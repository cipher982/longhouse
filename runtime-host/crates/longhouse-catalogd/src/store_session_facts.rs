//! Bulk session fact snapshot assembly, typed state heads, and read RPCs:
//! - `session.read.v2`
//! - `session.read.batch.v2`
//! - `session.shadow_state.read.v2`
//! - `session.shadow_state.read.batch.v2`
//! - `session.shadow_state.health.v2`
//!
//! Also exports `assemble_session_facts` for
//! timeline, subagents, input claim/activity, local resume, and Codex visibility repair.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::control::bounded_pause_projection;
use longhouse_catalog_core::heads::{
    heads_from_typed_state, runtime_failure_facts, storage_card_compat_row, truncate_utf8,
    TypedConnectionRow, TypedResumeRow, TypedStateRow, COMPACT_DELEGATION_PROVIDER_FACT_LIMITS,
    CONTROL_LEASE_TTL_SECS, LATEST_PROVIDER_FACT_LIMITS, MAX_HEADS_PER_FAMILY,
    SESSION_CONNECTION_LIMIT, SHADOW_STATE_HEALTH_SAMPLE_LIMIT, SHADOW_STATE_HEALTH_WINDOW_SECS,
    SLEEP_ERROR_AFTER_WAKE_SECS,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

use crate::store::{CatalogReadStore, StoreError};
use crate::store_directed_prefs::{owner_is_active, resolve_session_owners};

const MACHINE_ENROLLMENT_LIMIT: i64 = 128;
const MAX_CONTINUATION_CHAIN_DEPTH: usize = 64;

// The first agent handoffs were stored as continuations. Interpret each
// cross-provider edge as a fork in both directions without rewriting history.
// A restore that failed before producing a transcript must leave the
// source in the timeline and available for a retry.
// Caller aliases the child thread as t. Its parent_thread_id is indexed by PK.
pub(crate) const BRANCH_KIND_SQL: &str = "CASE WHEN t.branch_kind = 'continuation' AND EXISTS (\
    SELECT 1 FROM live_session_threads parent WHERE parent.id = t.parent_thread_id \
    AND parent.provider <> t.provider) THEN 'fork' \
    WHEN t.branch_kind = 'continuation' AND EXISTS (\
    SELECT 1 FROM live_console_turns first WHERE first.thread_id = t.id \
    AND first.fork_from_session_id IS NOT NULL AND first.state IN ('failed', 'cancelled') \
    AND first.transcript_started_at IS NULL \
    AND first.id = (SELECT last.id FROM live_console_turns last WHERE last.thread_id = t.id \
        AND last.fork_from_session_id IS NOT NULL ORDER BY last.created_at DESC, last.id DESC LIMIT 1)) THEN 'fork' ELSE t.branch_kind END";

// The launch row stores a snapshot of the original task. Only agent forks
// inherit it permanently. Native same-agent branches keep their own titles.
// Caller aliases live_session_catalog as catalog.
pub(crate) const AGENT_FORK_SQL: &str = "EXISTS (\
    SELECT 1 FROM live_session_threads child \
    JOIN live_session_threads parent ON parent.id = child.parent_thread_id \
    WHERE child.id = catalog.primary_thread_id AND child.branch_kind IN ('fork', 'continuation') \
    AND parent.provider <> child.provider)";

fn encode_opt_dt(raw: Option<&str>) -> Value {
    match raw.and_then(parse_sqlite_utc) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

pub(crate) fn opt_trunc(raw: Option<&str>, max_bytes: usize) -> Value {
    match raw {
        Some(s) => Value::String(truncate_utf8(s, max_bytes)),
        None => Value::Null,
    }
}

pub(crate) fn in_placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn row_opt_str(r: &Row<'_>, idx: usize) -> rusqlite::Result<Option<String>> {
    r.get(idx)
}

fn row_opt_i64(r: &Row<'_>, idx: usize) -> rusqlite::Result<Option<i64>> {
    r.get(idx)
}

fn row_i64_or(r: &Row<'_>, idx: usize, default: i64) -> rusqlite::Result<i64> {
    Ok(r.get::<_, Option<i64>>(idx)?.unwrap_or(default))
}

fn row_bool_int(r: &Row<'_>, idx: usize) -> rusqlite::Result<bool> {
    Ok(r.get::<_, Option<i64>>(idx)?.unwrap_or(0) != 0)
}

// =========================================================================
// Typed state heads (`read_typed_sessions_heads`)
// =========================================================================

fn read_typed_sessions_heads(
    conn: &Connection,
    session_ids: &[String],
    states_by_sid: &HashMap<String, TypedStateRow>,
) -> Result<HashMap<String, Vec<Value>>, StoreError> {
    let mut grouped = HashMap::new();
    let mut unique_ids: Vec<String> = session_ids
        .iter()
        .filter(|s| !s.is_empty())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    unique_ids.sort();
    let mut resumes_by_sid: HashMap<String, TypedResumeRow> = HashMap::new();
    let mut conns_by_sid: HashMap<String, Vec<TypedConnectionRow>> = HashMap::new();

    for chunk in unique_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let res_sql = format!(
            "SELECT session_id, contract_state, provider, provider_session_id, cwd, \
                    unavailable_reason, observed_at, valid_until, source, evidence_hash, \
                    COALESCE(updated_commit_seq, 0), updated_at \
             FROM live_resume_contracts WHERE session_id IN ({ph})"
        );
        {
            let mut stmt = conn.prepare(&res_sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        TypedResumeRow {
                            contract_state: r.get(1)?,
                            provider: r.get(2)?,
                            provider_session_id: r.get(3)?,
                            cwd: r.get(4)?,
                            unavailable_reason: r.get(5)?,
                            observed_at: r.get(6)?,
                            valid_until: r.get(7)?,
                            source: r.get(8)?,
                            evidence_hash: r.get(9)?,
                            updated_commit_seq: r.get(10)?,
                            updated_at: r.get(11)?,
                        },
                    ))
                })
                .map_err(StoreError::from)?;
            for r in mapped {
                let (sid, row) = r.map_err(StoreError::from)?;
                resumes_by_sid.insert(sid, row);
            }
        }

        let conn_sql = format!(
            "SELECT t.session_id, c.run_id, r.provider, c.adapter_connection_id, \
                    c.lease_generation, c.state, c.released_at, c.control_source, \
                    c.control_state, c.control_observed_at, c.control_lease_ttl_ms, \
                    c.control_terminal_attached, c.control_granted_ops_json, c.control_valid_until \
             FROM live_session_connections c \
             JOIN live_session_runs r ON r.id = c.run_id \
             JOIN live_session_threads t ON t.id = r.thread_id \
             WHERE t.session_id IN ({ph}) AND c.released_at IS NULL AND c.control_observed_at IS NOT NULL"
        );
        {
            let mut stmt = conn.prepare(&conn_sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        TypedConnectionRow {
                            run_id: r.get(1)?,
                            provider: r.get(2)?,
                            adapter_connection_id: r.get(3)?,
                            lease_generation: r.get(4)?,
                            state: r.get(5)?,
                            released_at: r.get(6)?,
                            control_source: r.get(7)?,
                            control_state: r.get(8)?,
                            control_observed_at: r.get(9)?,
                            control_lease_ttl_ms: r.get(10)?,
                            control_terminal_attached: r.get(11)?,
                            control_granted_ops_json: r.get(12)?,
                            control_valid_until: r.get(13)?,
                        },
                    ))
                })
                .map_err(StoreError::from)?;
            for r in mapped {
                let (sid, row) = r.map_err(StoreError::from)?;
                conns_by_sid.entry(sid).or_default().push(row);
            }
        }
    }

    for sid in &unique_ids {
        let heads = heads_from_typed_state(
            sid,
            states_by_sid.get(sid),
            conns_by_sid.get(sid).map(Vec::as_slice).unwrap_or(&[]),
            resumes_by_sid.get(sid),
        );
        grouped.insert(sid.clone(), heads);
    }
    Ok(grouped)
}

// =========================================================================
// Bulk session facts assembly (`assemble_session_facts`)
// =========================================================================

fn load_catalog_map(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, Map<String, Value>>, StoreError> {
    let mut out = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT session_id, provider, environment, project, device_id, device_name, cwd, \
                    git_repo, git_branch, started_at, ended_at, closed_at, close_reason, \
                    last_activity_at, user_messages, assistant_messages, tool_calls, \
                    summary, summary_title, anchor_title, anchor_title_source, \
                    title_retry_at, title_last_error, first_user_message_preview, \
                    transcript_revision, summary_revision, last_console_result_at, \
                    last_console_result_outcome, last_read_at, done_at, last_user_input_at, \
                    primary_thread_id, notification_muted, origin_kind, \
                    hidden_from_default_timeline, user_hidden_from_timeline, user_hidden_at, \
                    launch_actor, launch_surface, permission_mode, permission_mode_source \
             FROM live_session_catalog WHERE session_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(0)?;
                let mut m = Map::new();
                m.insert("session_id".into(), json!(sid));
                m.insert(
                    "provider".into(),
                    opt_trunc(row_opt_str(r, 1)?.as_deref(), 64),
                );
                m.insert(
                    "environment".into(),
                    opt_trunc(row_opt_str(r, 2)?.as_deref(), 32),
                );
                m.insert(
                    "project".into(),
                    opt_trunc(row_opt_str(r, 3)?.as_deref(), 255),
                );
                m.insert(
                    "device_id".into(),
                    opt_trunc(row_opt_str(r, 4)?.as_deref(), 255),
                );
                m.insert(
                    "device_name".into(),
                    opt_trunc(row_opt_str(r, 5)?.as_deref(), 255),
                );
                m.insert("cwd".into(), opt_trunc(row_opt_str(r, 6)?.as_deref(), 512));
                m.insert(
                    "git_repo".into(),
                    opt_trunc(row_opt_str(r, 7)?.as_deref(), 512),
                );
                m.insert(
                    "git_branch".into(),
                    opt_trunc(row_opt_str(r, 8)?.as_deref(), 255),
                );
                m.insert(
                    "started_at".into(),
                    encode_opt_dt(row_opt_str(r, 9)?.as_deref()),
                );
                m.insert(
                    "ended_at".into(),
                    encode_opt_dt(row_opt_str(r, 10)?.as_deref()),
                );
                m.insert(
                    "closed_at".into(),
                    encode_opt_dt(row_opt_str(r, 11)?.as_deref()),
                );
                m.insert("close_reason".into(), json!(row_opt_str(r, 12)?));
                m.insert(
                    "last_activity_at".into(),
                    encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                );
                m.insert("user_messages".into(), json!(row_i64_or(r, 14, 0)?));
                m.insert("assistant_messages".into(), json!(row_i64_or(r, 15, 0)?));
                m.insert("tool_calls".into(), json!(row_i64_or(r, 16, 0)?));
                m.insert(
                    "summary".into(),
                    opt_trunc(row_opt_str(r, 17)?.as_deref(), 768),
                );
                m.insert(
                    "summary_title".into(),
                    opt_trunc(row_opt_str(r, 18)?.as_deref(), 255),
                );
                m.insert(
                    "anchor_title".into(),
                    opt_trunc(row_opt_str(r, 19)?.as_deref(), 255),
                );
                m.insert("anchor_title_source".into(), json!(row_opt_str(r, 20)?));
                m.insert(
                    "title_retry_at".into(),
                    encode_opt_dt(row_opt_str(r, 21)?.as_deref()),
                );
                m.insert(
                    "title_last_error".into(),
                    opt_trunc(row_opt_str(r, 22)?.as_deref(), 128),
                );
                m.insert(
                    "first_user_message_preview".into(),
                    opt_trunc(row_opt_str(r, 23)?.as_deref(), 384),
                );
                m.insert("transcript_revision".into(), json!(row_i64_or(r, 24, 0)?));
                m.insert("summary_revision".into(), json!(row_i64_or(r, 25, 0)?));
                m.insert(
                    "last_console_result_at".into(),
                    encode_opt_dt(row_opt_str(r, 26)?.as_deref()),
                );
                m.insert(
                    "last_console_result_outcome".into(),
                    json!(row_opt_str(r, 27)?),
                );
                m.insert(
                    "last_read_at".into(),
                    encode_opt_dt(row_opt_str(r, 28)?.as_deref()),
                );
                m.insert(
                    "done_at".into(),
                    encode_opt_dt(row_opt_str(r, 29)?.as_deref()),
                );
                m.insert(
                    "last_user_input_at".into(),
                    encode_opt_dt(row_opt_str(r, 30)?.as_deref()),
                );
                m.insert("primary_thread_id".into(), json!(row_opt_str(r, 31)?));
                m.insert("notification_muted".into(), json!(row_bool_int(r, 32)?));
                m.insert("origin_kind".into(), json!(row_opt_str(r, 33)?));
                m.insert(
                    "hidden_from_default_timeline".into(),
                    json!(row_i64_or(r, 34, 0)?),
                );
                m.insert(
                    "user_hidden_from_timeline".into(),
                    json!(row_i64_or(r, 35, 0)?),
                );
                m.insert(
                    "user_hidden_at".into(),
                    encode_opt_dt(row_opt_str(r, 36)?.as_deref()),
                );
                m.insert("launch_actor".into(), json!(row_opt_str(r, 37)?));
                m.insert("launch_surface".into(), json!(row_opt_str(r, 38)?));
                m.insert("permission_mode".into(), json!(row_opt_str(r, 39)?));
                m.insert("permission_mode_source".into(), json!(row_opt_str(r, 40)?));
                Ok((sid, m))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, m) = r.map_err(StoreError::from)?;
            out.insert(sid, m);
        }
    }
    Ok(out)
}

struct StorageRowInfo {
    commit_seq: i64,
    transcript_revision: i64,
    current_render_generation: Option<String>,
    catalog_compat: Map<String, Value>,
    card_compat: Value,
}

fn load_storage_map(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, StorageRowInfo>, StoreError> {
    let mut out = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        // Early agent forks kept the inherited title only on their launch
        // row. Recover that snapshot until storage has its own title.
        let sql = format!(
            "SELECT s.session_id, s.provider, s.environment, s.machine_id, s.project, s.cwd, \
                    s.git_repo, s.git_branch, s.started_at, s.ended_at, s.last_activity_at, \
                    s.user_messages, s.assistant_messages, s.tool_calls, \
                    COALESCE(catalog.summary_title, s.summary_title), \
                    COALESCE(catalog.anchor_title, s.anchor_title), \
                    COALESCE(catalog.anchor_title_source, s.anchor_title_source), \
                    CASE WHEN catalog.anchor_title IS NULL THEN s.title_retry_at END, \
                    CASE WHEN catalog.anchor_title IS NULL THEN s.title_last_error END, \
                    COALESCE(catalog.first_user_message_preview, s.first_user_message_preview), \
                    s.transcript_revision, s.last_user_input_at, s.turn_state, s.notification_muted, \
                    s.origin_kind, s.hidden_from_default_timeline, s.user_hidden_from_timeline, \
                    s.user_hidden_at, s.launch_actor, s.launch_surface, s.render_state, \
                    s.current_render_generation, COALESCE(s.commit_seq, 0) \
             FROM sessions s LEFT JOIN live_session_catalog catalog \
               ON catalog.session_id = s.session_id AND NULLIF(s.anchor_title, '') IS NULL AND {AGENT_FORK_SQL} \
             WHERE s.session_id IN ({ph}) \
               AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = s.session_id)"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(0)?;
                let provider = row_opt_str(r, 1)?.unwrap_or_default();
                let environment = row_opt_str(r, 2)?.unwrap_or_default();
                let machine_id = row_opt_str(r, 3)?.unwrap_or_default();
                let project = row_opt_str(r, 4)?;
                let cwd = row_opt_str(r, 5)?;
                let git_repo = row_opt_str(r, 6)?;
                let git_branch = row_opt_str(r, 7)?;
                let started_at = encode_opt_dt(row_opt_str(r, 8)?.as_deref());
                let ended_at = encode_opt_dt(row_opt_str(r, 9)?.as_deref());
                let last_activity_at = encode_opt_dt(row_opt_str(r, 10)?.as_deref());
                let user_messages = row_i64_or(r, 11, 0)?;
                let assistant_messages = row_i64_or(r, 12, 0)?;
                let tool_calls = row_i64_or(r, 13, 0)?;
                let summary_title = row_opt_str(r, 14)?;
                let anchor_title_raw = row_opt_str(r, 15)?;
                let ai_title = anchor_title_raw
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let anchor_title_source = if ai_title.is_some() {
                    row_opt_str(r, 16)?
                } else {
                    None
                };
                let title_retry_at = encode_opt_dt(row_opt_str(r, 17)?.as_deref());
                let title_last_error = row_opt_str(r, 18)?;
                let first_preview = row_opt_str(r, 19)?;
                let transcript_revision = row_i64_or(r, 20, 0)?;
                let last_user_input_at = encode_opt_dt(row_opt_str(r, 21)?.as_deref());
                let turn_state = row_opt_str(r, 22)?;
                let notification_muted = row_bool_int(r, 23)?;
                let origin_kind = row_opt_str(r, 24)?;
                let hidden = row_i64_or(r, 25, 0)?;
                let user_hidden = row_i64_or(r, 26, 0)?;
                let user_hidden_at = encode_opt_dt(row_opt_str(r, 27)?.as_deref());
                let launch_actor = row_opt_str(r, 28)?;
                let launch_surface = row_opt_str(r, 29)?;
                let render_state = row_opt_str(r, 30)?;
                let current_render_generation = row_opt_str(r, 31)?;
                let commit_seq = r.get::<_, i64>(32)?;

                let mut m = Map::new();
                m.insert("session_id".into(), json!(sid));
                m.insert("provider".into(), json!(truncate_utf8(&provider, 64)));
                m.insert("environment".into(), json!(truncate_utf8(&environment, 32)));
                m.insert("project".into(), opt_trunc(project.as_deref(), 255));
                m.insert("device_id".into(), json!(truncate_utf8(&machine_id, 255)));
                m.insert("device_name".into(), json!(truncate_utf8(&machine_id, 255)));
                m.insert("cwd".into(), opt_trunc(cwd.as_deref(), 512));
                m.insert("git_repo".into(), opt_trunc(git_repo.as_deref(), 512));
                m.insert("git_branch".into(), opt_trunc(git_branch.as_deref(), 255));
                m.insert("started_at".into(), started_at);
                m.insert("ended_at".into(), ended_at);
                m.insert("closed_at".into(), Value::Null);
                m.insert("close_reason".into(), Value::Null);
                m.insert("last_activity_at".into(), last_activity_at.clone());
                m.insert("user_messages".into(), json!(user_messages));
                m.insert("assistant_messages".into(), json!(assistant_messages));
                m.insert("tool_calls".into(), json!(tool_calls));
                m.insert("summary".into(), Value::Null);
                m.insert(
                    "summary_title".into(),
                    opt_trunc(summary_title.as_deref(), 255),
                );
                m.insert("anchor_title".into(), opt_trunc(ai_title, 255));
                m.insert("anchor_title_source".into(), json!(anchor_title_source));
                m.insert("title_retry_at".into(), title_retry_at);
                m.insert(
                    "title_last_error".into(),
                    opt_trunc(title_last_error.as_deref(), 128),
                );
                m.insert(
                    "first_user_message_preview".into(),
                    opt_trunc(first_preview.as_deref(), 384),
                );
                m.insert("transcript_revision".into(), json!(transcript_revision));
                m.insert("summary_revision".into(), json!(0));
                m.insert("last_console_result_at".into(), Value::Null);
                m.insert("last_console_result_outcome".into(), Value::Null);
                m.insert("last_read_at".into(), Value::Null);
                m.insert("done_at".into(), Value::Null);
                m.insert("last_user_input_at".into(), last_user_input_at);
                m.insert(
                    "turn_state".into(),
                    opt_trunc(turn_state.as_deref(), 65_536),
                );
                m.insert("primary_thread_id".into(), Value::Null);
                m.insert("notification_muted".into(), json!(notification_muted));
                m.insert("origin_kind".into(), json!(origin_kind));
                m.insert("hidden_from_default_timeline".into(), json!(hidden));
                m.insert("user_hidden_from_timeline".into(), json!(user_hidden));
                m.insert("user_hidden_at".into(), user_hidden_at);
                m.insert("launch_actor".into(), json!(launch_actor));
                m.insert("launch_surface".into(), json!(launch_surface));
                m.insert("permission_mode".into(), json!("bypass"));
                m.insert("permission_mode_source".into(), Value::Null);

                let card = storage_card_compat_row(
                    &sid,
                    last_activity_at,
                    anchor_title_raw.as_deref(),
                    first_preview.as_deref(),
                    user_messages,
                    assistant_messages,
                    tool_calls,
                    transcript_revision,
                    render_state.as_deref(),
                );
                Ok((
                    sid,
                    StorageRowInfo {
                        commit_seq,
                        transcript_revision,
                        current_render_generation,
                        catalog_compat: m,
                        card_compat: card,
                    },
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, info) = r.map_err(StoreError::from)?;
            out.insert(sid, info);
        }
    }
    Ok(out)
}

fn load_cards_map(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, Value>, StoreError> {
    let mut out = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT session_id, last_activity_at, summary_title, first_user_message_preview, \
                    user_messages, assistant_messages, tool_calls, transcript_revision, archive_state \
             FROM live_timeline_cards WHERE session_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(0)?;
                Ok((
                    sid.clone(),
                    json!({
                        "session_id": sid,
                        "last_activity_at": encode_opt_dt(row_opt_str(r, 1)?.as_deref()),
                        "summary_title": opt_trunc(row_opt_str(r, 2)?.as_deref(), 255),
                        "first_user_message_preview": opt_trunc(row_opt_str(r, 3)?.as_deref(), 384),
                        "user_messages": row_i64_or(r, 4, 0)?,
                        "assistant_messages": row_i64_or(r, 5, 0)?,
                        "tool_calls": row_i64_or(r, 6, 0)?,
                        "transcript_revision": row_i64_or(r, 7, 0)?,
                        "archive_state": opt_trunc(row_opt_str(r, 8)?.as_deref(), 32),
                    }),
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, v) = r.map_err(StoreError::from)?;
            out.insert(sid, v);
        }
    }
    Ok(out)
}

// The INTEGER PRIMARY KEY (id) is the final, implicit index column.
// A fixed LIMIT per kind lets SQLite reuse the plan across the entire page.
fn latest_provider_facts_sql(limit: i64) -> String {
    format!(
        "SELECT at, source_epoch, source_position, payload_json, commit_seq
         FROM session_provider_facts INDEXED BY ix_session_provider_facts_session_kind_latest
         WHERE session_id = ?1 AND kind = ?2
         ORDER BY at DESC, source_position DESC, id DESC LIMIT {limit}"
    )
}

fn load_latest_provider_facts(
    conn: &Connection,
    session_ids: &[String],
    limits: &[(&str, i64)],
) -> Result<HashMap<String, Vec<Value>>, StoreError> {
    let mut by_session: HashMap<String, Vec<Value>> = HashMap::new();
    if session_ids.is_empty() {
        return Ok(by_session);
    }
    let mut seen = HashSet::new();
    let ids: Vec<_> = session_ids
        .iter()
        .filter(|s| seen.insert(s.as_str()))
        .collect();
    for &(kind, limit) in limits {
        // The newest four usage events may contain placeholder models.
        // Take the first real model, or the newest placeholder if all are synthetic.
        let prefer_real_usage = kind == "step.usage" && limit == 1;
        let count = if prefer_real_usage { 4 } else { limit };
        let mut stmt = conn.prepare_cached(&latest_provider_facts_sql(count))?;
        for &sid in &ids {
            let mut rows = stmt.query(params![sid, kind])?;
            let mut usage = None;
            while let Some(row) = rows.next()? {
                let payload: String = row.get(3)?;
                let synthetic = prefer_real_usage
                    && serde_json::from_str::<Value>(&payload)
                        .ok()
                        .is_some_and(|v| {
                            v["model"]
                                .as_str()
                                .is_some_and(|m| m.trim().starts_with('<'))
                        });
                if synthetic && usage.is_some() {
                    continue;
                }
                let fact = json!({
                    "kind": kind,
                    "at": encode_opt_dt(Some(&row.get::<_, String>(0)?)),
                    "source_epoch": row.get::<_, String>(1)?,
                    "source_position": row.get::<_, i64>(2)?,
                    "payload": payload,
                    "commit_seq": row.get::<_, i64>(4)?.to_string(),
                });
                if prefer_real_usage {
                    usage = Some(fact);
                    if !synthetic {
                        break;
                    }
                } else {
                    by_session.entry(sid.clone()).or_default().push(fact);
                }
            }
            if let Some(chosen) = usage {
                by_session.entry(sid.clone()).or_default().push(chosen);
            }
        }
    }
    Ok(by_session)
}

// Seek by thread/session and time, breaking ties only within the
// winning timestamp. Return one row even for a long Console history.
const LATEST_TURN: &str = "SELECT model, effort, created_at FROM live_console_turns
    WHERE thread_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1";

const LATEST_RUN: &str = "SELECT id, provider, host_id, boot_id, pid, process_start_time,
        cwd, launch_origin, started_at, ended_at, exit_status
    FROM live_session_runs WHERE thread_id = ?1
    ORDER BY started_at DESC, (ended_at IS NULL) DESC, id DESC LIMIT 1";

const FIRST_USER_PROMPT: &str = "SELECT substr(r.text, 1, 500)
    FROM live_console_turns ct JOIN live_session_input_receipts r ON r.id = ct.receipt_id
    WHERE ct.session_id = ?1 AND COALESCE(ct.origin, 'user') = 'user'
      AND length(trim(r.text)) > 0
    ORDER BY ct.created_at, ct.id LIMIT 1";

// The alias id is the implicit rowid, so a reverse index walk breaks ties.
// Keep those two seeks inside one statement per page. Compact reads skip
// the historical connection check altogether.
const THREAD_RESUME: &str = "
    SELECT req.value,
        (SELECT alias_value FROM live_session_thread_aliases
         WHERE thread_id = req.value AND alias_kind = 'provider_session_id'
         ORDER BY last_seen_at DESC, id DESC LIMIT 1),
        (SELECT alias_value FROM live_session_thread_aliases
         WHERE thread_id = req.value AND alias_kind = 'source_path'
         ORDER BY last_seen_at DESC, id DESC LIMIT 1),
        CASE WHEN ?2 THEN EXISTS (
            SELECT 1 FROM live_session_runs r WHERE r.thread_id = req.value
            AND EXISTS (SELECT 1 FROM live_session_connections c WHERE c.run_id = r.id)
        ) ELSE 0 END
    FROM json_each(?1) req";

struct ThreadResume {
    provider_session_id: Option<String>,
    source_path: Option<String>,
    ever_managed: bool,
}

fn load_thread_resume(
    conn: &Connection,
    thread_ids: &[String],
    compact: bool,
) -> Result<HashMap<String, ThreadResume>, StoreError> {
    if thread_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(thread_ids).map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let mut stmt = conn.prepare_cached(THREAD_RESUME)?;
    let rows = stmt.query_map(params![ids, !compact], |row| {
        Ok((
            row.get(0)?,
            ThreadResume {
                provider_session_id: row.get(1)?,
                source_path: row.get(2)?,
                ever_managed: row.get(3)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn latest_run(r: &Row<'_>, tid: &str) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "thread_id": tid,
        "provider": opt_trunc(row_opt_str(r, 1)?.as_deref(), 64),
        "host_id": opt_trunc(row_opt_str(r, 2)?.as_deref(), 255),
        "boot_id": opt_trunc(row_opt_str(r, 3)?.as_deref(), 64),
        "pid": row_opt_i64(r, 4)?,
        "process_start_time": row_opt_i64(r, 5)?,
        "cwd": opt_trunc(row_opt_str(r, 6)?.as_deref(), 512),
        "launch_origin": opt_trunc(row_opt_str(r, 7)?.as_deref(), 32),
        "started_at": encode_opt_dt(row_opt_str(r, 8)?.as_deref()),
        "ended_at": encode_opt_dt(row_opt_str(r, 9)?.as_deref()),
        "exit_status": opt_trunc(row_opt_str(r, 10)?.as_deref(), 64),
    }))
}

pub(crate) struct SessionFields {
    pub required_owner: Option<i64>,
    pub compact: bool,
    pub include_heads: bool,
}

#[derive(Default)]
pub(crate) struct SessionSnapshot {
    pub facts: Vec<Value>,
    pub heads: HashMap<String, Vec<Value>>,
}

pub(crate) fn assemble_session_facts(
    conn: &Connection,
    session_ids: &[String],
    observed_at: DateTime<Utc>,
    SessionFields {
        required_owner,
        compact,
        include_heads,
    }: SessionFields,
) -> Result<SessionSnapshot, StoreError> {
    if session_ids.is_empty() {
        return Ok(SessionSnapshot::default());
    }

    if let Some(owner) = required_owner {
        if !owner_is_active(conn, owner)? {
            return Ok(SessionSnapshot::default());
        }
    }

    // 1. Filter tombstoned sessions
    let mut tombstoned: HashSet<String> = HashSet::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!("SELECT session_id FROM session_tombstones WHERE session_id IN ({ph})");
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| r.get::<_, String>(0))
            .map_err(StoreError::from)?;
        for r in mapped {
            tombstoned.insert(r.map_err(StoreError::from)?);
        }
    }
    let mut session_ids: Vec<String> = session_ids
        .iter()
        .filter(|s| !tombstoned.contains(s.as_str()))
        .cloned()
        .collect();
    if session_ids.is_empty() {
        return Ok(SessionSnapshot::default());
    }

    // 2. Authorize before loading any session content. Reuse the same
    // owner for the returned facts and retain the requested order and repeats.
    let owner_by_session = resolve_session_owners(conn, &session_ids)?;
    if let Some(owner) = required_owner {
        let expected = owner.to_string();
        session_ids.retain(|sid| owner_by_session.get(sid) == Some(&expected));
        if session_ids.is_empty() {
            return Ok(SessionSnapshot::default());
        }
    }
    let mut catalogs = load_catalog_map(conn, &session_ids)?;
    let mut cards = load_cards_map(conn, &session_ids)?;
    let storage_rows = load_storage_map(conn, &session_ids)?;

    // 3. Merge storage overlay onto live_session_catalog + cards
    const OVERLAY_FIELDS: &[&str] = &[
        "ended_at",
        "last_activity_at",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "summary_title",
        "anchor_title",
        "anchor_title_source",
        "title_retry_at",
        "title_last_error",
        "first_user_message_preview",
        "transcript_revision",
        "turn_state",
    ];
    const FALLBACK_FIELDS: &[&str] = &[
        "project",
        "cwd",
        "git_repo",
        "git_branch",
        "device_name",
        "origin_kind",
        "launch_actor",
        "launch_surface",
    ];
    for (sid, info) in &storage_rows {
        let merged = if let Some(mut live_cat) = catalogs.remove(sid) {
            for &f in OVERLAY_FIELDS {
                if let Some(v) = info.catalog_compat.get(f) {
                    live_cat.insert(f.to_string(), v.clone());
                }
            }
            for &f in FALLBACK_FIELDS {
                if live_cat.get(f).map_or(true, Value::is_null) {
                    if let Some(v) = info.catalog_compat.get(f) {
                        live_cat.insert(f.to_string(), v.clone());
                    }
                }
            }
            live_cat
        } else {
            info.catalog_compat.clone()
        };
        catalogs.insert(sid.clone(), merged);
        cards.insert(sid.clone(), info.card_compat.clone());
    }

    // 4. Raw transcript heads & render revisions
    let mut raw_transcript_by_sid: HashMap<String, (Option<i64>, Option<String>)> = HashMap::new();
    {
        // One bound JSON array through `json_each` keeps a single cached,
        // indexed plan. A scope built as a UNION ALL of ~160 literal SELECTs was
        // re-parsed per statement (~25 ms each vs ~2.5 ms) and the writer hold
        // delayed user sends.
        let ids_json = serde_json::to_string(&session_ids).unwrap_or_else(|_| "[]".into());
        let mut stmt = conn
            .prepare_cached(
                "SELECT j.value AS session_id, \
                    (SELECT ro.commit_seq FROM raw_objects ro \
                     WHERE ro.session_id = j.value AND ro.retired_at IS NULL \
                       AND EXISTS (SELECT 1 FROM render_objects r WHERE r.source_envelope_id = ro.envelope_id AND r.retired_at IS NULL) \
                     ORDER BY ro.commit_seq DESC LIMIT 1) AS source_revision, \
                    (SELECT ro.sealed_at FROM raw_objects ro \
                     WHERE ro.session_id = j.value AND ro.retired_at IS NULL \
                     ORDER BY ro.sealed_at DESC LIMIT 1) AS last_append_at \
                 FROM json_each(?1) j",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![ids_json], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, src_rev, last_app) = r.map_err(StoreError::from)?;
            if last_app.is_some() {
                raw_transcript_by_sid.insert(sid, (src_rev, last_app));
            }
        }
    }
    let gen_ids: Vec<String> = storage_rows
        .values()
        .filter_map(|i| i.current_render_generation.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut render_rev_by_gen: HashMap<String, i64> = HashMap::new();
    for chunk in gen_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT generation_id, commit_seq FROM render_generations WHERE generation_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (gid, seq) = r.map_err(StoreError::from)?;
            render_rev_by_gen.insert(gid, seq);
        }
    }

    // 5. Runtime state, readiness, pending interactions
    let mut runtime_by_sid: HashMap<String, Value> = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT runtime_key, session_id, thread_id, run_id, provider, device_id, phase, \
                    phase_source, active_tool, phase_started_at, execution_started_at, \
                    last_runtime_signal_at, last_progress_at, last_live_at, last_asserted_at, \
                    timeline_anchor_at, freshness_expires_at, terminal_state, terminal_reason, \
                    terminal_source, terminal_at, pending_interaction_id, pending_interaction_kind, \
                    pending_interaction_opened_at, pending_interaction_updated_at, \
                    pending_interaction_projection_json, pending_interaction_can_respond, \
                    runtime_version, updated_at \
             FROM live_runtime_state WHERE session_id IN ({ph}) \
             ORDER BY updated_at DESC, runtime_version DESC, runtime_key DESC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(1)?;
                let proj_raw = row_opt_str(r, 25)?;
                let bounded_proj = proj_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| bounded_pause_projection(&v, compact))
                    .unwrap_or(Value::Null);
                let val = json!({
                    "runtime_key": opt_trunc(row_opt_str(r, 0)?.as_deref(), 255),
                    "session_id": sid,
                    "thread_id": row_opt_str(r, 2)?,
                    "run_id": row_opt_str(r, 3)?,
                    "provider": opt_trunc(row_opt_str(r, 4)?.as_deref(), 64),
                    "device_id": opt_trunc(row_opt_str(r, 5)?.as_deref(), 255),
                    "phase": opt_trunc(row_opt_str(r, 6)?.as_deref(), 32),
                    "phase_source": opt_trunc(row_opt_str(r, 7)?.as_deref(), 32),
                    "active_tool": opt_trunc(row_opt_str(r, 8)?.as_deref(), 128),
                    "phase_started_at": encode_opt_dt(row_opt_str(r, 9)?.as_deref()),
                    "execution_started_at": encode_opt_dt(row_opt_str(r, 10)?.as_deref()),
                    "last_runtime_signal_at": encode_opt_dt(row_opt_str(r, 11)?.as_deref()),
                    "last_progress_at": encode_opt_dt(row_opt_str(r, 12)?.as_deref()),
                    "last_live_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                    "last_asserted_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                    "timeline_anchor_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
                    "freshness_expires_at": encode_opt_dt(row_opt_str(r, 16)?.as_deref()),
                    "terminal_state": opt_trunc(row_opt_str(r, 17)?.as_deref(), 32),
                    "terminal_reason": opt_trunc(row_opt_str(r, 18)?.as_deref(), 64),
                    "terminal_source": opt_trunc(row_opt_str(r, 19)?.as_deref(), 64),
                    "terminal_at": encode_opt_dt(row_opt_str(r, 20)?.as_deref()),
                    "pending_interaction_id": opt_trunc(row_opt_str(r, 21)?.as_deref(), 255),
                    "pending_interaction_kind": opt_trunc(row_opt_str(r, 22)?.as_deref(), 32),
                    "pending_interaction_opened_at": encode_opt_dt(row_opt_str(r, 23)?.as_deref()),
                    "pending_interaction_updated_at": encode_opt_dt(row_opt_str(r, 24)?.as_deref()),
                    "pending_interaction_projection_json": bounded_proj,
                    "pending_interaction_can_respond": row_i64_or(r, 26, 0)?,
                    "runtime_version": row_i64_or(r, 27, 0)?,
                    "updated_at": encode_opt_dt(row_opt_str(r, 28)?.as_deref()),
                });
                Ok((sid, val))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, v) = r.map_err(StoreError::from)?;
            runtime_by_sid.entry(sid).or_insert(v);
        }
    }

    let mut readiness_by_sid: HashMap<String, Value> = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT session_id, owner_id, client_request_id, provider, device_id, machine_id, \
                    project, execution_lifetime, state, command_id, error_code, error_message, \
                    expires_at, created_at, updated_at \
             FROM live_launch_readiness WHERE session_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(0)?;
                let exp_raw = row_opt_str(r, 12)?;
                let val = json!({
                    "session_id": sid,
                    "owner_id": row_opt_str(r, 1)?,
                    "client_request_id": row_opt_str(r, 2)?,
                    "provider": row_opt_str(r, 3)?,
                    "device_id": row_opt_str(r, 4)?,
                    "machine_id": row_opt_str(r, 5)?,
                    "project": row_opt_str(r, 6)?,
                    "execution_lifetime": row_opt_str(r, 7)?,
                    "state": row_opt_str(r, 8)?,
                    "command_id": row_opt_str(r, 9)?,
                    "error_code": row_opt_str(r, 10)?,
                    "error_message": opt_trunc(row_opt_str(r, 11)?.as_deref(), 256),
                    "expires_at": encode_opt_dt(exp_raw.as_deref()),
                    "created_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                    "updated_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                });
                Ok((sid, exp_raw, val))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, exp_raw, val) = r.map_err(StoreError::from)?;
            let valid = exp_raw
                .as_deref()
                .and_then(parse_sqlite_utc)
                .map_or(true, |exp| exp > observed_at);
            if valid {
                readiness_by_sid.insert(sid, val);
            }
        }
    }

    let mut pending_interaction_by_sid: HashMap<String, Value> = HashMap::new();
    let obs_str = format_sqlite_naive_utc(observed_at);
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(2, chunk.len());
        let sql = format!(
            "SELECT id, session_id, runtime_key, run_id, provider, request_key, \
                    provider_request_id, source, reply_transport, kind, status, can_respond, \
                    projection_json, response_payload_json, response_text, occurred_at, \
                    last_seen_at, resolved_at, expires_at \
             FROM live_interaction_requests \
             WHERE session_id IN ({ph}) AND status = 'pending' \
               AND (expires_at IS NULL OR expires_at > ?1) \
             ORDER BY last_seen_at DESC, occurred_at DESC, id DESC"
        );
        let mut pvec: Vec<String> = Vec::with_capacity(chunk.len() + 1);
        pvec.push(obs_str.clone());
        pvec.extend(chunk.iter().cloned());
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(pvec.iter()), |r| {
                let sid: String = r.get(1)?;
                let proj_raw = row_opt_str(r, 12)?;
                let proj = proj_raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| bounded_pause_projection(&v, false))
                    .unwrap_or(Value::Null);
                let resp_payload = row_opt_str(r, 13)?
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .filter(|v| v.is_object())
                    .unwrap_or(Value::Null);
                let val = json!({
                    "id": r.get::<_, String>(0)?,
                    "session_id": sid,
                    "runtime_key": r.get::<_, String>(2)?,
                    "run_id": row_opt_str(r, 3)?,
                    "provider": r.get::<_, String>(4)?,
                    "request_key": r.get::<_, String>(5)?,
                    "provider_request_id": row_opt_str(r, 6)?,
                    "source": row_opt_str(r, 7)?,
                    "reply_transport": row_opt_str(r, 8)?,
                    "kind": r.get::<_, String>(9)?,
                    "status": r.get::<_, String>(10)?,
                    "can_respond": row_bool_int(r, 11)?,
                    "projection": proj,
                    "response_payload": resp_payload,
                    "response_text": row_opt_str(r, 14)?,
                    "occurred_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
                    "last_seen_at": encode_opt_dt(row_opt_str(r, 16)?.as_deref()),
                    "resolved_at": encode_opt_dt(row_opt_str(r, 17)?.as_deref()),
                    "expires_at": encode_opt_dt(row_opt_str(r, 18)?.as_deref()),
                });
                Ok((sid, val))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, v) = r.map_err(StoreError::from)?;
            pending_interaction_by_sid.entry(sid).or_insert(v);
        }
    }

    // 6. Latest heartbeat per device
    let mut device_ids: Vec<String> = catalogs
        .values()
        .filter_map(|c| c.get("device_id").and_then(|v| v.as_str()).map(str::trim))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    device_ids.sort();
    let mut heartbeat_by_device: HashMap<String, Value> = HashMap::new();
    {
        let mut stmt = conn
            .prepare_cached(
                "SELECT device_id, received_at, is_offline FROM live_heartbeat_stamps \
                 WHERE device_id = ?1 ORDER BY received_at DESC, id DESC LIMIT 1",
            )
            .map_err(StoreError::from)?;
        for dev in &device_ids {
            if let Some(hb) = stmt
                .query_row(params![dev], |r| {
                    Ok(json!({
                        "device_id": r.get::<_, String>(0)?,
                        "received_at": encode_opt_dt(row_opt_str(r, 1)?.as_deref()),
                        "is_offline": row_i64_or(r, 2, 0)?,
                    }))
                })
                .optional()
                .map_err(StoreError::from)?
            {
                heartbeat_by_device.insert(dev.clone(), hb);
            }
        }
    }

    // 7. Primary thread per session
    let mut threads_by_sid: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT id, session_id, provider, device_id, cwd, provider_config_json, \
                    parent_thread_id, parent_session_id, parent_event_id, {BRANCH_KIND_SQL}, \
                    origin_kind, hidden_from_default_timeline, is_primary, created_at, updated_at, \
                    config_updated_at \
             FROM live_session_threads t WHERE session_id IN ({ph}) \
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(1)?;
                Ok((
                    sid.clone(),
                    json!({
                        "id": r.get::<_, String>(0)?,
                        "session_id": sid,
                        "provider": row_opt_str(r, 2)?,
                        "device_id": row_opt_str(r, 3)?,
                        "cwd": row_opt_str(r, 4)?,
                        "provider_config_json": row_opt_str(r, 5)?,
                        "parent_thread_id": row_opt_str(r, 6)?,
                        "parent_session_id": row_opt_str(r, 7)?,
                        "parent_event_id": row_opt_str(r, 8)?,
                        "branch_kind": row_opt_str(r, 9)?,
                        "origin_kind": row_opt_str(r, 10)?,
                        "hidden_from_default_timeline": row_i64_or(r, 11, 0)?,
                        "is_primary": row_i64_or(r, 12, 0)?,
                        "created_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                        "updated_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                        "latest_turn_model": Value::Null,
                        "latest_turn_effort": Value::Null,
                        "latest_turn_created_at": Value::Null,
                        "config_updated_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
                    }),
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, v) = r.map_err(StoreError::from)?;
            threads_by_sid.entry(sid).or_default().push(v);
        }
    }
    let mut primary_by_sid: HashMap<String, Value> = HashMap::new();
    for (sid, mut rows) in threads_by_sid {
        let requested = catalogs
            .get(&sid)
            .and_then(|c| c.get("primary_thread_id"))
            .and_then(Value::as_str);
        // Each group contains at least one row, ordered by creation time.
        let index = requested
            .and_then(|id| rows.iter().position(|row| row["id"] == id))
            .or_else(|| rows.iter().position(|row| row["is_primary"] == 1))
            .unwrap_or(0);
        primary_by_sid.insert(sid, rows.swap_remove(index));
    }

    // 8. Latest turn, run and connections for each chosen thread
    let mut latest_run_by_tid = HashMap::new();
    let mut thread_ids = Vec::with_capacity(primary_by_sid.len());
    if !primary_by_sid.is_empty() {
        let mut turns = conn.prepare_cached(LATEST_TURN)?;
        let mut runs = conn.prepare_cached(LATEST_RUN)?;
        for thread in primary_by_sid.values_mut() {
            let Some(tid) = thread["id"].as_str().map(str::to_owned) else {
                continue;
            };
            let turn = turns
                .query_row([&tid], |r| {
                    Ok((row_opt_str(r, 0)?, row_opt_str(r, 1)?, row_opt_str(r, 2)?))
                })
                .optional()?;
            if let Some((model, effort, created_at)) = turn {
                thread["latest_turn_model"] = json!(model);
                thread["latest_turn_effort"] = json!(effort);
                thread["latest_turn_created_at"] = encode_opt_dt(created_at.as_deref());
            }
            if let Some(run) = runs.query_row([&tid], |r| latest_run(r, &tid)).optional()? {
                latest_run_by_tid.insert(tid.clone(), run);
            }
            thread_ids.push(tid);
        }
    }

    let run_ids: Vec<String> = latest_run_by_tid
        .values()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();
    let mut connections_by_run: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in run_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT id, run_id, adapter_connection_id, lease_generation, control_plane, \
                    acquisition_kind, state, device_id, can_send_input, can_interrupt, \
                    can_terminate, can_tail_output, can_resume, acquired_at, released_at, \
                    last_health_at \
             FROM live_session_connections WHERE run_id IN ({ph}) \
             ORDER BY acquired_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let rid: String = r.get(1)?;
                Ok((
                    rid.clone(),
                    json!({
                        "id": r.get::<_, i64>(0)?,
                        "run_id": rid,
                        "adapter_connection_id": row_opt_str(r, 2)?,
                        "lease_generation": row_opt_str(r, 3)?,
                        "control_plane": opt_trunc(row_opt_str(r, 4)?.as_deref(), 64),
                        "acquisition_kind": opt_trunc(row_opt_str(r, 5)?.as_deref(), 32),
                        "state": opt_trunc(row_opt_str(r, 6)?.as_deref(), 32),
                        "device_id": opt_trunc(row_opt_str(r, 7)?.as_deref(), 255),
                        "can_send_input": row_i64_or(r, 8, 0)?,
                        "can_interrupt": row_i64_or(r, 9, 0)?,
                        "can_terminate": row_i64_or(r, 10, 0)?,
                        "can_tail_output": row_i64_or(r, 11, 0)?,
                        "can_resume": row_i64_or(r, 12, 0)?,
                        "acquired_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                        "released_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                        "last_health_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
                    }),
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (rid, v) = r.map_err(StoreError::from)?;
            connections_by_run.entry(rid).or_default().push(v);
        }
    }

    // 9. Active console turns & console prompt preview
    let mut console_turn_by_sid: HashMap<String, Value> = HashMap::new();
    let turn_rank = |st: &str| match st {
        "queued" => 1,
        "starting" => 2,
        "active" => 3,
        "draining" => 4,
        _ => 0,
    };
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT id, session_id, thread_id, run_id, state, origin, created_at, updated_at \
             FROM live_console_turns \
             WHERE session_id IN ({ph}) AND state IN ('queued', 'starting', 'active', 'draining') \
             ORDER BY created_at ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                let sid: String = r.get(1)?;
                let st: String = r.get(4)?;
                Ok((
                    sid.clone(),
                    st.clone(),
                    json!({
                        "id": r.get::<_, String>(0)?,
                        "session_id": sid,
                        "thread_id": r.get::<_, String>(2)?,
                        "run_id": row_opt_str(r, 3)?,
                        "state": st,
                        "origin": row_opt_str(r, 5)?,
                        "created_at": encode_opt_dt(row_opt_str(r, 6)?.as_deref()),
                        "updated_at": encode_opt_dt(row_opt_str(r, 7)?.as_deref()),
                    }),
                ))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (sid, st, val) = r.map_err(StoreError::from)?;
            let replace = console_turn_by_sid
                .get(&sid)
                .and_then(|c| c["state"].as_str())
                .map_or(true, |cur| turn_rank(&st) > turn_rank(cur));
            if replace {
                console_turn_by_sid.insert(sid, val);
            }
        }
    }

    let console_sids: Vec<String> = session_ids
        .iter()
        .filter(|sid| {
            let cat = catalogs.get(*sid);
            let is_origin = cat
                .and_then(|c| c.get("origin_kind"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().eq_ignore_ascii_case("console"))
                .unwrap_or(false);
            let has_res = cat
                .and_then(|c| c.get("last_console_result_at"))
                .map_or(false, |v| !v.is_null());
            let has_turn = console_turn_by_sid.contains_key(*sid);
            let is_ct_run = primary_by_sid
                .get(*sid)
                .and_then(|t| t["id"].as_str())
                .and_then(|tid| latest_run_by_tid.get(tid))
                .and_then(|r| r["launch_origin"].as_str())
                == Some("console_turn");
            is_origin || has_res || has_turn || is_ct_run
        })
        .cloned()
        .collect();
    let mut console_prompt_by_sid: HashMap<String, String> = HashMap::new();
    if !console_sids.is_empty() {
        let mut prompts = conn.prepare_cached(FIRST_USER_PROMPT)?;
        for sid in console_sids {
            let prompt: Option<String> = prompts.query_row([&sid], |r| r.get(0)).optional()?;
            if let Some(p) = prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                console_prompt_by_sid.insert(sid, truncate_utf8(p, 2_000));
            }
        }
    }

    // 10. Non-compact: control leases & live previews
    let mut control_leases_by_sid: HashMap<String, Vec<Value>> = HashMap::new();
    let mut live_preview_by_sid: HashMap<String, Value> = HashMap::new();
    if !compact {
        for chunk in session_ids.chunks(500) {
            let ph = in_placeholders(1, chunk.len());
            let cl_sql = format!(
                "SELECT id, session_id, provider, device_id, machine_id, state, sequence, \
                        heartbeat_at, payload_json, updated_at \
                 FROM ( \
                     SELECT id, session_id, provider, device_id, machine_id, state, sequence, \
                            heartbeat_at, payload_json, updated_at, \
                            ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY heartbeat_at DESC, id DESC) AS rn \
                     FROM live_control_leases WHERE session_id IN ({ph}) \
                 ) WHERE rn <= 8 ORDER BY session_id ASC, heartbeat_at DESC, id DESC"
            );
            let mut stmt = conn.prepare(&cl_sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params_from_iter(chunk.iter()), |r| {
                    let sid: String = r.get(1)?;
                    Ok((
                        sid.clone(),
                        json!({
                            "id": r.get::<_, i64>(0)?,
                            "session_id": sid,
                            "provider": opt_trunc(row_opt_str(r, 2)?.as_deref(), 64),
                            "device_id": opt_trunc(row_opt_str(r, 3)?.as_deref(), 255),
                            "machine_id": opt_trunc(row_opt_str(r, 4)?.as_deref(), 255),
                            "state": opt_trunc(row_opt_str(r, 5)?.as_deref(), 32),
                            "sequence": row_i64_or(r, 6, 0)?,
                            "heartbeat_at": encode_opt_dt(row_opt_str(r, 7)?.as_deref()),
                            "payload_json": opt_trunc(row_opt_str(r, 8)?.as_deref(), 2048),
                            "updated_at": encode_opt_dt(row_opt_str(r, 9)?.as_deref()),
                        }),
                    ))
                })
                .map_err(StoreError::from)?;
            for r in mapped {
                let (sid, v) = r.map_err(StoreError::from)?;
                control_leases_by_sid.entry(sid).or_default().push(v);
            }

            let lp_sql = format!(
                "SELECT session_id, thread_id, turn_key, seq, preview_text, preview_role, \
                        tool_name, tool_input_json, tool_output_text, tool_call_id, \
                        tool_call_state, provisional_cursor, provisional_complete, event_origin, \
                        preview_observed_at, preview_updated_at, source, last_observation_id, \
                        superseded_at, kind \
                 FROM live_session_live_previews \
                 WHERE session_id IN ({ph}) AND superseded_at IS NULL"
            );
            let mut stmt = conn.prepare(&lp_sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params_from_iter(chunk.iter()), |r| {
                    let sid: String = r.get(0)?;
                    Ok((
                        sid.clone(),
                        json!({
                            "session_id": sid,
                            "thread_id": opt_trunc(row_opt_str(r, 1)?.as_deref(), 255),
                            "turn_key": opt_trunc(row_opt_str(r, 2)?.as_deref(), 512),
                            "seq": row_i64_or(r, 3, 0)?,
                            "preview_text": opt_trunc(row_opt_str(r, 4)?.as_deref(), 8_192),
                            "preview_role": opt_trunc(row_opt_str(r, 5)?.as_deref(), 32),
                            "tool_name": opt_trunc(row_opt_str(r, 6)?.as_deref(), 255),
                            "tool_input_json": opt_trunc(row_opt_str(r, 7)?.as_deref(), 8_192),
                            "tool_output_text": opt_trunc(row_opt_str(r, 8)?.as_deref(), 8_192),
                            "tool_call_id": opt_trunc(row_opt_str(r, 9)?.as_deref(), 255),
                            "tool_call_state": opt_trunc(row_opt_str(r, 10)?.as_deref(), 32),
                            "provisional_cursor": opt_trunc(row_opt_str(r, 11)?.as_deref(), 512),
                            "provisional_complete": row_bool_int(r, 12)?,
                            "event_origin": opt_trunc(row_opt_str(r, 13)?.as_deref(), 32),
                            "preview_observed_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                            "preview_updated_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
                            "source": opt_trunc(row_opt_str(r, 16)?.as_deref(), 128),
                            "last_observation_id": opt_trunc(row_opt_str(r, 17)?.as_deref(), 512),
                            "superseded_at": encode_opt_dt(row_opt_str(r, 18)?.as_deref()),
                            "kind": r.get::<_, String>(19)?,
                        }),
                    ))
                })
                .map_err(StoreError::from)?;
            for r in mapped {
                let (sid, v) = r.map_err(StoreError::from)?;
                live_preview_by_sid.insert(sid, v);
            }
        }
    }

    // 11. Latest thread aliases and evidence of managed execution
    let resume_by_tid = load_thread_resume(conn, &thread_ids, compact)?;

    // 12. Read state once, without fetching large source blobs for facts-only reads.
    let mut runtime_meta_by_sid: HashMap<String, Value> = HashMap::new();
    let mut activity_asserted_by_sid: HashMap<String, (Option<String>, String)> = HashMap::new();
    let mut states_by_sid = HashMap::new();
    let head_columns = if include_heads {
        ", updated_commit_seq, activity_sources_json, delegation_run_id, \
           delegation_sources_json, delegation_edges_json"
    } else {
        ""
    };
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT session_id, runtime_meta_json, activity_run_id, activity_asserted_at {head_columns}
             FROM live_session_state WHERE session_id IN ({ph})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let sid: String = r.get(0)?;
            let meta_raw = row_opt_str(r, 1)?;
            let act_rid = row_opt_str(r, 2)?;
            let act_ass = row_opt_str(r, 3)?;
            if include_heads {
                states_by_sid.insert(
                    sid.clone(),
                    TypedStateRow {
                        updated_commit_seq: row_i64_or(r, 4, 0)?,
                        activity_run_id: act_rid.clone(),
                        activity_sources_json: r.get(5)?,
                        delegation_run_id: r.get(6)?,
                        delegation_sources_json: r.get(7)?,
                        delegation_edges_json: r.get(8)?,
                    },
                );
            }
            if let Some(ass) = act_ass {
                activity_asserted_by_sid.insert(sid.clone(), (act_rid, ass));
            }
            if let Some(mjson) = meta_raw {
                if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(&mjson) {
                    runtime_meta_by_sid.insert(sid, v);
                }
            }
        }
    }

    // 13. Provider facts (full vs compact)
    let mut provider_facts_by_sid = if !compact {
        load_latest_provider_facts(conn, &session_ids, LATEST_PROVIDER_FACT_LIMITS)?
    } else {
        let open_compact: Vec<String> = session_ids
            .iter()
            .filter(|sid| {
                let Some(cat) = catalogs.get(*sid) else {
                    return false;
                };
                let tid = primary_by_sid.get(*sid).and_then(|t| t["id"].as_str());
                let lr = tid.and_then(|t| latest_run_by_tid.get(t));
                let rid = lr.and_then(|r| r["id"].as_str());
                cat.get("ended_at").map_or(true, Value::is_null)
                    || lr.map_or(false, |r| r["ended_at"].is_null())
                    || lr.and_then(|r| r["launch_origin"].as_str()) == Some("console_turn")
                    || rid.map_or(false, |r| {
                        connections_by_run.get(r).map_or(false, |c| !c.is_empty())
                    })
            })
            .cloned()
            .collect();
        load_latest_provider_facts(conn, &open_compact, COMPACT_DELEGATION_PROVIDER_FACT_LIMITS)?
    };

    // 14. Machine sleeps covering newest step.api_error (from transcript facts OR runtime_meta)
    let mut sleeps_by_sid: HashMap<String, Vec<Value>> = HashMap::new();
    let mut error_sids: HashSet<&String> = provider_facts_by_sid.keys().collect();
    error_sids.extend(runtime_meta_by_sid.keys());
    for sid in error_sids {
        let dev = catalogs
            .get(sid)
            .and_then(|c| c.get("device_id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(device_id) = dev else { continue };
        let runtime_errs = runtime_failure_facts(runtime_meta_by_sid.get(sid));
        let newest_err = provider_facts_by_sid
            .get(sid)
            .into_iter()
            .flatten()
            .chain(runtime_errs.iter())
            .filter(|f| f["kind"].as_str() == Some("step.api_error"))
            .max_by(|a, b| {
                let ta = a["at"].as_str().and_then(parse_sqlite_utc);
                let tb = b["at"].as_str().and_then(parse_sqlite_utc);
                let pa = a["source_position"].as_i64().unwrap_or(0);
                let pb = b["source_position"].as_i64().unwrap_or(0);
                (ta, pa).cmp(&(tb, pb))
            });
        let Some(err_at) = newest_err
            .and_then(|f| f["at"].as_str())
            .and_then(parse_sqlite_utc)
        else {
            continue;
        };
        let at_str = format_sqlite_naive_utc(err_at);
        let woke_floor =
            format_sqlite_naive_utc(err_at - Duration::seconds(SLEEP_ERROR_AFTER_WAKE_SECS));
        let sleep_row: Option<(String, String)> = conn
            .query_row(
                "SELECT slept_at, woke_at FROM machine_sleeps \
                 WHERE device_id = ?1 AND slept_at <= ?2 AND woke_at >= ?3 \
                 ORDER BY slept_at DESC LIMIT 1",
                params![device_id, at_str, woke_floor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some((slept, woke)) = sleep_row {
            sleeps_by_sid.insert(
                sid.clone(),
                vec![json!({
                    "slept_at": encode_opt_dt(Some(&slept)),
                    "woke_at": encode_opt_dt(Some(&woke)),
                })],
            );
        }
    }

    // 15. Continuation lineages (zero work on fast path when no session is part of a chain)
    let mut lineages_by_sid = resolve_continuation_lineages(
        conn,
        &session_ids,
        &primary_by_sid,
        &catalogs,
        &storage_rows,
    )?;

    let imported: Vec<&str> = storage_rows
        .keys()
        .filter(|sid| {
            primary_by_sid
                .get(*sid)
                .and_then(|t| t["id"].as_str())
                .and_then(|id| latest_run_by_tid.get(id))
                .is_none()
        })
        .map(String::as_str)
        .collect();
    let shadow_targets = crate::store_shadow_resume::shadow_targets(conn, &imported, observed_at)?;

    // 16. Assemble final per-session fact dicts
    let mut out: Vec<Value> = Vec::with_capacity(session_ids.len());
    // Most pages have unique ids. Move per-session objects once, preserving
    // order and duplicates for callers that requested them.
    let mut assembled = HashMap::<&str, usize>::new();
    for sid in &session_ids {
        if let Some(&index) = assembled.get(sid.as_str()) {
            out.push(out[index].clone());
            continue;
        }
        let Some(cat) = catalogs.remove(sid) else {
            continue;
        };
        let primary_thread = primary_by_sid.get(sid);
        let tid = primary_thread.and_then(|t| t["id"].as_str());
        let latest_run = tid.and_then(|t| latest_run_by_tid.get(t));
        let rid = latest_run.and_then(|r| r["id"].as_str());

        let transcript_coords = if let Some(st) = storage_rows.get(sid) {
            let raw_head = raw_transcript_by_sid.get(sid);
            let render_rev = st
                .current_render_generation
                .as_deref()
                .and_then(|g| render_rev_by_gen.get(g).copied());
            json!({
                "source_revision": raw_head.and_then(|h| h.0),
                "durable_revision": st.commit_seq,
                "transcript_revision": st.transcript_revision,
                "render_revision": render_rev,
                "last_append_at": raw_head.and_then(|h| h.1.as_deref()).map(|s| encode_opt_dt(Some(s))).unwrap_or(Value::Null),
            })
        } else {
            Value::Null
        };

        let bounded_conns = rid
            .and_then(|r| connections_by_run.get(r))
            .map(|list| bound_connections(list, observed_at))
            .unwrap_or_default();

        let dev_key = cat.get("device_id").and_then(|v| v.as_str()).unwrap_or("");
        let rmeta = runtime_meta_by_sid.get(sid);
        let asserted = activity_asserted_by_sid.get(sid).and_then(|(arid, ts)| {
            if arid.is_none() || rid.is_none() || arid.as_deref() == rid {
                Some(encode_opt_dt(Some(ts)))
            } else {
                None
            }
        });

        let mut all_pf = provider_facts_by_sid.remove(sid).unwrap_or_default();
        all_pf.extend(runtime_failure_facts(rmeta));

        let thread_resume = tid.and_then(|t| resume_by_tid.get(t));
        let resume_val = if let Some(target) = shadow_targets.get(sid) {
            target.facts()
        } else if let Some(resume) = thread_resume {
            json!({
                "provider_session_id": resume.provider_session_id.as_deref().map(|s| truncate_utf8(s, 512)),
                "source_path": resume.source_path.as_deref().map(|s| truncate_utf8(s, 4096)),
                "ever_managed": resume.ever_managed,
            })
        } else {
            Value::Null
        };

        let mut item = Map::new();
        item.insert(
            "owner_id".into(),
            json!(owner_by_session
                .get(sid)
                .and_then(|owner| owner.parse::<i64>().ok())),
        );
        // The catalog table describes an execution. The UI also needs the
        // conversation it belongs to, including the successor of a stale link.
        let heartbeat = heartbeat_by_device
            .get(dev_key)
            .cloned()
            .unwrap_or(Value::Null);
        let mut catalog = cat;
        if let Some(thread) = primary_thread {
            if matches!(thread["branch_kind"].as_str(), Some("continuation" | "fork")) {
                catalog.insert("continued_from_session_id".into(), thread["parent_session_id"].clone());
                catalog.insert("continuation_kind".into(), thread["branch_kind"].clone());
            }
        }
        if let Some(lineage) = lineages_by_sid.get(sid) {
            if let Some(thread_id) = tid.filter(|_| catalog.get("continuation_kind").and_then(Value::as_str) == Some("continuation")) {
                // Only the receipt that opened this segment marks a machine
                // change. A page of later messages must never repeat it.
                let first_request: Option<String> = conn.query_row(
                    "SELECT r.client_request_id FROM live_console_turns t
                     JOIN live_session_input_receipts r ON r.id = t.receipt_id
                     WHERE t.thread_id = ?1 AND t.fork_from_session_id IS NOT NULL
                     ORDER BY t.created_at DESC, t.id DESC LIMIT 1",
                    params![thread_id], |r| r.get(0)
                ).optional().map_err(StoreError::from)?;
                catalog.insert("continuation_request_id".into(), json!(first_request));
            }
            for (dest, source) in [
                ("thread_root_session_id", "root_session_id"),
                ("thread_head_session_id", "head_session_id"),
                ("thread_continuation_count", "continuation_count"),
            ] {
                catalog.insert(dest.into(), lineage[source].clone());
            }
            if lineage["root_session_id"] != *sid {
                if let Some(title) = lineage["root_anchor_title"].as_str()
                    .or_else(|| lineage["root_summary_title"].as_str())
                    .or_else(|| lineage["root_first_user_message_preview"].as_str()) {
                    catalog.insert("anchor_title".into(), json!(title));
                }
            }
        }
        item.insert("catalog".into(), Value::Object(catalog));
        item.insert(
            "card".into(),
            cards.remove(sid).unwrap_or(Value::Null),
        );
        item.insert(
            "continuation_lineage".into(),
            lineages_by_sid.remove(sid).unwrap_or(Value::Null),
        );
        item.insert("transcript_coordinates".into(), transcript_coords);
        item.insert(
            "runtime".into(),
            runtime_by_sid.remove(sid).unwrap_or(Value::Null),
        );
        item.insert(
            "pending_interaction".into(),
            pending_interaction_by_sid
                .remove(sid)
                .unwrap_or(Value::Null),
        );
        item.insert("machine_heartbeat".into(), heartbeat);
        item.insert(
            "readiness".into(),
            readiness_by_sid.remove(sid).unwrap_or(Value::Null),
        );
        item.insert(
            "primary_thread".into(),
            primary_thread.cloned().unwrap_or(Value::Null),
        );
        item.insert(
            "latest_run".into(),
            latest_run.cloned().unwrap_or(Value::Null),
        );
        item.insert("connections".into(), Value::Array(bounded_conns));
        item.insert(
            "console_prompt_preview".into(),
            console_prompt_by_sid
                .remove(sid)
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        item.insert(
            "latest_console_turn".into(),
            console_turn_by_sid.remove(sid).unwrap_or(Value::Null),
        );
        item.insert(
            "runtime_meta".into(),
            runtime_meta_by_sid.remove(sid).unwrap_or(Value::Null),
        );
        item.insert(
            "activity_asserted_at".into(),
            asserted.unwrap_or(Value::Null),
        );
        if !compact {
            item.insert(
                "control_leases".into(),
                Value::Array(control_leases_by_sid.remove(sid).unwrap_or_default()),
            );
            item.insert(
                "live_preview".into(),
                live_preview_by_sid.remove(sid).unwrap_or(Value::Null),
            );
            item.insert("provider_facts".into(), Value::Array(all_pf));
        } else if !all_pf.is_empty() {
            item.insert("provider_facts".into(), Value::Array(all_pf));
        }
        if let Some(sleeps) = sleeps_by_sid.remove(sid) {
            item.insert("machine_sleeps".into(), Value::Array(sleeps));
        }
        item.insert(
            "provider_alias".into(),
            if !compact {
                thread_resume
                    .and_then(|r| r.provider_session_id.as_deref())
                    .map(|s| Value::String(truncate_utf8(s, 512)))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            },
        );
        item.insert("resume".into(), resume_val);
        assembled.insert(sid, out.len());
        out.push(Value::Object(item));
    }
    let heads = if include_heads {
        read_typed_sessions_heads(conn, &session_ids, &states_by_sid)?
    } else {
        HashMap::new()
    };
    Ok(SessionSnapshot { facts: out, heads })
}

fn bound_connections(rows: &[Value], observed_at: DateTime<Utc>) -> Vec<Value> {
    let mut ranked: Vec<((i32, usize, i64, i64), &Value)> = rows
        .iter()
        .map(|r| {
            let mut st = r["state"].as_str().unwrap_or("");
            let last_health = r["last_health_at"].as_str().and_then(parse_sqlite_utc);
            if matches!(st, "attached" | "degraded") {
                let stale = last_health.map_or(true, |lh| {
                    observed_at - lh > Duration::seconds(CONTROL_LEASE_TTL_SECS)
                });
                if stale {
                    st = "detached";
                }
            }
            let sp = match st {
                "attached" => 5,
                "degraded" => 4,
                "detached" => 3,
                "released" => 2,
                "ended" => 1,
                _ => 0,
            };
            let caps = [
                "can_send_input",
                "can_interrupt",
                "can_terminate",
                "can_tail_output",
            ]
            .iter()
            .filter(|k| r[**k].as_i64().unwrap_or(0) != 0)
            .count();
            let lh_us = last_health
                .map(|dt| dt.timestamp_micros())
                .unwrap_or(i64::MIN);
            let id = r["id"].as_i64().unwrap_or(0);
            ((sp, caps, lh_us, id), r)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    ranked
        .into_iter()
        .take(SESSION_CONNECTION_LIMIT)
        .map(|(_, v)| v.clone())
        .collect()
}

fn resolve_continuation_lineages(
    conn: &Connection,
    session_ids: &[String],
    primary_by_sid: &HashMap<String, Value>,
    catalogs: &HashMap<String, Map<String, Value>>,
    storage_rows: &HashMap<String, StorageRowInfo>,
) -> Result<HashMap<String, Value>, StoreError> {
    let mut direct_child_by_parent: HashMap<String, String> = HashMap::new();
    for chunk in session_ids.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT t.parent_session_id, t.session_id FROM live_session_threads t \
             WHERE t.parent_session_id IN ({ph}) AND ({BRANCH_KIND_SQL}) = 'continuation' AND t.is_primary = 1 \
               AND NOT EXISTS (SELECT 1 FROM session_tombstones st WHERE st.session_id = t.session_id) \
             ORDER BY t.created_at DESC, t.session_id DESC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                Ok((row_opt_str(r, 0)?, row_opt_str(r, 1)?))
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            let (p, c) = r.map_err(StoreError::from)?;
            if let (Some(pid), Some(cid)) = (p, c) {
                if !pid.is_empty() && !cid.is_empty() {
                    direct_child_by_parent.entry(pid).or_insert(cid);
                }
            }
        }
    }

    let involved: Vec<String> = session_ids
        .iter()
        .filter(|sid| {
            direct_child_by_parent.contains_key(*sid)
                || primary_by_sid.get(*sid).map_or(false, |t| {
                    t["branch_kind"].as_str() == Some("continuation")
                        && t["parent_session_id"]
                            .as_str()
                            .map(|s| !s.is_empty())
                            .unwrap_or(false)
                })
        })
        .cloned()
        .collect();
    if involved.is_empty() {
        return Ok(HashMap::new());
    }

    let mut thread_cache: HashMap<String, Option<(String, Option<String>, Option<String>)>> =
        HashMap::new();
    for sid in session_ids {
        let entry = primary_by_sid.get(sid).map(|t| {
            (
                t["id"].as_str().unwrap_or("").to_string(),
                t["parent_session_id"].as_str().map(str::to_string),
                t["branch_kind"].as_str().map(str::to_string),
            )
        });
        thread_cache.insert(sid.clone(), entry);
    }
    let mut child_cache: HashMap<String, Option<String>> = session_ids
        .iter()
        .map(|s| (s.clone(), direct_child_by_parent.get(s).cloned()))
        .collect();
    let mut tomb_cache: HashMap<String, bool> = HashMap::new();

    let mut paths_by_sid: HashMap<String, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut needed_meta: HashSet<String> = HashSet::new();
    let mut needed_child_tids: HashMap<String, String> = HashMap::new();

    for sid in &involved {
        let mut ancestors = vec![sid.clone()];
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(sid.clone());
        let mut cur = sid.clone();
        for _ in 0..MAX_CONTINUATION_CHAIN_DEPTH {
            if !thread_cache.contains_key(&cur) {
                let row: Option<(String, Option<String>, Option<String>)> = conn
                    .query_row(
                        &format!("SELECT id, parent_session_id, {BRANCH_KIND_SQL} FROM live_session_threads t \
                         WHERE t.session_id = ?1 AND t.is_primary = 1 \
                           AND NOT EXISTS (SELECT 1 FROM session_tombstones st WHERE st.session_id = t.session_id) \
                         LIMIT 1"),
                        params![cur],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                thread_cache.insert(cur.clone(), row);
            }
            let Some((_, Some(psid), Some(bk))) = thread_cache.get(&cur).and_then(|o| o.as_ref())
            else {
                break;
            };
            if bk != "continuation" || psid.is_empty() || seen.contains(psid) {
                break;
            }
            let is_tomb = if let Some(&cached) = tomb_cache.get(psid) {
                cached
            } else {
                let found = conn
                    .query_row(
                        "SELECT 1 FROM session_tombstones WHERE session_id = ?1 LIMIT 1",
                        params![psid],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                    .is_some();
                tomb_cache.insert(psid.clone(), found);
                found
            };
            if is_tomb {
                break;
            }
            seen.insert(psid.clone());
            ancestors.push(psid.clone());
            cur = psid.clone();
        }
        ancestors.reverse();

        let mut descendants = Vec::new();
        let mut cur = sid.clone();
        for _ in 0..MAX_CONTINUATION_CHAIN_DEPTH {
            if !child_cache.contains_key(&cur) {
                let c: Option<String> = conn
                    .query_row(
                        &format!("SELECT session_id FROM live_session_threads t \
                         WHERE t.parent_session_id = ?1 AND ({BRANCH_KIND_SQL}) = 'continuation' AND t.is_primary = 1 \
                           AND NOT EXISTS (SELECT 1 FROM session_tombstones st WHERE st.session_id = t.session_id) \
                         ORDER BY t.created_at DESC, t.session_id DESC LIMIT 1"),
                        params![cur],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                child_cache.insert(cur.clone(), c);
            }
            let Some(cid) = child_cache.get(&cur).and_then(|o| o.as_ref()).cloned() else {
                break;
            };
            if cid.is_empty() || !seen.insert(cid.clone()) {
                break;
            }
            descendants.push(cid.clone());
            cur = cid;
        }

        let path_ids = ancestors.clone();
        let mut chain_ids = ancestors;
        chain_ids.extend(descendants);
        if chain_ids.len() <= 1 {
            continue;
        }
        if let Some(parent) = path_ids.iter().rev().nth(1) {
            needed_meta.insert(parent.clone());
        }
        needed_meta.insert(chain_ids[0].clone());
        needed_meta.insert(chain_ids[chain_ids.len() - 1].clone());
        for csid in &path_ids[1..] {
            if !thread_cache.contains_key(csid) {
                let row: Option<(String, Option<String>, Option<String>)> = conn
                    .query_row(
                        &format!("SELECT id, parent_session_id, {BRANCH_KIND_SQL} FROM live_session_threads t \
                         WHERE t.session_id = ?1 AND t.is_primary = 1 \
                           AND NOT EXISTS (SELECT 1 FROM session_tombstones st WHERE st.session_id = t.session_id) \
                         LIMIT 1"),
                        params![csid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                thread_cache.insert(csid.clone(), row);
            }
            if let Some((tid, _, _)) = thread_cache.get(csid).and_then(|o| o.as_ref()) {
                if !tid.is_empty() {
                    needed_child_tids.insert(tid.clone(), csid.clone());
                }
            }
        }
        paths_by_sid.insert(sid.clone(), (path_ids, chain_ids));
    }

    if paths_by_sid.is_empty() {
        return Ok(HashMap::new());
    }

    let mut forked_sids: HashSet<String> = HashSet::new();
    let child_tid_list: Vec<String> = needed_child_tids.keys().cloned().collect();
    for chunk in child_tid_list.chunks(500) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT thread_id FROM live_session_thread_aliases \
             WHERE thread_id IN ({ph}) AND alias_kind = 'forked_from_provider_session_id'"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params_from_iter(chunk.iter()), |r| r.get::<_, String>(0))
            .map_err(StoreError::from)?;
        for r in mapped {
            let tid = r.map_err(StoreError::from)?;
            if let Some(csid) = needed_child_tids.get(&tid) {
                forked_sids.insert(csid.clone());
            }
        }
    }

    let missing_meta: Vec<String> = needed_meta
        .iter()
        .filter(|m| !catalogs.contains_key(*m) || !storage_rows.contains_key(*m))
        .cloned()
        .collect();
    let extra_cats = load_catalog_map(conn, &missing_meta)?;
    let extra_storage = load_storage_map(conn, &missing_meta)?;

    let mut lineages = HashMap::new();
    for (sid, (path_ids, chain_ids)) in paths_by_sid {
        let root_id = &chain_ids[0];
        let head_id = &chain_ids[chain_ids.len() - 1];
        let meta_str = |mid: &str, key: &str| -> Option<String> {
            catalogs
                .get(mid)
                .or_else(|| extra_cats.get(mid))
                .and_then(|c| c.get(key))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    storage_rows
                        .get(mid)
                        .or_else(|| extra_storage.get(mid))
                        .and_then(|s| s.catalog_compat.get(key))
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_string)
        };
        let origin_label = |mid: &str| -> Option<String> {
            meta_str(mid, "device_name")
                .or_else(|| meta_str(mid, "device_id"))
                .or_else(|| meta_str(mid, "environment"))
        };
        let forked: Vec<String> = path_ids[1..]
            .iter()
            .filter(|pid| forked_sids.contains(*pid))
            .cloned()
            .collect();
        lineages.insert(
            sid,
            json!({
                "root_session_id": root_id,
                "head_session_id": head_id,
                "path_session_ids": path_ids,
                "chain_session_ids": chain_ids,
                "continuation_count": chain_ids.len(),
                "forked_session_ids": forked,
                "root_anchor_title": meta_str(root_id, "anchor_title").map(|s| truncate_utf8(&s, 255)),
                "root_anchor_title_source": meta_str(root_id, "anchor_title_source"),
                "root_summary_title": meta_str(root_id, "summary_title").map(|s| truncate_utf8(&s, 255)),
                "root_first_user_message_preview": meta_str(root_id, "first_user_message_preview").map(|s| truncate_utf8(&s, 384)),
                "root_origin_label": origin_label(root_id),
                "parent_origin_label": path_ids.iter().rev().nth(1).and_then(|id|origin_label(id)),
                "origin_label": origin_label(&chain_ids[path_ids.len()-1]),
                "head_origin_label": origin_label(head_id),
            }),
        );
    }
    Ok(lineages)
}

// =========================================================================
// CatalogReadStore methods (all 5 RPCs)
// =========================================================================

impl CatalogReadStore {
    /// Mirrors `SessionsMixin.read_session`.
    pub fn read_session(
        &self,
        session_id: &str,
        owner_id: Option<i64>,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let commit_seq = Self::current_commit_seq(conn)?;
            let facts = assemble_session_facts(
                conn,
                &[session_id.to_string()],
                observed_at,
                SessionFields {
                    required_owner: owner_id,
                    compact: false,
                    include_heads: false,
                },
            )?
            .facts;
            let found = !facts.is_empty();
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "found": found,
                "facts": facts.into_iter().next().unwrap_or(Value::Null),
            }))
        })
    }

    /// Mirrors `SessionsMixin.read_sessions`.
    pub fn read_sessions(
        &self,
        session_ids: &[String],
        owner_id: Option<i64>,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let facts = assemble_session_facts(
                conn,
                session_ids,
                observed_at,
                SessionFields {
                    required_owner: owner_id,
                    compact: false,
                    include_heads: false,
                },
            )?
            .facts;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "facts": facts,
            }))
        })
    }

    /// Mirrors `SessionsMixin.read_shadow_session_state`.
    pub fn read_shadow_session_state(
        &self,
        session_id: &str,
        owner_id: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let SessionSnapshot {
                mut facts,
                heads: mut heads_map,
            } = assemble_session_facts(
                conn,
                &[session_id.to_string()],
                observed_at,
                SessionFields {
                    required_owner: Some(owner_id),
                    compact: false,
                    include_heads: true,
                },
            )?;
            if facts.is_empty() {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": format_python_utc_iso(observed_at),
                    "found": false,
                    "provider": Value::Null,
                    "head_count": 0,
                    "heads_truncated": false,
                    "legacy_facts": Value::Null,
                    "heads": [],
                }));
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            crate::store_timeline::attach_delegation_children(conn, &mut facts, &heads_map)?;
            let fact = facts.into_iter().next().unwrap();
            let provider = fact["catalog"]["provider"]
                .as_str()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let heads = heads_map.remove(session_id).unwrap_or_default();
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "found": true,
                "provider": provider,
                "head_count": heads.len(),
                "heads_truncated": false,
                "legacy_facts": fact,
                "heads": heads,
            }))
        })
    }

    /// Mirrors `SessionsMixin.read_shadow_sessions_state`.
    pub fn read_shadow_sessions_state(
        &self,
        session_ids: &[String],
        owner_id: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let SessionSnapshot {
                mut facts,
                heads: mut heads_by_sid,
            } = assemble_session_facts(
                conn,
                session_ids,
                observed_at,
                SessionFields {
                    required_owner: Some(owner_id),
                    compact: false,
                    include_heads: true,
                },
            )?;
            let commit_seq = Self::current_commit_seq(conn)?;
            crate::store_timeline::attach_delegation_children(conn, &mut facts, &heads_by_sid)?;
            let mut facts_by_id: HashMap<String, Value> = HashMap::new();
            for item in facts {
                if let Some(sid) = item["catalog"]["session_id"].as_str() {
                    facts_by_id.insert(sid.to_string(), item);
                }
            }
            // The batch RPC validates unique ids. Move each owned result
            // into the caller's order, including placeholders for missing ids.
            let mut sessions = Vec::with_capacity(session_ids.len());
            for sid in session_ids {
                let sf = facts_by_id.remove(sid);
                let heads = heads_by_sid.remove(sid).unwrap_or_default();
                let provider = sf
                    .as_ref()
                    .and_then(|f| f["catalog"]["provider"].as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());
                let mut entry = json!({
                    "session_id": sid,
                    "found": sf.is_some(),
                    "provider": provider,
                    "head_count": heads.len(),
                    "heads_truncated": false,
                });
                entry["legacy_facts"] = sf.unwrap_or(Value::Null);
                entry["heads"] = Value::Array(heads);
                sessions.push(entry);
            }
            let mut response = json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
            });
            response["sessions"] = Value::Array(sessions);
            Ok(response)
        })
    }

    /// Mirrors `SessionsMixin.read_shadow_session_state_health`.
    pub fn read_shadow_session_state_health(
        &self,
        owner_id: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let owners: Vec<(i64, bool)> = {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT id, is_active FROM users \
                         WHERE provider IS NULL OR provider != 'service' \
                         ORDER BY id ASC LIMIT 2",
                    )
                    .map_err(StoreError::from)?;
                let mapped = stmt
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, row_bool_int(r, 1)?)))
                    .map_err(StoreError::from)?;
                let mut out = Vec::new();
                for r in mapped {
                    out.push(r.map_err(StoreError::from)?);
                }
                out
            };
            if owners.len() != 1 || owners[0].0 != owner_id || !owners[0].1 {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": format_python_utc_iso(observed_at),
                }));
            }

            let device_ids: Vec<String> = {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT DISTINCT device_id FROM device_tokens \
                         WHERE owner_id = ?1 AND revoked_at IS NULL \
                         ORDER BY device_id ASC LIMIT ?2",
                    )
                    .map_err(StoreError::from)?;
                let mapped = stmt
                    .query_map(params![owner_id, MACHINE_ENROLLMENT_LIMIT], |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(StoreError::from)?;
                let mut out = Vec::new();
                for r in mapped {
                    out.push(r.map_err(StoreError::from)?);
                }
                out
            };

            let owner_text = owner_id.to_string();
            let (act_cnt, del_cnt, meta_cnt): (i64, i64, i64) = conn
                .query_row(
                    "SELECT \
                        COALESCE(SUM(CASE WHEN s.activity_observed_at IS NOT NULL THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN s.delegation_sources_json IS NOT NULL THEN 1 ELSE 0 END), 0), \
                        COALESCE(SUM(CASE WHEN s.runtime_meta_json IS NOT NULL THEN 1 ELSE 0 END), 0) \
                     FROM live_session_state s \
                     LEFT JOIN live_sessions ls ON ls.session_id = s.session_id \
                     LEFT JOIN sessions ss ON ss.session_id = s.session_id \
                     WHERE ls.owner_id = ?1 OR ss.owner_id = ?1",
                    params![owner_text],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(StoreError::from)?;
            let cont_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM live_resume_contracts rc \
                     LEFT JOIN live_sessions ls ON ls.session_id = rc.session_id \
                     LEFT JOIN sessions ss ON ss.session_id = rc.session_id \
                     WHERE ls.owner_id = ?1 OR ss.owner_id = ?1",
                    params![owner_text],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let ctrl_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM live_session_connections c \
                     JOIN live_session_runs r ON r.id = c.run_id \
                     JOIN live_session_threads t ON t.id = r.thread_id \
                     LEFT JOIN live_sessions ls ON ls.session_id = t.session_id \
                     LEFT JOIN sessions ss ON ss.session_id = t.session_id \
                     WHERE (ls.owner_id = ?1 OR ss.owner_id = ?1) \
                       AND c.released_at IS NULL AND c.control_observed_at IS NOT NULL",
                    params![owner_text],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;

            let mut head_counts = Map::new();
            for (fam, cnt) in [
                ("activity", act_cnt),
                ("continuation", cont_cnt),
                ("control", ctrl_cnt),
                ("delegation", del_cnt),
                ("runtime_meta", meta_cnt),
            ] {
                if cnt > 0 {
                    head_counts.insert(fam.to_string(), json!(cnt));
                }
            }

            let mut recent_rows: Vec<(String, String)> = Vec::new();
            if !device_ids.is_empty() {
                let cutoff = format_sqlite_naive_utc(
                    observed_at - Duration::seconds(SHADOW_STATE_HEALTH_WINDOW_SECS),
                );
                let ph = in_placeholders(2, device_ids.len());
                let sql = format!(
                    "SELECT received_at, catalog_result_json FROM live_heartbeat_stamps \
                     WHERE device_id IN ({ph}) AND received_at >= ?1 AND catalog_result_json IS NOT NULL \
                     ORDER BY received_at DESC LIMIT {}",
                    SHADOW_STATE_HEALTH_SAMPLE_LIMIT + 1
                );
                let mut pvec = Vec::with_capacity(device_ids.len() + 1);
                pvec.push(cutoff);
                pvec.extend(device_ids.iter().cloned());
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let mapped = stmt
                    .query_map(params_from_iter(pvec.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(StoreError::from)?;
                for r in mapped {
                    recent_rows.push(r.map_err(StoreError::from)?);
                }
            }
            let recent_truncated = recent_rows.len() > SHADOW_STATE_HEALTH_SAMPLE_LIMIT;
            recent_rows.truncate(SHADOW_STATE_HEALTH_SAMPLE_LIMIT);

            let mut reducer_status_counts: HashMap<String, i64> = HashMap::new();
            let mut parity_status_counts: HashMap<String, i64> = HashMap::new();
            let mut changed_heads = 0i64;
            let mut duplicates = 0i64;
            let mut stale = 0i64;
            let mut conflicts = 0i64;
            let mut parity_deltas = 0i64;
            let mut parity_missing_heads = 0i64;
            let mut ib_bound = 0i64;
            let mut ib_matched = 0i64;
            let mut ib_unbound = 0i64;
            let mut ib_mismatched = 0i64;
            let mut malformed_results = 0i64;

            let non_neg = |obj: &Map<String, Value>, k: &str| -> Result<i64, ()> {
                match obj.get(k) {
                    None => Ok(0),
                    Some(v) if !v.is_boolean() => v.as_i64().filter(|&n| n >= 0).ok_or(()),
                    _ => Err(()),
                }
            };

            for (_, raw_json) in &recent_rows {
                let parsed = (|| -> Result<(), ()> {
                    let obj = serde_json::from_str::<Value>(raw_json)
                        .map_err(|_| ())?
                        .as_object()
                        .cloned()
                        .ok_or(())?;
                    let red = obj.get("shadow_reducer").and_then(|v| v.as_object()).ok_or(())?;
                    let par = obj.get("shadow_parity").and_then(|v| v.as_object()).ok_or(())?;
                    let r_st = red.get("status").and_then(|v| v.as_str()).ok_or(())?;
                    if !matches!(
                        r_st,
                        "disabled"
                            | "no_evidence"
                            | "unsupported_schema"
                            | "oversize_evidence"
                            | "applied"
                            | "failed"
                    ) {
                        return Err(());
                    }
                    let p_st = par.get("status").and_then(|v| v.as_str()).ok_or(())?;
                    if !matches!(
                        p_st,
                        "disabled"
                            | "legacy_unavailable"
                            | "no_evidence"
                            | "unsupported_schema"
                            | "oversize_evidence"
                            | "compared"
                            | "failed"
                    ) {
                        return Err(());
                    }
                    let ch = non_neg(red, "changed_heads")?;
                    let du = non_neg(red, "duplicates")?;
                    let st = non_neg(red, "stale")?;
                    let co = non_neg(red, "conflicts")?;
                    let pd = non_neg(par, "deltas")?;
                    let pm = non_neg(par, "missing_heads")?;
                    let mut b = 0;
                    let mut m = 0;
                    let mut u = 0;
                    let mut mm = 0;
                    if let Some(ib_val) = red.get("identity_binding") {
                        if !ib_val.is_null() {
                            let ib = ib_val.as_object().ok_or(())?;
                            b = non_neg(ib, "bound")?;
                            m = non_neg(ib, "matched")?;
                            u = non_neg(ib, "unbound")?;
                            mm = non_neg(ib, "mismatched")?;
                        }
                    }
                    *reducer_status_counts.entry(r_st.to_string()).or_insert(0) += 1;
                    *parity_status_counts.entry(p_st.to_string()).or_insert(0) += 1;
                    changed_heads = changed_heads.saturating_add(ch);
                    duplicates = duplicates.saturating_add(du);
                    stale = stale.saturating_add(st);
                    conflicts = conflicts.saturating_add(co);
                    parity_deltas = parity_deltas.saturating_add(pd);
                    parity_missing_heads = parity_missing_heads.saturating_add(pm);
                    ib_bound = ib_bound.saturating_add(b);
                    ib_matched = ib_matched.saturating_add(m);
                    ib_unbound = ib_unbound.saturating_add(u);
                    ib_mismatched = ib_mismatched.saturating_add(mm);
                    Ok(())
                })();
                if parsed.is_err() {
                    malformed_results += 1;
                }
            }

            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": true,
                "commit_seq": commit_seq.to_string(),
                "observed_at": format_python_utc_iso(observed_at),
                "ingest_enabled": true,
                "parity_enabled": false,
                "storage": {
                    "head_counts": Value::Object(head_counts),
                    "head_capacity_per_family": MAX_HEADS_PER_FAMILY,
                    "receipt_count": 0,
                    "conflict_count": 0,
                    "parity_delta_count": 0,
                },
                "recent_batches": {
                    "sample_size": recent_rows.len(),
                    "sample_limit": SHADOW_STATE_HEALTH_SAMPLE_LIMIT,
                    "window_seconds": SHADOW_STATE_HEALTH_WINDOW_SECS,
                    "truncated": recent_truncated,
                    "newest_received_at": recent_rows.first().map(|r| encode_opt_dt(Some(&r.0))).unwrap_or(Value::Null),
                    "oldest_received_at": recent_rows.last().map(|r| encode_opt_dt(Some(&r.0))).unwrap_or(Value::Null),
                    "malformed_results": malformed_results,
                    "reducer_status_counts": reducer_status_counts,
                    "parity_status_counts": parity_status_counts,
                    "identity_binding": {
                        "bound": ib_bound,
                        "matched": ib_matched,
                        "unbound": ib_unbound,
                        "mismatched": ib_mismatched,
                    },
                    "changed_heads": changed_heads,
                    "duplicates": duplicates,
                    "stale": stale,
                    "conflicts": conflicts,
                    "parity_deltas": parity_deltas,
                    "parity_missing_heads": parity_missing_heads,
                },
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn state_heads_share_the_facts_snapshot_and_exclude_tombstones() {
        let dir = std::env::temp_dir().join(format!("lh-snapshot-{}", uuid::Uuid::new_v4()));
        let db = dir.join("live.db");
        crate::schema::initialize_catalog_schema(&db).unwrap();
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            r#"UPDATE catalog_meta SET commit_seq = 124 WHERE singleton = 1;
               INSERT INTO users (id, email) VALUES (71, 'owner@example.invalid');
               INSERT INTO live_sessions (session_id, owner_id, provider)
               VALUES ('live', '71', 'test'), ('gone', '71', 'test'), ('other', '72', 'test');
               INSERT INTO live_session_catalog (session_id, provider, environment, started_at)
               SELECT session_id, provider, 'production', '2026-01-01' FROM live_sessions;
               INSERT INTO live_session_state (session_id, updated_at, updated_commit_seq, activity_run_id,
                   activity_asserted_at, activity_sources_json, runtime_meta_json)
               SELECT session_id, started_at, 123, 'run', '2026-01-01 01:00:00',
                      '{"hook":{"kind":"working"}}', '{"custom":"metadata"}' FROM live_session_catalog;
               INSERT INTO session_tombstones (session_id, deletion_revision, deleted_at, commit_seq)
               VALUES ('gone', 1, '2026-01-02', 124);"#,
        ).unwrap();
        let ids = ["gone".into(), "live".into(), "live".into()];
        let now = Utc::now();
        for compact in [true, false] {
            let plain = assemble_session_facts(
                &conn,
                &ids,
                now,
                SessionFields {
                    required_owner: None,
                    compact,
                    include_heads: false,
                },
            )
            .unwrap();
            let with_heads = assemble_session_facts(
                &conn,
                &ids,
                now,
                SessionFields {
                    required_owner: None,
                    compact,
                    include_heads: true,
                },
            )
            .unwrap();
            assert!(plain.heads.is_empty());
            assert_eq!(plain.facts, with_heads.facts);
            assert_eq!(plain.facts.len(), 2);
            assert_eq!(plain.facts[0], plain.facts[1]);
            assert_eq!(plain.facts[0]["runtime_meta"]["custom"], "metadata");
            assert!(plain.facts[0]["activity_asserted_at"].is_string());
            assert!(!with_heads.heads.contains_key("gone"));
            let activity = &with_heads.heads["live"][0];
            assert_eq!(activity["family"], "activity");
            assert_eq!(activity["value"]["run_id"], "run");
            assert_eq!(activity["updated_commit_seq"], 123);
        }
        drop(conn);

        let store = CatalogReadStore::open_readonly(db).unwrap();
        let single = store.read_shadow_session_state("live", 71, None).unwrap();
        let batch = store
            .read_shadow_sessions_state(&["gone".into(), "other".into(), "live".into()], 71, None)
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(single["commit_seq"], "124");
        assert_eq!(batch["commit_seq"], single["commit_seq"]);
        let sessions = &batch["sessions"];
        for i in 0..2 {
            assert_eq!(sessions[i]["found"], false);
            assert_eq!(sessions[i]["heads"], json!([]));
        }
        assert_eq!(single["head_count"], 1);
        assert_eq!(sessions[2]["heads"], single["heads"]);
        assert_eq!(sessions[2]["legacy_facts"], single["legacy_facts"]);
    }

    #[test]
    fn ownership_uses_the_first_authoritative_source_and_exact_active_user() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            r#"INSERT INTO users (id, email, is_active)
               VALUES (71, 'owner@example.invalid', 1), (72, 'inactive@example.invalid', 0);
               INSERT INTO live_sessions (session_id, owner_id, provider)
               VALUES ('live','71','test'), ('blank','','test'), ('padded','071','test'),
                      ('inactive','72','test'), ('storage',NULL,'test');
               INSERT INTO sessions (session_id, tenant_id, owner_id, provider, machine_id,
                   started_at, last_activity_at, commit_seq, created_at, updated_at)
               SELECT session_id, 'default', CASE WHEN session_id='live' THEN '72' ELSE '71' END,
                      'test', 'device', '2026-01-01', '2026-01-01', 1, '2026-01-01', '2026-01-01'
               FROM live_sessions;
               INSERT INTO live_session_catalog (session_id, provider, environment, started_at, origin_kind)
               VALUES ('launch','test','production','2026-01-01','console'),
                      ('ambiguous','test','production','2026-01-01','terminal'),
                      ('outbox','test','production','2026-01-01','console');
               WITH launches(sid, owner) AS (VALUES ('storage',72),('launch',71),('launch',71),
                   ('ambiguous',71),('ambiguous',72),('outbox',71),('outbox',72))
               INSERT INTO live_session_launch_attempts (session_id, owner_id, provider, created_at, updated_at)
               SELECT sid, owner, 'test', '2026-01-01', '2026-01-01' FROM launches;
               INSERT INTO live_archive_outbox (idempotency_key, kind, payload_json) VALUES
                 ('console_session_create.v1:launch','test','invalid'),
                 ('console_session_create.v1:ambiguous','test','{"session":{"owner_id":71}}'),
                 ('console_session_create.v1:outbox','test','{"session":{"owner_id":"71"}}');"#,
        ).unwrap();
        let ids = [
            "launch",
            "inactive",
            "missing",
            "ambiguous",
            "outbox",
            "blank",
            "padded",
            "storage",
            "live",
            "launch",
        ]
        .map(str::to_owned);
        let read = |owner| {
            assemble_session_facts(
                &conn,
                &ids,
                Utc::now(),
                SessionFields {
                    required_owner: Some(owner),
                    compact: false,
                    include_heads: true,
                },
            )
            .unwrap()
        };
        let snapshot = read(71);
        let found: Vec<_> = snapshot
            .facts
            .iter()
            .map(|f| {
                assert_eq!(f["owner_id"], 71);
                f["catalog"]["session_id"].as_str().unwrap()
            })
            .collect();
        assert_eq!(found, ["launch", "outbox", "storage", "live", "launch"]);
        for id in &ids {
            let allowed =
                crate::store_directed_prefs::session_explicitly_belongs_to_owner(&conn, id, 71)
                    .unwrap();
            assert_eq!(allowed, found.contains(&id.as_str()), "{id}");
            assert_eq!(snapshot.heads.contains_key(id), allowed);
        }
        let inactive = read(72);
        assert!(inactive.facts.is_empty() && inactive.heads.is_empty());
    }

    #[test]
    fn resume_aliases_seek_by_kind_and_keep_ties_and_prior_connections() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
             INSERT INTO live_session_thread_aliases
                (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at)
             SELECT 't','test','provider_session_id','native'||i,'2026-01-01','2026-01-01' FROM n;
             INSERT INTO live_session_thread_aliases
                (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at)
             VALUES ('t','test','source_path','latest','2026-01-01','2026-02-01'),
                    ('t','test','source_path','old','2026-01-01','2026-01-01');
             INSERT INTO live_session_runs (id, thread_id, provider, started_at)
             VALUES ('old','t','test','2026-01-01'), ('new','t','test','2026-02-01');
             INSERT INTO live_session_connections
                (run_id, control_plane, acquisition_kind, acquired_at, released_at)
             VALUES ('old','test','test','2026-01-01','2026-01-02');",
        )
        .unwrap();
        for compact in [true, false] {
            let resume = load_thread_resume(&conn, &["t".into(), "other".into()], compact).unwrap();
            assert_eq!(
                resume["t"].provider_session_id.as_deref(),
                Some("native500")
            );
            assert_eq!(resume["t"].source_path.as_deref(), Some("latest"));
            assert_eq!(resume["t"].ever_managed, !compact);
            assert!(resume["other"].provider_session_id.is_none());
            assert!(!resume["other"].ever_managed);
        }
        let mut stmt = conn.prepare(THREAD_RESUME).unwrap();
        stmt.query_row(params![r#"["t"]"#, true], |_| Ok(()))
            .unwrap();
        assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
        assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
    }

    #[test]
    fn provider_facts_seek_through_ties_and_prefer_real_usage_within_four() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            r#"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
               INSERT INTO session_provider_facts
                  (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at)
               SELECT 's', 'step.usage', '2026-01-01', 'e', i,
                      CASE WHEN i>497 THEN '{"model":" <placeholder>"}' ELSE '{"model":"real"}' END,
                      i, '2026-01-01' FROM n ORDER BY i DESC;
               INSERT INTO session_provider_facts
                  (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at)
               SELECT 's', 'delegation.background', at, source_epoch, source_position, '{}', commit_seq, at
               FROM session_provider_facts;"#,
        ).unwrap();
        let read = || {
            let mut facts = load_latest_provider_facts(
                &conn,
                &["s".into(), "missing".into(), "s".into()],
                COMPACT_DELEGATION_PROVIDER_FACT_LIMITS,
            )
            .unwrap();
            assert_eq!(facts.len(), 1);
            facts.remove("s").unwrap()
        };
        let facts = read();
        assert_eq!(facts.len(), 33);
        assert_eq!(facts[0]["source_position"], 497);
        assert_eq!(facts[1]["source_position"], 500);
        assert_eq!(facts[32]["source_position"], 469);

        // Same timestamp and position. Newest id wins and pushes the real
        // model outside the four-row window.
        conn.execute_batch(
            "INSERT INTO session_provider_facts
                (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at)
             SELECT session_id, kind, at, 'new', source_position, payload_json, commit_seq, at
             FROM session_provider_facts WHERE kind='step.usage' AND source_position=500;"
        ).unwrap();
        assert_eq!(read()[0]["source_epoch"], "new");

        let mut stmt = conn.prepare(&latest_provider_facts_sql(4)).unwrap();
        let mut rows = stmt.query(["s", "step.usage"]).unwrap();
        for _ in 0..4 {
            assert!(rows.next().unwrap().is_some());
        }
        assert!(rows.next().unwrap().is_none());
        drop(rows);
        assert_eq!(stmt.get_status(StatementStatus::Sort), 0);
        assert_eq!(stmt.get_status(StatementStatus::FullscanStep), 0);
    }

    #[test]
    fn history_lookups_seek_to_the_winner_and_preserve_ties() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO live_session_runs (id, thread_id, provider, started_at, ended_at)
             VALUES ('z', 't', 'test', '2030-01-01', '2030-01-02'),
                    ('b', 't', 'test', '2030-01-01', NULL),
                    ('a', 't', 'test', '2030-01-01', NULL);
             INSERT INTO live_session_input_receipts (id, owner_id, session_id, provider, intent, status, text)
             VALUES ('a', 1, 's', 'test', 'send', 'done', 'automation'),
                    ('b', 1, 's', 'test', 'send', 'done', '  '),
                    ('c', 1, 's', 'test', 'send', 'done', 'first'),
                    ('d', 1, 's', 'test', 'send', 'done', 'second');
             INSERT INTO live_console_turns
               (id, session_id, thread_id, receipt_id, origin, state, provider, device_id, cwd, model, created_at, updated_at)
             SELECT id, session_id, 't', id, CASE WHEN id = 'a' THEN 'wake' END, 'completed',
                    provider, 'dev', '/', id, '2020-01-01', '2020-01-01'
             FROM live_session_input_receipts;",
        ).unwrap();

        let check = |sql, key, expected| {
            let mut stmt = conn.prepare(sql).unwrap();
            let value: String = stmt.query_row([key], |r| r.get(0)).unwrap();
            assert_eq!(value, expected);
            stmt.get_status(StatementStatus::VmStep)
        };
        let lookup = || {
            [
                check(LATEST_RUN, "t", "b"),
                check(LATEST_TURN, "t", "d"),
                check(FIRST_USER_PROMPT, "s", "first"),
            ]
        };
        let before = lookup();
        // Insert history between the first prompt and the newest run.
        // Use another thread for the prompt history and another session
        // for the turn history so each winner stays unchanged.
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
             INSERT INTO live_session_runs (id, thread_id, provider, started_at)
             SELECT i, 't', 'test', datetime('2025-01-01', '+'||i||' seconds') FROM n;
             INSERT INTO live_console_turns
               (id, session_id, thread_id, receipt_id, state, provider, device_id, cwd, created_at, updated_at)
             SELECT id, 'other', 't', id, 'completed', provider, 'dev', '/', datetime(started_at, '-10 years'), started_at
             FROM live_session_runs WHERE id NOT IN ('a','b','z')
             UNION ALL
             SELECT 'p'||id, 's', 'other', 'p'||id, 'completed', provider, 'dev', '/', started_at, started_at
             FROM live_session_runs;",
        ).unwrap();
        for (index, (short, long)) in before.into_iter().zip(lookup()).enumerate() {
            assert!(
                long < 2 * short,
                "lookup {index} grew from {short} to {long} VM steps"
            );
        }
    }
}
