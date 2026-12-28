//! SQLite implementations for Console session creation, starting-turn device listing,
//! branch session creation, and continuation handoff-brief fallback.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::visibility::{evaluate_origin_visibility, SessionVisibilityFacts};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use uuid::Uuid;

use crate::store::{CatalogReadStore, StoreError};
use crate::store_console_turns::resolve_effective_thread_config;
use crate::store_directed_prefs::session_explicitly_belongs_to_owner;
use crate::store_inputs::{console_turns_with_reporting_run, TurnBrief};
use crate::store_visibility_ws::{
    console_turn_from_row, live_console_turn_dto, ConsoleTurnRow, CONSOLE_TURN_COLS,
    CONSOLE_TURN_COL_COUNT, CONSOLE_TURN_T_COLS,
};
use crate::writer_runtime::CatalogWriteStore;

const CONSOLE_PERMISSION_MODE: &str = "bypass";
const LIVE_CATALOG_CARD_REVISION: &str = "live-catalog-v1";
const CONSOLE_SESSION_CREATE_KIND: &str = "console_session_create.v1";
const MANAGED_LOCAL_LAUNCH_KIND: &str = "managed_local_launch.v1";
const LAUNCH_RECEIPT_RETENTION_DAYS: i64 = 30;

fn opt_trimmed_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn normalize_console_provider_config(val: Option<&Value>) -> Map<String, Value> {
    let mut cfg = val.and_then(|v| v.as_object()).cloned().unwrap_or_default();
    cfg.remove("permission_mode");
    cfg
}

pub(crate) fn live_thread_source_path(
    conn: &Connection,
    thread_id: &str,
    provider: &str,
) -> Result<Option<String>, StoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT alias_value FROM live_session_thread_aliases \
             WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'source_path' \
             ORDER BY last_seen_at DESC, first_seen_at DESC, id DESC LIMIT 1",
            params![thread_id, provider],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
}

/// Mirrors `zerg.services.live_catalog_launch.create_live_console_session_shell`.
pub(crate) fn create_live_console_session_shell(
    conn: &Connection,
    data: &Map<String, Value>,
    started_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let session_id = data["session_id"].as_str().unwrap_or("");
    let thread_id = data["thread_id"].as_str().unwrap_or("");
    let owner_id_str = data["owner_id"]
        .as_i64()
        .map(|n| n.to_string())
        .unwrap_or_else(|| data["owner_id"].as_str().unwrap_or("").to_string());
    let provider = data["provider"].as_str().unwrap_or("");
    let device_id = data["device_id"].as_str().unwrap_or("");
    let cwd = data["cwd"].as_str().unwrap_or("");
    let project = opt_trimmed_str(data, "project").unwrap_or("console");
    let display_name = opt_trimmed_str(data, "display_name");
    let inherited_anchor_title = opt_trimmed_str(data, "anchor_title");
    let inherited_anchor_title_source = if inherited_anchor_title.is_some() {
        opt_trimmed_str(data, "anchor_title_source")
    } else {
        None
    };
    let inherited_summary_title = display_name
        .or_else(|| opt_trimmed_str(data, "summary_title"))
        .or(inherited_anchor_title);
    let inherited_first_preview = opt_trimmed_str(data, "first_user_message_preview");
    let launch_actor = opt_trimmed_str(data, "launch_actor")
        .unwrap_or("user")
        .to_ascii_lowercase();
    let launch_surface = opt_trimmed_str(data, "launch_surface")
        .unwrap_or("console")
        .to_ascii_lowercase();
    let environment = if launch_actor == "automation" {
        "test"
    } else {
        "development"
    };
    let device_name = opt_trimmed_str(data, "machine_name").unwrap_or(device_id);
    let git_repo = data.get("git_repo").and_then(|v| v.as_str());
    let git_branch = data.get("git_branch").and_then(|v| v.as_str());
    let parent_thread_id = opt_trimmed_str(data, "parent_thread_id");
    let parent_session_id = opt_trimmed_str(data, "parent_session_id");
    let branch_kind = opt_trimmed_str(data, "branch_kind").unwrap_or("root");

    let provider_config = normalize_console_provider_config(data.get("provider_config"));
    let provider_config_json =
        serde_json::to_string(&Value::Object(provider_config)).unwrap_or_else(|_| "{}".into());

    let decision = evaluate_origin_visibility(&SessionVisibilityFacts {
        provider: Some(provider.to_string()),
        project: Some(project.to_string()),
        environment: Some(environment.to_string()),
        origin_kind: Some("console".to_string()),
        launch_actor: Some(launch_actor.clone()),
        launch_surface: Some(launch_surface.clone()),
        cwd: Some(cwd.to_string()),
        machine_id: Some(device_id.to_string()),
        ..Default::default()
    });
    let system_hidden: i64 = i64::from(decision.system_hidden);
    let started_ts = format_sqlite_naive_utc(started_at);

    conn.execute(
        "INSERT OR IGNORE INTO live_session_catalog (\
            session_id, provider, environment, project, device_id, device_name, cwd, \
            git_repo, git_branch, started_at, last_activity_at, user_messages, \
            assistant_messages, tool_calls, summary_title, anchor_title, \
            anchor_title_source, first_user_message_preview, primary_thread_id, \
            permission_mode, permission_mode_source, hidden_from_default_timeline, \
            launch_actor, launch_surface, origin_kind, created_at, updated_at\
         ) VALUES (\
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, \
            ?8, ?9, ?10, ?10, 0, \
            0, 0, ?11, ?12, \
            ?13, ?14, ?15, \
            ?16, 'console_default', ?17, \
            ?18, ?19, 'console', ?10, ?10\
         )",
        params![
            session_id,
            provider,
            environment,
            project,
            device_id,
            device_name,
            cwd,
            git_repo,
            git_branch,
            started_ts,
            inherited_summary_title,
            inherited_anchor_title,
            inherited_anchor_title_source,
            inherited_first_preview,
            thread_id,
            CONSOLE_PERMISSION_MODE,
            system_hidden,
            launch_actor,
            launch_surface,
        ],
    )
    .map_err(StoreError::from)?;

    conn.execute(
        "INSERT OR IGNORE INTO live_sessions (\
            session_id, owner_id, provider, device_id, machine_id, state, \
            started_at, last_seen_at, updated_at\
         ) VALUES (?1, ?2, ?3, ?4, ?4, 'idle', ?5, ?5, ?5)",
        params![session_id, owner_id_str, provider, device_id, started_ts],
    )
    .map_err(StoreError::from)?;

    conn.execute(
        "INSERT OR IGNORE INTO live_session_threads (\
            id, session_id, provider, device_id, cwd, provider_config_json, \
            parent_thread_id, parent_session_id, branch_kind, is_primary, \
            created_at, updated_at\
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, ?10)",
        params![
            thread_id,
            session_id,
            provider,
            device_id,
            cwd,
            provider_config_json,
            parent_thread_id,
            parent_session_id,
            branch_kind,
            started_ts,
        ],
    )
    .map_err(StoreError::from)?;

    conn.execute(
        "INSERT OR IGNORE INTO live_timeline_cards (\
            session_id, provider, environment, project, device_id, cwd, \
            started_at, last_activity_at, summary_title, first_user_message_preview, \
            user_messages, assistant_messages, tool_calls, transcript_revision, \
            archive_state, archive_lag_records, origin_kind, hidden_from_default_timeline, \
            launch_actor, launch_surface, derived_state, derived_revision, \
            parser_revision, updated_at\
         ) VALUES (\
            ?1, ?2, ?3, ?4, ?5, ?6, \
            ?7, ?7, ?8, ?9, \
            0, 0, 0, 0, \
            'pending', 0, 'console', ?10, \
            ?11, ?12, 'idle', '0', \
            ?13, ?7\
         )",
        params![
            session_id,
            provider,
            environment,
            project,
            device_id,
            cwd,
            started_ts,
            inherited_summary_title,
            inherited_first_preview,
            system_hidden,
            launch_actor,
            launch_surface,
            LIVE_CATALOG_CARD_REVISION,
        ],
    )
    .map_err(StoreError::from)?;

    Ok(())
}

/// Mirrors `zerg.services.live_archive_outbox.enqueue_console_session_create_outbox`.
pub(crate) fn enqueue_console_session_create_outbox(
    conn: &Connection,
    session_payload: &Value,
    session_id: &str,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let prune_cutoff = format_sqlite_naive_utc(now - Duration::days(LAUNCH_RECEIPT_RETENTION_DAYS));
    conn.execute(
        "DELETE FROM live_archive_outbox \
         WHERE kind = ?1 AND drained_at IS NOT NULL AND drained_at < ?2",
        params![MANAGED_LOCAL_LAUNCH_KIND, prune_cutoff],
    )
    .map_err(StoreError::from)?;

    let key = format!("{CONSOLE_SESSION_CREATE_KIND}:{}", session_id.trim());
    let now_ts = format_sqlite_naive_utc(now);
    let payload_json = serde_json::to_string(&json!({ "session": session_payload }))
        .unwrap_or_else(|_| "{}".into());
    conn.execute(
        "INSERT OR IGNORE INTO live_archive_outbox (\
            idempotency_key, kind, payload_json, created_at, drained_at, attempts\
         ) VALUES (?1, ?2, ?3, ?4, ?4, 0)",
        params![key, CONSOLE_SESSION_CREATE_KIND, payload_json, now_ts],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

impl CatalogReadStore {
    pub fn list_starting_console_turns_for_device(
        &self,
        owner_id: i64,
        device_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let q = format!(
                "SELECT {CONSOLE_TURN_T_COLS}, \
                        r.text, r.client_request_id, th.provider_config_json \
                 FROM live_console_turns t \
                 JOIN live_session_input_receipts r ON r.id = t.receipt_id \
                 JOIN live_session_threads th ON th.id = t.thread_id \
                 WHERE t.state = 'starting' AND t.device_id = ?1 AND r.owner_id = ?2 \
                 ORDER BY t.created_at ASC, t.id ASC \
                 LIMIT 100"
            );
            let mut rows_out: Vec<(ConsoleTurnRow, String, Option<String>, Option<String>)> =
                Vec::new();
            {
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![device_id, owner_id], |r| {
                        Ok((
                            console_turn_from_row(r)?,
                            r.get::<_, String>(CONSOLE_TURN_COL_COUNT)?,
                            r.get::<_, Option<String>>(CONSOLE_TURN_COL_COUNT + 1)?,
                            r.get::<_, Option<String>>(CONSOLE_TURN_COL_COUNT + 2)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    rows_out.push(r.map_err(StoreError::from)?);
                }
            }

            let briefs: Vec<TurnBrief> = rows_out
                .iter()
                .map(|(t, _, _, _)| TurnBrief {
                    id: t.id.clone(),
                    thread_id: t.thread_id.clone(),
                    run_id: t.run_id.clone(),
                    state: t.state.clone(),
                    updated_at: t.updated_at.as_deref().and_then(parse_sqlite_utc),
                    terminal_at: t.terminal_at.as_deref().and_then(parse_sqlite_utc),
                    started_at: None,
                    transcript_started_at: t
                        .transcript_started_at
                        .as_deref()
                        .and_then(parse_sqlite_utc),
                })
                .collect();
            let reporting = console_turns_with_reporting_run(conn, &briefs, observed_at)?;

            let mut turns = Vec::with_capacity(rows_out.len());
            for (t, msg, crid, pconf) in &rows_out {
                let src_path = live_thread_source_path(conn, &t.thread_id, &t.provider)?;
                turns.push(live_console_turn_dto(
                    t,
                    Some(msg.as_str()),
                    crid.as_deref(),
                    pconf.as_deref(),
                    src_path.as_deref(),
                    None,
                    observed_at,
                    &reporting,
                ));
            }
            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "turns": turns,
                "commit_seq": cseq.to_string(),
            }))
        })
    }
}

impl CatalogWriteStore {
    pub fn create_console_session(
        &mut self,
        data: &Map<String, Value>,
        started_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let session_id = data["session_id"].as_str().unwrap_or("");
        let thread_id = data["thread_id"].as_str().unwrap_or("");
        let provider = data["provider"].as_str().unwrap_or("");
        let device_id = data["device_id"].as_str().unwrap_or("");
        let cwd = data["cwd"].as_str().unwrap_or("");

        self.with_write_tx(|conn| {
            let existing: Option<(Option<String>, String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT primary_thread_id, provider, device_id, cwd \
                     FROM live_session_catalog WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_th, ex_prov, ex_dev, ex_cwd)) = existing {
                let exact = ex_th.as_deref().unwrap_or("") == thread_id
                    && ex_prov == provider
                    && ex_dev.as_deref().unwrap_or("") == device_id
                    && ex_cwd.as_deref().unwrap_or("") == cwd
                    && session_explicitly_belongs_to_owner(
                        conn,
                        session_id,
                        data["owner_id"].as_i64().unwrap_or(0),
                    )?;
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": exact,
                    "idempotency_conflict": !exact,
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "commit_seq": cseq.to_string(),
                }));
            }

            // Check the original identity and the launch gate atomically.
            // Retrying an accepted request never needs a new provider launch.
            if data.get("replay_only").and_then(Value::as_bool) == Some(true) {
                return Ok(json!({"created": false, "exact_replay": false}));
            }
            create_live_console_session_shell(conn, data, started_at)?;
            let mut outbox_map = data.clone();
            outbox_map.remove("replay_only");
            outbox_map.insert(
                "started_at".to_string(),
                Value::String(format_python_utc_iso(started_at)),
            );
            enqueue_console_session_create_outbox(
                conn,
                &Value::Object(outbox_map),
                session_id,
                Utc::now(),
            )?;
            let commit_seq = Self::advance_commit_seq(conn, started_at)?;
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "idempotency_conflict": false,
                "session_id": session_id,
                "thread_id": thread_id,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `session.branch.create.v2`: a child Console session that forks the
    /// parent at the provider.
    ///
    /// The child is never seeded with the parent's provider session id. The
    /// alias index `(provider, alias_value)` for `provider_session_id` is
    /// unique, so two Longhouse threads cannot own one provider id: the alias
    /// conflict would be caught and logged, the child's second turn would find
    /// nothing to resume and start a fresh provider thread, and the branch
    /// would silently forget everything. Resume is not a fork either (Codex
    /// resume appends to the parent's rollout in place). So the first turn
    /// carries `fork_from_provider_thread_id`, a turn field of its own that is
    /// set on the first turn only: putting it in `provider_config` would
    /// re-send it every turn and fork repeatedly. After the fork the child
    /// binds its own returned id and later turns resume that thread.
    ///
    /// Lineage (`parent_session_id`, `branch_kind`) is written here, at create
    /// time, because no storage row exists yet for a fresh branch. The child
    /// is not a subagent (`is_subagent` stays 0), so it shows in the default
    /// timeline without touching visibility policy. Device and cwd come from
    /// the parent thread, never from the caller.
    pub fn create_branch_session(
        &mut self,
        data: &Map<String, Value>,
        created_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let parent_session_id = data["parent_session_id"].as_str().unwrap_or("");
        let child_session_id = data["session_id"].as_str().unwrap_or("");
        let child_thread_id = data["thread_id"].as_str().unwrap_or("");
        let owner_id = data["owner_id"].as_i64().unwrap_or(0);
        let message = data["message"].as_str().unwrap_or("");
        let client_request_id = data["client_request_id"].as_str().unwrap_or("");
        let now_ts = format_sqlite_naive_utc(created_at);
        let observed_now = Utc::now();

        self.with_write_tx(|conn| {
            let parent_row: Option<(Option<String>, String, Option<String>)> = conn
                .query_row(
                    "SELECT primary_thread_id, provider, project \
                     FROM live_session_catalog WHERE session_id = ?1 LIMIT 1",
                    [parent_session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((Some(parent_thread_id), parent_provider, parent_project)) = parent_row
                .filter(|(th, _, _)| th.as_deref().map(|s| !s.is_empty()).unwrap_or(false))
            else {
                return Ok(json!({ "found": false }));
            };

            if !session_explicitly_belongs_to_owner(conn, parent_session_id, owner_id)? {
                return Ok(json!({ "found": false }));
            }

            // Idempotent replay keyed on (owner_id, client_request_id, parent_session_id).
            let existing: Option<(String, String, Option<String>, String, String, Option<String>)> =
                conn.query_row(
                    "SELECT r.id, r.text, r.client_request_id, \
                            t.id, t.session_id, t.provider_config_json \
                     FROM live_session_input_receipts r \
                     JOIN live_session_threads t ON t.session_id = r.session_id \
                     WHERE r.owner_id = ?1 AND r.client_request_id = ?2 \
                       AND t.parent_session_id = ?3 \
                     LIMIT 1",
                    params![owner_id, client_request_id, parent_session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((rec_id, rec_text, rec_crid, ex_tid, ex_sid, ex_pconf)) = existing {
                let tq = format!(
                    "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE receipt_id = ?1 LIMIT 1"
                );
                let turn = conn
                    .query_row(&tq, [&rec_id], console_turn_from_row)
                    .map_err(StoreError::from)?;
                let exact = rec_text == message;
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
                let replay = if exact {
                    live_console_turn_dto(
                        &turn,
                        Some(&rec_text),
                        rec_crid.as_deref(),
                        ex_pconf.as_deref(),
                        None,
                        None,
                        observed_now,
                        &reporting,
                    )
                } else {
                    Value::Null
                };
                return Ok(json!({
                    "found": true,
                    "created": false,
                    "idempotency_conflict": !exact,
                    "session_id": ex_sid,
                    "thread_id": ex_tid,
                    "turn": replay,
                }));
            }

            type ParentThread = (Option<String>, Option<String>, Option<String>, Option<String>);
            let parent_thread: Option<ParentThread> = conn
                .query_row(
                    "SELECT device_id, cwd, provider_config_json, config_updated_at \
                     FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [&parent_thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((
                Some(parent_device_id),
                Some(parent_cwd),
                parent_pconf_raw,
                parent_config_updated_at,
            )) =
                parent_thread.filter(|(d, c, _, _)| {
                    d.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                        && c.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
                })
            else {
                return Ok(json!({ "found": true, "unavailable": "execution_target_missing" }));
            };

            let parent_alias: Option<String> = conn
                .query_row(
                    "SELECT alias_value FROM live_session_thread_aliases \
                     WHERE thread_id = ?1 AND provider = ?2 AND alias_kind = 'provider_session_id' \
                     ORDER BY last_seen_at DESC, first_seen_at DESC, id DESC LIMIT 1",
                    params![parent_thread_id, parent_provider],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .filter(|s: &String| !s.is_empty());
            let Some(parent_alias_val) = parent_alias else {
                return Ok(json!({ "found": true, "unavailable": "provider_identity_missing" }));
            };

            // The child runs on what the parent's next turn would have. It keeps
            // both on its own thread: a summary retry reads them from there.
            let (model, effort) = resolve_effective_thread_config(
                conn,
                &parent_thread_id,
                parent_pconf_raw.as_deref(),
                parent_config_updated_at.as_deref(),
            )?;
            let mut child_pconf = Map::new();
            for (key, value) in [("model", &model), ("effort", &effort)] {
                if let Some(value) = value {
                    child_pconf.insert(key.to_string(), json!(value));
                }
            }

            let mut shell = Map::new();
            shell.insert("session_id".into(), Value::String(child_session_id.into()));
            shell.insert("thread_id".into(), Value::String(child_thread_id.into()));
            shell.insert("owner_id".into(), json!(owner_id));
            shell.insert("provider".into(), Value::String(parent_provider.clone()));
            shell.insert("device_id".into(), Value::String(parent_device_id.clone()));
            shell.insert("cwd".into(), Value::String(parent_cwd.clone()));
            if let Some(ref proj) = parent_project {
                shell.insert("project".into(), Value::String(proj.clone()));
            }
            if let Some(dn) = data.get("display_name") {
                shell.insert("display_name".into(), dn.clone());
            }
            shell.insert("provider_config".into(), Value::Object(child_pconf.clone()));
            shell.insert("launch_actor".into(), Value::String("user".into()));
            shell.insert(
                "launch_surface".into(),
                Value::String(
                    opt_trimmed_str(data, "launch_surface")
                        .unwrap_or("console")
                        .to_string(),
                ),
            );
            shell.insert(
                "started_at".into(),
                Value::String(format_python_utc_iso(created_at)),
            );
            shell.insert(
                "parent_thread_id".into(),
                Value::String(parent_thread_id.clone()),
            );
            shell.insert(
                "parent_session_id".into(),
                Value::String(parent_session_id.into()),
            );
            shell.insert("branch_kind".into(), Value::String("fork".into()));

            create_live_console_session_shell(conn, &shell, created_at)?;
            enqueue_console_session_create_outbox(
                conn,
                &Value::Object(shell),
                child_session_id,
                Utc::now(),
            )?;

            conn.execute(
                "INSERT INTO live_session_thread_aliases (\
                    thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at\
                 ) VALUES (?1, ?2, 'forked_from_provider_session_id', ?3, ?4, ?4)",
                params![child_thread_id, parent_provider, parent_alias_val, now_ts],
            )
            .map_err(StoreError::from)?;

            let receipt_id = Uuid::new_v4().to_string();
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();

            conn.execute(
                "INSERT INTO live_session_input_receipts (\
                    id, owner_id, session_id, thread_id, provider, device_id, origin, \
                    client_request_id, intent, status, text, delivery_request_id, \
                    delivery_attempts, created_at, updated_at\
                 ) VALUES (\
                    ?1, ?2, ?3, ?4, ?5, ?6, 'user', \
                    ?7, 'auto', 'delivering', ?8, ?9, \
                    0, ?10, ?10\
                 )",
                params![
                    receipt_id,
                    owner_id,
                    child_session_id,
                    child_thread_id,
                    parent_provider,
                    parent_device_id,
                    client_request_id,
                    message,
                    run_id,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_console_turns (\
                    id, session_id, thread_id, receipt_id, run_id, state, provider, \
                    device_id, cwd, model, effort, fork_from_provider_thread_id, created_at, updated_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'starting', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
                params![
                    turn_id,
                    child_session_id,
                    child_thread_id,
                    receipt_id,
                    run_id,
                    parent_provider,
                    parent_device_id,
                    parent_cwd,
                    model,
                    effort,
                    parent_alias_val,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_session_runs (\
                    id, thread_id, provider, host_id, cwd, launch_origin, started_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
                params![
                    run_id,
                    child_thread_id,
                    parent_provider,
                    parent_device_id,
                    parent_cwd,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            let tq = format!(
                "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE id = ?1 LIMIT 1"
            );
            let turn = conn
                .query_row(&tq, [&turn_id], console_turn_from_row)
                .map_err(StoreError::from)?;
            let child_pconf_json =
                serde_json::to_string(&Value::Object(child_pconf)).unwrap_or_else(|_| "{}".into());
            let empty_reporting = HashSet::new();
            Ok(json!({
                "found": true,
                "created": true,
                "session_id": child_session_id,
                "thread_id": child_thread_id,
                "turn": live_console_turn_dto(
                    &turn,
                    Some(message),
                    Some(client_request_id),
                    Some(&child_pconf_json),
                    None,
                    None,
                    observed_now,
                    &empty_reporting,
                ),
            }))
        })
    }

    pub fn fallback_continuation_to_brief(
        &mut self,
        session_id: &str,
        owner_id: i64,
        message: &str,
        provider_prompt_prefix: &str,
        client_request_id: &str,
        created_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let now_ts = format_sqlite_naive_utc(created_at);
        let observed_now = Utc::now();

        self.with_write_tx(|conn| {
            let sess_row: Option<(Option<String>, String)> = conn
                .query_row(
                    "SELECT primary_thread_id, provider FROM live_session_catalog \
                     WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((Some(thread_id), provider)) =
                sess_row.filter(|(th, _)| th.as_deref().map(|s| !s.is_empty()).unwrap_or(false))
            else {
                return Ok(json!({ "found": false }));
            };

            if !session_explicitly_belongs_to_owner(conn, session_id, owner_id)? {
                return Ok(json!({ "found": false }));
            }

            let thr_row: Option<(Option<String>, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT device_id, cwd, provider_config_json \
                     FROM live_session_threads WHERE id = ?1 LIMIT 1",
                    [&thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((device_id, cwd, pconf_raw)) = thr_row else {
                return Ok(json!({ "found": false }));
            };

            // Close any prior starting turns on this thread before inserting the fallback.
            conn.execute(
                "UPDATE live_console_turns \
                 SET state = 'failed', updated_at = ?1, terminal_at = ?1 \
                 WHERE thread_id = ?2 AND state = 'starting'",
                params![now_ts, thread_id],
            )
            .map_err(StoreError::from)?;

            let pconf_val = pconf_raw
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok());
            let model = pconf_val
                .as_ref()
                .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string));
            let effort = pconf_val
                .as_ref()
                .and_then(|v| v.get("effort").and_then(|e| e.as_str()).map(str::to_string));

            let receipt_id = Uuid::new_v4().to_string();
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();

            conn.execute(
                "INSERT INTO live_session_input_receipts (\
                    id, owner_id, session_id, thread_id, provider, device_id, origin, \
                    client_request_id, intent, status, text, delivery_request_id, \
                    delivery_attempts, created_at, updated_at\
                 ) VALUES (\
                    ?1, ?2, ?3, ?4, ?5, ?6, 'user', \
                    ?7, 'auto', 'delivering', ?8, ?9, \
                    0, ?10, ?10\
                 )",
                params![
                    receipt_id,
                    owner_id,
                    session_id,
                    thread_id,
                    provider,
                    device_id,
                    client_request_id,
                    message,
                    run_id,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_console_turns (\
                    id, session_id, thread_id, receipt_id, run_id, state, provider, \
                    device_id, cwd, model, effort, provider_prompt_prefix, created_at, updated_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'starting', ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
                params![
                    turn_id,
                    session_id,
                    thread_id,
                    receipt_id,
                    run_id,
                    provider,
                    device_id,
                    cwd,
                    model,
                    effort,
                    provider_prompt_prefix,
                    now_ts,
                ],
            )
            .map_err(StoreError::from)?;

            conn.execute(
                "INSERT INTO live_session_runs (\
                    id, thread_id, provider, host_id, cwd, launch_origin, started_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'console_turn', ?6)",
                params![run_id, thread_id, provider, device_id, cwd, now_ts],
            )
            .map_err(StoreError::from)?;

            let tq =
                format!("SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE id = ?1 LIMIT 1");
            let turn = conn
                .query_row(&tq, [&turn_id], console_turn_from_row)
                .map_err(StoreError::from)?;
            let empty_reporting = HashSet::new();
            Ok(json!({
                "found": true,
                "turn": live_console_turn_dto(
                    &turn,
                    Some(message),
                    Some(client_request_id),
                    pconf_raw.as_deref(),
                    None,
                    None,
                    observed_now,
                    &empty_reporting,
                ),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_keeps_the_parents_model_even_when_it_falls_back_to_a_summary() {
        let dir = std::env::temp_dir().join(format!("longhouse-branch-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("live.db");
        crate::schema::initialize_catalog_schema(&db).unwrap();
        let mut store = CatalogWriteStore::open(&db, None).unwrap();
        store
            .conn
            .execute(
                "INSERT INTO users (id, email) VALUES (1, 'owner@example.com')",
                [],
            )
            .unwrap();
        let object = |value: Value| value.as_object().unwrap().clone();
        let now = Utc::now();
        let [parent, parent_thread, child, child_thread] =
            std::array::from_fn(|_| Uuid::new_v4().to_string());
        store
            .create_console_session(
                &object(json!({
                    "session_id": parent, "thread_id": parent_thread, "owner_id": 1,
                    "provider": "claude", "device_id": "laptop", "cwd": "/project",
                    "provider_config": {"model": "claude-opus-5-5", "effort": "high"},
                })),
                now - Duration::minutes(2),
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO live_session_thread_aliases \
                 (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at) \
                 VALUES (?1, 'claude', 'provider_session_id', 'native-1', ?2, ?2)",
                params![parent_thread, format_sqlite_naive_utc(now)],
            )
            .unwrap();

        let branch = store
            .create_branch_session(
                &object(json!({
                    "parent_session_id": parent, "session_id": child, "thread_id": child_thread,
                    "owner_id": 1, "message": "go", "client_request_id": "branch-1",
                })),
                now - Duration::minutes(1),
            )
            .unwrap();
        assert_eq!(
            branch["turn"]["provider_config"]["model"],
            "claude-opus-5-5"
        );

        let retry = store
            .fallback_continuation_to_brief(&child, 1, "go", "summary", "branch-1-brief", now)
            .unwrap();
        assert_eq!(retry["turn"]["provider_config"]["model"], "claude-opus-5-5");
        assert_eq!(retry["turn"]["provider_config"]["effort"], "high");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
