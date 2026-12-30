//! What may enter a session, decided in the writer transaction that admits it.
//!
//! A receipt (`live_session_input_receipts`) is the one durable record of an
//! input, unique by `(owner_id, session_id, client_request_id)`. These checks
//! run in the same transaction that inserts it, so a Done click, a wake and two
//! concurrent sends always see each other.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::inputs::CONTROL_LEASE_TTL_SECS;
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use longhouse_catalog_core::timeline::WORKING_RAW_PHASES_SORTED;
use rusqlite::{Connection, OptionalExtension, Row};
use serde_json::{json, Value};

use crate::store::StoreError;
use crate::store_session_views::project_session_state_from_conn;

/// `live_session_input_receipts.origin` of an input a machine sent. A wake has
/// its own origin, `wake`; a human's is `user`.
pub(crate) const ORIGIN_AUTOMATION: &str = "automation";

/// The origin clients are served. The wire contract knows `user`, `wake` and
/// `longhouse`; an automated send reads as `user` there, and its text carries
/// the `<automated>` or directed-input envelope that names the sender.
pub(crate) fn served_origin(row: &Row<'_>) -> rusqlite::Result<String> {
    Ok(row
        .get::<_, Option<String>>("origin")?
        .filter(|s| !s.is_empty() && s != ORIGIN_AUTOMATION)
        .unwrap_or_else(|| "user".to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputRefusal {
    pub code: &'static str,
    pub message: String,
}

impl InputRefusal {
    pub fn to_json(&self) -> Value {
        json!({ "code": self.code, "message": self.message })
    }

    /// `error_json` of a receipt recorded only to show that its input was refused.
    pub fn receipt_error_json(&self) -> String {
        self.to_json().to_string()
    }
}

/// Whether a new automated input must be refused: the session is closed or
/// Done. Replays of an input already admitted never get here.
pub(crate) fn refuse_automated_input(
    conn: &Connection,
    session_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<Option<InputRefusal>, StoreError> {
    if let Some((_, _, projected)) =
        project_session_state_from_conn(conn, session_id, observed_at, true)?
    {
        if let Some((code, message)) = projected.automated_input_block() {
            return Ok(Some(InputRefusal {
                code,
                message: message.to_string(),
            }));
        }
    }
    Ok(None)
}

/// The work the catalog still records for a session, as stable reason codes.
/// It reads recorded state, not freshness: a machine that went quiet has not
/// proved that its work ended. Only an end (a settled turn, an ended run, an
/// answered or expired interaction, a delegation snapshot of zero) removes one.
pub(crate) fn live_work(
    conn: &Connection,
    session_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<Vec<&'static str>, StoreError> {
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let lease_floor_ts =
        format_sqlite_naive_utc(observed_at - Duration::seconds(CONTROL_LEASE_TTL_SECS));
    let exists = |sql: &str, binds: &[&dyn rusqlite::ToSql]| -> Result<bool, StoreError> {
        conn.query_row(&format!("SELECT EXISTS({sql})"), binds, |r| r.get(0))
            .map_err(StoreError::from)
    };
    let mut work = Vec::new();

    if exists(
        "SELECT 1 FROM live_console_turns WHERE session_id = ?1 AND state IN ('active', 'draining')",
        &[&session_id],
    )? {
        work.push("turn_running");
    }
    if exists(
        "SELECT 1 FROM live_console_turns WHERE session_id = ?1 AND state = 'starting' \
         UNION ALL \
         SELECT 1 FROM live_session_launch_attempts \
         WHERE session_id = ?1 AND state IN ('pending', 'dispatched') \
           AND (expires_at > ?2 OR (expires_at IS NULL AND created_at > ?3))",
        &[&session_id, &obs_ts, &lease_floor_ts],
    )? {
        work.push("starting");
    }
    // Every Console turn has a receipt, so a queued one is counted here once. A
    // message a running turn owns is that turn's work, not a second item.
    if exists(
        "SELECT 1 FROM live_session_input_receipts r \
         WHERE r.session_id = ?1 AND r.status IN ('queued', 'delivering') \
           AND NOT EXISTS (SELECT 1 FROM live_console_turns t \
                           WHERE t.receipt_id = r.id AND t.state != 'queued') \
         UNION ALL \
         SELECT 1 FROM live_console_turns WHERE session_id = ?1 AND state = 'queued'",
        &[&session_id],
    )? {
        work.push("input_queued");
    }
    if exists(
        "SELECT 1 FROM live_interaction_requests WHERE session_id = ?1 AND status = 'pending' \
           AND (expires_at IS NULL OR expires_at > ?2)",
        &[&session_id, &obs_ts],
    )? {
        work.push("interaction_pending");
    }

    let state: Option<(Option<String>, Option<String>, Option<String>, i64)> = conn
        .query_row(
            "SELECT activity_run_id, activity_kind, delegation_run_id, delegation_count \
             FROM live_session_state WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    // Activity and delegation belong to a run, and only the newest run is the
    // session's current one (the projector binds them the same way).
    let latest_run: Option<(String, String, bool)> = conn
        .query_row(
            "SELECT r.id, r.launch_origin, r.ended_at IS NOT NULL \
             FROM live_session_runs r \
             JOIN live_session_catalog c ON c.primary_thread_id = r.thread_id \
             WHERE c.session_id = ?1 ORDER BY r.started_at DESC, r.id DESC LIMIT 1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    if let (Some((activity_run, activity_kind, delegation_run, delegations)), Some(run)) =
        (state, latest_run)
    {
        let (run_id, launch_origin, ended) = run;
        let console_run = launch_origin == "console_turn";
        // A Console run's own turn says whether it works.
        if !console_run
            && !ended
            && activity_run.as_deref() == Some(run_id.as_str())
            && activity_kind.is_some_and(|k| {
                k == "compacting" || WORKING_RAW_PHASES_SORTED.contains(&k.as_str())
            })
        {
            work.push("agent_working");
        }
        // Background work outlives its Console turn, but not a terminal's exit.
        if delegations > 0
            && delegation_run.as_deref() == Some(run_id.as_str())
            && (console_run || !ended)
        {
            work.push("background_work");
        }
    }
    Ok(work)
}

/// The sentence a refused Done shows for [`live_work`]'s reasons.
pub(crate) fn live_work_message(work: &[&str]) -> String {
    let parts: Vec<&str> = work
        .iter()
        .map(|reason| match *reason {
            "turn_running" => "a running turn",
            "starting" => "a turn that is starting",
            "input_queued" => "a message waiting to be delivered",
            "interaction_pending" => "a question waiting for an answer",
            "agent_working" => "an agent at work",
            "background_work" => "background work",
            other => other,
        })
        .collect();
    format!(
        "This session still has {}. Stop it first, then mark the session Done.",
        parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use longhouse_catalog_core::runtime_events::RuntimeEventInput;
    use rusqlite::params;
    use serde_json::Map;
    use uuid::Uuid;

    use super::*;
    use crate::store_inputs::InputReceiptUpsertInput;
    use crate::writer_runtime::CatalogWriteStore;

    const OWNER: i64 = 1;
    const DEVICE: &str = "bench-device";

    /// One Console session on a real catalog schema. Turn times tick a second
    /// at a time from a few minutes ago, so their order is never a tie.
    struct Desk {
        dir: PathBuf,
        store: CatalogWriteStore,
        session: String,
        thread: String,
        clock: DateTime<Utc>,
    }

    impl Drop for Desk {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn create_session(store: &mut CatalogWriteStore, at: DateTime<Utc>) -> (String, String) {
        let session = Uuid::new_v4().to_string();
        let thread = Uuid::new_v4().to_string();
        let created = store
            .create_console_session(
                &object(json!({
                    "session_id": session,
                    "thread_id": thread,
                    "owner_id": OWNER,
                    "provider": "claude",
                    "device_id": DEVICE,
                    "cwd": "/project",
                })),
                at,
            )
            .unwrap();
        assert_eq!(created["created"], true);
        (session, thread)
    }

    impl Desk {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("longhouse-admission-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let db = dir.join("live.db");
            crate::schema::initialize_catalog_schema(&db).unwrap();
            let mut store = CatalogWriteStore::open(&db, None).unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO users (id, email) VALUES (?1, 'owner@example.com')",
                    [OWNER],
                )
                .unwrap();
            let clock = Utc::now() - Duration::minutes(5);
            let (session, thread) = create_session(&mut store, clock);
            Self {
                dir,
                store,
                session,
                thread,
                clock,
            }
        }

        fn tick(&mut self) -> DateTime<Utc> {
            self.clock += Duration::seconds(1);
            self.clock
        }

        fn enqueue(&mut self, client_request_id: &str, extra: Value) -> Value {
            let at = self.tick();
            let mut turn = object(json!({
                "session_id": self.session,
                "owner_id": OWNER,
                "message": format!("text of {client_request_id}"),
                "client_request_id": client_request_id,
            }));
            turn.extend(object(extra));
            self.store.enqueue_console_turn(&turn, at).unwrap().unwrap()
        }

        fn settle(&mut self, run_id: &str, state: &str) -> Value {
            let at = self.tick();
            let update = object(json!({
                "run_id": run_id,
                "session_id": self.session,
                "thread_id": self.thread,
                "provider": "claude",
                "device_id": DEVICE,
                "owner_id": OWNER,
                "state": state,
            }));
            let settled = self.store.update_console_turn(&update, at).unwrap();
            assert_eq!(settled["applied"], true, "{settled}");
            settled
        }

        /// A human turn that ran and ended; returns its run.
        fn finished_turn(&mut self, client_request_id: &str) -> String {
            let sent = self.enqueue(client_request_id, json!({}));
            let run_id = sent["turn"]["run_id"].as_str().unwrap().to_string();
            self.settle(&run_id, "active");
            self.settle(&run_id, "completed");
            run_id
        }

        fn mark_done(&mut self, done: bool) -> Value {
            self.mark_done_through(done, None, Utc::now())
        }

        fn mark_done_through(
            &mut self,
            done: bool,
            seen: Option<DateTime<Utc>>,
            at: DateTime<Utc>,
        ) -> Value {
            self.store
                .update_session_preferences(
                    &self.session,
                    OWNER,
                    Some(done),
                    seen,
                    None,
                    None,
                    None,
                    at,
                    None,
                    None,
                )
                .unwrap()
        }

        fn receipt(&self, client_request_id: &str, delivery: &str) -> InputReceiptUpsertInput {
            InputReceiptUpsertInput {
                receipt_id: None,
                owner_id: OWNER,
                session_id: self.session.clone(),
                provider: "claude".to_string(),
                text: format!("text of {client_request_id}"),
                intent: "steer".to_string(),
                status: "delivering".to_string(),
                client_request_id: Some(client_request_id.to_string()),
                payload_digest: None,
                device_id: Some(DEVICE.to_string()),
                thread_id: None,
                archive_session_input_id: None,
                control_command_id: None,
                delivery_request_id: Some(delivery.to_string()),
                error: None,
                expires_at: None,
                automated: false,
            }
        }

        fn receipts(&self, client_request_id: &str) -> i64 {
            self.store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND client_request_id = ?2",
                    params![self.session, client_request_id],
                    |r| r.get(0),
                )
                .unwrap()
        }

        /// Give the thread the provider id a wake names it by.
        fn name_provider_thread(&self) {
            let ts = format_sqlite_naive_utc(self.clock);
            self.store
                .conn
                .execute(
                    "INSERT INTO live_session_thread_aliases \
                     (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
                     VALUES (?1, 'claude', 'provider_session_id', 'native-1', ?2, ?2)",
                    params![self.thread, ts],
                )
                .unwrap();
        }

        /// Turns the wake started, as `settle_console_turns_from_runtime` answers.
        fn wake(&self, wake_id: &str) -> Vec<Value> {
            let event = RuntimeEventInput {
                runtime_key: format!("claude:{}", self.session),
                session_id: Some(self.session.clone()),
                thread_id: Some(self.thread.clone()),
                run_id: None,
                provider: "claude".to_string(),
                device_id: Some(DEVICE.to_string()),
                source: "claude_print".to_string(),
                kind: "wake_signal".to_string(),
                phase: None,
                tool_name: None,
                occurred_at: Utc::now(),
                freshness_ms: None,
                dedupe_key: format!("wake:{wake_id}"),
                payload: object(json!({
                    "wake_id": wake_id,
                    "provider_thread_id": "native-1",
                    "invocation_id": "invocation-1",
                })),
            };
            crate::store_runtime::settle_console_turns_from_runtime(
                &self.store.conn,
                &[event],
                Utc::now(),
            )
            .unwrap()
        }

        fn wake_receipt(&self, wake_id: &str) -> (String, String, Option<String>) {
            self.store
                .conn
                .query_row(
                    "SELECT status, origin, json_extract(error_json, '$.code') \
                     FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND client_request_id = ?2",
                    params![self.session, format!("wake:{wake_id}")],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        }
    }

    #[test]
    fn a_session_takes_any_number_of_automated_inputs_without_a_human() {
        let mut desk = Desk::new();
        for n in 0..30 {
            let sent = desk.enqueue(&format!("agent-{n}"), json!({"automated": true}));
            assert_eq!(sent["created"], true, "input {n}: {sent}");
            assert_eq!(
                sent["receipt"]["origin"], "user",
                "the wire contract has no `automation` origin"
            );
        }
        let replay = desk.enqueue("agent-3", json!({"automated": true}));
        assert_eq!(replay["created"], false);
        assert_eq!(replay["turn"]["client_request_id"], "agent-3");
        assert_eq!(desk.receipts("agent-3"), 1);
    }

    #[test]
    fn a_repeated_request_never_changes_the_receipt_it_already_has() {
        let mut desk = Desk::new();
        let first = desk.receipt("c-1", "delivery-1");
        let admitted = desk.store.upsert_input_receipt(&first).unwrap().unwrap();
        assert_eq!(admitted["created"], true);

        let again = desk.receipt("c-1", "delivery-2");
        let replay = desk.store.upsert_input_receipt(&again).unwrap().unwrap();
        assert_eq!(replay["created"], false);
        assert_eq!(replay["idempotency_conflict"], false);
        assert_eq!(replay["receipt"]["id"], admitted["receipt"]["id"]);
        assert_eq!(replay["receipt"]["delivery_request_id"], "delivery-1");

        let mut other = desk.receipt("c-1", "delivery-3");
        other.text = "different".to_string();
        let conflict = desk.store.upsert_input_receipt(&other).unwrap().unwrap();
        assert_eq!(conflict["created"], false);
        assert_eq!(conflict["idempotency_conflict"], true);
    }

    #[test]
    fn concurrent_requests_with_one_id_admit_one_input() {
        let desk = Desk::new();
        let db = desk.dir.join("live.db");
        let admitted: usize = std::thread::scope(|scope| {
            let sends: Vec<_> = (0..6)
                .map(|n| {
                    let input = desk.receipt("c-1", &format!("delivery-{n}"));
                    let db = &db;
                    scope.spawn(move || {
                        let mut store = CatalogWriteStore::open(db, None).unwrap();
                        let answer = store.upsert_input_receipt(&input).unwrap().unwrap();
                        usize::from(answer["created"] == true)
                    })
                })
                .collect();
            sends.into_iter().map(|send| send.join().unwrap()).sum()
        });
        assert_eq!(admitted, 1);
        assert_eq!(desk.receipts("c-1"), 1);
    }

    #[test]
    fn a_refused_steer_moves_to_a_turn_and_an_unknown_one_is_never_sent_again() {
        let mut desk = Desk::new();
        let running = desk.enqueue("human", json!({}));
        desk.settle(running["turn"]["run_id"].as_str().unwrap(), "active");

        let steer = desk.receipt("steer-1", "delivery-1");
        let admitted = desk.store.upsert_input_receipt(&steer).unwrap().unwrap();

        // Without the refused attempt's own id the outcome is not known.
        for refused in [Value::Null, json!("delivery-9")] {
            let answer = desk.enqueue("steer-1", json!({"refused_steer_delivery_id": refused}));
            assert_eq!(answer["receipt_only"], true);
            assert_eq!(answer["created"], false);
            assert!(answer["turn"].is_null());
        }

        let moved = desk.enqueue(
            "steer-1",
            json!({"refused_steer_delivery_id": "delivery-1"}),
        );
        assert_eq!(moved["created"], true);
        assert_eq!(moved["turn"]["state"], "queued");
        assert_eq!(moved["turn"]["receipt_id"], admitted["receipt"]["id"]);
        assert_eq!(moved["receipt"]["status"], "queued");
        assert_eq!(moved["receipt"]["intent"], "auto");
        assert_eq!(desk.receipts("steer-1"), 1);

        let replay = desk.enqueue(
            "steer-1",
            json!({"refused_steer_delivery_id": "delivery-1"}),
        );
        assert_eq!(replay["created"], false);
        assert_eq!(replay["turn"]["turn_id"], moved["turn"]["turn_id"]);
    }

    #[test]
    fn old_reopen_cannot_undo_a_new_done() {
        let mut desk = Desk::new();
        let first = desk.mark_done(true);
        let version = first["preferences"]["preference_version"].as_str().unwrap();
        let reopen = |desk: &mut Desk| desk.store.update_session_preferences(
            &desk.session, OWNER, Some(false), None, Some(version), None, None,
            Utc::now(), None, None,
        ).unwrap();
        assert_eq!(reopen(&mut desk)["updated"], true);
        assert_eq!(desk.mark_done(true)["updated"], true);
        assert_eq!(reopen(&mut desk)["version_changed"], true);
        assert_eq!(desk.mark_done(false)["updated"], true);
    }

    #[test]
    fn done_is_refused_while_turns_live_and_reopen_never_is() {
        let mut desk = Desk::new();
        let first = desk.enqueue("human-1", json!({}));
        let first_run = first["turn"]["run_id"].as_str().unwrap().to_string();
        let refused = desk.mark_done(true);
        assert_eq!(refused["live_work"], json!(["starting"]));
        assert_eq!(refused["updated"], false);
        assert!(refused["live_work_message"]
            .as_str()
            .unwrap()
            .contains("Stop it first"));

        desk.settle(&first_run, "active");
        assert_eq!(desk.mark_done(true)["live_work"], json!(["turn_running"]));
        desk.enqueue("human-2", json!({}));
        assert_eq!(
            desk.mark_done(true)["live_work"],
            json!(["turn_running", "input_queued"])
        );
        let reopened = desk.mark_done(false);
        assert_eq!(reopened["found"], true);
        assert!(reopened.get("live_work").is_none());

        // Ending the first turn starts the queued one, which is work as well.
        let settled = desk.settle(&first_run, "completed");
        assert_eq!(desk.mark_done(true)["live_work"], json!(["starting"]));
        let second_run = settled["next_turn"]["run_id"].as_str().unwrap().to_string();
        desk.settle(&second_run, "active");
        desk.settle(&second_run, "completed");

        let done = desk.mark_done(true);
        assert!(done.get("live_work").is_none(), "{done}");
        assert!(done["preferences"]["done_at"].is_string());
    }

    fn page(desk: &Desk, days_back: Option<i64>, limit: i64) -> Vec<Value> {
        let read =
            crate::store::CatalogReadStore::open_readonly(desk.dir.join("live.db")).unwrap();
        let request = crate::store_timeline::TimelineRequest {
            project: None,
            provider: None,
            environment: None,
            include_test: true,
            hide_autonomous: false,
            include_automation: true,
            include_hidden: false,
            device_id: None,
            days_back,
            limit,
            offset: 0,
            session_ids: None,
            owner_id: Some(OWNER),
            view: crate::store_timeline::TimelineView::Page,
        };
        let page = read.list_session_timeline(&request, None).unwrap();
        page["rows"].as_array().unwrap().clone()
    }

    fn page_ids(rows: &[Value]) -> Vec<&str> {
        rows.iter()
            .map(|row| row["facts"]["catalog"]["session_id"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn done_records_the_click_unless_a_result_was_not_seen() {
        let mut desk = Desk::new();
        desk.finished_turn("human-1");
        let first_result = desk.clock;
        let click = first_result + Duration::seconds(90);
        let done_at = |reply: Value| {
            let at = reply["preferences"]["done_at"].as_str().unwrap();
            DateTime::parse_from_rfc3339(at).unwrap().timestamp_micros()
        };
        let done = desk.mark_done_through(true, Some(first_result), click);
        assert_eq!(done_at(done), click.timestamp_micros());

        // The owner's screen still showed the first result: the second one
        // must keep the session Open, so Done stops at what was seen.
        desk.mark_done(false);
        desk.finished_turn("human-2");
        let done = desk.mark_done_through(true, Some(first_result), click);
        assert_eq!(done_at(done), first_result.timestamp_micros());
    }

    #[test]
    fn a_turn_after_done_is_when_the_session_opened_again() {
        let mut desk = Desk::new();
        desk.finished_turn("human-1");
        // A session without messages is not on the timeline.
        desk.store
            .conn
            .execute("UPDATE live_timeline_cards SET user_messages = 1", [])
            .unwrap();
        let done_at = desk.tick();
        desk.mark_done_through(true, None, done_at);
        assert!(page(&desk, None, 50)[0]["facts"]["console_opened_at"].is_null());

        desk.finished_turn("human-2");
        let reopened = page(&desk, None, 50)[0]["facts"]["console_opened_at"].clone();
        let at = DateTime::parse_from_rfc3339(reopened.as_str().unwrap()).unwrap();
        assert!(at > done_at && at < desk.clock);
        // Later turns belong to the same stretch in Open.
        desk.finished_turn("human-3");
        assert_eq!(
            page(&desk, None, 50)[0]["facts"]["console_opened_at"],
            reopened
        );
    }

    #[test]
    fn a_page_keeps_a_long_idle_session_that_was_just_marked_done() {
        let mut desk = Desk::new();
        desk.finished_turn("idle");
        let idle = desk.session.clone();
        let (recent, thread) = create_session(&mut desk.store, desk.clock);
        (desk.session, desk.thread) = (recent.clone(), thread);
        desk.finished_turn("recent");
        desk.mark_done_through(true, None, desk.clock);
        desk.session = idle.clone();
        desk.store
            .conn
            .execute_batch(&format!(
                "UPDATE live_timeline_cards SET user_messages = 1;
                 UPDATE live_timeline_cards SET last_activity_at = '2026-01-01 00:00:00',
                     started_at = '2026-01-01 00:00:00' WHERE session_id = '{idle}';
                 UPDATE live_session_catalog SET last_console_result_at = '2026-01-01 00:00:00'
                     WHERE session_id = '{idle}';"
            ))
            .unwrap();
        desk.mark_done(true);
        // Both window paths: up to SEEK_WINDOW_MAX_DAYS and beyond it.
        for days_back in [Some(14), Some(60), None] {
            assert_eq!(page_ids(&page(&desk, days_back, 50)), [&*idle, &*recent]);
            assert_eq!(page_ids(&page(&desk, days_back, 1)), [&*idle]);
        }
    }

    #[test]
    fn done_is_refused_for_an_open_question_and_for_stale_background_work() {
        let mut desk = Desk::new();
        let run_id = desk.finished_turn("human");
        let past = format_sqlite_naive_utc(desk.clock);

        desk.store
            .conn
            .execute(
                "INSERT INTO live_interaction_requests \
                 (id, session_id, runtime_key, provider, request_key, kind, status, \
                  projection_json, occurred_at, last_seen_at) \
                 VALUES ('q-1', ?1, 'claude:1', 'claude', 'k-1', 'question', 'pending', '{}', ?2, ?2)",
                params![desk.session, past],
            )
            .unwrap();
        assert_eq!(
            desk.mark_done(true)["live_work"],
            json!(["interaction_pending"])
        );
        desk.store
            .conn
            .execute(
                "UPDATE live_interaction_requests SET status = 'resolved'",
                [],
            )
            .unwrap();

        // The machine went quiet: its last count expired, but nothing ended it.
        desk.store
            .conn
            .execute(
                "INSERT INTO live_session_state \
                 (session_id, updated_at, delegation_run_id, delegation_count, delegation_valid_until) \
                 VALUES (?1, ?2, ?3, 2, ?2) \
                 ON CONFLICT (session_id) DO UPDATE SET \
                     delegation_run_id = excluded.delegation_run_id, \
                     delegation_count = excluded.delegation_count, \
                     delegation_valid_until = excluded.delegation_valid_until",
                params![desk.session, past, run_id],
            )
            .unwrap();
        assert_eq!(
            desk.mark_done(true)["live_work"],
            json!(["background_work"])
        );

        desk.store
            .conn
            .execute("UPDATE live_session_state SET delegation_count = 0", [])
            .unwrap();
        assert!(desk.mark_done(true).get("live_work").is_none());
    }

    #[test]
    fn done_and_a_wake_always_see_each_other() {
        // Done first: the wake does not run, and says why once.
        let mut desk = Desk::new();
        desk.finished_turn("human");
        desk.name_provider_thread();
        assert!(desk.mark_done(true).get("live_work").is_none());
        for _ in 0..2 {
            assert!(desk.wake("w-1").is_empty());
        }
        assert_eq!(desk.receipts("wake:w-1"), 1);
        let (status, origin, code) = desk.wake_receipt("w-1");
        assert_eq!((status.as_str(), origin.as_str()), ("failed", "wake"));
        assert_eq!(code.as_deref(), Some("session_done"));

        // The owner's own message still goes in, and a refused wake does not
        // stand in the way of the next Done.
        let human = desk.enqueue("human-again", json!({}));
        assert_eq!(human["created"], true);

        // Wake first: Done sees the turn it started.
        let mut desk = Desk::new();
        desk.finished_turn("human");
        desk.name_provider_thread();
        assert_eq!(desk.wake("w-1").len(), 1);
        assert_eq!(desk.mark_done(true)["live_work"], json!(["starting"]));
    }

    #[test]
    fn wake_turn_inherits_previous_invocation_model_and_effort_not_unsent_patch() {
        let mut desk = Desk::new();
        let turn1 = desk.enqueue(
            "human-t1",
            json!({
                "model": "claude-sonnet-4-5",
                "effort": "low",
            }),
        );
        let run1 = turn1["turn"]["run_id"].as_str().unwrap().to_string();
        desk.store
            .conn
            .execute(
                "UPDATE live_console_turns SET state = 'completed', invocation_id = 'invocation-1' \
                 WHERE run_id = ?1",
                params![run1],
            )
            .unwrap();
        desk.name_provider_thread();

        // Simulate an unsent composer dropdown PATCH on the thread while the
        // invocation is parked.
        let patch_ts = format_sqlite_naive_utc(desk.clock + chrono::Duration::seconds(5));
        desk.store
            .conn
            .execute(
                "UPDATE live_session_threads \
                 SET provider_config_json = ?1, config_updated_at = ?2 \
                 WHERE id = ?3",
                params![
                    json!({"model": "claude-opus-5-5", "effort": "max"}).to_string(),
                    patch_ts,
                    desk.thread,
                ],
            )
            .unwrap();

        let wakes = desk.wake("w-cfg");
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        let wake_turn = &wakes[0]["turn"];
        assert_eq!(wake_turn["origin"], "wake", "{wake_turn}");
        assert_eq!(
            wake_turn["provider_config"]["model"], "claude-sonnet-4-5",
            "wake turn must inherit previous invocation model, not NULL or unsent PATCH"
        );
        assert_eq!(
            wake_turn["provider_config"]["effort"], "low",
            "wake turn must inherit previous invocation effort, not unsent PATCH"
        );

        // Even though the wake row was created AFTER the PATCH and carries the
        // old invocation's Sonnet/low config, a subsequent user send that omits
        // model/effort must still inherit the user's PATCHed Opus/max config.
        let follow_up = desk.enqueue("human-after-wake", json!({}));
        assert_eq!(
            follow_up["turn"]["provider_config"]["model"], "claude-opus-5-5",
            "wake turn must not discard the user's PATCHed model: {follow_up}"
        );
        assert_eq!(
            follow_up["turn"]["provider_config"]["effort"], "max",
            "wake turn must not discard the user's PATCHed effort: {follow_up}"
        );
    }

    #[test]
    fn a_done_target_refuses_an_agents_message_but_replays_an_earlier_one() {
        let mut desk = Desk::new();
        desk.finished_turn("human");
        let (sender, _) = create_session(&mut desk.store, desk.clock);
        let target = desk.session.clone();
        let send = |desk: &mut Desk, id: &str| {
            desk.store
                .create_directed_input(OWNER, &sender, &target, "hello", None, id, Utc::now())
                .unwrap()
        };
        let before = send(&mut desk, "di-1");
        assert_eq!(before["created"], true);
        assert!(desk.mark_done(true).get("live_work").is_none());

        let replay = send(&mut desk, "di-1");
        assert_eq!(replay["created"], false);
        assert_eq!(
            replay["directed_input"]["id"],
            before["directed_input"]["id"]
        );

        let refused = send(&mut desk, "di-2");
        assert_eq!(refused["blocked"]["code"], "session_done");
        assert!(refused["directed_input"].is_null());
        let stored: i64 = desk
            .store
            .conn
            .query_row("SELECT COUNT(*) FROM directed_inputs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 1);

        // A machine-token turn meets the same rule; reopening lifts it.
        let turn = desk.enqueue("agent-1", json!({"automated": true}));
        assert_eq!(turn["blocked"]["code"], "session_done");
        desk.mark_done(false);
        let turn = desk.enqueue("agent-1", json!({"automated": true}));
        assert_eq!(turn["created"], true);
    }
}
