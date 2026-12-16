//! SQLite implementations for `machine.workspace.list.v2`,
//! `session.continuation.lookup.v2`, and `catalogd.session.reconcile_visibility_all.v2`.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::visibility::{
    evaluate_origin_visibility, increment_reason_counts, rank_human_workspace_candidates,
    visible_in_test_scope, SessionVisibilityFacts, WorkspaceSessionFacts,
    WORKSPACE_CANDIDATE_MAX_PAGES, WORKSPACE_CANDIDATE_PAGE_SIZE,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::store::{CatalogReadStore, StoreError};
use crate::store_inputs::{
    console_turn_state_is_fresh, console_turns_with_reporting_run, TurnBrief,
};
use crate::writer_runtime::CatalogWriteStore;

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

fn ws_facts_from_row(row: &Row<'_>) -> rusqlite::Result<WorkspaceSessionFacts> {
    let last_act_raw: Option<String> = row.get(7)?;
    let started_raw: Option<String> = row.get(8)?;
    let hidden: i64 = row.get::<_, Option<i64>>(10)?.unwrap_or(0);
    let user_hidden: i64 = row.get::<_, Option<i64>>(11)?.unwrap_or(0);
    let branch_kind: Option<String> = row.get(13)?;
    Ok(WorkspaceSessionFacts {
        device_id: row.get(0)?,
        provider: row.get(1)?,
        environment: row.get(2)?,
        project: row.get(3)?,
        cwd: row.get(4)?,
        git_repo: row.get(5)?,
        git_branch: row.get(6)?,
        last_activity_at: last_act_raw.as_deref().and_then(parse_sqlite_utc),
        started_at: started_raw.as_deref().and_then(parse_sqlite_utc),
        origin_kind: row.get(9)?,
        hidden_from_default_timeline: hidden != 0,
        user_hidden_from_timeline: user_hidden != 0,
        launch_actor: row.get(12)?,
        is_sidechain: branch_kind.as_deref() == Some("subagent"),
    })
}

/// Reusable builder for `_live_console_turn_dto` from a `live_console_turns` row.
#[derive(Debug, Clone)]
pub(crate) struct ConsoleTurnRow {
    pub id: String,
    pub session_id: String,
    pub thread_id: String,
    pub run_id: Option<String>,
    pub receipt_id: Option<String>,
    pub state: String,
    pub report_id: Option<String>,
    pub attachments_json: Option<String>,
    pub provider: String,
    pub device_id: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub origin: Option<String>,
    pub wake_id: Option<String>,
    pub invocation_id: Option<String>,
    pub resume_provider_thread_id: Option<String>,
    pub fork_from_provider_thread_id: Option<String>,
    pub fork_from_session_id: Option<String>,
    pub provider_prompt_prefix: Option<String>,
    pub error: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub terminal_at: Option<String>,
    /// The turn's start on the transcript's clock (the machine running the
    /// provider), recorded from the first runtime event of the run.
    pub transcript_started_at: Option<String>,
}

pub(crate) const CONSOLE_TURN_COLS: &str = "\
    id, session_id, thread_id, run_id, receipt_id, state, report_id, attachments_json, \
    provider, device_id, cwd, model, effort, origin, wake_id, invocation_id, \
    resume_provider_thread_id, fork_from_provider_thread_id, fork_from_session_id, \
    provider_prompt_prefix, error, created_at, updated_at, terminal_at, transcript_started_at";

pub(crate) const CONSOLE_TURN_T_COLS: &str = "\
    t.id, t.session_id, t.thread_id, t.run_id, t.receipt_id, t.state, t.report_id, t.attachments_json, \
    t.provider, t.device_id, t.cwd, t.model, t.effort, t.origin, t.wake_id, t.invocation_id, \
    t.resume_provider_thread_id, t.fork_from_provider_thread_id, t.fork_from_session_id, \
    t.provider_prompt_prefix, t.error, t.created_at, t.updated_at, t.terminal_at, t.transcript_started_at";

pub(crate) const CONSOLE_TURN_COL_COUNT: usize = 25;

pub(crate) fn console_turn_from_row(row: &Row<'_>) -> rusqlite::Result<ConsoleTurnRow> {
    #[cfg(debug_assertions)]
    {
        let stmt = row.as_ref();
        debug_assert_eq!(stmt.column_name(0), Ok("id"));
        debug_assert_eq!(stmt.column_name(12), Ok("effort"));
        debug_assert_eq!(stmt.column_name(13), Ok("origin"));
        debug_assert_eq!(stmt.column_name(16), Ok("resume_provider_thread_id"));
        debug_assert_eq!(stmt.column_name(23), Ok("terminal_at"));
        debug_assert_eq!(stmt.column_name(24), Ok("transcript_started_at"));
    }
    Ok(ConsoleTurnRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        thread_id: row.get(2)?,
        run_id: row.get(3)?,
        receipt_id: row.get(4)?,
        state: row.get(5)?,
        report_id: row.get(6)?,
        attachments_json: row.get(7)?,
        provider: row.get(8)?,
        device_id: row.get(9)?,
        cwd: row.get(10)?,
        model: row.get(11)?,
        effort: row.get(12)?,
        origin: row.get(13)?,
        wake_id: row.get(14)?,
        invocation_id: row.get(15)?,
        resume_provider_thread_id: row.get(16)?,
        fork_from_provider_thread_id: row.get(17)?,
        fork_from_session_id: row.get(18)?,
        provider_prompt_prefix: row.get(19)?,
        error: row.get(20)?,
        created_at: row.get(21)?,
        updated_at: row.get(22)?,
        terminal_at: row.get(23)?,
        transcript_started_at: row.get(24)?,
    })
}

pub(crate) fn live_console_turn_dto(
    turn: &ConsoleTurnRow,
    message: Option<&str>,
    client_request_id: Option<&str>,
    provider_config_json: Option<&str>,
    resume_session_file: Option<&str>,
    error_code: Option<&str>,
    observed_at: DateTime<Utc>,
    reporting_turn_ids: &HashSet<String>,
) -> Value {
    let mut config: Map<String, Value> = provider_config_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    config.remove("model");
    config.remove("effort");
    config.remove("permission_mode");
    if let Some(ref m) = turn.model {
        config.insert("model".to_string(), Value::String(m.clone()));
    }
    if let Some(ref e) = turn.effort {
        config.insert("effort".to_string(), Value::String(e.clone()));
    }
    let attachments = turn
        .attachments_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("refs").cloned())
        .filter(|v| v.is_array())
        .unwrap_or_else(|| json!([]));
    let origin = turn
        .origin
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("user");
    let prefix = if matches!(turn.state.as_str(), "queued" | "starting") {
        turn.provider_prompt_prefix.clone()
    } else {
        None
    };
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
    json!({
        "turn_id": turn.id,
        "session_id": turn.session_id,
        "thread_id": turn.thread_id,
        "run_id": turn.run_id,
        "receipt_id": turn.receipt_id,
        "state": turn.state,
        "report_id": turn.report_id,
        "attachments": attachments,
        "provider": turn.provider,
        "device_id": turn.device_id,
        "cwd": turn.cwd,
        "message": message,
        "client_request_id": client_request_id,
        "origin": origin,
        "wake_id": turn.wake_id,
        "invocation_id": turn.invocation_id,
        "provider_config": Value::Object(config),
        "resume_provider_thread_id": turn.resume_provider_thread_id,
        "resume_session_file": resume_session_file,
        "fork_from_provider_thread_id": turn.fork_from_provider_thread_id,
        "fork_from_session_id": turn.fork_from_session_id,
        "provider_prompt_prefix": prefix,
        "error_code": error_code,
        "error": turn.error,
        "created_at": enc_opt_ts(turn.created_at.clone()),
        "updated_at": enc_opt_ts(turn.updated_at.clone()),
        "transcript_started_at": enc_opt_ts(turn.transcript_started_at.clone()),
        "is_fresh": console_turn_state_is_fresh(&brief, observed_at, reporting_turn_ids),
    })
}

impl CatalogReadStore {
    pub fn list_machine_workspaces(
        &self,
        owner_id: i64,
        device_id: &str,
        limit: usize,
        days_back: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let since_ts = format_sqlite_naive_utc(observed_at - Duration::days(days_back));
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut owner_device_ids: Vec<String> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT device_id FROM device_tokens \
                         WHERE owner_id = ?1 AND revoked_at IS NULL",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([owner_id], |r| r.get::<_, Option<String>>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    if let Some(d) = r.map_err(StoreError::from)? {
                        if !d.trim().is_empty() {
                            owner_device_ids.push(d);
                        }
                    }
                }
            }

            let mut limit_exceeded = false;
            let mut workspaces = Vec::new();

            if owner_device_ids.iter().any(|d| d == device_id) {
                let mut candidates: Vec<WorkspaceSessionFacts> = Vec::new();
                let page_fetch = (WORKSPACE_CANDIDATE_PAGE_SIZE + 1) as i64;
                for page in 0..WORKSPACE_CANDIDATE_MAX_PAGES {
                    let offset = (page * WORKSPACE_CANDIDATE_PAGE_SIZE) as i64;
                    let mut stmt = conn
                        .prepare(
                            "SELECT c.device_id, c.provider, c.environment, c.project, c.cwd, \
                                    c.git_repo, c.git_branch, c.last_activity_at, c.started_at, \
                                    c.origin_kind, c.hidden_from_default_timeline, \
                                    c.user_hidden_from_timeline, c.launch_actor, t.branch_kind \
                             FROM live_session_catalog c \
                             LEFT JOIN live_session_threads t \
                               ON t.session_id = c.session_id AND t.is_primary = 1 \
                             WHERE c.device_id = ?1 \
                               AND COALESCE(c.last_activity_at, c.started_at) >= ?2 \
                             ORDER BY COALESCE(c.last_activity_at, c.started_at) DESC, \
                                      c.session_id DESC \
                             LIMIT ?3 OFFSET ?4",
                        )
                        .map_err(StoreError::from)?;
                    let rows: Vec<WorkspaceSessionFacts> = stmt
                        .query_map(
                            params![device_id, since_ts, page_fetch, offset],
                            ws_facts_from_row,
                        )
                        .map_err(StoreError::from)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(StoreError::from)?;
                    let has_more = rows.len() > WORKSPACE_CANDIDATE_PAGE_SIZE;
                    candidates.extend(rows.into_iter().take(WORKSPACE_CANDIDATE_PAGE_SIZE));
                    limit_exceeded = has_more;
                    if !has_more {
                        break;
                    }
                }

                let mut ranked = rank_human_workspace_candidates(
                    &candidates,
                    device_id,
                    observed_at,
                    days_back,
                    limit,
                    &[],
                );

                let other_device_ids: Vec<&str> = owner_device_ids
                    .iter()
                    .map(String::as_str)
                    .filter(|&d| d != device_id)
                    .collect();
                if ranked.len() < limit && !other_device_ids.is_empty() {
                    let ph: String = (0..other_device_ids.len())
                        .map(|i| format!("?{}", i + 3))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let q = format!(
                        "SELECT c.device_id, c.provider, c.environment, c.project, c.cwd, \
                                c.git_repo, c.git_branch, c.last_activity_at, c.started_at, \
                                c.origin_kind, c.hidden_from_default_timeline, \
                                c.user_hidden_from_timeline, c.launch_actor, t.branch_kind \
                         FROM live_session_catalog c \
                         LEFT JOIN live_session_threads t \
                           ON t.session_id = c.session_id AND t.is_primary = 1 \
                         WHERE c.device_id IN ({ph}) \
                           AND c.git_repo IS NOT NULL AND c.git_repo != '' \
                           AND COALESCE(c.last_activity_at, c.started_at) >= ?1 \
                         ORDER BY COALESCE(c.last_activity_at, c.started_at) DESC, \
                                  c.session_id DESC \
                         LIMIT ?2"
                    );
                    let remote_limit = WORKSPACE_CANDIDATE_PAGE_SIZE as i64;
                    let mut binds: Vec<&dyn rusqlite::ToSql> =
                        Vec::with_capacity(other_device_ids.len() + 2);
                    binds.push(&since_ts);
                    binds.push(&remote_limit);
                    for d in &other_device_ids {
                        binds.push(d);
                    }
                    let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                    let remote_candidates: Vec<WorkspaceSessionFacts> = stmt
                        .query_map(rusqlite::params_from_iter(binds), ws_facts_from_row)
                        .map_err(StoreError::from)?
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(StoreError::from)?;
                    if !remote_candidates.is_empty() {
                        ranked = rank_human_workspace_candidates(
                            &candidates,
                            device_id,
                            observed_at,
                            days_back,
                            limit,
                            &remote_candidates,
                        );
                    }
                }

                workspaces = ranked
                    .into_iter()
                    .map(|e| {
                        json!({
                            "path": e.path,
                            "label": e.label,
                            "git_repo": e.git_repo,
                            "git_branch": e.git_branch,
                            "score": e.score,
                            "last_used_at": e.last_used_at.map(format_python_utc_iso),
                            "session_count": e.session_count,
                            "device_id": e.device_id,
                        })
                    })
                    .collect();
            }

            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": cseq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "device_id": device_id,
                "workspaces": workspaces,
                "limit_exceeded": limit_exceeded,
            }))
        })
    }

    pub fn lookup_continuation_by_request_id(
        &self,
        parent_session_id: &str,
        owner_id: i64,
        client_request_id: &str,
        target_device_id: &str,
        explicit_cwd: Option<&str>,
        message: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let target_dev = target_device_id.trim();
        let exp_cwd = explicit_cwd.map(str::trim).filter(|s| !s.is_empty());
        self.with_snapshot(deadline_mono_ns, |conn| {
            let existing: Option<(
                String,
                String,
                Option<String>,
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = conn
                .query_row(
                    "SELECT r.id, r.text, r.client_request_id, \
                            t.id, t.session_id, t.device_id, t.cwd, t.provider_config_json \
                     FROM live_session_input_receipts r \
                     JOIN live_session_threads t ON t.session_id = r.session_id \
                     WHERE r.owner_id = ?1 AND r.client_request_id = ?2 \
                       AND t.parent_session_id = ?3 \
                     LIMIT 1",
                    params![owner_id, client_request_id, parent_session_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((
                rec_id,
                rec_text,
                rec_crid,
                thread_id,
                child_session_id,
                thread_device_id,
                thread_cwd,
                thread_pconf,
            )) = existing
            else {
                return Ok(json!({ "found": false }));
            };

            let tq = format!(
                "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns WHERE receipt_id = ?1 LIMIT 1"
            );
            let turn: Option<ConsoleTurnRow> = conn
                .query_row(&tq, [&rec_id], console_turn_from_row)
                .optional()
                .map_err(StoreError::from)?;
            let Some(turn) = turn else {
                return Ok(json!({ "found": false }));
            };

            let cwd_matches = exp_cwd
                .map(|c| thread_cwd.as_deref().unwrap_or("") == c)
                .unwrap_or(true);
            let exact = rec_text == message
                && thread_device_id.as_deref().unwrap_or("") == target_dev
                && cwd_matches;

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
            let reporting =
                console_turns_with_reporting_run(conn, std::slice::from_ref(&brief), observed_at)?;
            let replay = if exact {
                live_console_turn_dto(
                    &turn,
                    Some(&rec_text),
                    rec_crid.as_deref(),
                    thread_pconf.as_deref(),
                    None,
                    None,
                    observed_at,
                    &reporting,
                )
            } else {
                Value::Null
            };

            let mechanism = if turn
                .fork_from_session_id
                .as_deref()
                .map(|s| !s.is_empty())
                .unwrap_or(false)
            {
                "native_fork"
            } else {
                "handoff_brief"
            };

            Ok(json!({
                "found": true,
                "idempotency_conflict": !exact,
                "session_id": child_session_id,
                "thread_id": thread_id,
                "target_device_id": thread_device_id.unwrap_or_default(),
                "target_cwd": thread_cwd.filter(|s| !s.is_empty()).unwrap_or_else(|| "~".to_string()),
                "mechanism": mechanism,
                "turn": replay,
            }))
        })
    }
}

#[derive(Default)]
struct VisRow {
    provider: Option<String>,
    project: Option<String>,
    environment: Option<String>,
    origin_kind: Option<String>,
    launch_actor: Option<String>,
    launch_surface: Option<String>,
    cwd: Option<String>,
    machine_or_device_id: Option<String>,
    branch_kind: Option<String>,
    is_subagent: bool,
    raw_state: Option<String>,
    render_state: Option<String>,
    hidden_from_default_timeline: bool,
    user_hidden_from_timeline: bool,
}

fn load_catalog_or_card_vis(
    conn: &Connection,
    table: &str,
) -> Result<HashMap<String, VisRow>, StoreError> {
    let q = format!(
        "SELECT session_id, provider, project, environment, origin_kind, launch_actor, \
                launch_surface, cwd, device_id, hidden_from_default_timeline, \
                user_hidden_from_timeline \
         FROM {table}"
    );
    let mut out = HashMap::new();
    let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
    let rows = stmt
        .query_map([], |r| {
            let sid: String = r.get(0)?;
            Ok((
                sid,
                VisRow {
                    provider: r.get(1)?,
                    project: r.get(2)?,
                    environment: r.get(3)?,
                    origin_kind: r.get(4)?,
                    launch_actor: r.get(5)?,
                    launch_surface: r.get(6)?,
                    cwd: r.get(7)?,
                    machine_or_device_id: r.get(8)?,
                    hidden_from_default_timeline: r.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
                    user_hidden_from_timeline: r.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                    ..Default::default()
                },
            ))
        })
        .map_err(StoreError::from)?;
    for r in rows {
        let (sid, vr) = r.map_err(StoreError::from)?;
        out.insert(sid, vr);
    }
    Ok(out)
}

fn load_storage_vis(conn: &Connection) -> Result<HashMap<String, VisRow>, StoreError> {
    let mut out = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT session_id, provider, project, environment, origin_kind, launch_actor, \
                    launch_surface, cwd, machine_id, is_subagent, raw_state, render_state, \
                    hidden_from_default_timeline, user_hidden_from_timeline \
             FROM sessions",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([], |r| {
            let sid: String = r.get(0)?;
            Ok((
                sid,
                VisRow {
                    provider: r.get(1)?,
                    project: r.get(2)?,
                    environment: r.get(3)?,
                    origin_kind: r.get(4)?,
                    launch_actor: r.get(5)?,
                    launch_surface: r.get(6)?,
                    cwd: r.get(7)?,
                    machine_or_device_id: r.get(8)?,
                    is_subagent: r.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
                    raw_state: r.get(10)?,
                    render_state: r.get(11)?,
                    hidden_from_default_timeline: r.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0,
                    user_hidden_from_timeline: r.get::<_, Option<i64>>(13)?.unwrap_or(0) != 0,
                    ..Default::default()
                },
            ))
        })
        .map_err(StoreError::from)?;
    for r in rows {
        let (sid, vr) = r.map_err(StoreError::from)?;
        out.insert(sid, vr);
    }
    Ok(out)
}

fn load_primary_thread_vis(conn: &Connection) -> Result<HashMap<String, VisRow>, StoreError> {
    let mut out = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT session_id, branch_kind, hidden_from_default_timeline \
             FROM live_session_threads WHERE is_primary = 1 ORDER BY id ASC",
        )
        .map_err(StoreError::from)?;
    let rows = stmt
        .query_map([], |r| {
            let sid: String = r.get(0)?;
            Ok((
                sid,
                VisRow {
                    branch_kind: r.get(1)?,
                    hidden_from_default_timeline: r.get::<_, Option<i64>>(2)?.unwrap_or(0) != 0,
                    ..Default::default()
                },
            ))
        })
        .map_err(StoreError::from)?;
    for r in rows {
        let (sid, vr) = r.map_err(StoreError::from)?;
        out.insert(sid, vr);
    }
    Ok(out)
}

impl CatalogWriteStore {
    pub fn reconcile_all_session_visibility(
        &mut self,
        apply: bool,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let catalogs = load_catalog_or_card_vis(conn, "live_session_catalog")?;
            let cards = load_catalog_or_card_vis(conn, "live_timeline_cards")?;
            let storage = load_storage_vis(conn)?;
            let primary_threads = load_primary_thread_vis(conn)?;

            let mut all_ids: BTreeSet<&str> = BTreeSet::new();
            for k in catalogs.keys() {
                all_ids.insert(k.as_str());
            }
            for k in cards.keys() {
                all_ids.insert(k.as_str());
            }
            for k in storage.keys() {
                all_ids.insert(k.as_str());
            }
            for k in primary_threads.keys() {
                all_ids.insert(k.as_str());
            }

            let empty = VisRow::default();
            let mut actionable: Vec<String> = Vec::new();
            let mut targets: HashMap<String, i64> = HashMap::new();
            let mut reason_counts: BTreeMap<String, i64> = BTreeMap::new();
            let mut mirror_rows: Vec<Value> = Vec::new();
            let mut proven_hidden_count: usize = 0;

            for sid in &all_ids {
                let cat = catalogs.get(*sid);
                let stor = storage.get(*sid);
                let card = cards.get(*sid);
                let thr = primary_threads.get(*sid);

                let prov = cat.or(stor).or(card).unwrap_or(&empty);
                let content = stor.or(cat).or(card).unwrap_or(&empty);

                let decision = evaluate_origin_visibility(&SessionVisibilityFacts {
                    provider: prov.provider.clone(),
                    project: prov.project.clone(),
                    environment: prov.environment.clone(),
                    origin_kind: prov.origin_kind.clone(),
                    launch_actor: prov.launch_actor.clone(),
                    launch_surface: prov.launch_surface.clone(),
                    cwd: content.cwd.clone(),
                    machine_id: content
                        .machine_or_device_id
                        .clone()
                        .or_else(|| prov.machine_or_device_id.clone()),
                    primary_thread_is_worker_only: thr
                        .and_then(|t| t.branch_kind.as_deref())
                        == Some("subagent"),
                    is_subagent: stor.map(|s| s.is_subagent).unwrap_or(false),
                });

                let retired = stor
                    .map(|s| {
                        s.raw_state.as_deref() == Some("retired")
                            || s.render_state.as_deref() == Some("retired")
                    })
                    .unwrap_or(false);
                let system_hidden = decision.system_hidden || retired;
                increment_reason_counts(&mut reason_counts, &decision.reason_keys);
                if retired {
                    *reason_counts.entry("retired_source".to_string()).or_insert(0) += 1;
                }

                let mut differs = false;
                for maybe_row in [cat, card, stor, thr] {
                    if let Some(r) = maybe_row {
                        if r.hidden_from_default_timeline != system_hidden {
                            differs = true;
                            break;
                        }
                    }
                }
                if differs {
                    actionable.push((*sid).to_string());
                    targets.insert((*sid).to_string(), i64::from(system_hidden));
                }

                let prefs = cat.or(stor).or(card).unwrap_or(&empty);
                let user_hidden = prefs.user_hidden_from_timeline;
                if differs || system_hidden || user_hidden {
                    if system_hidden {
                        proven_hidden_count += 1;
                    }
                    mirror_rows.push(json!({
                        "session_id": sid,
                        "system_hidden": system_hidden,
                        "test_scope_visible": visible_in_test_scope(&decision),
                        "user_hidden_from_timeline": user_hidden,
                    }));
                }
            }

            let mut changed_rows: usize = 0;
            let mut commit_seq = Self::current_commit_seq(conn)?;
            if apply && !actionable.is_empty() {
                commit_seq = Self::advance_commit_seq(conn, observed_at)?;
                for target in [0i64, 1i64] {
                    let target_ids: Vec<&String> = targets
                        .iter()
                        .filter_map(|(sid, &v)| if v == target { Some(sid) } else { None })
                        .collect();
                    if target_ids.is_empty() {
                        continue;
                    }
                    for chunk in target_ids.chunks(500) {
                        let ph: String = (0..chunk.len())
                            .map(|i| format!("?{}", i + 3))
                            .collect::<Vec<_>>()
                            .join(", ");
                        for tbl in ["live_session_catalog", "live_timeline_cards"] {
                            let q = format!(
                                "UPDATE {tbl} \
                                 SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                                 WHERE session_id IN ({ph}) \
                                   AND COALESCE(hidden_from_default_timeline, 0) != ?1"
                            );
                            let mut binds: Vec<&dyn rusqlite::ToSql> =
                                Vec::with_capacity(chunk.len() + 2);
                            binds.push(&target);
                            binds.push(&obs_ts);
                            for sid in chunk {
                                binds.push(*sid);
                            }
                            changed_rows += conn
                                .execute(&q, rusqlite::params_from_iter(binds))
                                .map_err(StoreError::from)?;
                        }
                        {
                            let ph_s: String = (0..chunk.len())
                                .map(|i| format!("?{}", i + 4))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let q = format!(
                                "UPDATE sessions \
                                 SET hidden_from_default_timeline = ?1, updated_at = ?2, commit_seq = ?3 \
                                 WHERE session_id IN ({ph_s}) \
                                   AND COALESCE(hidden_from_default_timeline, 0) != ?1"
                            );
                            let mut binds: Vec<&dyn rusqlite::ToSql> =
                                Vec::with_capacity(chunk.len() + 3);
                            binds.push(&target);
                            binds.push(&obs_ts);
                            binds.push(&commit_seq);
                            for sid in chunk {
                                binds.push(*sid);
                            }
                            changed_rows += conn
                                .execute(&q, rusqlite::params_from_iter(binds))
                                .map_err(StoreError::from)?;
                        }
                        {
                            let q = format!(
                                "UPDATE live_session_threads \
                                 SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                                 WHERE session_id IN ({ph}) AND is_primary = 1 \
                                   AND COALESCE(hidden_from_default_timeline, 0) != ?1"
                            );
                            let mut binds: Vec<&dyn rusqlite::ToSql> =
                                Vec::with_capacity(chunk.len() + 2);
                            binds.push(&target);
                            binds.push(&obs_ts);
                            for sid in chunk {
                                binds.push(*sid);
                            }
                            changed_rows += conn
                                .execute(&q, rusqlite::params_from_iter(binds))
                                .map_err(StoreError::from)?;
                        }
                    }
                }
            }

            let derived_visibility_count = mirror_rows.len();
            Ok(json!({
                "mode": if apply { "apply" } else { "dry_run" },
                "evaluated": all_ids.len(),
                "actionable_count": actionable.len(),
                "actionable_session_ids": actionable,
                "proven_hidden_count": proven_hidden_count,
                "derived_visibility_count": derived_visibility_count,
                "unresolved_hidden_count": 0,
                "unresolved_hidden_session_ids": [],
                "reason_counts": reason_counts,
                "changed_rows": changed_rows,
                "mirror_rows": if apply { mirror_rows } else { Vec::new() },
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_turn_col_lists_match_and_have_expected_width() {
        let plain: Vec<&str> = CONSOLE_TURN_COLS.split(',').map(str::trim).collect();
        let aliased: Vec<String> = CONSOLE_TURN_T_COLS
            .split(',')
            .map(|c| c.trim().strip_prefix("t.").expect("t. prefix").to_string())
            .collect();
        assert_eq!(plain.len(), CONSOLE_TURN_COL_COUNT);
        assert_eq!(aliased.len(), CONSOLE_TURN_COL_COUNT);
        for (p, a) in plain.iter().zip(aliased.iter()) {
            assert_eq!(*p, a.as_str());
        }
        assert_eq!(plain[12], "effort");
        assert_eq!(plain[13], "origin");
        assert_eq!(plain[16], "resume_provider_thread_id");
        assert_eq!(plain[23], "terminal_at");
    }
}
