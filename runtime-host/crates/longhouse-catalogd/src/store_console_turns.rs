//! SQLite implementations for `session.console.turn.enqueue.v2` and
//! `session.console.turn.update.v2`, plus reusable Helm ownership & Console turn
//! settlement helpers.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::inputs::CONTROL_LEASE_TTL_SECS;
use longhouse_catalog_core::session_views::{resolve_console_effort, sendable_model};
use longhouse_catalog_core::time::{format_sqlite_naive_utc, parse_sqlite_utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use uuid::Uuid;

use crate::store::StoreError;
use crate::store_console::live_thread_source_path;
use crate::store_input_admission::{refuse_automated_input, ORIGIN_AUTOMATION};
use crate::store_inputs::{console_turns_with_reporting_run, load_full_receipt_dto, TurnBrief};
use crate::store_visibility_ws::{
    console_turn_from_row, live_console_turn_dto, ConsoleTurnRow, CONSOLE_TURN_COLS,
    CONSOLE_TURN_COL_COUNT, CONSOLE_TURN_T_COLS,
};
use crate::writer_runtime::CatalogWriteStore;

fn is_terminal_turn_state(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "cancelled")
}

fn receipt_error_code(error_json: Option<&str>) -> Option<String> {
    let raw = error_json?;
    let val: Value = serde_json::from_str(raw).ok()?;
    let code = val.get("code")?.as_str()?.trim();
    if code.is_empty() {
        None
    } else {
        Some(code.to_string())
    }
}

fn console_turn_attachments_digest(attachments_json: Option<&str>) -> Option<String> {
    let raw = attachments_json?;
    let val: Value = serde_json::from_str(raw).ok()?;
    val.get("digest")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// A turn someone sent. Wakes repeat an earlier turn's choice.
pub(crate) const LATEST_CHOSEN_TURN: &str = "SELECT model, effort, created_at \
    FROM live_console_turns \
    WHERE thread_id = ?1 AND COALESCE(origin, 'user') <> 'wake' \
    ORDER BY created_at DESC, id DESC LIMIT 1";

/// When a terminal last took the thread over. Any run a Console turn did not
/// start is one, as in `thread_has_active_helm_ownership`.
const LATEST_TERMINAL_RUN: &str = "SELECT started_at FROM live_session_runs \
    WHERE thread_id = ?1 AND COALESCE(launch_origin, '') NOT IN ('', 'console_turn') \
    ORDER BY started_at DESC LIMIT 1";

/// The model and effort of the newest response the provider recorded, if it
/// came at or after `since`.
/// Placeholder rows (`<synthetic>`) can follow it, never many in a row.
pub(crate) fn last_ran_config(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    since: Option<DateTime<Utc>>,
) -> Result<(Option<String>, Option<String>), StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT payload_json, at FROM session_provider_facts \
         INDEXED BY ix_session_provider_facts_session_kind_latest \
         WHERE session_id = ?1 AND kind = 'step.usage' \
         ORDER BY at DESC, source_position DESC, id DESC LIMIT 4",
    )?;
    let mut rows = stmt.query([session_id])?;
    while let Some(row) = rows.next()? {
        if since.is_some() && parse_sqlite_utc(&row.get::<_, String>(1)?) < since {
            break;
        }
        let Ok(usage) = serde_json::from_str::<Value>(&row.get::<_, String>(0)?) else {
            continue;
        };
        let Some(name) = usage["model"].as_str().filter(|m| !m.starts_with('<')) else {
            continue;
        };
        let model = sendable_model(provider, name, usage["native_provider"].as_str());
        let effort = resolve_console_effort(provider, usage["effort"].as_str()).unwrap_or(None);
        return Ok((model, effort));
    }
    Ok((None, None))
}

/// Resolve the effective `(model, effort)` a new Console turn on `thread_id`
/// would inherit when a send omits `model` or `effort`.
///
/// Mirrors the precedence between `live_session_threads.provider_config_json`
/// (written by `PATCH .../config` with `config_updated_at`) and the latest turn
/// row: if `config_updated_at >= latest_turn.created_at`, the thread config
/// wins (even when it clears a field back to `None`); otherwise the latest
/// turn's own config wins with thread config as fallback.
///
/// A terminal that ran after the last choice here, or before any, decides
/// instead: the session keeps the model and effort it last ran on.
pub(crate) fn resolve_effective_thread_config(
    conn: &Connection,
    thread_id: &str,
    pconf_raw: Option<&str>,
    config_updated_at_raw: Option<&str>,
) -> Result<(Option<String>, Option<String>), StoreError> {
    let latest_turn_meta: Option<(Option<String>, Option<String>, Option<String>)> = conn
        .prepare_cached(LATEST_CHOSEN_TURN)?
        .query_row([thread_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .optional()
        .map_err(StoreError::from)?;
    let (latest_turn_model, latest_turn_effort, latest_turn_created_at) = match latest_turn_meta {
        Some((m, e, c)) => (
            m.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
            e.map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            c.as_deref().and_then(parse_sqlite_utc),
        ),
        None => (None, None, None),
    };
    let config_updated_at = config_updated_at_raw.and_then(parse_sqlite_utc);
    let config_is_authoritative = match (config_updated_at, latest_turn_created_at) {
        (Some(cfg_dt), Some(turn_dt)) => cfg_dt >= turn_dt,
        (Some(_), None) => true,
        (None, _) => false,
    };
    let pconf_parsed = pconf_raw.and_then(|s| serde_json::from_str::<Value>(s).ok());
    let pconf_model = pconf_parsed
        .as_ref()
        .and_then(|v| v.get("model").and_then(|m| m.as_str()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let pconf_effort = pconf_parsed
        .as_ref()
        .and_then(|v| v.get("effort").and_then(|e| e.as_str()))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let chosen_at = config_updated_at.max(latest_turn_created_at);
    let never_chosen = chosen_at.is_none() && pconf_model.is_none() && pconf_effort.is_none();
    let terminal_at = conn
        .prepare_cached(LATEST_TERMINAL_RUN)?
        .query_row([thread_id], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten()
        .and_then(|at| parse_sqlite_utc(&at))
        .filter(|at| chosen_at.is_some_and(|chosen| *at > chosen));
    if never_chosen || terminal_at.is_some() {
        let (session_id, provider): (String, String) = conn
            .prepare_cached("SELECT session_id, provider FROM live_session_threads WHERE id = ?1")?
            .query_row([thread_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let ran = last_ran_config(conn, &session_id, &provider, terminal_at)?;
        if never_chosen || ran.0.is_some() {
            return Ok(ran);
        }
    }

    let thread_model = if config_is_authoritative {
        pconf_model
    } else {
        latest_turn_model.or(pconf_model)
    };
    let thread_effort = if config_is_authoritative {
        pconf_effort
    } else {
        latest_turn_effort.or(pconf_effort)
    };
    Ok((thread_model, thread_effort))
}

/// Mirrors `zerg.services.helm_ownership.thread_has_active_helm_ownership`.
pub(crate) fn thread_has_active_helm_ownership(
    conn: &Connection,
    thread_id: &str,
) -> Result<bool, StoreError> {
    let mut open_run_ids: Vec<String> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, launch_origin FROM live_session_runs \
                 WHERE thread_id = ?1 AND ended_at IS NULL",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map([thread_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            })
            .map_err(StoreError::from)?;
        for row in rows {
            let (rid, origin) = row.map_err(StoreError::from)?;
            let norm = origin.as_deref().unwrap_or("").trim();
            if !norm.is_empty() && norm != "console_turn" {
                return Ok(true);
            }
            open_run_ids.push(rid);
        }
    }
    if open_run_ids.is_empty() {
        return Ok(false);
    }
    for chunk in open_run_ids.chunks(500) {
        let ph: String = (1..=chunk.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "SELECT 1 FROM live_session_connections \
             WHERE run_id IN ({ph}) AND released_at IS NULL \
               AND acquisition_kind IN ('spawned_control', 'adopted_control') \
               AND LOWER(COALESCE(state, '')) NOT IN ('released', 'ended') \
             LIMIT 1"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let found: Option<i64> = stmt
            .query_row(rusqlite::params_from_iter(chunk.iter()), |r| r.get(0))
            .optional()
            .map_err(StoreError::from)?;
        if found.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn console_turn_dispatch_dto(
    conn: &Connection,
    turn: &ConsoleTurnRow,
    observed_at: DateTime<Utc>,
) -> Result<Value, StoreError> {
    let rec: Option<(String, Option<String>, Option<String>)> = match &turn.receipt_id {
        Some(rid) => conn
            .query_row(
                "SELECT text, client_request_id, error_json FROM live_session_input_receipts \
                 WHERE id = ?1 LIMIT 1",
                [rid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(StoreError::from)?,
        None => None,
    };
    let pconf: Option<String> = conn
        .query_row(
            "SELECT provider_config_json FROM live_session_threads WHERE id = ?1 LIMIT 1",
            [&turn.thread_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .flatten();
    let src_path = live_thread_source_path(conn, &turn.thread_id, &turn.provider)?;
    let (msg, crid, err_code) = match rec {
        Some((t, c, e)) => (Some(t), c, receipt_error_code(e.as_deref())),
        None => (None, None, None),
    };
    let empty_reporting = HashSet::new();
    Ok(live_console_turn_dto(
        turn,
        msg.as_deref(),
        crid.as_deref(),
        pconf.as_deref(),
        src_path.as_deref(),
        err_code.as_deref(),
        observed_at,
        &empty_reporting,
    ))
}

/// The provider took this run's prompt: its receipt, if still sending, now
/// reads as delivered. A receipt already settled (delivered, failed,
/// cancelled) is left as it is, so a repeated signal changes nothing.
pub(crate) fn mark_console_prompt_delivered(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    provider: &str,
    device_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let changed = conn
        .execute(
            "UPDATE live_session_input_receipts \
             SET status = 'delivered', updated_at = ?6 \
             WHERE status = 'delivering' AND id = ( \
                 SELECT receipt_id FROM live_console_turns \
                 WHERE run_id = ?1 AND session_id = ?2 AND thread_id = ?3 \
                   AND provider = ?4 AND device_id = ?5 \
                   AND state IN ('starting', 'active', 'draining') \
                 LIMIT 1)",
            params![
                run_id,
                session_id,
                thread_id,
                provider,
                device_id,
                format_sqlite_naive_utc(now)
            ],
        )
        .map_err(StoreError::from)?;
    Ok(changed > 0)
}

/// The provider's answer to the command this run started with
/// (`{name, ran, turn_started?}`), kept on the run's receipt as a command
/// sent into a running turn keeps its own. Anything else is ignored.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record_console_command_answer(
    conn: &Connection,
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    provider: &str,
    device_id: &str,
    command: &Value,
    now: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let Some(obj) = command.as_object() else {
        return Ok(false);
    };
    let name_ok = obj
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|n| !n.trim().is_empty() && n.len() <= 64);
    if !name_ok
        || !obj.get("ran").is_some_and(Value::is_boolean)
        || obj.get("turn_started").is_some_and(|v| !v.is_boolean())
        || obj
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "ran" | "turn_started"))
    {
        return Ok(false);
    }
    let changed = conn
        .execute(
            "UPDATE live_session_input_receipts \
             SET command_json = ?6, updated_at = ?7 \
             WHERE id = ( \
                 SELECT receipt_id FROM live_console_turns \
                 WHERE run_id = ?1 AND session_id = ?2 AND thread_id = ?3 \
                   AND provider = ?4 AND device_id = ?5 \
                 LIMIT 1)",
            params![
                run_id,
                session_id,
                thread_id,
                provider,
                device_id,
                command.to_string(),
                format_sqlite_naive_utc(now)
            ],
        )
        .map_err(StoreError::from)?;
    Ok(changed > 0)
}

pub(crate) fn starting_console_turn_dto(
    conn: &Connection,
    thread_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<Option<Value>, StoreError> {
    let tq = format!(
        "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns \
         WHERE thread_id = ?1 AND state = 'starting' \
         ORDER BY created_at ASC, id ASC LIMIT 1"
    );
    let starting: Option<ConsoleTurnRow> = conn
        .query_row(&tq, [thread_id], console_turn_from_row)
        .optional()
        .map_err(StoreError::from)?;
    match starting {
        Some(t) => Ok(Some(console_turn_dispatch_dto(conn, &t, observed_at)?)),
        None => Ok(None),
    }
}

/// The adapter's terminal signal is a Console turn's only result, and it is
/// applied here inside the same transaction as `apply_session_runtime`: turn
/// result, run end, released connections, unread stamp and the next FIFO claim
/// commit together. A two-transaction path could serve an ended run under an
/// `active` turn and wedge the thread's FIFO. Console runs have no local
/// process, so their liveness horizon is the dispatch turn state.
///
/// `prompt_delivered` is false when the turn became active before its
/// provider held the prompt; its receipt then stays sending until
/// [`mark_console_prompt_delivered`] or the turn's end.
#[allow(clippy::too_many_arguments)]
pub(crate) fn settle_console_turn(
    conn: &Connection,
    turn: &ConsoleTurnRow,
    receipt_status: Option<&str>,
    next_state: &str,
    prompt_delivered: bool,
    error: Option<&str>,
    error_code: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<Value>, StoreError> {
    let now_ts = format_sqlite_naive_utc(now);
    let observed_now = Utc::now();

    if is_terminal_turn_state(next_state) {
        conn.execute(
            "UPDATE live_console_turns \
             SET state = ?1, updated_at = ?2, error = ?3, terminal_at = ?2 \
             WHERE id = ?4",
            params![next_state, now_ts, error, turn.id],
        )
        .map_err(StoreError::from)?;
    } else {
        conn.execute(
            "UPDATE live_console_turns \
             SET state = ?1, updated_at = ?2, error = ?3 \
             WHERE id = ?4",
            params![next_state, now_ts, error, turn.id],
        )
        .map_err(StoreError::from)?;
    }

    if let Some(ref rid) = turn.receipt_id {
        let stopped_after_delivery =
            next_state == "cancelled" && receipt_status == Some("delivered");
        let new_rec_status: Option<&str> =
            if next_state == "completed" || (next_state == "active" && prompt_delivered) {
                Some("delivered")
            } else if next_state == "failed" {
                Some("failed")
            } else if next_state == "cancelled" && !stopped_after_delivery {
                Some("cancelled")
            } else {
                None
            };
        let err_json: Option<String> = match error {
            Some(e) if !e.is_empty() && !stopped_after_delivery => {
                serde_json::to_string(&json!({ "code": error_code, "message": e })).ok()
            }
            _ => None,
        };
        if let Some(st) = new_rec_status {
            conn.execute(
                "UPDATE live_session_input_receipts \
                 SET status = ?1, error_json = ?2, updated_at = ?3 \
                 WHERE id = ?4",
                params![st, err_json, now_ts, rid],
            )
            .map_err(StoreError::from)?;
        } else {
            conn.execute(
                "UPDATE live_session_input_receipts \
                 SET error_json = ?1, updated_at = ?2 \
                 WHERE id = ?3",
                params![err_json, now_ts, rid],
            )
            .map_err(StoreError::from)?;
        }
    }

    if !is_terminal_turn_state(next_state) {
        return Ok(None);
    }

    conn.execute(
        "UPDATE live_session_catalog \
         SET last_console_result_at = ?1, last_console_result_outcome = ?2, updated_at = ?1 \
         WHERE session_id = ?3",
        params![now_ts, next_state, turn.session_id],
    )
    .map_err(StoreError::from)?;

    if let Some(ref run_id) = turn.run_id {
        let exit_status = error_code.filter(|s| !s.is_empty()).unwrap_or(next_state);
        conn.execute(
            "UPDATE live_session_runs \
             SET ended_at = COALESCE(ended_at, ?1), \
                 exit_status = CASE WHEN exit_status IS NULL OR exit_status = '' THEN ?2 ELSE exit_status END \
             WHERE id = ?3",
            params![now_ts, exit_status, run_id],
        )
        .map_err(StoreError::from)?;
        conn.execute(
            "UPDATE live_session_connections \
             SET state = 'ended', released_at = ?1, last_health_at = ?1, \
                 can_send_input = 0, can_interrupt = 0, can_terminate = 0, \
                 can_tail_output = 0, can_resume = 0 \
             WHERE run_id = ?2 AND released_at IS NULL",
            params![now_ts, run_id],
        )
        .map_err(StoreError::from)?;
    }

    // If this turn failed, do not run queued follow-ups out of order behind
    // it: fail them in the same transaction with a retryable reason so the
    // user sees clearly that they were never sent.
    if next_state == "failed" {
        const PRIOR_FAILED_MSG: &str = "Not sent because an earlier message failed";
        let prior_failed_err = serde_json::to_string(&json!({
            "code": "prior_turn_failed",
            "message": PRIOR_FAILED_MSG,
        }))
        .ok();
        conn.execute(
            "UPDATE live_session_input_receipts \
             SET status = 'failed', error_json = ?1, updated_at = ?2 \
             WHERE id IN ( \
                 SELECT receipt_id FROM live_console_turns \
                 WHERE thread_id = ?3 AND state = 'queued' AND receipt_id IS NOT NULL \
             )",
            params![prior_failed_err, now_ts, turn.thread_id],
        )
        .map_err(StoreError::from)?;
        conn.execute(
            "UPDATE live_console_turns \
             SET state = 'failed', error = ?1, updated_at = ?2, terminal_at = ?2 \
             WHERE thread_id = ?3 AND state = 'queued'",
            params![PRIOR_FAILED_MSG, now_ts, turn.thread_id],
        )
        .map_err(StoreError::from)?;
        return Ok(None);
    }

    // Claim the next queued FIFO turn on this thread, if any.
    let next_q = format!(
        "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns \
         WHERE thread_id = ?1 AND state = 'queued' \
         ORDER BY created_at ASC, id ASC LIMIT 1"
    );
    let next_turn: Option<ConsoleTurnRow> = conn
        .query_row(&next_q, [&turn.thread_id], console_turn_from_row)
        .optional()
        .map_err(StoreError::from)?;
    let Some(next_turn) = next_turn else {
        return Ok(None);
    };

    let resume_alias: Option<String> = conn
        .query_row(
            "SELECT alias_value FROM live_session_thread_aliases \
             WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'provider_session_id' \
             ORDER BY last_seen_at DESC, first_seen_at DESC, id DESC LIMIT 1",
            params![next_turn.thread_id, next_turn.provider],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .filter(|s: &String| !s.trim().is_empty());

    let mut fork_prov_tid = next_turn.fork_from_provider_thread_id.clone();
    let mut fork_sid = next_turn.fork_from_session_id.clone();
    let mut prompt_prefix = next_turn.provider_prompt_prefix.clone();

    if resume_alias.is_some() {
        fork_prov_tid = None;
        fork_sid = None;
        prompt_prefix = None;
    } else if fork_sid.is_none() && fork_prov_tid.is_none() && prompt_prefix.is_none() {
        let branch_kind: Option<String> = conn
            .query_row(
                "SELECT branch_kind FROM live_session_threads WHERE id = ?1 LIMIT 1",
                [&next_turn.thread_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?
            .flatten();
        if branch_kind.as_deref() == Some("continuation") {
            let mut stmt = conn
                .prepare(
                    "SELECT state, fork_from_provider_thread_id, fork_from_session_id, \
                            provider_prompt_prefix \
                     FROM live_console_turns \
                     WHERE thread_id = ?1 AND id != ?2 \
                     ORDER BY created_at DESC, id DESC",
                )
                .map_err(StoreError::from)?;
            let earlier: Vec<(String, Option<String>, Option<String>, Option<String>)> = stmt
                .query_map(params![next_turn.thread_id, next_turn.id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .map_err(StoreError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;
            if !earlier.is_empty()
                && earlier
                    .iter()
                    .all(|(st, _, _, _)| matches!(st.as_str(), "failed" | "cancelled"))
            {
                fork_prov_tid = earlier[0].1.clone();
                fork_sid = earlier[0].2.clone();
                prompt_prefix = earlier[0].3.clone();
            }
        }
    }

    let next_run_id = Uuid::new_v4().to_string();
    conn.execute(
        "UPDATE live_console_turns \
         SET run_id = ?1, state = 'starting', resume_provider_thread_id = ?2, \
             fork_from_provider_thread_id = ?3, fork_from_session_id = ?4, \
             provider_prompt_prefix = ?5, updated_at = ?6 \
         WHERE id = ?7 AND state = 'queued'",
        params![
            next_run_id,
            resume_alias,
            fork_prov_tid,
            fork_sid,
            prompt_prefix,
            now_ts,
            next_turn.id,
        ],
    )
    .map_err(StoreError::from)?;

    if let Some(ref nrid) = next_turn.receipt_id {
        conn.execute(
            "UPDATE live_session_input_receipts \
             SET status = 'delivering', delivery_request_id = ?1, updated_at = ?2 \
             WHERE id = ?3",
            params![next_run_id, now_ts, nrid],
        )
        .map_err(StoreError::from)?;
    }

    conn.execute(
        "INSERT INTO live_session_runs (\
            id, thread_id, provider, host_id, cwd, launch_origin, started_at\
         ) VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
        params![
            next_run_id,
            next_turn.thread_id,
            next_turn.provider,
            next_turn.device_id,
            next_turn.cwd,
            now_ts,
        ],
    )
    .map_err(StoreError::from)?;

    let reload_q =
        format!("SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE id = ?1 LIMIT 1");
    let updated_next = conn
        .query_row(&reload_q, [&next_turn.id], console_turn_from_row)
        .map_err(StoreError::from)?;
    Ok(Some(console_turn_dispatch_dto(
        conn,
        &updated_next,
        observed_now,
    )?))
}

impl CatalogWriteStore {
    /// Admit one Console turn, or replay the turn or receipt its
    /// `client_request_id` already has.
    ///
    /// `automated` marks input no human sent: it must pass
    /// `refuse_automated_input` (answered as `blocked`). When a running turn
    /// definitely refused this same request as a steer, its receipt comes back
    /// with `refused_steer_delivery_id` naming that attempt, and the receipt
    /// moves to the new turn in this transaction. Any other receipt with no
    /// turn was steered, or may have been, and is only reported back
    /// (`receipt_only`), never sent again.
    pub fn enqueue_console_turn(
        &mut self,
        data: &Map<String, Value>,
        created_at: DateTime<Utc>,
    ) -> Result<Result<Value, (&'static str, String)>, StoreError> {
        let session_id = data["session_id"].as_str().unwrap_or("");
        let owner_id = data["owner_id"].as_i64().unwrap_or(0);
        let message = data["message"].as_str().unwrap_or("");
        let client_request_id = data["client_request_id"].as_str().unwrap_or("");
        let intent = data
            .get("intent")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("auto");

        let report_id: Option<String> = match data.get("report_id") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                Some(u) => Some(u.to_string()),
                None => return Ok(Err(("invalid_request", "invalid report_id".to_string()))),
            },
        };
        let attachment_refs: Vec<Value> = match data.get("attachments") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(arr)) if arr.iter().all(|v| v.is_object()) => arr.clone(),
            _ => return Ok(Err(("invalid_request", "invalid attachments".to_string()))),
        };
        let attachments_digest: Option<String> = data
            .get("attachments_digest")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let requested_receipt_id: Option<String> = match data.get("receipt_id") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                Some(u) => Some(u.to_string()),
                None => return Ok(Err(("invalid_request", "invalid receipt_id".to_string()))),
            },
        };
        let attachments_json: Option<String> =
            if !attachment_refs.is_empty() || attachments_digest.is_some() {
                serde_json::to_string(&json!({
                    "digest": attachments_digest,
                    "refs": attachment_refs,
                }))
                .ok()
            } else {
                None
            };
        let has_model_key = data.contains_key("model");
        let explicit_model = data
            .get("model")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let has_effort_key = data.contains_key("effort");
        let automated = data.get("automated").and_then(Value::as_bool) == Some(true);
        let refused_steer_delivery_id = data
            .get("refused_steer_delivery_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let now_ts = format_sqlite_naive_utc(created_at);
        let lease_floor_ts =
            format_sqlite_naive_utc(created_at - Duration::seconds(CONTROL_LEASE_TTL_SECS));
        let observed_now = Utc::now();

        self.with_write_tx(|conn| {
            if let Some(refusal) = crate::store_shadow_resume::prepare_console_target(conn, session_id, owner_id, Utc::now())? {
                return Ok(Ok(refusal));
            }
            let sess_row: Option<(Option<String>, Option<String>, String)> = conn
                .query_row(
                    "SELECT primary_thread_id, origin_kind, provider FROM live_session_catalog WHERE session_id = ?1",
                    [session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((Some(thread_id), origin_kind, provider)) = sess_row else {
                return Ok(Ok(json!({ "found": false })));
            };
            let is_console_origin = origin_kind
                .as_deref()
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("console");
            let thr_row: Option<(
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = conn
                .query_row(
                    "SELECT device_id, cwd, provider_config_json, branch_kind, config_updated_at \
                     FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [&thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((Some(device_id), Some(cwd), pconf_raw, branch_kind, config_updated_at_raw)) =
                thr_row.filter(|(d, c, _, _, _)| {
                    d.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                        && c.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                })
            else {
                return Ok(Ok(json!({ "found": true, "unavailable": "execution_target_missing" })));
            };

            let config_updated_at = config_updated_at_raw
                .as_deref()
                .and_then(parse_sqlite_utc);
            let (thread_model, thread_effort) = resolve_effective_thread_config(
                conn,
                &thread_id,
                pconf_raw.as_deref(),
                config_updated_at_raw.as_deref(),
            )?;
            let turn_model = if has_model_key {
                explicit_model.clone()
            } else {
                thread_model
            };
            let requested_effort = if has_effort_key {
                let raw = data.get("effort").and_then(|v| v.as_str());
                match resolve_console_effort(&provider, raw) {
                    Ok(v) => v,
                    Err(msg) => {
                        return Ok(Ok(json!({ "found": true, "invalid_effort": msg })));
                    }
                }
            } else {
                None
            };
            let turn_effort = if has_effort_key {
                requested_effort.clone()
            } else {
                thread_effort
            };

            // Idempotent replay by (owner_id, session_id, client_request_id).
            let mut refused_steer_receipt: Option<String> = None;
            let existing_rec: Option<(
                String,
                String,
                Option<String>,
                Option<String>,
                String,
                Option<String>,
            )> = conn
                .query_row(
                    "SELECT id, text, client_request_id, error_json, status, delivery_request_id \
                     FROM live_session_input_receipts \
                     WHERE owner_id = ?1 AND session_id = ?2 AND client_request_id = ?3 LIMIT 1",
                    params![owner_id, session_id, client_request_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let existing_turn: Option<ConsoleTurnRow> = match &existing_rec {
                Some((rec_id, ..)) => conn
                    .query_row(
                        &format!(
                            "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns \
                             WHERE receipt_id = ?1 LIMIT 1"
                        ),
                        [rec_id],
                        console_turn_from_row,
                    )
                    .optional()
                    .map_err(StoreError::from)?,
                None => None,
            };
            if let (Some((rec_id, rec_text, _, _, rec_status, rec_delivery)), None) =
                (&existing_rec, &existing_turn)
            {
                let refused_here = rec_status == "delivering"
                    && refused_steer_delivery_id.is_some()
                    && rec_delivery.as_deref() == refused_steer_delivery_id
                    && rec_text == message;
                if refused_here {
                    refused_steer_receipt = Some(rec_id.clone());
                } else {
                    return Ok(Ok(json!({
                        "found": true,
                        "created": false,
                        "receipt_only": true,
                        "idempotency_conflict": rec_text != message,
                        "turn": Value::Null,
                        "receipt": load_full_receipt_dto(conn, session_id, rec_id, observed_now)?
                            .unwrap_or(Value::Null),
                    })));
                }
            }
            if let (Some((rec_id, rec_text, rec_crid, rec_err, _, _)), Some(turn)) =
                (existing_rec, existing_turn)
            {
                let stored_digest = console_turn_attachments_digest(turn.attachments_json.as_deref());
                let digest_matches = stored_digest == attachments_digest;
                let model_matches = !has_model_key || turn.model == turn_model;
                let effort_matches = !has_effort_key || turn.effort == turn_effort;
                let exact = rec_text == message
                    && turn.report_id == report_id
                    && digest_matches
                    && model_matches
                    && effort_matches;
                let brief = TurnBrief {
                    id: turn.id.clone(),
                    thread_id: turn.thread_id.clone(),
                    run_id: turn.run_id.clone(),
                    state: turn.state.clone(),
                    updated_at: turn.updated_at.as_deref().and_then(parse_sqlite_utc),
                    terminal_at: turn.terminal_at.as_deref().and_then(parse_sqlite_utc),
                    started_at: None,
                    transcript_started_at: turn
                        .transcript_started_at
                        .as_deref()
                        .and_then(parse_sqlite_utc),
                };
                let reporting = console_turns_with_reporting_run(
                    conn,
                    std::slice::from_ref(&brief),
                    observed_now,
                )?;
                let src_path = live_thread_source_path(conn, &thread_id, &provider)?;
                let err_code = receipt_error_code(rec_err.as_deref());
                let replay_turn = if exact {
                    live_console_turn_dto(
                        &turn,
                        Some(&rec_text),
                        rec_crid.as_deref(),
                        pconf_raw.as_deref(),
                        src_path.as_deref(),
                        err_code.as_deref(),
                        observed_now,
                        &reporting,
                    )
                } else {
                    Value::Null
                };
                let replay_receipt = if exact {
                    load_full_receipt_dto(conn, session_id, &rec_id, observed_now)?
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                return Ok(Ok(json!({
                    "found": true,
                    "created": false,
                    "idempotency_conflict": !exact,
                    "turn": replay_turn,
                    "receipt": replay_receipt,
                })));
            }

            if let Some(ref rep_id) = report_id {
                let rq = format!(
                    "SELECT {CONSOLE_TURN_T_COLS} \
                     FROM live_console_turns t \
                     JOIN live_session_input_receipts r ON r.id = t.receipt_id \
                     WHERE r.owner_id = ?1 AND t.report_id = ?2 \
                       AND t.state IN ('queued', 'starting', 'active', 'draining') \
                     ORDER BY t.created_at ASC LIMIT 1"
                );
                let existing_rep: Option<ConsoleTurnRow> = conn
                    .query_row(&rq, params![owner_id, rep_id], console_turn_from_row)
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(rep_turn) = existing_rep {
                    let brief = TurnBrief {
                        id: rep_turn.id.clone(),
                        thread_id: rep_turn.thread_id.clone(),
                        run_id: rep_turn.run_id.clone(),
                        state: rep_turn.state.clone(),
                        updated_at: rep_turn.updated_at.as_deref().and_then(parse_sqlite_utc),
                        terminal_at: rep_turn.terminal_at.as_deref().and_then(parse_sqlite_utc),
                        started_at: None,
                        transcript_started_at: rep_turn
                            .transcript_started_at
                            .as_deref()
                            .and_then(parse_sqlite_utc),
                    };
                    let reporting = console_turns_with_reporting_run(
                        conn,
                        std::slice::from_ref(&brief),
                        observed_now,
                    )?;
                    let ex_rec: Option<(String, Option<String>, Option<String>)> = match &rep_turn.receipt_id {
                        Some(rid) => conn
                            .query_row(
                                "SELECT text, client_request_id, error_json \
                                 FROM live_session_input_receipts WHERE id = ?1 LIMIT 1",
                                [rid],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()
                            .map_err(StoreError::from)?,
                        None => None,
                    };
                    let ex_pconf: Option<String> = conn
                        .query_row(
                            "SELECT provider_config_json FROM live_session_threads WHERE id = ?1 LIMIT 1",
                            [&rep_turn.thread_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(StoreError::from)?
                        .flatten();
                    let ex_src =
                        live_thread_source_path(conn, &rep_turn.thread_id, &rep_turn.provider)?;
                    let (em, ec, ecode) = match ex_rec {
                        Some((m, c, e)) => (Some(m), c, receipt_error_code(e.as_deref())),
                        None => (None, None, None),
                    };
                    let dto = live_console_turn_dto(
                        &rep_turn,
                        em.as_deref(),
                        ec.as_deref(),
                        ex_pconf.as_deref(),
                        ex_src.as_deref(),
                        ecode.as_deref(),
                        observed_now,
                        &reporting,
                    );
                    return Ok(Ok(json!({
                        "found": true,
                        "created": false,
                        "report_conflict": true,
                        "turn": dto,
                    })));
                }
            }

            // A refused steer passed this check when its receipt was admitted.
            if automated && refused_steer_receipt.is_none() {
                if let Some(refusal) = refuse_automated_input(conn, session_id, observed_now)? {
                    return Ok(Ok(json!({
                        "found": true,
                        "created": false,
                        "blocked": refusal.to_json(),
                    })));
                }
            }

            if thread_has_active_helm_ownership(conn, &thread_id)? {
                return Ok(Ok(json!({ "found": true, "unavailable": "execution_owner_conflict" })));
            }

            let pending_helm_launch: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_launch_attempts \
                     WHERE session_id = ?1 AND execution_lifetime = 'live_control' \
                       AND state IN ('pending', 'dispatched') \
                       AND ( \
                           (expires_at IS NOT NULL AND expires_at > ?2) \
                           OR (expires_at IS NULL AND created_at > ?3) \
                       ) LIMIT 1",
                    params![session_id, now_ts, lease_floor_ts],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if pending_helm_launch.is_some() {
                return Ok(Ok(json!({ "found": true, "unavailable": "execution_owner_conflict" })));
            }

            let src_path = live_thread_source_path(conn, &thread_id, &provider)?;
            let resume_alias: Option<String> = conn
                .query_row(
                    "SELECT alias_value FROM live_session_thread_aliases \
                     WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'provider_session_id' \
                     ORDER BY last_seen_at DESC, first_seen_at DESC, id DESC LIMIT 1",
                    params![thread_id, provider],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .filter(|s: &String| !s.trim().is_empty());

            if !is_console_origin {
                if resume_alias.is_none() {
                    return Ok(Ok(json!({ "found": true, "unavailable": "native_thread_missing" })));
                }
                // Imported files have opaque paths. Their original Machine Agent resolves the exact native ID.
                if matches!(provider.as_str(), "pi" | "omp") && src_path.is_none()
                    && !conn.query_row("SELECT origin_kind IS 'shadow' FROM live_session_threads WHERE id=?1",
                        [&thread_id], |row| row.get::<_, bool>(0))?
                {
                    return Ok(Ok(json!({ "found": true, "unavailable": "native_thread_missing" })));
                }
                let cancel_err = serde_json::to_string(&json!({
                    "code": "superseded_by_console_turn",
                    "message": "Queued terminal input was cancelled when the conversation continued in Console.",
                }))
                .unwrap_or_default();
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET status = 'cancelled', error_json = ?1, updated_at = ?2 \
                     WHERE session_id = ?3 AND status = 'queued' \
                       AND id NOT IN ( \
                           SELECT receipt_id FROM live_console_turns \
                           WHERE session_id = ?3 AND receipt_id IS NOT NULL \
                       )",
                    params![cancel_err, now_ts, session_id],
                )
                .map_err(StoreError::from)?;
            }

            // Carry continuation fork/brief parameters if all prior turns failed/cancelled.
            let mut carry_fork_prov: Option<String> = None;
            let mut carry_fork_sid: Option<String> = None;
            let mut carry_prefix: Option<String> = None;
            if resume_alias.is_none() && branch_kind.as_deref() == Some("continuation") {
                let mut stmt = conn
                    .prepare(
                        "SELECT state, fork_from_provider_thread_id, fork_from_session_id, \
                                provider_prompt_prefix \
                         FROM live_console_turns \
                         WHERE thread_id = ?1 \
                         ORDER BY created_at DESC, id DESC",
                    )
                    .map_err(StoreError::from)?;
                let prior: Vec<(String, Option<String>, Option<String>, Option<String>)> = stmt
                    .query_map([&thread_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .map_err(StoreError::from)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(StoreError::from)?;
                if !prior.is_empty()
                    && prior
                        .iter()
                        .all(|(st, _, _, _)| matches!(st.as_str(), "failed" | "cancelled"))
                {
                    carry_fork_prov = prior[0].1.clone();
                    carry_fork_sid = prior[0].2.clone();
                    carry_prefix = prior[0].3.clone();
                }
            }

            // Build effective provider_config for this turn and persist explicit
            // mid-session model/effort updates onto live_session_threads so
            // reloads and subsequent turns stay sticky across all managed origins.
            let mut effective_pconf: Map<String, Value> = pconf_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let mut config_changed = false;
            if has_model_key {
                match turn_model.as_deref() {
                    Some(m) => {
                        if effective_pconf.get("model").and_then(Value::as_str) != Some(m) {
                            effective_pconf.insert("model".to_string(), Value::String(m.to_string()));
                            config_changed = true;
                        }
                    }
                    None => {
                        if effective_pconf.remove("model").is_some() {
                            config_changed = true;
                        }
                    }
                }
            } else if let Some(m) = turn_model.as_deref() {
                if effective_pconf.get("model").and_then(Value::as_str) != Some(m) {
                    effective_pconf.insert("model".to_string(), Value::String(m.to_string()));
                    config_changed = true;
                }
            }
            if has_effort_key {
                match turn_effort.as_deref() {
                    Some(e) => {
                        if effective_pconf.get("effort").and_then(Value::as_str) != Some(e) {
                            effective_pconf.insert("effort".to_string(), Value::String(e.to_string()));
                            config_changed = true;
                        }
                    }
                    None => {
                        if effective_pconf.remove("effort").is_some() {
                            config_changed = true;
                        }
                    }
                }
            } else if let Some(e) = turn_effort.as_deref() {
                if effective_pconf.get("effort").and_then(Value::as_str) != Some(e) {
                    effective_pconf.insert("effort".to_string(), Value::String(e.to_string()));
                    config_changed = true;
                }
            }
            let effective_pconf_json: Option<String> = if effective_pconf.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&Value::Object(effective_pconf)).unwrap_or_default())
            };
            let enqueue_is_newest = config_updated_at.map(|dt| created_at >= dt).unwrap_or(true);
            if enqueue_is_newest && config_changed {
                conn.execute(
                    "UPDATE live_session_threads \
                     SET provider_config_json = ?1, config_updated_at = ?2, updated_at = ?2 \
                     WHERE id = ?3",
                    params![effective_pconf_json, now_ts, thread_id],
                )
                .map_err(StoreError::from)?;
            }

            let active_owner: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_console_turns \
                     WHERE thread_id = ?1 AND state IN ('starting', 'active', 'draining') \
                     LIMIT 1",
                    [&thread_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;

            let moves_receipt = refused_steer_receipt.is_some();
            let receipt_id = refused_steer_receipt
                .or(requested_receipt_id)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            let turn_id = Uuid::new_v4().to_string();
            let (turn_state, run_id, rec_status, delivery_req_id) = if active_owner.is_none() {
                let rid = Uuid::new_v4().to_string();
                ("starting", Some(rid.clone()), "delivering", Some(rid))
            } else {
                ("queued", None, "queued", None)
            };

            if moves_receipt {
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET intent = ?1, status = ?2, delivery_request_id = ?3, \
                         control_command_id = NULL, error_json = NULL, updated_at = ?4 \
                     WHERE id = ?5",
                    params![intent, rec_status, delivery_req_id, now_ts, receipt_id],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "INSERT INTO live_session_input_receipts (\
                        id, owner_id, session_id, thread_id, provider, device_id, origin, \
                        client_request_id, intent, status, text, delivery_request_id, \
                        delivery_attempts, created_at, updated_at\
                     ) VALUES (\
                        ?1, ?2, ?3, ?4, ?5, ?6, ?13, \
                        ?7, ?8, ?9, ?10, ?11, \
                        0, ?12, ?12\
                     )",
                    params![
                        receipt_id,
                        owner_id,
                        session_id,
                        thread_id,
                        provider,
                        device_id,
                        client_request_id,
                        intent,
                        rec_status,
                        message,
                        delivery_req_id,
                        now_ts,
                        if automated { ORIGIN_AUTOMATION } else { "user" },
                    ],
                )
                .map_err(StoreError::from)?;
            }

            conn.execute(
                "INSERT INTO live_console_turns (\
                    id, session_id, thread_id, receipt_id, run_id, origin, state, report_id, \
                    attachments_json, provider, device_id, cwd, model, effort, \
                    resume_provider_thread_id, fork_from_provider_thread_id, \
                    fork_from_session_id, provider_prompt_prefix, created_at, updated_at\
                 ) VALUES (\
                    ?1, ?2, ?3, ?4, ?5, 'user', ?6, ?7, \
                    ?8, ?9, ?10, ?11, ?12, ?13, \
                    ?14, ?15, \
                    ?16, ?17, ?18, ?18\
                 )",
                params![
                    turn_id,
                    session_id,
                    thread_id,
                    receipt_id,
                    run_id,
                    turn_state,
                    report_id,
                    attachments_json,
                    provider,
                    device_id,
                    cwd,
                    turn_model,
                    turn_effort,
                    resume_alias,
                    carry_fork_prov,
                    carry_fork_sid,
                    carry_prefix,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            if let Some(ref rid) = run_id {
                conn.execute(
                    "INSERT INTO live_session_runs (\
                        id, thread_id, provider, host_id, cwd, launch_origin, started_at\
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
                    params![rid, thread_id, provider, device_id, cwd, now_ts],
                )
                .map_err(StoreError::from)?;
            }

            let tq = format!(
                "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE id = ?1 LIMIT 1"
            );
            let turn = conn
                .query_row(&tq, [&turn_id], console_turn_from_row)
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, created_at)?;
            let empty_reporting = HashSet::new();
            let created_receipt =
                load_full_receipt_dto(conn, session_id, &receipt_id, observed_now)?
                    .unwrap_or(Value::Null);
            Ok(Ok(json!({
                "found": true,
                "created": true,
                "idempotency_conflict": false,
                "turn": live_console_turn_dto(
                    &turn,
                    Some(message),
                    Some(client_request_id),
                    effective_pconf_json.as_deref(),
                    src_path.as_deref(),
                    None,
                    observed_now,
                    &empty_reporting,
                ),
                "receipt": created_receipt,
                "commit_seq": commit_seq.to_string(),
            })))
        })
    }

    pub fn update_console_turn(
        &mut self,
        data: &Map<String, Value>,
        updated_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let run_id = data["run_id"].as_str().unwrap_or("");
        let session_id = data["session_id"].as_str().unwrap_or("");
        let thread_id = data["thread_id"].as_str().unwrap_or("");
        let provider = data["provider"].as_str().unwrap_or("");
        let device_id = data["device_id"].as_str().unwrap_or("");
        let owner_id = data["owner_id"].as_i64().unwrap_or(0);
        let turn_id_filter = data.get("turn_id").and_then(|v| v.as_str());
        let expected_state = data.get("expected_state").and_then(|v| v.as_str());
        let next_state = data["state"].as_str().unwrap_or("");
        let prompt_delivered = data
            .get("prompt_delivered")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let error = data.get("error").and_then(|v| v.as_str());
        let error_code = data.get("error_code").and_then(|v| v.as_str());
        let observed_now = Utc::now();

        self.with_write_tx(|conn| {
            let q = format!(
                "SELECT {CONSOLE_TURN_T_COLS}, \
                        r.text, r.client_request_id, r.status, r.error_json \
                 FROM live_console_turns t \
                 JOIN live_session_input_receipts r ON r.id = t.receipt_id \
                 WHERE t.run_id = ?1 AND t.session_id = ?2 AND t.thread_id = ?3 \
                   AND t.provider = ?4 AND t.device_id = ?5 AND r.owner_id = ?6 \
                 LIMIT 1"
            );
            let found: Option<(
                ConsoleTurnRow,
                String,
                Option<String>,
                String,
                Option<String>,
            )> = conn
                .query_row(
                    &q,
                    params![run_id, session_id, thread_id, provider, device_id, owner_id],
                    |r| {
                        Ok((
                            console_turn_from_row(r)?,
                            r.get::<_, String>(CONSOLE_TURN_COL_COUNT)?,
                            r.get::<_, Option<String>>(CONSOLE_TURN_COL_COUNT + 1)?,
                            r.get::<_, String>(CONSOLE_TURN_COL_COUNT + 2)?,
                            r.get::<_, Option<String>>(CONSOLE_TURN_COL_COUNT + 3)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((turn, rec_text, rec_crid, rec_status, rec_err_json)) = found else {
                return Ok(json!({ "found": false }));
            };
            if let Some(tid_f) = turn_id_filter {
                if !tid_f.is_empty() && turn.id != tid_f {
                    return Ok(json!({ "found": false }));
                }
            }

            let pconf: Option<String> = conn
                .query_row(
                    "SELECT provider_config_json FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [&turn.thread_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .flatten();
            let src_path = live_thread_source_path(conn, &turn.thread_id, &turn.provider)?;
            let empty_reporting = HashSet::new();

            if let Some(exp) = expected_state {
                if turn.state != exp {
                    let cseq = Self::current_commit_seq(conn)?;
                    let ecode = receipt_error_code(rec_err_json.as_deref());
                    return Ok(json!({
                        "found": true,
                        "applied": false,
                        "stale": true,
                        "turn": live_console_turn_dto(
                            &turn,
                            Some(&rec_text),
                            rec_crid.as_deref(),
                            pconf.as_deref(),
                            src_path.as_deref(),
                            ecode.as_deref(),
                            observed_now,
                            &empty_reporting,
                        ),
                        "next_turn": Value::Null,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            if is_terminal_turn_state(&turn.state) {
                let cseq = Self::current_commit_seq(conn)?;
                let ecode = receipt_error_code(rec_err_json.as_deref());
                let turn_dto = live_console_turn_dto(
                    &turn,
                    None,
                    rec_crid.as_deref(),
                    pconf.as_deref(),
                    src_path.as_deref(),
                    ecode.as_deref(),
                    observed_now,
                    &empty_reporting,
                );
                if next_state != turn.state {
                    return Ok(json!({
                        "found": true,
                        "applied": false,
                        "stale": true,
                        "exact_replay": false,
                        "turn": turn_dto,
                        "next_turn": Value::Null,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let next_turn = starting_console_turn_dto(conn, &turn.thread_id, observed_now)?;
                return Ok(json!({
                    "found": true,
                    "applied": false,
                    "stale": false,
                    "exact_replay": true,
                    "turn": turn_dto,
                    "next_turn": next_turn,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let next_turn = settle_console_turn(
                conn,
                &turn,
                Some(rec_status.as_str()),
                next_state,
                prompt_delivered,
                error,
                error_code,
                updated_at,
            )?;

            let reload_q =
                format!("SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE id = ?1 LIMIT 1");
            let updated_turn = conn
                .query_row(&reload_q, [&turn.id], console_turn_from_row)
                .map_err(StoreError::from)?;
            let updated_rec_err: Option<String> = match &updated_turn.receipt_id {
                Some(rid) => conn
                    .query_row(
                        "SELECT error_json FROM live_session_input_receipts WHERE id = ?1 LIMIT 1",
                        [rid],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                    .flatten(),
                None => None,
            };
            let ecode = receipt_error_code(updated_rec_err.as_deref());
            let commit_seq = Self::advance_commit_seq(conn, updated_at)?;
            Ok(json!({
                "found": true,
                "applied": true,
                "stale": false,
                "exact_replay": false,
                "turn": live_console_turn_dto(
                    &updated_turn,
                    None,
                    rec_crid.as_deref(),
                    pconf.as_deref(),
                    src_path.as_deref(),
                    ecode.as_deref(),
                    observed_now,
                    &empty_reporting,
                ),
                "next_turn": next_turn,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn update_console_config(
        &mut self,
        data: &Map<String, Value>,
        updated_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let session_id = data["session_id"].as_str().unwrap_or("");
        let owner_id = data["owner_id"].as_i64().unwrap_or(0);
        let has_model_key = data.contains_key("model");
        let explicit_model = data
            .get("model")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let has_effort_key = data.contains_key("effort");
        let now_ts = format_sqlite_naive_utc(updated_at);

        self.with_write_tx(|conn| {
            if let Some(refusal) = crate::store_shadow_resume::prepare_console_target(conn, session_id, owner_id, Utc::now())? {
                return Ok(refusal);
            }
            let sess_row: Option<(Option<String>, Option<String>, String)> = conn
                .query_row(
                    "SELECT primary_thread_id, origin_kind, provider FROM live_session_catalog WHERE session_id = ?1",
                    [session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((Some(thread_id), _, provider)) = sess_row else {
                return Ok(json!({ "found": false }));
            };
            let requested_effort = if has_effort_key {
                let raw = data.get("effort").and_then(|v| v.as_str());
                match resolve_console_effort(&provider, raw) {
                    Ok(v) => v,
                    Err(msg) => {
                        return Ok(json!({ "found": true, "invalid_effort": msg }));
                    }
                }
            } else {
                None
            };

            let thr_row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider_config_json, config_updated_at \
                     FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [&thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((pconf_raw, config_updated_at_raw)) = thr_row else {
                return Ok(json!({ "found": true, "unavailable": "execution_target_missing" }));
            };

            let mut pconf: Map<String, Value> = pconf_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();

            // Monotonic guard: an earlier-sampled PATCH arriving after a newer
            // enqueue or PATCH must not overwrite the newer config or roll
            // config_updated_at backwards.
            if let Some(existing_dt) = config_updated_at_raw.as_deref().and_then(parse_sqlite_utc) {
                if updated_at < existing_dt {
                    let selected_model = pconf
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let selected_effort = pconf
                        .get("effort")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let commit_seq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "found": true,
                        "selected_model": selected_model,
                        "selected_effort": selected_effort,
                        "commit_seq": commit_seq.to_string(),
                    }));
                }
            }

            // If this is a legacy thread whose config_updated_at was never stamped,
            // carry forward its latest turn's model/effort for whichever field the
            // caller did not explicitly overwrite.
            if config_updated_at_raw.is_none() {
                let latest_turn: Option<(Option<String>, Option<String>)> = conn
                    .query_row(
                        "SELECT model, effort FROM live_console_turns \
                         WHERE thread_id = ?1 AND COALESCE(origin, 'user') <> 'wake' \
                         ORDER BY created_at DESC, id DESC LIMIT 1",
                        [&thread_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some((lt_model, lt_effort)) = latest_turn {
                    if !has_model_key {
                        if let Some(m) = lt_model
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                        {
                            pconf.insert("model".to_string(), Value::String(m));
                        }
                    }
                    if !has_effort_key {
                        if let Some(e) = lt_effort
                            .map(|s| s.trim().to_ascii_lowercase())
                            .filter(|s| !s.is_empty())
                        {
                            pconf.insert("effort".to_string(), Value::String(e));
                        }
                    }
                }
            }

            if has_model_key {
                match explicit_model {
                    Some(m) => {
                        pconf.insert("model".to_string(), Value::String(m));
                    }
                    None => {
                        pconf.remove("model");
                    }
                }
            }
            if has_effort_key {
                match requested_effort {
                    Some(e) => {
                        pconf.insert("effort".to_string(), Value::String(e));
                    }
                    None => {
                        pconf.remove("effort");
                    }
                }
            }

            let selected_model = pconf
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let selected_effort = pconf
                .get("effort")
                .and_then(Value::as_str)
                .map(str::to_string);
            let pconf_json: Option<String> = if pconf.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&Value::Object(pconf)).unwrap_or_default())
            };

            conn.execute(
                "UPDATE live_session_threads \
                 SET provider_config_json = ?1, config_updated_at = ?2, updated_at = ?2 \
                 WHERE id = ?3",
                params![pconf_json, now_ts, thread_id],
            )
            .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, updated_at)?;
            Ok(json!({
                "found": true,
                "selected_model": selected_model,
                "selected_effort": selected_effort,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::CatalogReadStore;
    use rusqlite::Connection;
    use std::path::PathBuf;

    fn setup_console_turn_db(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "longhouse-console-turns-{}-{}",
            name,
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("live.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE catalog_meta (
                singleton INTEGER PRIMARY KEY,
                commit_seq INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO catalog_meta (singleton, commit_seq, updated_at)
            VALUES (1, 10, '2026-12-14T04:23:41Z');

            CREATE TABLE live_session_catalog (
                session_id TEXT PRIMARY KEY,
                last_console_result_at TEXT,
                last_console_result_outcome TEXT,
                updated_at TEXT
            );
            CREATE TABLE live_session_threads (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                provider_config_json TEXT,
                branch_kind TEXT
            );
            CREATE TABLE live_session_thread_aliases (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                alias_kind TEXT NOT NULL,
                alias_value TEXT NOT NULL,
                first_seen_at TEXT,
                last_seen_at TEXT
            );
            CREATE TABLE live_session_input_receipts (
                id TEXT PRIMARY KEY,
                owner_id INTEGER NOT NULL,
                text TEXT NOT NULL,
                client_request_id TEXT,
                status TEXT NOT NULL,
                error_json TEXT,
                command_json TEXT,
                updated_at TEXT,
                session_id TEXT
            );
            CREATE TABLE live_console_turns (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                thread_id TEXT NOT NULL,
                run_id TEXT,
                receipt_id TEXT,
                state TEXT NOT NULL,
                report_id TEXT,
                attachments_json TEXT,
                provider TEXT NOT NULL,
                device_id TEXT,
                cwd TEXT,
                model TEXT,
                effort TEXT,
                origin TEXT,
                wake_id TEXT,
                invocation_id TEXT,
                resume_provider_thread_id TEXT,
                fork_from_provider_thread_id TEXT,
                fork_from_session_id TEXT,
                provider_prompt_prefix TEXT,
                error TEXT,
                created_at TEXT,
                updated_at TEXT,
                terminal_at TEXT,
                transcript_started_at TEXT
            );
            CREATE TABLE live_session_runs (
                id TEXT PRIMARY KEY,
                thread_id TEXT,
                ended_at TEXT,
                exit_status TEXT
            );
            CREATE TABLE live_session_connections (
                run_id TEXT,
                state TEXT,
                released_at TEXT,
                last_health_at TEXT,
                can_send_input INTEGER,
                can_interrupt INTEGER,
                can_terminate INTEGER,
                can_tail_output INTEGER,
                can_resume INTEGER
            );",
        )
        .unwrap();
        let now_str = format_sqlite_naive_utc(Utc::now());
        conn.execute(
            "INSERT INTO live_session_catalog (session_id, updated_at) VALUES (?1, ?2)",
            params!["sess-1", now_str],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_threads (id, session_id, provider, provider_config_json, branch_kind)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                "thread-1",
                "sess-1",
                "codex",
                r#"{"model":"gpt-6.3-astra","effort":"high"}"#,
                "root"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_input_receipts (id, owner_id, text, client_request_id, status, error_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                "rec-1",
                1i64,
                "Keep iterating",
                "web-req-1",
                "queued",
                Option::<String>::None,
                now_str
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_console_turns (
                id, session_id, thread_id, run_id, receipt_id, state,
                report_id, attachments_json, provider, device_id, cwd, model,
                effort, origin, wake_id, invocation_id, resume_provider_thread_id,
                fork_from_provider_thread_id, fork_from_session_id,
                provider_prompt_prefix, error, created_at, updated_at, terminal_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, 'starting',
                NULL, NULL, 'codex', 'cube-ws', '/Users/davidrose', 'gpt-6.3-astra',
                'high', 'user', NULL, NULL, '01a272b8-6760-7f80-bcd8-1265ee838a73',
                NULL, NULL,
                NULL, NULL, ?6, ?6, NULL
             )",
            params!["turn-1", "sess-1", "thread-1", "run-1", "rec-1", now_str],
        )
        .unwrap();
        (dir, db)
    }

    #[test]
    fn starting_console_turns_and_update_preserve_effort_origin_and_resume_thread_id() {
        let (dir, db) = setup_console_turn_db("column-alignment");

        // Regression test for missing `t.effort` in joined SELECT lists, which
        // shifted `t.origin` ("user") into `effort` and dropped `resume_provider_thread_id`.
        let reader = CatalogReadStore::open_readonly(db.clone()).unwrap();
        let listed = reader
            .list_starting_console_turns_for_device(1, "cube-ws", None)
            .unwrap();
        let turns = listed["turns"].as_array().unwrap();
        assert_eq!(turns.len(), 1);
        let turn = &turns[0];
        assert_eq!(turn["turn_id"], "turn-1");
        assert_eq!(turn["message"], "Keep iterating");
        assert_eq!(turn["client_request_id"], "web-req-1");
        assert_eq!(turn["origin"], "user");
        assert_eq!(turn["provider_config"]["model"], "gpt-6.3-astra");
        assert_eq!(turn["provider_config"]["effort"], "high");
        assert_eq!(
            turn["resume_provider_thread_id"],
            "01a272b8-6760-7f80-bcd8-1265ee838a73"
        );
        assert!(turn["error"].is_null());
        drop(reader);

        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        let stale_payload = json!({
            "run_id": "run-1",
            "session_id": "sess-1",
            "thread_id": "thread-1",
            "provider": "codex",
            "device_id": "cube-ws",
            "owner_id": 1,
            "expected_state": "active",
            "state": "completed",
        });
        let stale = writer
            .update_console_turn(stale_payload.as_object().unwrap(), Utc::now())
            .unwrap();
        assert_eq!(stale["found"], true);
        assert_eq!(stale["applied"], false);
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["turn"]["message"], "Keep iterating");
        assert_eq!(stale["turn"]["client_request_id"], "web-req-1");
        assert_eq!(stale["turn"]["origin"], "user");
        assert_eq!(stale["turn"]["provider_config"]["effort"], "high");
        assert_eq!(
            stale["turn"]["resume_provider_thread_id"],
            "01a272b8-6760-7f80-bcd8-1265ee838a73"
        );

        let activate_payload = json!({
            "run_id": "run-1",
            "session_id": "sess-1",
            "thread_id": "thread-1",
            "provider": "codex",
            "device_id": "cube-ws",
            "owner_id": 1,
            "expected_state": "starting",
            "state": "active",
        });
        let updated = writer
            .update_console_turn(activate_payload.as_object().unwrap(), Utc::now())
            .unwrap();
        assert_eq!(updated["found"], true);
        assert_eq!(updated["applied"], true);
        assert_eq!(updated["turn"]["state"], "active");
        assert_eq!(updated["turn"]["origin"], "user");
        assert_eq!(updated["turn"]["provider_config"]["effort"], "high");
        assert_eq!(
            updated["turn"]["resume_provider_thread_id"],
            "01a272b8-6760-7f80-bcd8-1265ee838a73"
        );

        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The fixture turn as an OMP turn whose message is on its way.
    fn omp_turn_sending(name: &str) -> (PathBuf, PathBuf) {
        let (dir, db) = setup_console_turn_db(name);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "UPDATE live_console_turns SET provider = 'omp';
             UPDATE live_session_input_receipts SET status = 'delivering';",
        )
        .unwrap();
        (dir, db)
    }

    fn receipt(db: &PathBuf) -> (String, Option<String>) {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT status, error_json FROM live_session_input_receipts WHERE id = 'rec-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn acknowledge_at_spawn(db: &PathBuf) {
        let mut writer = CatalogWriteStore::open(db, None).unwrap();
        let updated = writer
            .update_console_turn(
                json!({
                    "run_id": "run-1",
                    "session_id": "sess-1",
                    "thread_id": "thread-1",
                    "provider": "omp",
                    "device_id": "cube-ws",
                    "owner_id": 1,
                    "expected_state": "starting",
                    "state": "active",
                    "prompt_delivered": false,
                })
                .as_object()
                .unwrap(),
                Utc::now(),
            )
            .unwrap();
        assert_eq!(updated["turn"]["state"], "active");
    }

    fn run_event(
        kind: &str,
        payload: Value,
    ) -> longhouse_catalog_core::runtime_events::RuntimeEventInput {
        longhouse_catalog_core::runtime_events::RuntimeEventInput {
            runtime_key: "omp:sess-1".to_string(),
            session_id: Some("sess-1".to_string()),
            thread_id: Some("thread-1".to_string()),
            run_id: Some("run-1".to_string()),
            provider: "omp".to_string(),
            device_id: Some("cube-ws".to_string()),
            source: "omp_print".to_string(),
            kind: kind.to_string(),
            phase: None,
            tool_name: None,
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: format!("run-1:{kind}"),
            payload: payload.as_object().unwrap().clone(),
        }
    }

    fn apply(db: &PathBuf, event: longhouse_catalog_core::runtime_events::RuntimeEventInput) {
        let conn = Connection::open(db).unwrap();
        crate::store_runtime::settle_console_turns_from_runtime(&conn, &[event], Utc::now())
            .unwrap();
    }

    #[test]
    fn an_omp_message_reads_sending_until_omp_takes_it_then_delivered() {
        let (dir, db) = omp_turn_sending("omp-delivery");
        acknowledge_at_spawn(&db);
        assert_eq!(
            receipt(&db).0,
            "delivering",
            "acknowledged at spawn, OMP does not hold the prompt yet"
        );

        let delivered = run_event(
            "progress_signal",
            json!({"progress_kind": longhouse_catalog_core::runtime_events::PROMPT_DELIVERED_PROGRESS_KIND}),
        );
        apply(&db, delivered.clone());
        assert_eq!(receipt(&db).0, "delivered");
        apply(&db, delivered);
        assert_eq!(
            receipt(&db).0,
            "delivered",
            "a repeated signal changes nothing"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_command_a_run_started_with_keeps_the_providers_answer_on_its_receipt() {
        let (dir, db) = omp_turn_sending("console-command-answer");
        let answer = json!({"name": "goal", "ran": true, "turn_started": false});
        apply(
            &db,
            run_event(
                "progress_signal",
                json!({
                    "progress_kind": longhouse_catalog_core::runtime_events::PROMPT_DELIVERED_PROGRESS_KIND,
                    "command": answer,
                }),
            ),
        );
        let conn = Connection::open(&db).unwrap();
        let stored: Option<String> = conn
            .query_row(
                "SELECT command_json FROM live_session_input_receipts LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let stored: Value = serde_json::from_str(stored.as_deref().unwrap()).unwrap();
        assert_eq!(stored, answer);
        assert_eq!(receipt(&db).0, "delivered");

        // A malformed answer is dropped, not stored over the real one.
        apply(
            &db,
            run_event(
                "progress_signal",
                json!({
                    "progress_kind": longhouse_catalog_core::runtime_events::PROMPT_DELIVERED_PROGRESS_KIND,
                    "command": {"name": "goal"},
                }),
            ),
        );
        let kept: String = conn
            .query_row(
                "SELECT command_json FROM live_session_input_receipts LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&kept).unwrap(), answer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stop_before_omp_took_the_message_leaves_it_cancelled_not_delivered() {
        let (dir, db) = omp_turn_sending("omp-stopped-starting");
        acknowledge_at_spawn(&db);
        apply(
            &db,
            run_event(
                "terminal_signal",
                json!({"terminal_state": "run_cancelled", "stderr_tail": "Stopped before OMP took the message"}),
            ),
        );
        assert_eq!(receipt(&db).0, "cancelled");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_omp_launch_failure_is_not_delivered_with_omps_reason_and_retry() {
        let (dir, db) = omp_turn_sending("omp-launch-failed");
        acknowledge_at_spawn(&db);
        apply(
            &db,
            run_event(
                "terminal_signal",
                json!({
                    "terminal_state": "run_failed",
                    "terminal_reason": "provider_launch_failed",
                    "stderr_tail": "OMP exited (exit status: 3) before it was ready: error: model x is not configured",
                }),
            ),
        );
        let (status, error_json) = receipt(&db);
        assert_eq!(status, "failed", "never shown as delivered");
        let error: Value = serde_json::from_str(error_json.as_deref().unwrap()).unwrap();
        assert_eq!(error["code"], "provider_launch_failed");
        assert!(error["message"]
            .as_str()
            .unwrap()
            .contains("model x is not configured"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stop_after_omp_took_the_message_reads_delivered_even_if_the_terminal_lands_first() {
        // The outbox sends terminal events ahead of status, so hosted can read
        // the terminal before `prompt_delivered`. The terminal carries the fact.
        let (dir, db) = omp_turn_sending("omp-stopped-after-delivery");
        acknowledge_at_spawn(&db);
        apply(
            &db,
            run_event(
                "terminal_signal",
                json!({"terminal_state": "run_cancelled", "prompt_delivered": true}),
            ),
        );
        assert_eq!(receipt(&db).0, "delivered");
        apply(
            &db,
            run_event(
                "progress_signal",
                json!({"progress_kind": longhouse_catalog_core::runtime_events::PROMPT_DELIVERED_PROGRESS_KIND}),
            ),
        );
        assert_eq!(
            receipt(&db).0,
            "delivered",
            "the late signal changes nothing"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_console_turn_keeps_its_sending_message_past_the_stale_sweep() {
        // A slow OMP start leaves an active turn's message sending for as long
        // as OMP takes; only the turn's own end settles it.
        let (dir, db) = omp_turn_sending("omp-slow-start-sweep");
        acknowledge_at_spawn(&db);
        let long_ago = format_sqlite_naive_utc(Utc::now() - Duration::hours(1));
        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE live_session_input_receipts SET updated_at = ?1 WHERE id = 'rec-1'",
            [&long_ago],
        )
        .unwrap();
        drop(conn);
        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        assert_eq!(
            writer.sweep_stale_delivering_inputs(10).unwrap()["swept"],
            0
        );
        assert_eq!(receipt(&db).0, "delivering");
        Connection::open(&db)
            .unwrap()
            .execute("UPDATE live_console_turns SET state = 'draining'", [])
            .unwrap();
        assert_eq!(
            writer.sweep_stale_delivering_inputs(10).unwrap()["swept"],
            0,
            "a draining turn still owns it"
        );

        Connection::open(&db)
            .unwrap()
            .execute("UPDATE live_console_turns SET state = 'completed'", [])
            .unwrap();
        assert_eq!(
            writer.sweep_stale_delivering_inputs(10).unwrap()["swept"],
            1,
            "a sending message no live turn owns is still swept"
        );
        let error: Value = serde_json::from_str(&receipt(&db).1.unwrap()).unwrap();
        assert_eq!(
            error["code"], "delivery_unknown",
            "a late delivered reply may still correct it"
        );

        // A claim runs the same sweep for its own session.
        let conn = Connection::open(&db).unwrap();
        let stale = format_sqlite_naive_utc(Utc::now() - Duration::seconds(100));
        conn.execute(
            "UPDATE live_session_input_receipts \
             SET session_id = 'sess-1', status = 'delivering', error_json = NULL, updated_at = ?1",
            [&stale],
        )
        .unwrap();
        let sweep = |session| {
            crate::store_inputs::fail_stale_delivering_receipts(
                &conn,
                Some(session),
                -1,
                Utc::now(),
            )
            .unwrap()
        };
        assert_eq!((sweep("another-session"), sweep("sess-1")), (0, 1));
        assert!(receipt(&db).1.unwrap().contains("delivery_unknown"));
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_turn_whose_reply_means_delivery_reads_delivered_at_once() {
        let (dir, db) = omp_turn_sending("reply-delivers");
        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        writer
            .update_console_turn(
                json!({
                    "run_id": "run-1",
                    "session_id": "sess-1",
                    "thread_id": "thread-1",
                    "provider": "omp",
                    "device_id": "cube-ws",
                    "owner_id": 1,
                    "expected_state": "starting",
                    "state": "active",
                    "prompt_delivered": true,
                })
                .as_object()
                .unwrap(),
                Utc::now(),
            )
            .unwrap();
        drop(writer);
        assert_eq!(receipt(&db).0, "delivered");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_turn_update_omitting_prompt_delivered_fails_closed_as_delivering() {
        let (dir, db) = omp_turn_sending("reply-omits-delivered");
        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        writer
            .update_console_turn(
                json!({
                    "run_id": "run-1",
                    "session_id": "sess-1",
                    "thread_id": "thread-1",
                    "provider": "codex",
                    "device_id": "cube-ws",
                    "owner_id": 1,
                    "expected_state": "starting",
                    "state": "active",
                })
                .as_object()
                .unwrap(),
                Utc::now(),
            )
            .unwrap();
        drop(writer);
        assert_eq!(receipt(&db).0, "delivering");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_turn_fails_queued_followups_instead_of_promoting_them() {
        let (dir, db) = omp_turn_sending("queued-fails-after-failure");
        let now_str = format_sqlite_naive_utc(Utc::now());
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "UPDATE live_console_turns SET provider = 'codex', device_id = 'test-host' WHERE id = 'turn-1'",
                [],
            )
            .unwrap();
            for (i, (rec_id, turn_id, text)) in [
                ("rec-2", "turn-2", "Second step"),
                ("rec-3", "turn-3", "Third step"),
            ]
            .into_iter()
            .enumerate()
            {
                conn.execute(
                    "INSERT INTO live_session_input_receipts (id, owner_id, text, client_request_id, status, error_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 'queued', NULL, ?5)",
                    params![rec_id, 1i64, text, format!("web-req-{}", i + 2), now_str],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO live_console_turns (
                        id, session_id, thread_id, run_id, receipt_id, state,
                        provider, device_id, cwd, origin, created_at, updated_at
                     ) VALUES (?1, 'sess-1', 'thread-1', NULL, ?2, 'queued',
                               'codex', 'test-host', '/tmp', 'user', ?3, ?3)",
                    params![turn_id, rec_id, now_str],
                )
                .unwrap();
            }
        }

        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        let res = writer
            .update_console_turn(
                json!({
                    "run_id": "run-1",
                    "session_id": "sess-1",
                    "thread_id": "thread-1",
                    "provider": "codex",
                    "device_id": "test-host",
                    "owner_id": 1,
                    "expected_state": "starting",
                    "state": "failed",
                    "error": "provider refused",
                    "error_code": "provider_launch_failed",
                })
                .as_object()
                .unwrap(),
                Utc::now(),
            )
            .unwrap();
        assert!(
            res["next_turn"].is_null(),
            "queued turns must not be promoted after a failed turn"
        );
        drop(writer);

        let conn = Connection::open(&db).unwrap();
        for (rec_id, turn_id) in [("rec-2", "turn-2"), ("rec-3", "turn-3")] {
            let (turn_state, turn_err): (String, Option<String>) = conn
                .query_row(
                    "SELECT state, error FROM live_console_turns WHERE id = ?1",
                    [turn_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(turn_state, "failed");
            assert_eq!(
                turn_err.as_deref(),
                Some("Not sent because an earlier message failed")
            );
            let (rec_status, rec_err): (String, Option<String>) = conn
                .query_row(
                    "SELECT status, error_json FROM live_session_input_receipts WHERE id = ?1",
                    [rec_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(rec_status, "failed");
            let parsed: Value = serde_json::from_str(rec_err.as_deref().unwrap()).unwrap();
            assert_eq!(parsed["code"], "prior_turn_failed");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_session_nobody_configured_keeps_what_it_last_ran_on() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE live_session_threads (id TEXT, session_id TEXT, provider TEXT);
             CREATE TABLE live_console_turns
                 (id TEXT, thread_id TEXT, origin TEXT, model TEXT, effort TEXT, created_at TEXT);
             CREATE TABLE session_provider_facts (id INTEGER PRIMARY KEY, session_id TEXT,
                 kind TEXT, at TEXT, source_position INTEGER, payload_json TEXT);
             CREATE TABLE live_session_runs (thread_id TEXT, launch_origin TEXT, started_at TEXT);
             CREATE INDEX ix_session_provider_facts_session_kind_latest
                 ON session_provider_facts (session_id, kind, at, source_position);",
        )
        .unwrap();
        let ran = |provider: &str, usage: &[Value]| {
            let id = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO live_session_threads VALUES (?1, ?1, ?2)",
                params![id, provider],
            )
            .unwrap();
            for (position, payload) in usage.iter().enumerate() {
                conn.execute(
                    "INSERT INTO session_provider_facts
                         (session_id, kind, at, source_position, payload_json)
                     VALUES (?1, 'step.usage', '2026-12-28 12:00:00', ?2, ?3)",
                    params![id, position as i64, payload.to_string()],
                )
                .unwrap();
            }
            id
        };
        let next = |id: &str, config: Option<&str>, chosen_at: Option<&str>| {
            resolve_effective_thread_config(&conn, id, config, chosen_at).unwrap()
        };
        let some = |s: &str| Some(s.to_string());

        let claude = ran(
            "claude",
            &[
                json!({"model": "claude-sonnet-5-6", "native_provider": "anthropic", "effort": "low"}),
                json!({"model": "claude-opus-5-6", "native_provider": "anthropic", "effort": "high"}),
                json!({"model": "<synthetic>"}),
            ],
        );
        let last = (some("claude-opus-5-6"), some("high"));
        assert_eq!(next(&claude, Some("{}"), None), last);

        // Choosing the CLI's default is a choice too.
        assert_eq!(
            next(&claude, None, Some("2026-12-28 13:00:00")),
            (None, None)
        );

        // The route decides the id, and an unknown route decides nothing.
        for (provider, usage, model) in [
            (
                "claude",
                json!({"model": "claude-opus-5-5", "native_provider": "bedrock"}),
                None,
            ),
            ("claude", json!({"model": "claude-opus-5-5"}), None),
            (
                "opencode",
                json!({"model": "deepseek/v4", "native_provider": "openrouter"}),
                some("openrouter/deepseek/v4"),
            ),
            ("omp", json!({"model": "gemini-4-neon"}), None),
            (
                "antigravity",
                json!({"model": "gemini-4-neon-high"}),
                some("gemini-4-neon-high"),
            ),
        ] {
            assert_eq!(
                next(&ran(provider, &[usage]), None, None).0,
                model,
                "{provider}"
            );
        }

        conn.execute(
            "INSERT INTO live_console_turns
             VALUES ('t', ?1, 'user', 'claude-haiku-5-5', NULL, '2026-12-28 13:00:00')",
            [&claude],
        )
        .unwrap();
        let chosen = (some("claude-haiku-5-5"), None);
        assert_eq!(next(&claude, None, None), chosen);

        // Taken back to a terminal: what runs there wins once it has answered.
        conn.execute(
            "INSERT INTO live_session_runs VALUES (?1, 'longhouse_spawned', '2026-12-28 14:00:00')",
            [&claude],
        )
        .unwrap();
        assert_eq!(next(&claude, None, None), chosen);
        conn.execute(
            "INSERT INTO session_provider_facts (session_id, kind, at, source_position, payload_json)
             VALUES (?1, 'step.usage', '2026-12-28 14:01:00', 9, ?2)",
            params![
                claude,
                r#"{"model":"claude-sonnet-5-6","native_provider":"anthropic"}"#
            ],
        )
        .unwrap();
        assert_eq!(next(&claude, None, None), (some("claude-sonnet-5-6"), None));
    }
}
