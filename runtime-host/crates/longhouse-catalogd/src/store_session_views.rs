//! Store implementations for Slice 2b-W8j-b (6 RPCs):
//! - `session.input.activity.read.v2` (`read_session_activity`) — READER
//! - `session.console.turn.current.v2` (`read_current_console_turn`) — READER
//! - `session.subagents.list.v2` (`list_session_subagents`) — READER
//! - `session.input.claim.v2` (`claim_queued_input`) — WRITER
//! - `session.launch.local.resume.v2` (`resume_local_launch`) — WRITER
//! - `session.repair.codex_launch_visibility.v2` (`repair_codex_launch_visibility`) — WRITER

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::envelope::SESSION_READ_DELEGATION_FACT_LIMIT;
use longhouse_catalog_core::inputs::MAX_DELIVERY_AGE_SECS;
use longhouse_catalog_core::launch::{
    managed_local_resume_run_id, project_live_launch_result,
};
use longhouse_catalog_core::session_views::{
    codex_launch_visibility_repair_fingerprint, codex_launch_visibility_repair_refusals,
    copy_delegation_item_metadata, extract_activity_head_state, infer_context_window,
    input_activity_state, is_steerable_activity_state,
    is_turn_start_dispatchable_activity_state, plan_codex_launch_visibility_repair,
    subagent_native_variants, CodexLaunchVisibilityRepairFacts,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::visibility::{evaluate_origin_visibility, SessionVisibilityFacts};
use longhouse_core::state_contract::SessionStateFacts;
use longhouse_core::state_projector::project_catalog_session_facts;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;
use crate::store_console::live_thread_source_path;
use crate::store_directed_prefs::session_explicitly_belongs_to_owner;
use crate::store_inputs::{
    console_turn_state_is_fresh, console_turns_with_reporting_run, open_run_holds_live_ownership,
    fail_stale_delivering_receipts, TurnBrief,
};
use crate::store_launch_facts::{
    attach_live_catalog_control_for_launch, upsert_live_launch_readiness, AttachControlArgs,
};
use crate::store_session_facts::{assemble_session_facts, SessionFields};
use crate::store_visibility_ws::{
    console_turn_from_row, live_console_turn_dto, ConsoleTurnRow, CONSOLE_TURN_COLS,
};

const ACTIVE_TURN_EXPIRY_REFRESH_STEP_SECS: i64 = 5 * 60;

fn encode_sqlite_dt(raw: Option<&str>) -> Value {
    match raw.and_then(parse_sqlite_utc) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

fn non_empty_trimmed(s: Option<&str>) -> Option<String> {
    s.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn receipt_error_code(error_json: Option<&str>) -> Option<String> {
    let raw = error_json?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let code = parsed.get("code")?.as_str()?.trim();
    if code.is_empty() {
        None
    } else {
        Some(code.to_string())
    }
}

pub(crate) fn project_session_state_from_conn(
    conn: &Connection,
    session_id: &str,
    observed_at: DateTime<Utc>,
    compact: bool,
) -> Result<Option<(Value, Vec<Value>, SessionStateFacts)>, StoreError> {
    let mut snapshots = assemble_session_facts(
        conn,
        &[session_id.to_string()],
        observed_at,
        SessionFields {
            required_owner: None,
            compact,
            include_heads: true,
        },
    )?;
    let Some(snapshot) = snapshots.facts.into_iter().next() else {
        return Ok(None);
    };
    let commit_seq = CatalogReadStore::current_commit_seq(conn)?;
    let heads = snapshots.heads.remove(session_id).unwrap_or_default();
    let row = json!({
        "facts": snapshot,
        "heads": heads,
    });
    let observed_str = format_python_utc_iso(observed_at);
    let projected = project_catalog_session_facts(&row, commit_seq, &observed_str);
    Ok(Some((snapshot, heads, projected.session_state)))
}

fn input_activity_for_projection(proj: &SessionStateFacts) -> String {
    input_activity_state(
        &proj.mode,
        proj.run.is_some(),
        &proj.activity.state,
        proj.activity.raw_kind.as_deref(),
        proj.control.is_some(),
        proj.control.as_ref().map(|c| c.connection.as_str()),
        proj.control.as_ref().and_then(|c| c.terminal_attached),
    )
}

struct LiveControlSessionDtoRow {
    id: String,
    provider: String,
    device_id: Option<String>,
    device_name: Option<String>,
    cwd: Option<String>,
    project: Option<String>,
    git_repo: Option<String>,
    git_branch: Option<String>,
    ended_at: Option<String>,
    closed_at: Option<String>,
    close_reason: Option<String>,
    permission_mode: String,
    primary_thread_id: Option<String>,
}

fn load_live_control_session_row(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<LiveControlSessionDtoRow>, StoreError> {
    let row = conn
        .query_row(
            "SELECT session_id, provider, device_id, device_name, cwd, project, git_repo, \
                    git_branch, ended_at, closed_at, close_reason, permission_mode, \
                    primary_thread_id \
             FROM live_session_catalog WHERE session_id = ?1",
            params![session_id],
            |r| {
                let raw_sid: String = r.get(0)?;
                let raw_provider: Option<String> = r.get(1)?;
                let raw_device_id: Option<String> = r.get(2)?;
                let raw_device_name: Option<String> = r.get(3)?;
                let raw_close_reason: Option<String> = r.get(10)?;
                let raw_perm: Option<String> = r.get(11)?;
                let raw_thread_id: Option<String> = r.get(12)?;
                Ok((
                    raw_sid,
                    raw_provider,
                    raw_device_id,
                    raw_device_name,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    raw_close_reason,
                    raw_perm,
                    raw_thread_id,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((
        raw_sid,
        raw_provider,
        raw_device_id,
        raw_device_name,
        cwd,
        project,
        git_repo,
        git_branch,
        ended_at,
        closed_at,
        raw_close_reason,
        raw_perm,
        raw_thread_id,
    )) = row
    else {
        return Ok(None);
    };
    let Ok(parsed_sid) = uuid::Uuid::parse_str(&raw_sid) else {
        return Ok(None);
    };
    let primary_thread_id = raw_thread_id
        .as_deref()
        .and_then(|t| uuid::Uuid::parse_str(t).ok())
        .map(|u| u.to_string());
    Ok(Some(LiveControlSessionDtoRow {
        id: parsed_sid.to_string(),
        provider: raw_provider
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string()),
        device_id: non_empty_trimmed(raw_device_id.as_deref()),
        device_name: non_empty_trimmed(raw_device_name.as_deref()),
        cwd,
        project,
        git_repo,
        git_branch,
        ended_at,
        closed_at,
        close_reason: non_empty_trimmed(raw_close_reason.as_deref()),
        permission_mode: raw_perm
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "bypass".to_string()),
        primary_thread_id,
    }))
}

fn live_control_session_to_json(s: &LiveControlSessionDtoRow) -> Value {
    json!({
        "id": s.id,
        "provider": s.provider,
        "device_id": s.device_id,
        "device_name": s.device_name,
        "cwd": s.cwd,
        "project": s.project,
        "git_repo": s.git_repo,
        "git_branch": s.git_branch,
        "ended_at": encode_sqlite_dt(s.ended_at.as_deref()),
        "closed_at": encode_sqlite_dt(s.closed_at.as_deref()),
        "close_reason": s.close_reason,
        "permission_mode": s.permission_mode,
        "primary_thread_id": s.primary_thread_id,
    })
}

fn load_active_console_turn(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<ConsoleTurnRow>, StoreError> {
    let sql = format!(
        "SELECT {CONSOLE_TURN_COLS} FROM live_console_turns \
         WHERE session_id = ?1 AND state IN ('starting', 'active', 'draining') \
         ORDER BY created_at ASC, id ASC LIMIT 1"
    );
    conn.query_row(&sql, params![session_id], console_turn_from_row)
        .optional()
        .map_err(StoreError::from)
}

/// Keeps queued receipts alive while a turn runs. Directed input to a target
/// mid-turn used to expire at `MAX_DELIVERY_AGE_SECS` because OMP turns run for
/// hours; the expiry only counts time the session could have taken the input.
/// Receipts owned by a queued Console turn behind a live one are left alone.
fn extend_active_turn_receipts_for_session(
    conn: &Connection,
    session_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<usize, StoreError> {
    let target_expires_at = observed_at + Duration::seconds(MAX_DELIVERY_AGE_SECS);
    let refresh_before =
        target_expires_at - Duration::seconds(ACTIVE_TURN_EXPIRY_REFRESH_STEP_SECS);
    let target_ts = format_sqlite_naive_utc(target_expires_at);
    let refresh_ts = format_sqlite_naive_utc(refresh_before);
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let mut extend = conn.prepare(
        "UPDATE live_session_input_receipts \
         SET expires_at = ?1, updated_at = ?2 \
         WHERE session_id = ?3 AND status = 'queued' \
           AND id NOT IN ( \
               SELECT receipt_id FROM live_console_turns \
               WHERE session_id = ?3 AND state = 'queued' AND receipt_id IS NOT NULL \
                 AND thread_id IN ( \
                     SELECT thread_id FROM live_console_turns \
                     WHERE session_id = ?3 AND state IN ('starting', 'active', 'draining') \
                 ) \
           ) \
           AND (expires_at IS NULL OR expires_at < ?4) \
         RETURNING id, owner_id, payload_digest IS NOT NULL",
    )?;
    let mut rows = extend.query(params![target_ts, obs_ts, session_id, refresh_ts])?;
    let mut updated = 0;
    while let Some(row) = rows.next()? {
        updated += 1;
        // A turn can outlast normal blob retention. Never revive an expired image.
        if row.get::<_, bool>(2)? {
            let receipt_id: String = row.get(0)?;
            let owner_id: i64 = row.get(1)?;
            conn.execute(
                "UPDATE live_session_input_attachments SET expires_at = ?1 \
                 WHERE input_receipt_id = ?2 AND owner_id = ?3 AND session_id = ?4 \
                   AND expires_at > ?5 AND expires_at < ?1",
                params![target_ts, receipt_id, owner_id, session_id, obs_ts],
            )?;
        }
    }
    Ok(updated)
}

fn expire_stale_receipts_for_session(
    conn: &Connection,
    session_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<usize, StoreError> {
    let swept = fail_stale_delivering_receipts(conn, Some(session_id), -1, observed_at)?;
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let cutoff_ts = format_sqlite_naive_utc(observed_at - Duration::seconds(MAX_DELIVERY_AGE_SECS));
    let mut rows_to_expire: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, COALESCE(delivery_attempts, 0) FROM live_session_input_receipts \
                 WHERE session_id = ?1 AND status = 'queued' \
                   AND id NOT IN ( \
                       SELECT receipt_id FROM live_console_turns \
                       WHERE session_id = ?1 AND state = 'queued' AND receipt_id IS NOT NULL \
                         AND thread_id IN ( \
                             SELECT thread_id FROM live_console_turns \
                             WHERE session_id = ?1 AND state IN ('starting', 'active', 'draining') \
                         ) \
                   ) \
                   AND ( \
                       (expires_at IS NOT NULL AND expires_at < ?2) \
                       OR (expires_at IS NULL AND created_at < ?3) \
                   )",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![session_id, obs_ts, cutoff_ts], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            rows_to_expire.push(r.map_err(StoreError::from)?);
        }
    }
    for (rid, attempts) in &rows_to_expire {
        let err_str = serde_json::to_string(&json!({
            "attempts": attempts,
            "message": "session input expired before delivery",
            "reason": "delivery_expired",
        }))
        .unwrap_or_default();
        conn.execute(
            "UPDATE live_session_input_receipts \
             SET status = 'failed', error_json = ?1, updated_at = ?2 \
             WHERE id = ?3",
            params![err_str, obs_ts, rid],
        )
        .map_err(StoreError::from)?;
    }
    Ok(swept + rows_to_expire.len())
}

const OPEN_THREAD_RUNS: &str = "SELECT id FROM live_session_runs
    WHERE thread_id = ?1 AND ended_at IS NULL";

const LAST_THREAD_ORIGIN: &str = "SELECT launch_origin FROM live_session_runs
    WHERE thread_id = ?1 ORDER BY started_at DESC, id DESC LIMIT 1";

fn retire_orphaned_open_run(
    conn: &Connection,
    run_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let obs_ts = format_sqlite_naive_utc(observed_at);
    conn.execute(
        "UPDATE live_session_runs SET ended_at = ?1, exit_status = 'stale_run_superseded' \
         WHERE id = ?2",
        params![obs_ts, run_id],
    )
    .map_err(StoreError::from)?;

    let mut turn_receipts: Vec<String> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT receipt_id FROM live_console_turns \
                 WHERE run_id = ?1 AND state IN ('queued', 'starting', 'active', 'draining')",
            )
            .map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params![run_id], |r| r.get::<_, Option<String>>(0))
            .map_err(StoreError::from)?;
        for r in rows {
            if let Some(rid) = r.map_err(StoreError::from)? {
                turn_receipts.push(rid);
            }
        }
    }
    conn.execute(
        "UPDATE live_console_turns \
         SET state = 'failed', terminal_at = ?1, updated_at = ?1, error = 'superseded_by_helm_resume' \
         WHERE run_id = ?2 AND state IN ('queued', 'starting', 'active', 'draining')",
        params![obs_ts, run_id],
    )
    .map_err(StoreError::from)?;
    for rid in &turn_receipts {
        conn.execute(
            "UPDATE live_session_input_receipts \
             SET status = 'failed', updated_at = ?1 \
             WHERE id = ?2 AND status IN ('queued', 'delivering')",
            params![obs_ts, rid],
        )
        .map_err(StoreError::from)?;
    }

    conn.execute(
        "UPDATE live_session_connections \
         SET state = 'ended', released_at = ?1, last_health_at = ?1, \
             can_send_input = 0, can_interrupt = 0, can_terminate = 0, \
             can_tail_output = 0, can_resume = 0 \
         WHERE run_id = ?2 AND released_at IS NULL",
        params![obs_ts, run_id],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn launch_attempt_to_result_json(
    conn: &Connection,
    attempt_id: i64,
) -> Result<Option<Value>, StoreError> {
    let row = conn
        .query_row(
            "SELECT session_id, state, execution_lifetime, error_code, error_message \
             FROM live_session_launch_attempts WHERE id = ?1",
            params![attempt_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((session_id, state, execution_lifetime, error_code, error_message)) = row else {
        return Ok(None);
    };
    Ok(Some(project_live_launch_result(
        &session_id,
        state.as_deref(),
        execution_lifetime.as_deref(),
        error_code.as_deref(),
        error_message.as_deref(),
    )))
}

// Some older children have no catalog parent. Require two independent
// identifiers (the call and the worker), on the same machine and account.
// The time range bounds the indexed scan only. A result can be written
// hours after a spawn, or just before the last transcript batch arrives.
fn orphan_workers(
    conn: &Connection,
    parent: &str,
    provider: &str,
    owner: &str,
    machine: Option<&str>,
    references: &[Value],
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT c.session_id, c.subagent_parent_tool_call_id, f.payload_json
         FROM sessions AS c INDEXED BY ix_sessions_timeline
         JOIN session_provider_facts f ON f.session_id=c.session_id AND f.kind='delegation.metadata'
         WHERE c.last_activity_at BETWEEN datetime(?1,'-1 day') AND datetime(?2,'+1 day')
           AND c.started_at >= (SELECT started_at FROM sessions WHERE session_id=?3)
           AND c.provider=?4 AND c.owner_id=?5 AND c.machine_id IS ?6
           AND c.is_subagent=1 AND c.subagent_parent_session_id IS NULL
           AND c.subagent_parent_tool_call_id IS NOT NULL
           AND c.origin_kind IS NOT 'hatch_automation'
           AND NOT EXISTS (
             SELECT 1 FROM sessions p WHERE p.provider=c.provider
               AND p.provider_session_id=c.subagent_parent_provider_session_id
               AND p.owner_id=c.owner_id AND p.machine_id IS c.machine_id AND p.session_id<>?3
           )",
        )
        .map_err(StoreError::from)?;
    let mut keys = HashMap::new();
    for reference in references {
        if let (Some(call), Some(native)) = (
            reference["parent_tool_call_id"].as_str(),
            reference["provider_session_id"].as_str(),
        ) {
            keys.insert((call.to_owned(), native.to_owned()), HashSet::new());
        }
    }
    let mut rows = stmt
        .query(params![
            references.last().and_then(|r| r["at"].as_str()),
            references.first().and_then(|r| r["at"].as_str()),
            parent,
            provider,
            owner,
            machine
        ])
        .map_err(StoreError::from)?;
    while let Some(row) = rows.next().map_err(StoreError::from)? {
        let call: String = row.get(1).map_err(StoreError::from)?;
        let raw: String = row.get(2).map_err(StoreError::from)?;
        let Ok(fact) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(native) = fact["provider_session_id"].as_str() else {
            continue;
        };
        if let Some(ids) = keys.get_mut(&(call, native.to_owned())) {
            ids.insert(row.get::<_, String>(0).map_err(StoreError::from)?);
        }
    }
    Ok(keys
        .into_values()
        .filter(|ids| ids.len() == 1)
        .flatten()
        .collect())
}

// A nonterminal observation (for example, another Codex interaction)
// invalidates earlier results for that worker.
#[derive(Clone, Copy)]
struct WorkerObservation {
    at: DateTime<Utc>,
    terminal: Option<&'static str>,
}

fn worker_terminal(state: Option<&str>) -> Option<&'static str> {
    match state {
        Some("interrupted" | "aborted") => Some("cancelled"),
        Some("error") => Some("failed"),
        other => {
            longhouse_catalog_core::provider_facts::normalize_task_notification_terminal_status(
                other,
            )
        }
    }
}

fn worker_outcomes(
    conn: &Connection,
    parent_id: &str,
    provider: &str,
) -> Result<HashMap<String, WorkerObservation>, StoreError> {
    use longhouse_catalog_core::provider_facts::task_notification_entries;
    let (kind, id_field, state_field) = match provider {
        "codex" | "opencode" => ("delegation.activity", "provider_session_id", "kind"),
        "claude" => ("delegation.task_notification", "task_id", "status"),
        _ => return Ok(HashMap::new()),
    };
    let mut stmt = conn
        .prepare(
            "SELECT at, payload_json FROM session_provider_facts
         WHERE session_id = ?1 AND kind = ?2 ORDER BY at DESC, source_position DESC, id DESC",
        )
        .map_err(StoreError::from)?;
    let mut rows = stmt
        .query(params![parent_id, kind])
        .map_err(StoreError::from)?;
    let mut outcomes = HashMap::new();
    while let Some(row) = rows.next().map_err(StoreError::from)? {
        let raw: String = row.get(1).map_err(StoreError::from)?;
        let Ok(fact) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let at: Option<String> = row.get(0).map_err(StoreError::from)?;
        let Some(at) = at.as_deref().and_then(parse_sqlite_utc) else {
            continue;
        };
        for item in task_notification_entries(&fact) {
            if item.get("interim").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(id) = non_empty_trimmed(item.get(id_field).and_then(Value::as_str)) else {
                continue;
            };
            outcomes.entry(id).or_insert_with(|| WorkerObservation {
                at,
                terminal: worker_terminal(item.get(state_field).and_then(Value::as_str)),
            });
        }
    }
    Ok(outcomes)
}

/// The boilerplate OMP opens every assignment with.
const OMP_ASSIGNMENT_OPENER: &str = "Complete assignment thoroughly:";

/// What a worker is called: the task its parent gave it.
///
/// Codex nicknames its workers after philosophers ("Sartre") and keeps the name
/// the parent chose in the path (`/root/policy_release`).
fn worker_name(metadata: &Map<String, Value>, description: Option<String>) -> Option<String> {
    let assigned = metadata
        .get("agent_path")
        .and_then(Value::as_str)
        .and_then(|path| path.strip_prefix("/root/"))
        .and_then(|path| path.rsplit('/').next())
        .map(|name| name.replace(['_', '-'], " ").trim().to_string())
        .filter(|name| !name.is_empty())
        .map(|name| {
            let mut letters = name.chars();
            let first = letters.next().into_iter().flat_map(char::to_uppercase);
            first.chain(letters).collect::<String>()
        });
    assigned.or_else(|| {
        let description = description?;
        let task = description
            .strip_prefix(OMP_ASSIGNMENT_OPENER)
            .map(str::trim_start)
            .filter(|task| !task.is_empty());
        Some(task.map(str::to_string).unwrap_or(description))
    })
}

/// What a worker's last turn left running, when that work wakes it again.
///
/// Antigravity ends a worker's turn at every "Waiting for task-31 to finish"
/// and wakes it with the task's notice, so such an end finishes nothing. In 369
/// real workers (2026-12-30) 1,160 of 1,526 ends were of this kind. Elsewhere a
/// worker reports to its parent when it ends, whatever it leaves running. One
/// that failed or was cancelled waits for nothing.
fn worker_open_work<'a>(
    provider: &str,
    extra: Option<&'a Map<String, Value>>,
) -> Option<&'a Value> {
    extra
        .filter(|_| provider == "antigravity")
        .filter(|m| {
            let outcome = m.get("turn_outcome").and_then(Value::as_str);
            !matches!(worker_terminal(outcome), Some("failed" | "cancelled"))
        })
        .and_then(|m| m.get("turn_open_work"))
        .filter(|kinds| !kinds.is_null())
}

fn worker_result(
    parent: Option<WorkerObservation>,
    spawn: Option<&Value>,
    extra: Option<&Map<String, Value>>,
    hatch: bool,
    has_open_work: bool,
    started: Option<&str>,
    last_activity: Option<&str>,
) -> Option<(DateTime<Utc>, &'static str)> {
    let field = |k: &str| extra.and_then(|m| m.get(k)).and_then(Value::as_str);
    let spawn_result = spawn.and_then(|r| {
        Some(WorkerObservation {
            at: parse_sqlite_utc(r["at"].as_str()?)?,
            terminal: worker_terminal(r["metadata"]["status"].as_str()),
        })
    });
    // A child turn result can stand in for a missing parent notification.
    // In particular, a successful Codex spawn says nothing about its result.
    let turn = field("turn_at").and_then(parse_sqlite_utc).map(|at| {
        let outcome = field("turn_outcome");
        let terminal = if hatch && outcome == Some("stop_hook_summary") {
            Some("completed")
        } else {
            worker_terminal(outcome).filter(|_| !has_open_work)
        };
        WorkerObservation { at, terminal }
    });
    let event = [spawn_result, turn, parent]
        .into_iter()
        .flatten()
        .max_by_key(|obs| obs.at)?;
    let terminal = event.terminal?;
    // An interrupt may be flushed just before the worker records its last
    // abort row. Never apply this tolerance to renewed live activity.
    let flush = if matches!(terminal, "failed" | "cancelled") {
        Duration::seconds(5)
    } else {
        Duration::zero()
    };
    if started
        .and_then(parse_sqlite_utc)
        .is_some_and(|at| at > event.at)
        || last_activity
            .and_then(parse_sqlite_utc)
            .is_some_and(|at| at > event.at + flush)
        || field("live_observed_at")
            .and_then(parse_sqlite_utc)
            .is_some_and(|at| at > event.at)
    {
        return None;
    }
    Some((event.at, terminal))
}

/// Helper: enrich subagent child stats matching `_enrich_subagent_child_stats`.
pub(crate) fn enrich_subagent_child_stats(
    conn: &Connection,
    child_ids: &[String],
    now: DateTime<Utc>,
) -> Result<HashMap<String, Map<String, Value>>, StoreError> {
    if child_ids.is_empty() {
        return Ok(HashMap::new());
    }

    struct Entry {
        metadata: Map<String, Value>,
        extra: Map<String, Value>,
        has_usage: bool,
        duration_ms_sum: i64,
        has_duration: bool,
    }

    let mut stats: HashMap<String, Entry> = HashMap::with_capacity(child_ids.len());
    for cid in child_ids {
        stats.insert(
            cid.clone(),
            Entry {
                metadata: Map::new(),
                extra: Map::new(),
                has_usage: false,
                duration_ms_sum: 0,
                has_duration: false,
            },
        );
    }

    let placeholders: String = (0..child_ids.len())
        .map(|i| format!("?{}", i + 1))
        .collect::<Vec<_>>()
        .join(", ");

    // 1. Provider facts: delegation.metadata, step.usage, turn.duration, turn.end
    {
        let sql = format!(
            "SELECT session_id, kind, payload_json, at FROM session_provider_facts \
             WHERE session_id IN ({placeholders}) \
               AND kind IN ('delegation.metadata', 'step.usage', 'turn.duration', 'turn.end', \
                            'turn.pending_background') \
             ORDER BY at ASC, source_position ASC, kind = 'turn.pending_background' ASC, id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(child_ids.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, kind, raw_payload, at) = r.map_err(StoreError::from)?;
            let Some(entry) = stats.get_mut(&sid) else {
                continue;
            };
            let Some(Value::Object(payload)) = raw_payload
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
            else {
                continue;
            };
            if matches!(kind.as_str(), "turn.end" | "turn.duration")
                && payload.contains_key("outcome")
            {
                entry.extra.insert("turn_at".into(), json!(at));
                entry
                    .extra
                    .insert("turn_outcome".into(), payload["outcome"].clone());
                entry.extra.remove("turn_open_work");
            }
            // The seal beside a turn end names what it left running.
            if kind == "turn.pending_background" {
                if let Some(kinds) = payload
                    .get("kinds")
                    .and_then(Value::as_object)
                    .filter(|kinds| !kinds.is_empty())
                {
                    entry
                        .extra
                        .insert("turn_open_work".into(), Value::Object(kinds.clone()));
                }
            }
            if kind == "delegation.metadata" {
                if let Some(native) =
                    non_empty_trimmed(payload.get("provider_session_id").and_then(Value::as_str))
                {
                    entry
                        .extra
                        .insert("provider_session_id".into(), Value::String(native));
                }
                let meta = match payload.get("metadata") {
                    Some(Value::Object(m)) => m,
                    _ => &payload,
                };
                for (k, v) in meta {
                    entry.metadata.insert(k.clone(), v.clone());
                }
                copy_delegation_item_metadata(&mut entry.extra, meta, Some(&entry.metadata));
                if let Some(desc) = meta
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    entry.extra.insert(
                        "description".to_string(),
                        Value::String(desc.chars().take(255).collect()),
                    );
                } else if !entry.extra.contains_key("description") {
                    let fb = meta
                        .get("agent_nickname")
                        .or_else(|| meta.get("subagent_name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(name) = fb {
                        entry.extra.insert(
                            "description".to_string(),
                            Value::String(name.chars().take(255).collect()),
                        );
                    }
                }
                if let Some(fin) = meta.get("finished").and_then(Value::as_bool) {
                    entry.extra.insert("finished".to_string(), Value::Bool(fin));
                }
                let tool_use_id = meta
                    .get("parent_tool_call_id")
                    .or_else(|| meta.get("tool_use_id"))
                    .or_else(|| meta.get("toolUseId"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(tid) = tool_use_id {
                    entry
                        .extra
                        .entry("parent_tool_call_id".to_string())
                        .or_insert_with(|| Value::String(tid.to_string()));
                }
            } else if kind == "step.usage" {
                let Some(raw_out) = payload
                    .get("output_tokens")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                else {
                    continue;
                };
                entry.has_usage = true;
                let output_tokens = raw_out.max(0);
                let context_tokens = if let Some(ctx) = payload
                    .get("context_tokens")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                {
                    ctx.max(0)
                } else {
                    [
                        "input_tokens",
                        "cache_read_input_tokens",
                        "cache_creation_input_tokens",
                    ]
                    .iter()
                    .filter_map(|k| {
                        payload
                            .get(*k)
                            .filter(|v| !v.is_boolean())
                            .and_then(Value::as_i64)
                    })
                    .map(|v| v.max(0))
                    .sum()
                };
                let total_tokens = context_tokens + output_tokens;
                entry
                    .extra
                    .insert("context_tokens".to_string(), Value::from(context_tokens));
                entry
                    .extra
                    .insert("input_tokens".to_string(), Value::from(context_tokens));
                entry
                    .extra
                    .insert("output_tokens".to_string(), Value::from(output_tokens));
                entry
                    .extra
                    .insert("total_tokens".to_string(), Value::from(total_tokens));
                entry
                    .extra
                    .insert("tokens".to_string(), Value::from(total_tokens));
                if let Some(cw) = payload
                    .get("context_window")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                    .filter(|&w| w > 0)
                {
                    entry
                        .extra
                        .insert("context_window".to_string(), Value::from(cw));
                }
                if !entry.extra.contains_key("model") {
                    if let Some(m) = payload
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        entry.extra.insert(
                            "model".to_string(),
                            Value::String(m.chars().take(128).collect()),
                        );
                    }
                }
            } else if kind == "turn.duration" {
                if let Some(dur) = payload
                    .get("duration_ms")
                    .filter(|v| !v.is_boolean())
                    .and_then(Value::as_i64)
                    .filter(|&d| d >= 0)
                {
                    entry.has_duration = true;
                    entry.duration_ms_sum = entry.duration_ms_sum.saturating_add(dur);
                }
            }
        }
    }

    // 2. LiveSessionState activity heads
    {
        let sql = format!(
            "SELECT session_id, activity_kind, activity_raw_kind, activity_tool, \
                    activity_observed_at, activity_valid_until \
             FROM live_session_state \
             WHERE session_id IN ({placeholders}) AND activity_kind IS NOT NULL"
        );
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(child_ids.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, kind, raw_kind, tool, obs_at, valid_until_raw) = r.map_err(StoreError::from)?;
            let Some(entry) = stats.get_mut(&sid) else {
                continue;
            };
            let valid_until = valid_until_raw.as_deref().and_then(parse_sqlite_utc);
            // A transcript ending in a tool call is not a live execution lease.
            // Only a fresh activity head can claim running or waiting.
            if !valid_until.is_some_and(|deadline| deadline > now) {
                continue;
            }
            let (live_status, tool_name, step_label) = extract_activity_head_state(
                None,
                kind.as_deref(),
                raw_kind.as_deref(),
                tool.as_deref(),
                None,
                None,
            );
            if let Some(status) = live_status {
                entry
                    .extra
                    .insert("live_status".to_string(), Value::String(status.to_string()));
                if let Some(dt) = obs_at.as_deref().and_then(parse_sqlite_utc) {
                    entry.extra.insert(
                        "live_observed_at".to_string(),
                        Value::String(format_python_utc_iso(dt)),
                    );
                }
                if let Some(vu) = valid_until {
                    entry.extra.insert(
                        "live_valid_until".to_string(),
                        Value::String(format_python_utc_iso(vu)),
                    );
                }
                if let Some(tn) = tool_name {
                    entry
                        .extra
                        .insert("live_current_tool".to_string(), Value::String(tn));
                } else {
                    entry.extra.remove("live_current_tool");
                }
                if let Some(sl) = step_label {
                    entry
                        .extra
                        .insert("live_step_label".to_string(), Value::String(sl));
                } else {
                    entry.extra.remove("live_step_label");
                }
            }
        }
    }

    let mut out: HashMap<String, Map<String, Value>> = HashMap::with_capacity(stats.len());
    for (sid, entry) in stats {
        let context_tokens = entry.extra.get("context_tokens").and_then(Value::as_i64);
        let model = entry
            .extra
            .get("model")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut context_window = entry.extra.get("context_window").and_then(Value::as_i64);
        if context_window.is_none() && (model.is_some() || context_tokens.is_some()) {
            context_window = infer_context_window(None, model.as_deref(), context_tokens);
        }
        let mut m = Map::new();
        m.insert("metadata".to_string(), Value::Object(entry.metadata));
        for key in [
            "agent_type",
            "description",
            "is_fork",
            "parent_agent_id",
            "parent_tool_call_id",
            "provider_session_id",
            "turn_at",
            "turn_outcome",
            "turn_open_work",
            "spawn_depth",
            "finished",
            "live_status",
            "live_observed_at",
            "live_valid_until",
            "live_current_tool",
            "live_step_label",
        ] {
            m.insert(
                key.to_string(),
                entry.extra.get(key).cloned().unwrap_or(Value::Null),
            );
        }
        m.insert(
            "model".to_string(),
            model.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert(
            "duration_ms".to_string(),
            if entry.has_duration {
                Value::from(entry.duration_ms_sum)
            } else {
                Value::Null
            },
        );
        for key in [
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "tokens",
            "context_tokens",
        ] {
            m.insert(
                key.to_string(),
                if entry.has_usage {
                    entry.extra.get(key).cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
        }
        m.insert(
            "context_window".to_string(),
            context_window.map(Value::from).unwrap_or(Value::Null),
        );
        out.insert(sid, m);
    }
    Ok(out)
}

impl CatalogReadStore {
    /// `session.input.activity.read.v2` — read-only.
    pub fn read_session_activity(
        &self,
        session_id: &str,
        owner_id: Option<i64>,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let observed_iso = format_python_utc_iso(observed_at);
        self.with_snapshot(deadline_mono_ns, |conn| {
            if let Some(oid) = owner_id {
                if !session_explicitly_belongs_to_owner(conn, session_id, oid)? {
                    return Ok(json!({
                        "found": false,
                        "observed_at": observed_iso,
                        "activity_state": Value::Null,
                    }));
                }
            }
            let session = load_live_control_session_row(conn, session_id)?;
            if session.is_none() {
                return Ok(json!({
                    "found": false,
                    "observed_at": observed_iso,
                    "activity_state": Value::Null,
                }));
            }
            let proj = project_session_state_from_conn(conn, session_id, observed_at, true)?;
            let activity_state = proj
                .as_ref()
                .map(|(_, _, p)| Value::String(input_activity_for_projection(p)))
                .unwrap_or(Value::Null);
            Ok(json!({
                "found": true,
                "observed_at": observed_iso,
                "activity_state": activity_state,
            }))
        })
    }

    /// `session.console.turn.current.v2` — read-only.
    pub fn read_current_console_turn(
        &self,
        session_id: &str,
        owner_id: i64,
        include_parked: bool,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            if !session_explicitly_belongs_to_owner(conn, session_id, owner_id)? {
                return Ok(json!({"found": false}));
            }
            let active_turn = load_active_console_turn(conn, session_id)?;

            let observed_at = Utc::now();
            let Some(turn) = active_turn else {
                if !include_parked {
                    return Ok(json!({"found": true, "turn": Value::Null}));
                }
                if let Some((snapshot, _heads, projected)) =
                    project_session_state_from_conn(conn, session_id, observed_at, true)?
                {
                    let primary_thread = snapshot.get("primary_thread");
                    let latest_run = snapshot.get("latest_run");
                    let thread_id = primary_thread
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let run_id = latest_run
                        .and_then(|r| r.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let latest_turn: Option<(String, String)> = conn
                        .query_row(
                            "SELECT id, state FROM live_console_turns \
                             WHERE session_id = ?1 AND thread_id = ?2 AND run_id = ?3 \
                             ORDER BY created_at DESC, id DESC LIMIT 1",
                            params![session_id, thread_id, run_id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    let is_terminal = latest_turn
                        .as_ref()
                        .map(|(_, st)| matches!(st.as_str(), "completed" | "failed" | "cancelled"))
                        .unwrap_or(false);
                    if projected.mode == "console"
                        && projected.disposition.state == "open"
                        && projected
                            .run
                            .as_ref()
                            .map(|r| r.lifecycle == "ended")
                            .unwrap_or(false)
                        && projected.delegation.state == "pending"
                        && projected.delegation.count > 0
                        && latest_run
                            .and_then(|r| r.get("ended_at"))
                            .map(|v| !v.is_null())
                            .unwrap_or(false)
                        && is_terminal
                    {
                        let (lt_id, _) = latest_turn.unwrap();
                        let provider = snapshot
                            .get("catalog")
                            .and_then(|c| c.get("provider"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let device_id = primary_thread
                            .and_then(|t| t.get("device_id"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        return Ok(json!({
                            "found": true,
                            "turn": Value::Null,
                            "parked_invocation": {
                                "turn_id": lt_id,
                                "run_id": run_id,
                                "thread_id": thread_id,
                                "provider": provider,
                                "device_id": device_id,
                            },
                        }));
                    }
                }
                return Ok(json!({"found": true, "turn": Value::Null}));
            };

            let receipt_info: Option<(String, String, Option<String>)> = conn
                .query_row(
                    "SELECT text, client_request_id, error_json FROM live_session_input_receipts \
                     WHERE id = ?1",
                    params![turn.receipt_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let thread_config_row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider_config_json, config_updated_at FROM live_session_threads WHERE id = ?1",
                    params![turn.thread_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let (thread_provider_config, effective_thread_config) = match thread_config_row {
                Some((pconf_raw, config_updated_at_raw)) => {
                    let (eff_model, eff_effort) =
                        crate::store_console_turns::resolve_effective_thread_config(
                            conn,
                            &turn.thread_id,
                            pconf_raw.as_deref(),
                            config_updated_at_raw.as_deref(),
                        )?;
                    (
                        Some(pconf_raw),
                        Some(json!({
                            "model": eff_model,
                            "effort": eff_effort,
                        })),
                    )
                }
                None => (None, None),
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
            let reporting_ids = console_turns_with_reporting_run(conn, &[brief], observed_at)?;
            let resume_session_file = if thread_provider_config.is_some() {
                live_thread_source_path(conn, &turn.thread_id, &turn.provider)?
            } else {
                None
            };
            let (msg, crid, err_code) = match receipt_info {
                Some((text, c, ej)) => (Some(text), Some(c), receipt_error_code(ej.as_deref())),
                None => (None, None, None),
            };
            let dto = live_console_turn_dto(
                &turn,
                msg.as_deref(),
                crid.as_deref(),
                thread_provider_config.flatten().as_deref(),
                resume_session_file.as_deref(),
                err_code.as_deref(),
                observed_at,
                &reporting_ids,
            );
            Ok(json!({
                "found": true,
                "turn": dto,
                "effective_thread_config": effective_thread_config,
            }))
        })
    }

    /// `session.subagents.list.v2` — read-only.
    pub fn list_session_subagents(
        &self,
        session_id: &str,
        owner_id: &str,
        limit: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let child_limit = limit.clamp(1, 500) as usize;
        self.with_snapshot(deadline_mono_ns, |conn| {
            let parent: Option<(String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider, provider_session_id, machine_id FROM sessions \
                     WHERE session_id = ?1 AND owner_id = ?2",
                    params![session_id, owner_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((parent_provider, parent_native, parent_machine_id)) = parent else {
                return Ok(json!({
                    "found": false,
                    "session_id": session_id,
                    "children": [],
                    "child_references": [],
                }));
            };

            // Delegation spawn facts for parent session
            let mut references: Vec<Value> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT kind, source_epoch, source_position, at, payload_json \
                         FROM session_provider_facts \
                         WHERE session_id = ?1 \
                           AND kind = 'delegation.spawn' \
                         ORDER BY at DESC, source_position DESC, id DESC \
                         LIMIT ?2",
                    )
                    .map_err(StoreError::from)?;
                let fact_rows = stmt
                    .query_map(
                        params![session_id, SESSION_READ_DELEGATION_FACT_LIMIT as i64],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, Option<String>>(4)?,
                            ))
                        },
                    )
                    .map_err(StoreError::from)?;
                for fr in fact_rows {
                    let (kind, source_epoch, source_position, at_raw, payload_raw) =
                        fr.map_err(StoreError::from)?;
                    let Some(Value::Object(payload)) =
                        payload_raw.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok())
                    else {
                        continue;
                    };
                    let Some(Value::Array(fact_children)) = payload.get("children") else {
                        continue;
                    };
                    for child in fact_children {
                        let Some(child_obj) = child.as_object() else {
                            continue;
                        };
                        let Some(native_id) = child_obj
                            .get("provider_session_id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let metadata = child_obj
                            .get("metadata")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default();
                        references.push(json!({
                            "session_id": null,
                            "provider_session_id": native_id,
                            "parent_tool_call_id": child_obj.get("parent_tool_call_id").cloned().unwrap_or(Value::Null),
                            "metadata": Value::Object(metadata),
                            "kind": kind,
                            "source_epoch": source_epoch,
                            "source_position": source_position,
                            "at": encode_sqlite_dt(at_raw.as_deref()),
                        }));
                        if references.len() >= SESSION_READ_DELEGATION_FACT_LIMIT {
                            break;
                        }
                    }
                    if references.len() >= SESSION_READ_DELEGATION_FACT_LIMIT {
                        break;
                    }
                }
            }

            // Older Antigravity transcripts can predate the sidecar importer.
            // Recover only the exact conversation the parent explicitly spawned.
            // Never claim a reused native id, a fork or a conflicting parent.
            let mut recovered = Vec::new();
            if parent_provider == "antigravity" && !references.is_empty() {
                let mut lookup = conn.prepare(
                    "SELECT session_id, subagent_parent_session_id IS NULL AND
                            subagent_parent_provider_session_id IS NULL AND origin_kind IS NULL
                     FROM sessions WHERE provider = ?1 AND provider_session_id = ?2
                       AND owner_id = ?3 AND machine_id IS ?4 LIMIT 2"
                ).map_err(StoreError::from)?;
                for reference in &references {
                    let mut matches = lookup.query(params![
                        parent_provider, reference["provider_session_id"].as_str(),
                        owner_id, parent_machine_id
                    ]).map_err(StoreError::from)?;
                    if let Some(row) = matches.next().map_err(StoreError::from)? {
                        let id: String = row.get(0).map_err(StoreError::from)?;
                        if row.get::<_, bool>(1).map_err(StoreError::from)?
                            && id != session_id && matches.next().map_err(StoreError::from)?.is_none()
                        {
                            recovered.push(id);
                        }
                    }
                }
            }

            if matches!(parent_provider.as_str(), "claude" | "opencode") && !references.is_empty() {
                recovered.extend(orphan_workers(conn, session_id, &parent_provider, owner_id,
                    parent_machine_id.as_deref(), &references)?);
            }

            let mut frontier_session_ids: Vec<String> = vec![session_id.to_string()];
            let mut frontier_native_ids: HashSet<String> = HashSet::new();
            if let Some(pn) = non_empty_trimmed(parent_native.as_deref()) {
                frontier_native_ids.insert(pn);
            }
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT a.alias_value FROM live_session_thread_aliases a \
                         JOIN live_session_threads t ON t.id = a.thread_id \
                         WHERE t.session_id = ?1 AND a.alias_kind = 'provider_session_id'",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id], |r| r.get::<_, Option<String>>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    if let Some(a) = non_empty_trimmed(r.map_err(StoreError::from)?.as_deref()) {
                        frontier_native_ids.insert(a);
                    }
                }
            }

            struct ChildRow {
                session_id: String,
                provider: String,
                provider_session_id: Option<String>,
                started_at: Option<String>,
                last_activity_at: Option<String>,
                ended_at: Option<String>,
                user_messages: i64,
                assistant_messages: i64,
                tool_calls: i64,
                summary_title: Option<String>,
                first_user_message_preview: Option<String>,
                last_visible_text_preview: Option<String>,
                subagent_parent_session_id: Option<String>,
                subagent_parent_tool_call_id: Option<String>,
                subagent_run_id: Option<String>,
                parent_native: Option<String>,
                origin_kind: Option<String>,
            }

            let mut visited_ids: HashSet<String> = HashSet::new();
            visited_ids.insert(session_id.to_string());
            let mut rows: Vec<ChildRow> = Vec::new();

            let mut direct_ids = HashSet::new();
            for depth in 0..8 {
                if (frontier_session_ids.is_empty() && frontier_native_ids.is_empty())
                    || rows.len() >= child_limit
                {
                    break;
                }
                let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();
                let mut next_idx = 1usize;
                let mut parent_clauses: Vec<String> = Vec::new();
                if !frontier_session_ids.is_empty() {
                    let ph: Vec<String> = frontier_session_ids
                        .iter()
                        .map(|s| {
                            sql_params.push(rusqlite::types::Value::Text(s.clone()));
                            let p = format!("?{next_idx}");
                            next_idx += 1;
                            p
                        })
                        .collect();
                    parent_clauses.push(format!("subagent_parent_session_id IN ({})", ph.join(", ")));
                }
                if !frontier_native_ids.is_empty() {
                    let mut sorted_natives: Vec<String> =
                        frontier_native_ids.iter().cloned().collect();
                    sorted_natives.sort();
                    let ph: Vec<String> = sorted_natives
                        .iter()
                        .map(|s| {
                            sql_params.push(rusqlite::types::Value::Text(s.clone()));
                            let p = format!("?{next_idx}");
                            next_idx += 1;
                            p
                        })
                        .collect();
                    parent_clauses.push(format!(
                        "(subagent_parent_session_id IS NULL AND subagent_parent_provider_session_id IN ({}))",
                        ph.join(", ")
                    ));
                }

                let recovery = if depth == 0 && !recovered.is_empty() {
                    let params = recovered.iter().map(|id| {
                        sql_params.push(rusqlite::types::Value::Text(id.clone()));
                        next_idx += 1;
                        format!("?{}", next_idx - 1)
                    }).collect::<Vec<_>>();
                    format!("OR session_id IN ({})", params.join(", "))
                } else {
                    String::new()
                };
                let owner_p = format!("?{next_idx}");
                next_idx += 1;
                sql_params.push(rusqlite::types::Value::Text(owner_id.to_string()));

                let machine_clause = if let Some(ref mid) = parent_machine_id {
                    let p = format!("?{next_idx}");
                    next_idx += 1;
                    sql_params.push(rusqlite::types::Value::Text(mid.clone()));
                    format!("machine_id = {p}")
                } else {
                    "machine_id IS NULL".to_string()
                };

                let prov_p = format!("?{next_idx}");
                next_idx += 1;
                sql_params.push(rusqlite::types::Value::Text(parent_provider.clone()));

                let mut sorted_visited: Vec<String> = visited_ids.iter().cloned().collect();
                sorted_visited.sort();
                let vis_ph: Vec<String> = sorted_visited
                    .iter()
                    .map(|s| {
                        sql_params.push(rusqlite::types::Value::Text(s.clone()));
                        let p = format!("?{next_idx}");
                        next_idx += 1;
                        p
                    })
                    .collect();

                let rem_limit = (child_limit - rows.len()) as i64;
                let lim_p = format!("?{next_idx}");
                sql_params.push(rusqlite::types::Value::Integer(rem_limit));

                let sql = format!(
                    "SELECT session_id, provider, provider_session_id, started_at, \
                            last_activity_at, ended_at, COALESCE(user_messages, 0), \
                            COALESCE(assistant_messages, 0), COALESCE(tool_calls, 0), \
                            summary_title, first_user_message_preview, \
                            last_visible_text_preview, subagent_parent_session_id, \
                            subagent_parent_tool_call_id, subagent_run_id, origin_kind, subagent_parent_provider_session_id \
                     FROM sessions \
                     WHERE ((({parent_match}) \
                       AND ( \
                           is_subagent = 1 OR EXISTS ( \
                               SELECT 1 FROM live_session_threads t \
                               WHERE t.session_id = sessions.session_id \
                                 AND t.is_primary = 1 AND t.branch_kind = 'subagent' \
                           ) \
                       ) \
                       ) {recovery}) AND owner_id = {owner_p} \
                       AND {machine_clause} \
                       AND (provider = {prov_p} OR subagent_run_id IS NOT NULL OR origin_kind = 'hatch_automation') \
                       AND session_id NOT IN ({vis}) \
                     ORDER BY started_at DESC, session_id ASC \
                     LIMIT {lim_p}",
                    parent_match = parent_clauses.join(" OR "),
                    vis = vis_ph.join(", "),
                );

                let mut hop_rows: Vec<ChildRow> = Vec::new();
                {
                    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                    let mapped = stmt
                        .query_map(params_from_iter(sql_params.iter()), |r| {
                            Ok(ChildRow {
                                session_id: r.get(0)?,
                                provider: r.get(1)?,
                                provider_session_id: r.get(2)?,
                                started_at: r.get(3)?,
                                last_activity_at: r.get(4)?,
                                ended_at: r.get(5)?,
                                user_messages: r.get(6)?,
                                assistant_messages: r.get(7)?,
                                tool_calls: r.get(8)?,
                                summary_title: r.get(9)?,
                                first_user_message_preview: r.get(10)?,
                                last_visible_text_preview: r.get(11)?,
                                subagent_parent_session_id: r.get(12)?,
                                subagent_parent_tool_call_id: r.get(13)?,
                                subagent_run_id: r.get(14)?,
                                origin_kind: r.get(15)?,
                                parent_native: r.get(16)?,
                            })
                        })
                        .map_err(StoreError::from)?;
                    for hr in mapped {
                        hop_rows.push(hr.map_err(StoreError::from)?);
                    }
                }
                if hop_rows.is_empty() {
                    break;
                }
                let mut next_session_ids: Vec<String> = Vec::new();
                let mut next_native_ids: HashSet<String> = HashSet::new();
                for row in hop_rows {
                    if !visited_ids.insert(row.session_id.clone()) {
                        continue;
                    }
                    if depth == 0 {
                        direct_ids.insert(row.session_id.clone());
                    }
                    next_session_ids.push(row.session_id.clone());
                    if let Some(cn) = non_empty_trimmed(row.provider_session_id.as_deref()) {
                        next_native_ids.insert(cn);
                    }
                    rows.push(row);
                }
                if !next_session_ids.is_empty() {
                    let ph: String = (0..next_session_ids.len())
                        .map(|i| format!("?{}", i + 1))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let alias_sql = format!(
                        "SELECT a.alias_value FROM live_session_thread_aliases a \
                         JOIN live_session_threads t ON t.id = a.thread_id \
                         WHERE t.session_id IN ({ph}) AND a.alias_kind = 'provider_session_id'"
                    );
                    let mut stmt = conn.prepare(&alias_sql).map_err(StoreError::from)?;
                    let alias_rows = stmt
                        .query_map(params_from_iter(next_session_ids.iter()), |r| {
                            r.get::<_, Option<String>>(0)
                        })
                        .map_err(StoreError::from)?;
                    for ar in alias_rows {
                        if let Some(cl) = non_empty_trimmed(ar.map_err(StoreError::from)?.as_deref())
                        {
                            next_native_ids.insert(cl);
                        }
                    }
                }
                frontier_session_ids = next_session_ids;
                frontier_native_ids = next_native_ids;
            }

            let child_ids: Vec<String> = rows.iter().map(|r| r.session_id.clone()).collect();
            let mut alias_map: BTreeMap<String, String> = BTreeMap::new();
            let mut native_to_child_session_id: HashMap<String, Option<String>> = HashMap::new();
            let mut remember_alias = |key: String, cid: &String| {
                native_to_child_session_id.entry(key).and_modify(|prior| {
                    if prior.as_ref() != Some(cid) {
                        *prior = None;
                    }
                }).or_insert_with(|| Some(cid.clone()));
            };
            for row in &rows {
                if let Some(ref psid) = row.provider_session_id {
                    if !psid.is_empty() {
                        alias_map.insert(row.session_id.clone(), psid.clone());
                    }
                }
                for v in subagent_native_variants(row.provider_session_id.as_deref()) {
                    remember_alias(v, &row.session_id);
                }
            }
            if !child_ids.is_empty() {
                let ph: String = (0..child_ids.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let sql = format!(
                    "SELECT t.session_id, a.alias_value FROM live_session_thread_aliases a \
                     JOIN live_session_threads t ON t.id = a.thread_id \
                     WHERE t.session_id IN ({ph}) AND a.alias_kind = 'provider_session_id'"
                );
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let alias_rows = stmt
                    .query_map(params_from_iter(child_ids.iter()), |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(StoreError::from)?;
                for ar in alias_rows {
                    let (cid, val) = ar.map_err(StoreError::from)?;
                    alias_map.entry(cid.clone()).or_insert_with(|| val.clone());
                    for v in subagent_native_variants(Some(&val)) {
                        remember_alias(v, &cid);
                    }
                }
            }

            let enriched_by_child = enrich_subagent_child_stats(conn, &child_ids, Utc::now())?;

            // Earlier imports may carry the worker id only on the child's
            // delegation.metadata fact. Its own session is the scope.
            for (cid, extra) in &enriched_by_child {
                if let Some(native) = extra["provider_session_id"].as_str() {
                    alias_map.entry(cid.clone()).or_insert_with(|| native.to_string());
                    for variant in subagent_native_variants(Some(native)) {
                        remember_alias(variant, cid);
                    }
                }
            }
            // One swarm call can spawn multiple workers even while only one
            // has a transcript. A call alone identifies a worker only 1:1.
            let mut calls = HashMap::<String, HashSet<String>>::new();
            for reference in &references {
                if let (Some(call), Some(native)) = (reference["parent_tool_call_id"].as_str(), reference["provider_session_id"].as_str()) {
                    calls.entry(call.into()).or_default().insert(native.into());
                }
            }
            let mut children_by_tool_call: HashMap<String, Vec<String>> = HashMap::new();
            for row in &rows {
                if row.provider != parent_provider || row.origin_kind.as_deref() == Some("hatch_automation") {
                    direct_ids.remove(&row.session_id);
                }
                if !direct_ids.contains(&row.session_id) {
                    continue;
                }
                if let Some(tcid) = non_empty_trimmed(row.subagent_parent_tool_call_id.as_deref()) {
                    children_by_tool_call
                        .entry(tcid)
                        .or_default()
                        .push(row.session_id.clone());
                }
            }

            // Resolve parent evidence against direct children only. Descendants can
            // reuse the same call IDs in their own transcripts.
            let mut spawn_by_child = HashMap::new();
            for reference in &mut references {
                let native = reference["provider_session_id"].as_str().unwrap_or_default();
                let call = reference["parent_tool_call_id"].as_str();
                let candidates = native_to_child_session_id.get(native);
                let resolved = match candidates {
                    Some(Some(cid)) if direct_ids.contains(cid) => Some(cid),
                    Some(_) => None,
                    None => call.filter(|id| calls.get(*id).is_some_and(|ids| ids.len() == 1))
                        .and_then(|id| children_by_tool_call.get(id))
                        .filter(|ids| ids.len() == 1)
                        .map(|ids| &ids[0])
                        .filter(|cid| alias_map.get(*cid).is_none_or(|value| value == *cid)),
                };
                if let Some(cid) = resolved {
                    reference["session_id"] = json!(cid);
                    spawn_by_child.entry(cid).or_insert(&*reference);
                }
            }

            let providers = rows.iter().map(|r| (r.session_id.as_str(),r.provider.as_str()))
                .chain(std::iter::once((session_id,parent_provider.as_str()))).collect::<HashMap<_,_>>();
            let mut outcomes = HashMap::new();

            let meta_str = |meta: &Map<String, Value>, key: &str| -> Option<String> {
                meta.get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            };

            let mut children: Vec<Value> = Vec::with_capacity(rows.len());
            for row in &rows {
                let cid = &row.session_id;
                let spawn = spawn_by_child.get(cid);
                let extra = enriched_by_child.get(cid);
                let mut merged_metadata = spawn
                    .and_then(|r| r["metadata"].as_object()).cloned().unwrap_or_default();
                if let Some(Value::Object(cm)) = extra.and_then(|e| e.get("metadata")) {
                    for (k, v) in cm {
                        merged_metadata.insert(k.clone(), v.clone());
                    }
                }
                let parent_agent_id = extra
                    .and_then(|e| e.get("parent_agent_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        meta_str(&merged_metadata, "parent_agent_id")
                            .or_else(|| meta_str(&merged_metadata, "parentAgentId"))
                    });
                let mut resolved_parent_session_id = row
                    .subagent_parent_session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(session_id)
                    .to_string();
                let native_parent = parent_agent_id.as_ref().or_else(|| {
                    row.parent_native.as_ref().filter(|_| row.subagent_parent_session_id.is_none())
                });
                if let Some(paid) = native_parent.filter(|_| resolved_parent_session_id == session_id) {
                    for v in subagent_native_variants(Some(paid.as_str())) {
                        if let Some(Some(cand)) = native_to_child_session_id.get(&v) {
                            if cand != cid {
                                resolved_parent_session_id = cand.clone();
                                break;
                            }
                        }
                    }
                }
                let mut duration_ms = extra.and_then(|e| e.get("duration_ms")).and_then(Value::as_i64);
                if duration_ms.is_none() {
                    if let (Some(st), Some(en)) = (
                        row.started_at.as_deref().and_then(parse_sqlite_utc),
                        row.ended_at.as_deref().and_then(parse_sqlite_utc),
                    ) {
                        let delta_ms = (en - st).num_milliseconds();
                        if delta_ms >= 0 {
                            duration_ms = Some(delta_ms);
                        }
                    }
                }
                let mut agent_type = extra
                    .and_then(|e| e.get("agent_type"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| meta_str(&merged_metadata, "agent_type"));
                if agent_type.is_none() {
                    agent_type = meta_str(&merged_metadata, "role")
                        .or_else(|| meta_str(&merged_metadata, "agent_role"))
                        .or_else(|| meta_str(&merged_metadata, "subagent_type"));
                }
                let mut description = extra
                    .and_then(|e| e.get("description"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| meta_str(&merged_metadata, "description"));
                if description.is_none() {
                    description = meta_str(&merged_metadata, "name")
                        .or_else(|| meta_str(&merged_metadata, "agent_nickname"));
                }
                let description = worker_name(&merged_metadata, description);
                let model = extra
                    .and_then(|e| e.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| meta_str(&merged_metadata, "model"))
                    .or_else(|| meta_str(merged_metadata.get("model")?.as_object()?, "modelID"));
                let title = description
                    .clone()
                    .or_else(|| row.summary_title.clone());
                let extra_val = |k: &str| -> Value {
                    extra.and_then(|e| e.get(k)).cloned().unwrap_or(Value::Null)
                };
                let call = row.subagent_parent_tool_call_id.clone()
                    .or_else(|| non_empty_trimmed(extra_val("parent_tool_call_id").as_str()))
                    .or_else(|| spawn.and_then(|r| non_empty_trimmed(r["parent_tool_call_id"].as_str())));
                let mut finished = extra_val("finished");
                let mut status = extra_val("live_status");
                if let Some(origin) = &row.origin_kind {
                    merged_metadata.insert("origin_kind".into(), json!(origin));
                }
                let worker_id = spawn.and_then(|r| r["provider_session_id"].as_str())
                    .or_else(|| alias_map.get(cid).map(String::as_str));
                let hatch = row.origin_kind.as_deref() == Some("hatch_automation");
                let parent_id = resolved_parent_session_id.as_str();
                let mut parent_observation = None;
                // Never apply a root notice to a nested child or a Hatch run.
                if !hatch && providers.get(parent_id).copied() == Some(row.provider.as_str()) {
                    if let Some(id) = worker_id.filter(|id| native_to_child_session_id.get(*id).is_none_or(|v| v.as_ref() == Some(cid))) {
                        if !outcomes.contains_key(parent_id) {
                            outcomes.insert(parent_id.to_string(), worker_outcomes(conn, parent_id, &row.provider)?);
                        }
                        parent_observation = outcomes[parent_id].get(id).copied();
                    }
                }
                let open_work = worker_open_work(&row.provider, extra);
                if let Some(kinds) = open_work.filter(|_| {
                    // Anything written since says the wait is over.
                    let at = |raw: Option<&str>| raw.and_then(parse_sqlite_utc);
                    at(extra_val("turn_at").as_str()) >= at(row.last_activity_at.as_deref())
                }) {
                    merged_metadata.insert("waiting_on".into(), kinds.clone());
                }
                // The engine reads one batch at a time, and cannot tell an answer
                // from "Waiting for task-31" when the task started before it.
                if open_work.is_some() {
                    finished = Value::Null;
                }
                let outcome = worker_result(parent_observation, spawn.copied(), extra, hatch, open_work.is_some(),
                    row.started_at.as_deref(),row.last_activity_at.as_deref());
                if let Some((at, terminal)) = outcome {
                    finished = Value::Bool(true);
                    merged_metadata.insert("finished_at".into(),json!(format_python_utc_iso(at)));
                    status = if terminal == "completed" { Value::Null } else { json!(terminal) };
                } else if !status.is_null() {
                    finished = Value::Bool(false);
                    for key in ["live_current_tool", "live_step_label", "live_observed_at", "live_valid_until"] {
                        let value = extra_val(key);
                        if !value.is_null() {
                            merged_metadata.insert(key.into(), value);
                        }
                    }
                }
                children.push(json!({
                    "session_id": cid,
                    "provider": row.provider,
                    "provider_session_id": worker_id,
                    "parent_session_id": resolved_parent_session_id,
                    "parent_tool_call_id": call,
                    "parent_agent_id": parent_agent_id,
                    "run_id": row.subagent_run_id,
                    "agent_type": agent_type,
                    "description": description,
                    "model": model,
                    "is_fork": extra_val("is_fork"),
                    "spawn_depth": extra_val("spawn_depth"),
                    "finished": finished,
                    "live_status": status,
                    "duration_ms": duration_ms,
                    "input_tokens": extra_val("input_tokens"),
                    "output_tokens": extra_val("output_tokens"),
                    "total_tokens": extra_val("total_tokens"),
                    "context_tokens": extra_val("context_tokens"),
                    "context_window": extra_val("context_window"),
                    "started_at": encode_sqlite_dt(row.started_at.as_deref()),
                    "last_activity_at": encode_sqlite_dt(row.last_activity_at.as_deref()),
                    "ended_at": encode_sqlite_dt(row.ended_at.as_deref()),
                    "user_messages": row.user_messages,
                    "assistant_messages": row.assistant_messages,
                    "tool_calls": row.tool_calls,
                    "title": title,
                    "first_user_message_preview": row.first_user_message_preview,
                    "last_visible_text_preview": row.last_visible_text_preview,
                    "metadata": Value::Object(merged_metadata),
                }));
            }

            Ok(json!({
                "found": true,
                "session_id": session_id,
                "children": children,
                "child_references": references,
            }))
        })
    }
}

impl CatalogWriteStore {
    /// `session.input.claim.v2` — writer.
    pub fn claim_queued_input(
        &self,
        session_id: &str,
        delivery_request_id: &str,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let observed_at = Utc::now();
            conn.execute_batch("SAVEPOINT sp_claim_input")
                .map_err(StoreError::from)?;
            let rollback_and_return = |conn: &Connection, payload: Value| -> Result<Value, StoreError> {
                conn.execute_batch("ROLLBACK TO sp_claim_input; RELEASE sp_claim_input;")
                    .map_err(StoreError::from)?;
                Ok(payload)
            };

            let session = load_live_control_session_row(conn, session_id)?;
            let proj = if session.is_some() {
                project_session_state_from_conn(conn, session_id, observed_at, true)?
            } else {
                None
            };
            let activity_state = proj
                .as_ref()
                .map(|(_, _, p)| input_activity_for_projection(p));

            // While a live turn is actively running, keep queued inputs alive
            // instead of expiring them at MAX_DELIVERY_AGE; still sweep wedged
            // delivering receipts (note: Python's sweep/extend commit their own
            // savepoint, then outer orm.rollback() rolls back only uncommitted
            // changes). So we release sp_claim_input after sweep+extend so those
            // updates persist just like Python's db.commit() inside extend/sweep.
            if is_steerable_activity_state(activity_state.as_deref()) {
                let _ = fail_stale_delivering_receipts(conn, Some(session_id), -1, observed_at)?;
                let _ = extend_active_turn_receipts_for_session(conn, session_id, observed_at)?;
                conn.execute_batch("RELEASE sp_claim_input")
                    .map_err(StoreError::from)?;
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claimed": false,
                    "reason": "activity_not_drainable",
                    "commit_seq": cseq.to_string(),
                }));
            }

            let _ = expire_stale_receipts_for_session(conn, session_id, observed_at)?;
            // Persist expiry/sweep mutations before early-return checks (Python
            // calls db.commit() inside expire_stale_live_receipts / sweep).
            conn.execute_batch("RELEASE sp_claim_input; SAVEPOINT sp_claim_input;")
                .map_err(StoreError::from)?;

            let replay_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND delivery_request_id = ?2 AND status = 'delivering' \
                     LIMIT 1",
                    params![session_id, delivery_request_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;

            let obs_ts = format_sqlite_naive_utc(observed_at);
            let cutoff_ts =
                format_sqlite_naive_utc(observed_at - Duration::seconds(MAX_DELIVERY_AGE_SECS));

            if replay_id.is_none() {
                let fresh_id: Option<String> = conn
                    .query_row(
                        "SELECT id FROM live_session_input_receipts \
                         WHERE session_id = ?1 AND status = 'queued' \
                           AND id NOT IN ( \
                               SELECT receipt_id FROM live_console_turns \
                               WHERE session_id = ?1 AND state = 'queued' AND receipt_id IS NOT NULL \
                                 AND thread_id IN ( \
                                     SELECT thread_id FROM live_console_turns \
                                     WHERE session_id = ?1 AND state IN ('starting', 'active', 'draining') \
                                 ) \
                           ) \
                           AND ( \
                               (expires_at IS NOT NULL AND expires_at >= ?2) \
                               OR (expires_at IS NULL AND created_at >= ?3) \
                           ) \
                         LIMIT 1",
                        params![session_id, obs_ts, cutoff_ts],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if fresh_id.is_none() {
                    let cseq = Self::current_commit_seq(conn)?;
                    return rollback_and_return(
                        conn,
                        json!({
                            "claimed": false,
                            "reason": "queue_empty",
                            "commit_seq": cseq.to_string(),
                        }),
                    );
                }
            }

            let Some(session_row) = session else {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "session_not_found",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            };
            let Some((_, _, projected)) = proj else {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "activity_not_drainable",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            };
            if !is_turn_start_dispatchable_activity_state(activity_state.as_deref()) {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "activity_not_drainable",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            }
            let send_available = projected
                .control
                .as_ref()
                .map(|c| c.actions.send_input.state == "available")
                .unwrap_or(false);
            if !send_available {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "control_unavailable",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            }

            if let Some(rid) = replay_id {
                let receipt_dto = crate::store_inputs::load_claimed_input(conn, &rid, &obs_ts)?;
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": true,
                        "exact_replay": true,
                        "session": live_control_session_to_json(&session_row),
                        "receipt": receipt_dto,
                        "commit_seq": cseq.to_string(),
                    }),
                );
            }

            let candidate_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND status = 'queued' \
                       AND id NOT IN ( \
                           SELECT receipt_id FROM live_console_turns \
                           WHERE session_id = ?1 AND state = 'queued' AND receipt_id IS NOT NULL \
                             AND thread_id IN ( \
                                 SELECT thread_id FROM live_console_turns \
                                 WHERE session_id = ?1 AND state IN ('starting', 'active', 'draining') \
                             ) \
                       ) \
                       AND ( \
                           (expires_at IS NOT NULL AND expires_at >= ?2) \
                           OR (expires_at IS NULL AND created_at >= ?3) \
                       ) \
                     ORDER BY created_at ASC, id ASC LIMIT 1",
                    params![session_id, obs_ts, cutoff_ts],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some(cid) = candidate_id else {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "queue_empty",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            };
            let claim_ts = format_sqlite_naive_utc(Utc::now());
            let updated = conn
                .execute(
                    "UPDATE live_session_input_receipts \
                     SET status = 'delivering', delivery_request_id = ?1, updated_at = ?2 \
                     WHERE id = ?3 AND status = 'queued'",
                    params![delivery_request_id, claim_ts, cid],
                )
                .map_err(StoreError::from)?;
            if updated == 0 {
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "claimed": false,
                        "reason": "queue_empty",
                        "commit_seq": cseq.to_string(),
                    }),
                );
            }
            let receipt_dto = crate::store_inputs::load_claimed_input(conn, &cid, &obs_ts)?;
            conn.execute_batch("RELEASE sp_claim_input")
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "claimed": true,
                "exact_replay": false,
                "session": live_control_session_to_json(&session_row),
                "receipt": receipt_dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `session.launch.local.resume.v2` — writer.
    ///
    /// One provider-neutral transaction for every provider's Resume, keyed by a
    /// client `resume_attempt_id` scoped to `(session_id, thread_id)`: one
    /// winner, a replay of the same id gets the winner's run, and a different
    /// attempt against a live run is refused. Providers add only contract
    /// validation and the native selector, never a second resume framework.
    /// Resume keeps `(session_id, thread_id)` and creates a new run and
    /// connection; earlier runs and their terminal evidence stay immutable.
    /// Unclaimed queued input stays queued: Resume must not claim it.
    pub fn resume_local_launch(&self, resume: &Map<String, Value>) -> Result<Value, StoreError> {
        let session_id = resume
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let attempt_id = resume
            .get("resume_attempt_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let provider = resume
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let provider_thread_id = resume
            .get("provider_thread_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let device_id = resume
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let cwd = resume
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let owner_id = resume
            .get("owner_id")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let incoming_actor = non_empty_trimmed(resume.get("launch_actor").and_then(Value::as_str));
        let incoming_surface =
            non_empty_trimmed(resume.get("launch_surface").and_then(Value::as_str));
        let incoming_origin = non_empty_trimmed(resume.get("origin_kind").and_then(Value::as_str));
        let observed_at = resume
            .get("started_at")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc)
            .unwrap_or_else(Utc::now);
        let expires_at = resume
            .get("expires_at")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc)
            .unwrap_or_else(|| observed_at + Duration::seconds(60));

        let run_id = managed_local_resume_run_id(&session_id, &attempt_id);
        let command_id = format!("managed-resume-{attempt_id}");

        self.with_write_tx(|conn| {
            conn.execute_batch("SAVEPOINT sp_resume_launch")
                .map_err(StoreError::from)?;
            let rollback_and_return =
                |conn: &Connection, payload: Value| -> Result<Value, StoreError> {
                    conn.execute_batch("ROLLBACK TO sp_resume_launch; RELEASE sp_resume_launch;")
                        .map_err(StoreError::from)?;
                    Ok(payload)
                };

            // 1. Idempotency check
            let existing: Option<(i64, Option<String>, Option<String>, String, Option<String>, Option<i64>)> = conn
                .query_row(
                    "SELECT id, thread_id, run_id, provider, host_id, owner_id \
                     FROM live_session_launch_attempts \
                     WHERE session_id = ?1 AND client_request_id = ?2",
                    params![session_id, attempt_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((ex_id, ex_thread_id, ex_run_id, ex_provider, ex_host_id, ex_owner_id)) =
                existing
            {
                let ex_run_cwd: Option<Option<String>> = conn
                    .query_row(
                        "SELECT cwd FROM live_session_runs WHERE id = ?1",
                        params![run_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let ex_alias: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM live_session_thread_aliases \
                         WHERE thread_id = ?1 AND provider = ?2 \
                           AND alias_kind = 'provider_session_id' AND alias_value = ?3 \
                         LIMIT 1",
                        params![
                            ex_thread_id.as_deref().unwrap_or(""),
                            provider,
                            provider_thread_id
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let exact = ex_run_id.as_deref().unwrap_or("") == run_id
                    && ex_provider == provider
                    && ex_host_id.as_deref().unwrap_or("") == device_id
                    && ex_owner_id.unwrap_or(0) == owner_id
                    && ex_run_cwd
                        .as_ref()
                        .map(|c| c.as_deref().unwrap_or("") == cwd)
                        .unwrap_or(false)
                    && ex_alias.is_some();
                let launch_json = if exact {
                    launch_attempt_to_result_json(conn, ex_id)?
                } else {
                    None
                };
                let cseq = Self::current_commit_seq(conn)?;
                return rollback_and_return(
                    conn,
                    json!({
                        "created": false,
                        "exact_replay": exact,
                        "conflict": if exact { Value::Null } else { Value::String("resume attempt identity was reused with different attributes".to_string()) },
                        "run_id": run_id,
                        "provider_session_id": provider_thread_id,
                        "launch": launch_json,
                        "commit_seq": cseq.to_string(),
                    }),
                );
            }

            // 2. Load catalog + original attempt
            let catalog_row: Option<(
                String,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = conn
                .query_row(
                    "SELECT provider, device_id, cwd, project, environment, primary_thread_id, \
                            origin_kind, launch_actor, launch_surface, last_console_result_at, \
                            done_at \
                     FROM live_session_catalog WHERE session_id = ?1",
                    params![session_id],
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
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;
            let original_owner_id: Option<Option<i64>> = conn
                .query_row(
                    "SELECT owner_id FROM live_session_launch_attempts \
                     WHERE session_id = ?1 ORDER BY id ASC LIMIT 1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((
                cat_provider,
                cat_device_id,
                cat_cwd,
                cat_project,
                cat_env,
                cat_primary_thread_id,
                cat_origin_kind,
                cat_launch_actor,
                cat_launch_surface,
                cat_last_console_result_at,
                cat_done_at,
            )) = catalog_row
            else {
                return rollback_and_return(
                    conn,
                    json!({"conflict": "managed session is not present in the live catalog"}),
                );
            };
            let Some(orig_owner_opt) = original_owner_id else {
                return rollback_and_return(
                    conn,
                    json!({"conflict": "managed session is not present in the live catalog"}),
                );
            };
            let Some(thread_id) = cat_primary_thread_id.filter(|s| !s.is_empty()) else {
                return rollback_and_return(
                    conn,
                    json!({"conflict": "managed session is not present in the live catalog"}),
                );
            };

            if let Some(ref ia) = incoming_actor {
                if cat_launch_actor.is_some() && cat_launch_actor.as_deref() != Some(ia.as_str()) {
                    return rollback_and_return(
                        conn,
                        json!({"conflict": "managed resume launch actor conflicts with retained provenance"}),
                    );
                }
            }
            if let Some(ref isurf) = incoming_surface {
                if cat_launch_surface.is_some()
                    && cat_launch_surface.as_deref() != Some(isurf.as_str())
                {
                    return rollback_and_return(
                        conn,
                        json!({"conflict": "managed resume launch surface conflicts with retained provenance"}),
                    );
                }
            }
            let identity_matches = cat_provider == provider
                && cat_device_id.as_deref().unwrap_or("") == device_id
                && cat_cwd.as_deref().unwrap_or("") == cwd
                && orig_owner_opt.unwrap_or(0) == owner_id;
            if !identity_matches {
                return rollback_and_return(
                    conn,
                    json!({"conflict": "managed resume contract does not match the retained session"}),
                );
            }

            let provider_alias: Option<i64> = conn
                .query_row(
                    "SELECT id FROM live_session_thread_aliases \
                     WHERE thread_id = ?1 AND provider = ?2 \
                       AND alias_kind = 'provider_session_id' AND alias_value = ?3 \
                     LIMIT 1",
                    params![thread_id, provider, provider_thread_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if provider_alias.is_none() {
                return rollback_and_return(
                    conn,
                    json!({"conflict": "provider thread does not match the session primary thread"}),
                );
            }

            // Fill missing provenance & recompute visibility
            let eff_actor = cat_launch_actor.clone().or(incoming_actor);
            let eff_surface = cat_launch_surface.clone().or(incoming_surface);
            let eff_origin = cat_origin_kind.clone().or(incoming_origin);

            let storage_info: Option<(Option<String>, Option<String>, i64)> = conn
                .query_row(
                    "SELECT cwd, machine_id, COALESCE(is_subagent, 0) FROM sessions WHERE session_id = ?1",
                    params![session_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let thread_branch_kind: Option<Option<String>> = conn
                .query_row(
                    "SELECT branch_kind FROM live_session_threads WHERE id = ?1",
                    params![thread_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let eff_cwd = storage_info
                .as_ref()
                .and_then(|(c, _, _)| c.clone())
                .or(cat_cwd.clone());
            let eff_machine = storage_info
                .as_ref()
                .and_then(|(_, m, _)| m.clone())
                .or(cat_device_id.clone());
            let is_subagent = storage_info.as_ref().map(|(_, _, s)| *s != 0).unwrap_or(false);
            let primary_is_worker = thread_branch_kind
                .as_ref()
                .and_then(|o| o.as_deref())
                == Some("subagent");

            let policy_hidden = evaluate_origin_visibility(&SessionVisibilityFacts {
                provider: Some(cat_provider.clone()),
                project: cat_project.clone(),
                environment: cat_env.clone(),
                origin_kind: eff_origin.clone(),
                launch_actor: eff_actor.clone(),
                launch_surface: eff_surface.clone(),
                cwd: eff_cwd.clone(),
                machine_id: eff_machine.clone(),
                primary_thread_is_worker_only: primary_is_worker,
                is_subagent,
            })
            .system_hidden;
            let hidden_int: i64 = if policy_hidden { 1 } else { 0 };
            let obs_ts = format_sqlite_naive_utc(observed_at);

            conn.execute(
                "UPDATE live_session_catalog \
                 SET launch_actor = ?1, launch_surface = ?2, origin_kind = ?3, \
                     hidden_from_default_timeline = ?4 \
                 WHERE session_id = ?5",
                params![eff_actor, eff_surface, eff_origin, hidden_int, session_id],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "UPDATE live_timeline_cards \
                 SET launch_actor = COALESCE(launch_actor, ?1), \
                     launch_surface = COALESCE(launch_surface, ?2), \
                     hidden_from_default_timeline = ?3, updated_at = ?4 \
                 WHERE session_id = ?5",
                params![eff_actor, eff_surface, hidden_int, obs_ts, session_id],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "UPDATE live_session_threads \
                 SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                 WHERE id = ?3",
                params![hidden_int, obs_ts, thread_id],
            )
            .map_err(StoreError::from)?;

            // 3. Check Console turn ownership before open runs
            let mut nonterminal_turns: Vec<(TurnBrief, Option<String>)> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, thread_id, run_id, state, updated_at, terminal_at, receipt_id \
                         FROM live_console_turns \
                         WHERE thread_id = ?1 AND state IN ('queued', 'starting', 'active', 'draining') \
                         ORDER BY created_at ASC, id ASC",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![thread_id], |r| {
                        let upd: Option<String> = r.get(4)?;
                        let term: Option<String> = r.get(5)?;
                        Ok((
                            TurnBrief {
                                id: r.get(0)?,
                                thread_id: r.get(1)?,
                                run_id: r.get(2)?,
                                state: r.get(3)?,
                                updated_at: upd.as_deref().and_then(parse_sqlite_utc),
                                terminal_at: term.as_deref().and_then(parse_sqlite_utc),
                                started_at: None,
                                transcript_started_at: None,
                            },
                            r.get::<_, Option<String>>(6)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    nonterminal_turns.push(r.map_err(StoreError::from)?);
                }
            }
            if !nonterminal_turns.is_empty() {
                let briefs: Vec<TurnBrief> =
                    nonterminal_turns.iter().map(|(b, _)| b.clone()).collect();
                let reporting_ids = console_turns_with_reporting_run(conn, &briefs, observed_at)?;
                let has_fresh = briefs
                    .iter()
                    .any(|b| console_turn_state_is_fresh(b, observed_at, &reporting_ids));
                if has_fresh {
                    return rollback_and_return(conn, json!({"conflict": "console_turn_active"}));
                }
                for (brief, receipt_id) in &nonterminal_turns {
                    conn.execute(
                        "UPDATE live_console_turns \
                         SET state = 'failed', terminal_at = ?1, updated_at = ?1, \
                             error = 'superseded_by_helm_resume' \
                         WHERE id = ?2",
                        params![obs_ts, brief.id],
                    )
                    .map_err(StoreError::from)?;
                    if let Some(ref rid) = receipt_id {
                        conn.execute(
                            "UPDATE live_session_input_receipts \
                             SET status = 'failed', updated_at = ?1 \
                             WHERE id = ?2 AND status IN ('queued', 'delivering')",
                            params![obs_ts, rid],
                        )
                        .map_err(StoreError::from)?;
                    }
                    if let Some(ref stale_run_id) = brief.run_id {
                        conn.execute(
                            "UPDATE live_session_runs \
                             SET ended_at = ?1, exit_status = 'stale_run_superseded' \
                             WHERE id = ?2 AND ended_at IS NULL",
                            params![obs_ts, stale_run_id],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }

            // 4. Check every open run before retiring any orphan. An older
            // live run still owns the session even if another run ended later.
            let open_runs = conn
                .prepare_cached(OPEN_THREAD_RUNS)?
                .query_map([&thread_id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for id in &open_runs {
                if open_run_holds_live_ownership(conn, id, &thread_id, observed_at)? {
                    return rollback_and_return(
                        conn,
                        json!({"conflict": "managed session already has a current run"}),
                    );
                }
            }

            // 5. Only a thread with no open runs can be a parked Console invocation.
            if open_runs.is_empty() {
                let last_origin: Option<String> = conn
                    .query_row(LAST_THREAD_ORIGIN, [&thread_id], |row| row.get(0))
                    .optional()?;
                if last_origin.is_some_and(|origin| {
                    origin == "console_turn"
                        || eff_origin.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("console"))
                }) {
                    if let Some((_, _, projected_now)) =
                        project_session_state_from_conn(conn, &session_id, observed_at, false)?
                    {
                        if projected_now.mode == "console"
                            && projected_now.delegation.state == "pending"
                            && projected_now.delegation.count > 0
                        {
                            return rollback_and_return(
                                conn,
                                json!({
                                    "conflict": "console_invocation_parked",
                                    "message": "Stop background work in Console before resuming this session in a terminal.",
                                }),
                            );
                        }
                    }
                }
            }
            for id in open_runs {
                retire_orphaned_open_run(conn, &id, observed_at)?;
            }

            // 6. Settle stale delivering Helm receipts.
            // Longhouse never replays uncertain input after a run dies: the
            // last action may have had external side effects, so the user
            // retries explicitly. Receipts already bound to a console turn are
            // settled by that turn's own path.
            let delivery_unknown_err = serde_json::to_string(&json!({
                "code": "delivery_unknown",
                "message": "Input was not carried across the managed-session recovery boundary; retry explicitly.",
            }))
            .unwrap_or_default();
            conn.execute(
                "UPDATE live_session_input_receipts \
                 SET status = 'failed', error_json = ?1, updated_at = ?2 \
                 WHERE session_id = ?3 AND status = 'delivering' \
                   AND id NOT IN (SELECT receipt_id FROM live_console_turns WHERE session_id = ?3 AND receipt_id IS NOT NULL)",
                params![delivery_unknown_err, obs_ts, session_id],
            )
            .map_err(StoreError::from)?;

            // 7. Hand desk-open ownership back from Console to terminal
            if let Some(last_cr) = cat_last_console_result_at
                .as_deref()
                .and_then(parse_sqlite_utc)
            {
                let cur_done = cat_done_at.as_deref().and_then(parse_sqlite_utc);
                if cur_done.map(|d| last_cr > d).unwrap_or(true) {
                    let lcr_ts = format_sqlite_naive_utc(last_cr);
                    conn.execute(
                        "UPDATE live_session_catalog SET done_at = ?1 WHERE session_id = ?2",
                        params![lcr_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            // 8. Insert LiveSessionRun + LiveSessionLaunchAttempt
            let exp_ts = format_sqlite_naive_utc(expires_at);
            conn.execute(
                "INSERT INTO live_session_runs (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'longhouse_continued', ?6)",
                params![run_id, thread_id, provider, device_id, cwd, obs_ts],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "INSERT INTO live_session_launch_attempts ( \
                    session_id, thread_id, run_id, provider, host_id, owner_id, \
                    execution_lifetime, client_request_id, command_id, state, \
                    expires_at, created_at, updated_at \
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'live_control', ?7, ?8, 'pending', ?9, ?10, ?10)",
                params![
                    session_id,
                    thread_id,
                    run_id,
                    provider,
                    device_id,
                    owner_id,
                    attempt_id,
                    command_id,
                    exp_ts,
                    obs_ts,
                ],
            )
            .map_err(StoreError::from)?;
            let attempt_rowid = conn.last_insert_rowid();

            // 9. Attach control & upsert readiness
            attach_live_catalog_control_for_launch(
                conn,
                &AttachControlArgs {
                    session_id: &session_id,
                    provider: &provider,
                    device_id: Some(device_id.as_str()),
                    state: "detached",
                    external_name: None,
                    run_id: &run_id,
                    provider_session_id: Some(provider_thread_id.as_str()),
                    source_path: None,
                    can_send_input: None,
                    launch_origin: "longhouse_continued",
                    observed_at,
                },
            )?;
            upsert_live_launch_readiness(
                conn,
                &session_id,
                owner_id,
                &device_id,
                &provider,
                "live_control",
                "pending",
                &command_id,
                Some(attempt_id.as_str()),
                Some(device_id.as_str()),
                Some(cat_project.as_deref().unwrap_or("")),
                Some(expires_at),
                observed_at,
            )?;

            let launch_json = launch_attempt_to_result_json(conn, attempt_rowid)?;
            conn.execute_batch("RELEASE sp_resume_launch")
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "conflict": Value::Null,
                "run_id": run_id,
                "provider_session_id": provider_thread_id,
                "launch": launch_json,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `session.repair.codex_launch_visibility.v2` — writer.
    pub fn repair_codex_launch_visibility(
        &self,
        session_id: &str,
        dry_run: bool,
        expected_fingerprint: Option<&str>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let observed_at = Utc::now();
            let catalog_row: Option<(
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
                i64,
            )> = conn
                .query_row(
                    "SELECT provider, origin_kind, launch_actor, launch_surface, environment, \
                            COALESCE(hidden_from_default_timeline, 0), \
                            COALESCE(user_hidden_from_timeline, 0) \
                     FROM live_session_catalog WHERE session_id = ?1",
                    params![session_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;
            let card_row: Option<(
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                i64,
                i64,
            )> = conn
                .query_row(
                    "SELECT provider, environment, origin_kind, launch_actor, launch_surface, \
                            COALESCE(hidden_from_default_timeline, 0), \
                            COALESCE(user_hidden_from_timeline, 0) \
                     FROM live_timeline_cards WHERE session_id = ?1",
                    params![session_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let (cat, card) = match (catalog_row, card_row) {
                (Some(cat), Some(card)) => (cat, card),
                (None, _) => {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "eligible": false,
                        "applied": false,
                        "dry_run": dry_run,
                        "refusals": ["session_not_found"],
                        "commit_seq": cseq.to_string(),
                    }));
                }
                (Some(_), None) => {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "eligible": false,
                        "applied": false,
                        "dry_run": dry_run,
                        "refusals": ["timeline_card_missing"],
                        "commit_seq": cseq.to_string(),
                    }));
                }
            };

            let Some((snapshot, heads, projected)) =
                project_session_state_from_conn(conn, session_id, observed_at, true)?
            else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "eligible": false,
                    "applied": false,
                    "dry_run": dry_run,
                    "refusals": ["canonical_snapshot_missing"],
                    "commit_seq": cseq.to_string(),
                }));
            };

            let primary_thread = snapshot.get("primary_thread");
            let latest_run = snapshot.get("latest_run");
            let connections = snapshot
                .get("connections")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let current_run_id = latest_run
                .and_then(|r| r.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let owned_connection = connections.iter().any(|item| {
                let Some(obj) = item.as_object() else {
                    return false;
                };
                obj.get("run_id").and_then(Value::as_str).unwrap_or("") == current_run_id
                    && obj.get("released_at").map(Value::is_null).unwrap_or(true)
                    && matches!(
                        obj.get("state").and_then(Value::as_str),
                        Some("attached" | "degraded")
                    )
                    && matches!(
                        obj.get("acquisition_kind").and_then(Value::as_str),
                        Some("spawned_control" | "adopted_control")
                    )
            });
            let managed_local = !current_run_id.is_empty()
                && latest_run
                    .and_then(|r| r.get("ended_at"))
                    .map(Value::is_null)
                    .unwrap_or(true)
                && matches!(
                    latest_run
                        .and_then(|r| r.get("launch_origin"))
                        .and_then(Value::as_str),
                    Some("longhouse_spawned" | "longhouse_continued")
                )
                && owned_connection;

            // Derive control_run_id from the fresh control head (matching _control_run_id).
            let control_run_id: Option<String> = heads.iter().find_map(|h| {
                if h.get("family").and_then(Value::as_str) != Some("control") {
                    return None;
                }
                let vu = h
                    .get("valid_until")
                    .and_then(Value::as_str)
                    .and_then(parse_sqlite_utc)?;
                if vu <= observed_at {
                    return None;
                }
                h.get("value")
                    .and_then(|v| v.get("run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });

            let catalog_origin = non_empty_trimmed(cat.1.as_deref());
            let thread_origin = non_empty_trimmed(
                primary_thread
                    .and_then(|t| t.get("origin_kind"))
                    .and_then(Value::as_str),
            );
            let facts = CodexLaunchVisibilityRepairFacts {
                session_id: session_id.to_string(),
                provider: non_empty_trimmed(cat.0.as_deref()),
                mode: Some(projected.mode.clone()),
                execution_home: if managed_local {
                    Some("managed_local".to_string())
                } else {
                    None
                },
                control_ownership: Some(
                    if owned_connection
                        && projected
                            .control
                            .as_ref()
                            .map(|c| c.ownership == "owned")
                            .unwrap_or(false)
                    {
                        "owned".to_string()
                    } else {
                        "unowned".to_string()
                    },
                ),
                fresh_exact_terminal_attached: projected
                    .control
                    .as_ref()
                    .and_then(|c| c.terminal_attached)
                    == Some(true)
                    && control_run_id.as_deref() == Some(current_run_id),
                fresh_exact_active_run: projected
                    .run
                    .as_ref()
                    .map(|r| r.lifecycle == "running")
                    .unwrap_or(false)
                    && matches!(projected.activity.state.as_str(), "thinking" | "executing"),
                launch_actor: non_empty_trimmed(cat.2.as_deref()),
                launch_surface: non_empty_trimmed(cat.3.as_deref()),
                origin_kind: catalog_origin.or(thread_origin),
                is_sidechain: primary_thread
                    .and_then(|t| t.get("branch_kind"))
                    .and_then(Value::as_str)
                    == Some("subagent"),
                environment: non_empty_trimmed(cat.4.as_deref()),
                hidden_from_default_timeline: cat.5 != 0,
                primary_thread_hidden_from_default_timeline: primary_thread
                    .and_then(|t| t.get("hidden_from_default_timeline"))
                    .map(|v| v.as_bool().unwrap_or_else(|| v.as_i64().unwrap_or(0) != 0))
                    .unwrap_or(false),
                user_hidden_from_timeline: cat.6 != 0,
            };

            let mut refusals: Vec<String> = codex_launch_visibility_repair_refusals(&facts)
                .into_iter()
                .map(str::to_string)
                .collect();
            if card.0 != cat.0 {
                refusals.push("timeline_card_provider_mismatch".to_string());
            }
            if card.1 != cat.4 {
                refusals.push("timeline_card_environment_mismatch".to_string());
            }
            if card.2.is_some() {
                refusals.push("timeline_card_origin_kind_already_set".to_string());
            }
            if card.3.is_some() {
                refusals.push("timeline_card_launch_actor_already_set".to_string());
            }
            if card.4.is_some() {
                refusals.push("timeline_card_launch_surface_already_set".to_string());
            }
            if card.5 == 0 {
                refusals.push("timeline_card_not_policy_hidden".to_string());
            }
            if card.6 != 0 {
                refusals.push("timeline_card_user_hidden".to_string());
            }

            let plan = plan_codex_launch_visibility_repair(&facts);
            let cseq = Self::current_commit_seq(conn)?;
            let Some(plan) = plan.filter(|_| refusals.is_empty()) else {
                return Ok(json!({
                    "eligible": false,
                    "applied": false,
                    "dry_run": dry_run,
                    "refusals": refusals,
                    "commit_seq": cseq.to_string(),
                }));
            };

            let fingerprint = codex_launch_visibility_repair_fingerprint(&plan);
            let base_response = json!({
                "eligible": true,
                "applied": false,
                "dry_run": dry_run,
                "expected_fingerprint": fingerprint,
                "compare_and_set": plan.compare_and_set,
                "updates": plan.updates,
                "commit_seq": cseq.to_string(),
            });
            if dry_run {
                return Ok(base_response);
            }
            if expected_fingerprint != Some(fingerprint.as_str()) {
                return Ok(json!({
                    "eligible": false,
                    "applied": false,
                    "dry_run": dry_run,
                    "expected_fingerprint": fingerprint,
                    "compare_and_set": plan.compare_and_set,
                    "updates": plan.updates,
                    "refusals": ["compare_and_set_failed"],
                    "commit_seq": cseq.to_string(),
                }));
            }

            let obs_ts = format_sqlite_naive_utc(observed_at);
            let env_val = facts.environment.as_deref().unwrap_or("");
            let pt_id = primary_thread
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let pt_hidden_int: i64 = if facts.primary_thread_hidden_from_default_timeline {
                1
            } else {
                0
            };

            let cat_upd = conn
                .execute(
                    "UPDATE live_session_catalog \
                     SET launch_actor = 'human_shell', launch_surface = 'terminal', \
                         hidden_from_default_timeline = 0, updated_at = ?1 \
                     WHERE session_id = ?2 AND provider = 'codex' AND environment = ?3 \
                       AND origin_kind IS NULL AND launch_actor IS NULL AND launch_surface IS NULL \
                       AND hidden_from_default_timeline = 1 AND user_hidden_from_timeline = 0",
                    params![obs_ts, session_id, env_val],
                )
                .map_err(StoreError::from)?;
            let card_upd = conn
                .execute(
                    "UPDATE live_timeline_cards \
                     SET launch_actor = 'human_shell', launch_surface = 'terminal', \
                         hidden_from_default_timeline = 0, updated_at = ?1 \
                     WHERE session_id = ?2 AND provider = 'codex' AND environment = ?3 \
                       AND origin_kind IS NULL AND launch_actor IS NULL AND launch_surface IS NULL \
                       AND hidden_from_default_timeline = 1 AND user_hidden_from_timeline = 0",
                    params![obs_ts, session_id, env_val],
                )
                .map_err(StoreError::from)?;
            let thread_upd = conn
                .execute(
                    "UPDATE live_session_threads \
                     SET hidden_from_default_timeline = 0, updated_at = ?1 \
                     WHERE id = ?2 AND session_id = ?3 AND branch_kind = 'root' \
                       AND origin_kind IS NULL AND hidden_from_default_timeline = ?4",
                    params![obs_ts, pt_id, session_id, pt_hidden_int],
                )
                .map_err(StoreError::from)?;
            if (cat_upd, card_upd, thread_upd) != (1, 1, 1) {
                return Err(StoreError::Sqlite(
                    "Codex launch visibility CAS changed during its write transaction".to_string(),
                ));
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "eligible": true,
                "applied": true,
                "dry_run": false,
                "expected_fingerprint": fingerprint,
                "compare_and_set": plan.compare_and_set,
                "updates": plan.updates,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    #[test]
    fn a_long_turn_extends_only_live_images_on_its_queued_receipts() {
        let db = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&db).unwrap();
        db.execute_batch(
            "INSERT INTO live_session_input_receipts
                (id, owner_id, session_id, provider, intent, status, text, payload_digest)
             VALUES ('r', 1, 's', 'claude', 'follow_up', 'queued', '', 'digest');
             WITH images(id, receipt, owner, session, expiry) AS (VALUES
                ('live','r',1,'s','2026-01-01 00:01:00'),
                ('expired','r',1,'s','2025-12-31'),
                ('other','r',2,'s','2026-01-01 00:01:00'),
                ('another','r',1,'another','2026-01-01 00:01:00'),
                ('staged','other',1,'s','2026-01-01 00:01:00'),
                ('longer','r',1,'s','2026-01-02'))
             INSERT INTO live_session_input_attachments
                (id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, blob_path, expires_at)
             SELECT id, receipt, owner, session, 'image/png', 1, 'sha', id, expiry FROM images;"
        ).unwrap();
        let now = parse_sqlite_utc("2026-01-01 00:00:00").unwrap();
        assert_eq!(extend_active_turn_receipts_for_session(&db, "s", now).unwrap(), 1);
        let extended: String = db.query_row(
            "SELECT group_concat(id) FROM live_session_input_attachments
             WHERE expires_at = (SELECT expires_at FROM live_session_input_receipts WHERE id='r')",
            [], |r| r.get(0),
        ).unwrap();
        assert_eq!(extended, "live");
    }

    fn subagent_view(provider: &str, seed: impl FnOnce(&Connection)) -> Value {
        let path = std::env::temp_dir().join(format!("workers-{}.db", uuid::Uuid::new_v4()));
        let db = Connection::open(&path).unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&db).unwrap();
        db.execute(
            "INSERT INTO sessions (session_id, tenant_id, owner_id, provider, machine_id,
                provider_session_id, started_at, last_activity_at, created_at, updated_at, commit_seq)
             VALUES ('root','tenant','1',?1,'machine','native','2026-01-01','2026-01-01',
                '2026-01-01','2026-01-01',1)",
            [provider],
        )
        .unwrap();
        seed(&db);
        drop(db);
        let reader = CatalogReadStore::open_readonly(path.clone()).unwrap();
        let result = reader
            .list_session_subagents("root", "1", 500, None)
            .unwrap();
        drop(reader);
        std::fs::remove_file(path).unwrap();
        result
    }

    fn worker(conn: &Connection, id: &str, native: Option<&str>, parent: Option<&str>) {
        conn.execute(
            "INSERT INTO sessions (session_id, tenant_id, owner_id, provider, machine_id,
                provider_session_id, subagent_parent_session_id, is_subagent, started_at,
                last_activity_at, created_at, updated_at, commit_seq)
             SELECT ?1, tenant_id, owner_id, provider, machine_id, ?2, ?3, ?3 IS NOT NULL,
                '2026-01-01 01:00:00','2026-01-01 01:00:00','2026-01-01','2026-01-01',1
             FROM sessions WHERE session_id='root'",
            params![id, native, parent],
        )
        .unwrap();
    }

    fn worker_fact(conn: &Connection, id: &str, kind: &str, position: i64, fact: Value) {
        conn.execute(
            "INSERT INTO session_provider_facts (session_id,kind,at,source_epoch,source_position,
                 payload_json,commit_seq,created_at)
             VALUES (?1,?2,'2026-01-01 01:01:00','epoch',?3,?4,1,'2026-01-01')",
            params![id, kind, position, fact.to_string()],
        )
        .unwrap();
    }

    #[test]
    fn subagent_orphan_requires_both_call_and_worker_in_scope() {
        let result = subagent_view("opencode", |conn| {
            for (worker_id, native) in [("first", "a"), ("wrong", "b"), ("other", "a")] {
                worker(conn, worker_id, None, None);
                worker_fact(
                    conn,
                    worker_id,
                    "delegation.metadata",
                    1,
                    json!({"provider_session_id":native,"metadata":{"model":{"modelID":"sample"}}}),
                );
            }
            conn.execute_batch(
                "UPDATE sessions SET is_subagent=1, subagent_parent_tool_call_id='call'
                 WHERE session_id!='root';
                 UPDATE sessions SET machine_id='remote' WHERE session_id='other';",
            )
            .unwrap();
            worker_fact(
                conn,
                "root",
                "delegation.spawn",
                1,
                json!({"children":[
                    {"provider_session_id":"a","parent_tool_call_id":"call"},
                    {"provider_session_id":"b","parent_tool_call_id":"another"}
                ]}),
            );
        });
        assert_eq!(result["children"].as_array().unwrap().len(), 1);
        assert_eq!(result["children"][0]["session_id"], "first");
        assert_eq!(result["children"][0]["model"], "sample");
        assert!(result["child_references"][1]["session_id"].is_null());
    }

    #[test]
    fn subagent_swarm_binds_only_unique_workers_in_parent_scope() {
        let result = subagent_view("antigravity", |conn| {
            worker(conn, "first", Some("a"), Some("root"));
            worker(conn, "legacy", Some("b"), None);
            worker(conn, "foreign", Some("c"), None);
            worker(conn, "other", Some("d"), None);
            worker(conn, "conflict", Some("e"), Some("elsewhere"));
            worker(conn, "copy1", Some("f"), None);
            worker(conn, "copy2", Some("f"), None);
            conn.execute_batch(
                "UPDATE sessions SET owner_id='2' WHERE session_id='foreign';
                 UPDATE sessions SET machine_id='other' WHERE session_id='other';
                 UPDATE sessions SET subagent_parent_tool_call_id='swarm' WHERE session_id='first';"
            ).unwrap();
            let children: Vec<_> = ["a", "b", "c", "d", "e", "f", "missing"]
                .iter()
                .map(|id| json!({"provider_session_id":id,"parent_tool_call_id":"swarm"}))
                .collect();
            worker_fact(
                conn,
                "root",
                "delegation.spawn",
                1,
                json!({"children":children}),
            );
        });
        let children = result["children"].as_array().unwrap();
        assert_eq!(children.len(), 2);
        assert!(children.iter().all(|c| c["parent_tool_call_id"] == "swarm"));
        let refs = result["child_references"].as_array().unwrap();
        assert_eq!(refs[0]["session_id"], "first");
        assert_eq!(refs[1]["session_id"], "legacy");
        assert!(refs[2..].iter().all(|r| r["session_id"].is_null()));
    }

    #[test]
    fn subagent_legacy_metadata_binds_codex_call_and_respects_later_activity() {
        let result = subagent_view("codex", |conn| {
            worker(conn, "child", None, Some("root"));
            worker(conn, "nested", Some("grandchild"), Some("child"));
            worker_fact(
                conn,
                "child",
                "delegation.metadata",
                1,
                json!({"provider_session_id":"worker","metadata":{"agent_nickname":"Reader"}}),
            );
            worker_fact(
                conn,
                "root",
                "delegation.spawn",
                1,
                json!({"children":[
                    {"provider_session_id":"worker","parent_tool_call_id":"spawn"},
                    {"provider_session_id":"grandchild","parent_tool_call_id":"foreign"}
                ]}),
            );
            for (position, kind) in [(2, "completed"), (3, "interacted")] {
                worker_fact(
                    conn,
                    "root",
                    "delegation.activity",
                    position,
                    json!({"provider_session_id":"worker","kind":kind}),
                );
            }
        });
        let child = &result["children"][0];
        assert_eq!(child["description"], "Reader");
        assert_eq!(child["parent_tool_call_id"], "spawn");
        assert_eq!(child["provider_session_id"], "worker");
        assert!(child["finished"].is_null());
        assert_eq!(result["children"][1]["parent_session_id"], "child");
        assert!(result["child_references"][1]["session_id"].is_null());
    }

    #[test]
    fn subagent_liveness_requires_unexpired_evidence_and_terminal_notices_are_scoped() {
        let result = subagent_view("claude", |conn| {
            for id in ["a", "b", "c", "d"] {
                worker(conn, id, Some(id), Some("root"));
                worker_fact(
                    conn,
                    id,
                    "delegation.metadata",
                    1,
                    json!({"metadata":{"finished":false}}),
                );
            }
            conn.execute_batch(
                "UPDATE sessions SET last_activity_at=datetime('now') WHERE session_id='a';
                 INSERT INTO live_session_state(session_id, updated_at, activity_kind,
                      activity_observed_at,activity_valid_until,activity_tool)
                 VALUES ('b',datetime('now'),'executing',datetime('now'),datetime('now','+1 minute'),'Read'),
                        ('c',datetime('now'),'executing',datetime('now'),datetime('now','-1 minute'),'Read');"
            ).unwrap();
            worker_fact(
                conn,
                "root",
                "delegation.task_notification",
                1,
                json!({"task_id":"d","status":"failed"}),
            );
        });
        let children = &result["children"];
        assert!(children[0]["live_status"].is_null());
        assert_eq!(children[1]["live_status"], "running");
        assert_eq!(children[1]["metadata"]["live_current_tool"], "Read");
        assert!(children[1]["metadata"]["live_valid_until"].is_string());
        assert!(children[2]["live_status"].is_null());
        assert_eq!(children[3]["live_status"], "failed");
        assert_eq!(children[3]["finished"], true);
    }

    #[test]
    fn subagent_notifications_expand_all_ids_and_follow_the_immediate_parent() {
        let result = subagent_view("claude", |conn| {
            for id in ["a", "b", "resumed"] {
                worker(conn, id, Some(id), Some("root"));
            }
            worker(conn, "nested", Some("nested"), Some("a"));
            worker_fact(
                conn,
                "root",
                "delegation.task_notification",
                2,
                json!({"task_id":"a","status":"completed","additional_items":[
                    {"task_id":"b","status":"failed"},
                    {"task_id":"nested","status":"failed"}
                ]}),
            );
            worker_fact(
                conn,
                "a",
                "delegation.task_notification",
                3,
                json!({"task_id":"nested","status":"cancelled"}),
            );
            worker_fact(
                conn,
                "root",
                "delegation.spawn",
                1,
                json!({"children":[{"provider_session_id":"resumed","metadata":{"status":"completed"}}]}),
            );
            conn.execute_batch(
                "UPDATE sessions SET last_activity_at='2026-01-01 01:01:03'
                    WHERE session_id IN ('resumed','nested')",
            )
            .unwrap();
        });
        let children = &result["children"];
        assert_eq!(children[0]["finished"], true);
        assert_eq!(children[1]["live_status"], "failed");
        assert!(children[1]["metadata"]["finished_at"].is_string());
        assert!(children[2]["finished"].is_null());
        assert_eq!(children[3]["live_status"], "cancelled");
    }

    #[test]
    fn subagent_child_turn_outcomes_do_not_survive_a_resume_or_cross_hatch_boundaries() {
        let result = subagent_view("codex", |conn| {
            for id in ["done", "error", "hatch", "resumed"] {
                worker(conn, id, Some(id), Some("root"));
                worker_fact(
                    conn,
                    id,
                    "turn.duration",
                    1,
                    json!({"outcome":if id=="error" {"error"} else {"completed"},"duration_ms":1000}),
                );
            }
            conn.execute_batch("UPDATE sessions SET last_activity_at='2026-01-01 01:03:00' WHERE session_id='resumed';
                 UPDATE sessions SET origin_kind='hatch_automation' WHERE session_id='hatch'").unwrap();
            worker_fact(
                conn,
                "root",
                "delegation.activity",
                1,
                json!({"provider_session_id":"hatch","kind":"interrupted"}),
            );
        });
        let children = &result["children"];
        assert_eq!(children[0]["finished"], true);
        assert_eq!(children[1]["live_status"], "failed");
        assert_eq!(children[2]["finished"], true);
        assert!(children[2]["live_status"].is_null());
        assert!(children[3]["finished"].is_null());
    }

    #[test]
    fn a_worker_is_named_for_the_task_its_parent_gave_it() {
        let name = |metadata: Value, description: Option<&str>| {
            worker_name(
                metadata.as_object().unwrap(),
                description.map(str::to_string),
            )
        };
        let codex = json!({"agent_path":"/root/policy_release","agent_nickname":"Sartre"});
        assert_eq!(
            name(codex, Some("Sartre")).as_deref(),
            Some("Policy release")
        );
        let nested = json!({"agent_path":"/root/audit/mobile-layout"});
        assert_eq!(name(nested, None).as_deref(), Some("Mobile layout"));
        let unnamed = json!({"agent_path":"/root","agent_nickname":"Planck"});
        assert_eq!(name(unnamed, Some("Planck")).as_deref(), Some("Planck"));
        let omp = "Complete assignment thoroughly:\n\nWrite the forms tests";
        assert_eq!(
            name(json!({}), Some(omp)).as_deref(),
            Some("Write the forms tests")
        );
        assert_eq!(name(json!({}), None), None);
    }

    #[test]
    fn an_antigravity_worker_waiting_on_its_own_command_has_not_finished() {
        let seed = |conn: &Connection| {
            for id in ["waits", "woke", "ended", "stopped"] {
                worker(conn, id, Some(id), Some("root"));
                // The engine says so of every batch that ends in words.
                let said = json!({"provider_session_id":id,"metadata":{"finished":true}});
                worker_fact(conn, id, "delegation.metadata", 1, said);
                worker_fact(conn, id, "turn.end", 1, json!({"outcome":"completed"}));
                worker_fact(
                    conn,
                    id,
                    "turn.pending_background",
                    1,
                    json!({"count":1,"kinds":{"shell":1},"open":{"task-1":"shell"}}),
                );
            }
            // The command ended and the worker works on.
            conn.execute_batch(
                "UPDATE sessions SET last_activity_at='2026-01-01 01:03:00' WHERE session_id='woke'",
            )
            .unwrap();
            // It answered with nothing left open.
            worker_fact(conn, "ended", "turn.end", 2, json!({"outcome":"completed"}));
            worker_fact(
                conn,
                "ended",
                "turn.pending_background",
                2,
                json!({"count":0,"kinds":{},"open":{}}),
            );
            // Cancelled with a command still open, it waits for nothing.
            worker(conn, "cut", Some("cut"), Some("root"));
            worker_fact(conn, "cut", "turn.end", 1, json!({"outcome":"interrupted"}));
            worker_fact(
                conn,
                "cut",
                "turn.pending_background",
                1,
                json!({"count":1,"kinds":{"shell":1},"open":{"task-1":"shell"}}),
            );
            // A later end with no seal beside it left nothing running either.
            worker_fact(
                conn,
                "stopped",
                "turn.end",
                2,
                json!({"outcome":"interrupted"}),
            );
        };
        let child = |result: &Value, id: &str| {
            let children = result["children"].as_array().unwrap();
            children
                .iter()
                .find(|c| c["session_id"] == id)
                .unwrap()
                .clone()
        };
        let result = subagent_view("antigravity", seed);
        let waits = child(&result, "waits");
        assert!(waits["finished"].is_null());
        assert_eq!(waits["metadata"]["waiting_on"], json!({"shell": 1}));
        let woke = child(&result, "woke");
        assert!(woke["finished"].is_null());
        assert!(woke["metadata"]["waiting_on"].is_null());
        assert_eq!(child(&result, "ended")["finished"], true);
        assert_eq!(child(&result, "stopped")["live_status"], "cancelled");
        let cut = child(&result, "cut");
        assert_eq!(cut["live_status"], "cancelled");
        assert!(cut["metadata"]["waiting_on"].is_null());

        // A Claude worker is done when it reports, whatever it left running.
        let result = subagent_view("claude", seed);
        assert_eq!(child(&result, "waits")["finished"], true);
    }

    #[test]
    fn resume_checks_every_open_run_before_retiring_orphans() {
        let store = CatalogWriteStore::open(std::path::Path::new(":memory:"), None).unwrap();
        let conn = &store.conn;
        crate::schema::initialize_catalog_schema_on_conn(conn).unwrap();
        conn.execute_batch(
            "INSERT INTO live_session_catalog
                (session_id, provider, environment, device_id, cwd, primary_thread_id, started_at)
             VALUES ('s', 'codex', 'production', 'dev', '/', 't', '2026-01-01');
             INSERT INTO live_session_threads (id, session_id, provider, created_at, updated_at)
             VALUES ('t','s','codex','2026-01-01','2026-01-01');
             INSERT INTO live_session_thread_aliases
                (thread_id, provider, alias_kind, alias_value, first_seen_at, last_seen_at)
             VALUES ('t','codex','provider_session_id','native','2026-01-01','2026-01-01');
             INSERT INTO live_session_launch_attempts
                (session_id, owner_id, provider, created_at, updated_at)
             VALUES ('s',71,'codex','2026-01-01','2026-01-01');
             INSERT INTO live_session_runs (id, thread_id, provider, started_at)
             VALUES ('stale','t','codex','2026-01-01'), ('active','t','codex','2026-01-02');
             INSERT INTO live_session_connections
                (run_id, control_plane, acquisition_kind, acquired_at, last_health_at)
             VALUES ('active','test','test','2026-01-02','2026-02-01 00:00:00');",
        )
        .unwrap();
        let count_open = || {
            let mut stmt = conn.prepare(OPEN_THREAD_RUNS).unwrap();
            let ids = stmt
                .query_map(["t"], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            (ids.len(), stmt.get_status(StatementStatus::VmStep))
        };
        let before = count_open();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
             INSERT INTO live_session_runs (id, thread_id, provider, started_at, ended_at)
             SELECT i, 't', 'codex', datetime('2026-01-05', '+'||i||' seconds'), '2026-01-06' FROM n;"
        ).unwrap();
        assert_eq!(count_open(), before);
        let request = json!({
            "session_id":"s", "resume_attempt_id":"attempt", "provider":"codex",
            "provider_thread_id":"native", "owner_id":71, "device_id":"dev", "cwd":"/",
            "started_at":"2026-02-01 00:00:01"
        });
        let resume = || {
            store
                .resume_local_launch(request.as_object().unwrap())
                .unwrap()
        };
        assert_eq!(
            resume()["conflict"],
            "managed session already has a current run"
        );
        assert_eq!(count_open().0, 2);
        conn.execute(
            "UPDATE live_session_connections SET released_at='2026-02-01'",
            [],
        )
        .unwrap();
        let result = resume();
        assert_eq!(result["created"], true, "{result}");
        assert_eq!(count_open().0, 1);
        assert_eq!(resume()["exact_replay"], true);
        assert_eq!(count_open().0, 1);
    }
}
