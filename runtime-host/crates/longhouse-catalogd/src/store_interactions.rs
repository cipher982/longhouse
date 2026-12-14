//! SQLite implementations for all 5 interaction RPCs:
//! - `interaction.register.v2`
//! - `interaction.resolve.v2`
//! - `interaction.list.v2`
//! - `interaction.decision.read.v2`
//! - `interaction.expire_due.v2`
//!
//! Also exports reusable `pub(crate)` interaction & run-terminal helpers for
//! `session.runtime.apply.v2`.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::control::bounded_pause_projection;
use longhouse_catalog_core::interactions::{
    build_pause_runtime_projection, clean_str, exit_status_for_terminal, extract_request_payload,
    is_execution_owned_interaction, is_execution_terminal_state, make_pause_request_key,
    normalize_terminal_status, pause_request_id, val_bool, val_clean_str,
    EXECUTION_OWNED_REPLY_TRANSPORTS, PAUSE_KIND_PERMISSION_PROMPT, PAUSE_KIND_STRUCTURED_QUESTION,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Map, Value};

use crate::store::StoreError;
use crate::writer_runtime::CatalogWriteStore;

#[derive(Debug, Clone)]
pub(crate) struct InteractionRow {
    pub id: String,
    pub session_id: String,
    pub runtime_key: String,
    pub run_id: Option<String>,
    pub provider: String,
    pub request_key: String,
    pub provider_request_id: Option<String>,
    pub source: Option<String>,
    pub reply_transport: Option<String>,
    pub kind: String,
    pub status: String,
    pub can_respond: i64,
    pub request_payload_json: Option<String>,
    pub projection_json: Option<String>,
    pub response_payload_json: Option<String>,
    pub response_text: Option<String>,
    pub occurred_at: String,
    pub last_seen_at: String,
    pub resolved_at: Option<String>,
    pub expires_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

const INTERACTION_COLS: &str = "\
    id, session_id, runtime_key, run_id, provider, request_key, provider_request_id, \
    source, reply_transport, kind, status, can_respond, request_payload_json, \
    projection_json, response_payload_json, response_text, occurred_at, last_seen_at, \
    resolved_at, expires_at, created_at, updated_at";

fn interaction_from_row(r: &Row<'_>) -> rusqlite::Result<InteractionRow> {
    Ok(InteractionRow {
        id: r.get("id")?,
        session_id: r.get("session_id")?,
        runtime_key: r.get("runtime_key")?,
        run_id: r.get("run_id")?,
        provider: r.get("provider")?,
        request_key: r.get("request_key")?,
        provider_request_id: r.get("provider_request_id")?,
        source: r.get("source")?,
        reply_transport: r.get("reply_transport")?,
        kind: r.get("kind")?,
        status: r.get("status")?,
        can_respond: r.get::<_, Option<i64>>("can_respond")?.unwrap_or(0),
        request_payload_json: r.get("request_payload_json")?,
        projection_json: r.get("projection_json")?,
        response_payload_json: r.get("response_payload_json")?,
        response_text: r.get("response_text")?,
        occurred_at: r.get("occurred_at")?,
        last_seen_at: r.get("last_seen_at")?,
        resolved_at: r.get("resolved_at")?,
        expires_at: r.get("expires_at")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
    })
}

fn encode_opt_dt(raw: Option<&str>) -> Value {
    match raw.and_then(parse_sqlite_utc) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

pub(crate) fn interaction_dto(row: &InteractionRow) -> Value {
    let proj_val = row
        .projection_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let bounded_proj = proj_val
        .as_ref()
        .and_then(|v| bounded_pause_projection(v, false))
        .unwrap_or(Value::Null);
    let resp_payload = row
        .response_payload_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .filter(|v| v.is_object())
        .unwrap_or(Value::Null);
    json!({
        "id": row.id,
        "session_id": row.session_id,
        "runtime_key": row.runtime_key,
        "run_id": row.run_id,
        "provider": row.provider,
        "request_key": row.request_key,
        "provider_request_id": row.provider_request_id,
        "source": row.source,
        "reply_transport": row.reply_transport,
        "kind": row.kind,
        "status": row.status,
        "can_respond": row.can_respond != 0,
        "projection": bounded_proj,
        "response_payload": resp_payload,
        "response_text": row.response_text,
        "occurred_at": encode_opt_dt(Some(&row.occurred_at)),
        "last_seen_at": encode_opt_dt(Some(&row.last_seen_at)),
        "resolved_at": encode_opt_dt(row.resolved_at.as_deref()),
        "expires_at": encode_opt_dt(row.expires_at.as_deref()),
    })
}

#[derive(Debug, Clone)]
struct RuntimeInteractionStateRow {
    runtime_key: String,
    session_id: Option<String>,
    thread_id: Option<String>,
    run_id: Option<String>,
    provider: String,
    phase: String,
    execution_started_at: Option<String>,
    last_progress_at: Option<String>,
    terminal_state: Option<String>,
    terminal_reason: Option<String>,
    terminal_at: Option<String>,
    pending_interaction_id: Option<String>,
    pending_interaction_kind: Option<String>,
    pending_interaction_opened_at: Option<String>,
    pending_interaction_updated_at: Option<String>,
    pending_interaction_projection_json: Option<String>,
    pending_interaction_can_respond: i64,
    updated_at: Option<String>,
}

const RUNTIME_INTERACTION_COLS: &str = "\
    runtime_key, session_id, thread_id, run_id, provider, phase, \
    execution_started_at, last_progress_at, terminal_state, terminal_reason, terminal_at, \
    pending_interaction_id, pending_interaction_kind, pending_interaction_opened_at, \
    pending_interaction_updated_at, pending_interaction_projection_json, \
    pending_interaction_can_respond, updated_at";

fn runtime_state_from_row(r: &Row<'_>) -> rusqlite::Result<RuntimeInteractionStateRow> {
    Ok(RuntimeInteractionStateRow {
        runtime_key: r.get("runtime_key")?,
        session_id: r.get("session_id")?,
        thread_id: r.get("thread_id")?,
        run_id: r.get("run_id")?,
        provider: r.get("provider")?,
        phase: r
            .get::<_, Option<String>>("phase")?
            .unwrap_or_else(|| "idle".to_string()),
        execution_started_at: r.get("execution_started_at")?,
        last_progress_at: r.get("last_progress_at")?,
        terminal_state: r.get("terminal_state")?,
        terminal_reason: r.get("terminal_reason")?,
        terminal_at: r.get("terminal_at")?,
        pending_interaction_id: r.get("pending_interaction_id")?,
        pending_interaction_kind: r.get("pending_interaction_kind")?,
        pending_interaction_opened_at: r.get("pending_interaction_opened_at")?,
        pending_interaction_updated_at: r.get("pending_interaction_updated_at")?,
        pending_interaction_projection_json: r.get("pending_interaction_projection_json")?,
        pending_interaction_can_respond: r
            .get::<_, Option<i64>>("pending_interaction_can_respond")?
            .unwrap_or(0),
        updated_at: r.get("updated_at")?,
    })
}

fn load_runtime_state(
    conn: &Connection,
    runtime_key: &str,
) -> Result<Option<RuntimeInteractionStateRow>, StoreError> {
    let sql = format!(
        "SELECT {RUNTIME_INTERACTION_COLS} FROM live_runtime_state WHERE runtime_key = ?1"
    );
    conn.query_row(&sql, params![runtime_key], runtime_state_from_row)
        .optional()
        .map_err(StoreError::from)
}

fn ensure_runtime_state_for_interaction(
    conn: &Connection,
    runtime_key: &str,
    session_id: Option<&str>,
    thread_id: Option<&str>,
    run_id: Option<&str>,
    provider: &str,
    device_id: Option<&str>,
    occurred_at: DateTime<Utc>,
) -> Result<RuntimeInteractionStateRow, StoreError> {
    if let Some(existing) = load_runtime_state(conn, runtime_key)? {
        return Ok(existing);
    }
    let ts = format_sqlite_naive_utc(occurred_at);
    conn.execute(
        "INSERT INTO live_runtime_state ( \
            runtime_key, session_id, thread_id, run_id, provider, device_id, \
            phase, phase_source, active_tool, phase_started_at, execution_started_at, \
            last_runtime_signal_at, last_progress_at, last_live_at, timeline_anchor_at, \
            freshness_expires_at, terminal_state, terminal_reason, terminal_source, terminal_at, \
            runtime_version, updated_at \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'idle', 'fallback', NULL, ?7, NULL, NULL, NULL, NULL, ?7, NULL, NULL, NULL, NULL, NULL, 0, ?7)",
        params![runtime_key, session_id, thread_id, run_id, provider, device_id, ts],
    )
    .map_err(StoreError::from)?;
    load_runtime_state(conn, runtime_key)?
        .ok_or_else(|| StoreError::Sqlite("failed to reload inserted live_runtime_state".into()))
}

fn runtime_interaction_dto(runtime: &RuntimeInteractionStateRow) -> Option<Value> {
    let raw_proj: Value = runtime
        .pending_interaction_projection_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())?;
    let proj = bounded_pause_projection(&raw_proj, false)?;
    let req_key = runtime
        .pending_interaction_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let interaction_id = proj
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| pause_request_id(req_key));
    let provider = runtime.provider.as_str();
    let kind = runtime
        .pending_interaction_kind
        .as_deref()
        .or_else(|| proj.get("kind").and_then(|v| v.as_str()))
        .unwrap_or(PAUSE_KIND_STRUCTURED_QUESTION);
    let prefix = format!("{provider}:{}:", runtime.runtime_key);
    let provider_request_id = req_key.strip_prefix(&prefix).map(str::to_string);
    let (source, transport) = if kind == PAUSE_KIND_PERMISSION_PROMPT {
        match provider {
            "claude" => (Some("claude_permission_gate"), Some("claude_pretooluse_pull")),
            "cursor" => (Some("cursor_permission_gate"), Some("cursor_permission_poll")),
            "opencode" => (Some("opencode_bridge"), Some("managed_push")),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    let last_seen = runtime
        .pending_interaction_updated_at
        .as_deref()
        .or(runtime.updated_at.as_deref());
    Some(json!({
        "id": interaction_id,
        "session_id": runtime.session_id.as_deref().unwrap_or(""),
        "runtime_key": runtime.runtime_key,
        "provider": provider,
        "request_key": req_key,
        "provider_request_id": provider_request_id,
        "source": source,
        "reply_transport": transport,
        "kind": kind,
        "status": "pending",
        "can_respond": runtime.pending_interaction_can_respond != 0,
        "projection": proj,
        "response_payload": Value::Null,
        "response_text": Value::Null,
        "occurred_at": encode_opt_dt(runtime.pending_interaction_opened_at.as_deref()),
        "last_seen_at": encode_opt_dt(last_seen),
        "resolved_at": Value::Null,
        "expires_at": proj.get("expires_at").cloned().unwrap_or(Value::Null),
    }))
}

pub(crate) fn clear_live_interaction_pointer(
    conn: &Connection,
    runtime_key: &str,
    request_key: &str,
    occurred_at: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let Some(state) = load_runtime_state(conn, runtime_key)? else {
        return Ok(false);
    };
    if state.pending_interaction_id.as_deref() != Some(request_key) {
        return Ok(false);
    }
    let next_pi_upd = state
        .pending_interaction_updated_at
        .as_deref()
        .and_then(parse_sqlite_utc)
        .map_or(occurred_at, |prev| prev.max(occurred_at));
    let next_upd = state
        .updated_at
        .as_deref()
        .and_then(parse_sqlite_utc)
        .map_or(occurred_at, |prev| prev.max(occurred_at));
    let updated = conn
        .execute(
            "UPDATE live_runtime_state SET \
                pending_interaction_id = NULL, \
                pending_interaction_kind = NULL, \
                pending_interaction_opened_at = NULL, \
                pending_interaction_projection_json = NULL, \
                pending_interaction_can_respond = 0, \
                pending_interaction_updated_at = ?1, \
                runtime_version = COALESCE(runtime_version, 0) + 1, \
                updated_at = ?2 \
             WHERE runtime_key = ?3 AND pending_interaction_id = ?4",
            params![
                format_sqlite_naive_utc(next_pi_upd),
                format_sqlite_naive_utc(next_upd),
                runtime_key,
                request_key,
            ],
        )
        .map_err(StoreError::from)?;
    Ok(updated > 0)
}

fn upsert_interaction_row(conn: &Connection, row: &InteractionRow) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO live_interaction_requests ( \
            id, session_id, runtime_key, run_id, provider, request_key, provider_request_id, \
            source, reply_transport, kind, status, can_respond, request_payload_json, \
            projection_json, response_payload_json, response_text, occurred_at, last_seen_at, \
            resolved_at, expires_at, created_at, updated_at \
         ) VALUES ( \
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22 \
         ) ON CONFLICT(request_key) DO UPDATE SET \
            session_id = excluded.session_id, runtime_key = excluded.runtime_key, \
            run_id = excluded.run_id, provider = excluded.provider, \
            provider_request_id = excluded.provider_request_id, source = excluded.source, \
            reply_transport = excluded.reply_transport, kind = excluded.kind, \
            status = excluded.status, can_respond = excluded.can_respond, \
            request_payload_json = excluded.request_payload_json, \
            projection_json = excluded.projection_json, \
            response_payload_json = excluded.response_payload_json, \
            response_text = excluded.response_text, occurred_at = excluded.occurred_at, \
            last_seen_at = excluded.last_seen_at, resolved_at = excluded.resolved_at, \
            expires_at = excluded.expires_at, updated_at = excluded.updated_at",
        params![
            row.id,
            row.session_id,
            row.runtime_key,
            row.run_id,
            row.provider,
            row.request_key,
            row.provider_request_id,
            row.source,
            row.reply_transport,
            row.kind,
            row.status,
            row.can_respond,
            row.request_payload_json,
            row.projection_json,
            row.response_payload_json,
            row.response_text,
            row.occurred_at,
            row.last_seen_at,
            row.resolved_at,
            row.expires_at,
            row.created_at,
            row.updated_at,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

pub(crate) fn expire_live_interaction(
    conn: &Connection,
    row: &mut InteractionRow,
    occurred_at: DateTime<Utc>,
    reason: &str,
) -> Result<(), StoreError> {
    let next_seen = parse_sqlite_utc(&row.last_seen_at).map_or(occurred_at, |p| p.max(occurred_at));
    let occ_str = format_sqlite_naive_utc(occurred_at);
    row.status = "expired".to_string();
    row.can_respond = 0;
    row.resolved_at = Some(occ_str.clone());
    row.last_seen_at = format_sqlite_naive_utc(next_seen);
    row.updated_at = occ_str;
    row.response_payload_json = Some(
        json!({"permissionDecision": "deny", "permissionDecisionReason": reason}).to_string(),
    );
    row.response_text = Some(reason.to_string());
    upsert_interaction_row(conn, row)?;
    clear_live_interaction_pointer(conn, &row.runtime_key, &row.request_key, occurred_at)?;
    Ok(())
}

pub(crate) fn live_interaction_terminal_reason(
    conn: &Connection,
    row: &InteractionRow,
) -> Result<Option<&'static str>, StoreError> {
    if !is_execution_owned_interaction(&row.kind, row.reply_transport.as_deref()) {
        return Ok(None);
    }
    if let Some(ref rid) = row.run_id {
        let run_info: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT thread_id, ended_at FROM live_session_runs WHERE id = ?1",
                params![rid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some((tid, Some(_))) = run_info {
            let owned: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM live_session_threads WHERE id = ?1",
                    params![tid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if owned.as_deref() == Some(row.session_id.as_str()) {
                return Ok(Some("Owning execution ended"));
            }
        }
    }
    let Some(state) = load_runtime_state(conn, &row.runtime_key)? else {
        return Ok(None);
    };
    if state.session_id.as_deref() != Some(row.session_id.as_str()) {
        return Ok(None);
    }
    let last_seen_at = parse_sqlite_utc(&row.last_seen_at);
    let resumed_at = state.execution_started_at.as_deref().and_then(parse_sqlite_utc);
    let progress_at = state.last_progress_at.as_deref().and_then(parse_sqlite_utc);
    let rt_is_exec = row
        .reply_transport
        .as_deref()
        .map(|rt| EXECUTION_OWNED_REPLY_TRANSPORTS.contains(&rt))
        .unwrap_or(false);
    if rt_is_exec
        && state.phase == "idle"
        && resumed_at.is_some()
        && last_seen_at.is_some()
        && resumed_at > last_seen_at
        && progress_at.is_some()
        && progress_at >= resumed_at
        && (row.run_id.is_none() || state.run_id.is_none() || row.run_id == state.run_id)
    {
        return Ok(Some("Provider continued after the interaction"));
    }
    if !is_execution_terminal_state(state.terminal_state.as_deref()) {
        return Ok(None);
    }
    if row.run_id.is_some() && state.run_id.is_some() {
        return Ok(if row.run_id == state.run_id {
            Some("Owning execution ended")
        } else {
            None
        });
    }
    let terminal_at = state.terminal_at.as_deref().and_then(parse_sqlite_utc);
    if let (Some(ta), Some(ls)) = (terminal_at, last_seen_at) {
        if ls <= ta {
            return Ok(Some("Owning execution ended"));
        }
    }
    Ok(None)
}

fn materialize_live_interaction(
    conn: &Connection,
    state: &RuntimeInteractionStateRow,
    persist: bool,
) -> Result<Option<(InteractionRow, bool)>, StoreError> {
    let Some(ref req_key) = state.pending_interaction_id else {
        return Ok(None);
    };
    let Some(ref sid) = state.session_id else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT {INTERACTION_COLS} FROM live_interaction_requests WHERE request_key = ?1"
    );
    if let Some(existing) = conn
        .query_row(&sql, params![req_key], interaction_from_row)
        .optional()
        .map_err(StoreError::from)?
    {
        return Ok(Some((existing, false)));
    }
    let Some(ref proj_str) = state.pending_interaction_projection_json else {
        return Ok(None);
    };
    let Ok(Value::Object(proj_obj)) = serde_json::from_str::<Value>(proj_str) else {
        return Ok(None);
    };
    let Some(occurred_at) = state
        .pending_interaction_opened_at
        .as_deref()
        .and_then(parse_sqlite_utc)
    else {
        return Ok(None);
    };
    let provider = state.provider.as_str();
    let kind = state
        .pending_interaction_kind
        .as_deref()
        .or_else(|| proj_obj.get("kind").and_then(|v| v.as_str()))
        .unwrap_or(PAUSE_KIND_STRUCTURED_QUESTION)
        .to_string();
    let (source, transport) = if kind == PAUSE_KIND_PERMISSION_PROMPT {
        match provider {
            "claude" => (
                Some("claude_permission_gate".to_string()),
                Some("claude_pretooluse_pull".to_string()),
            ),
            "cursor" => (
                Some("cursor_permission_gate".to_string()),
                Some("cursor_permission_poll".to_string()),
            ),
            "opencode" => (
                Some("opencode_bridge".to_string()),
                Some("managed_push".to_string()),
            ),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    let prefix = format!("{provider}:{}:", state.runtime_key);
    let provider_request_id = req_key.strip_prefix(&prefix).map(str::to_string);
    let id = proj_obj
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| pause_request_id(req_key));
    let occ_str = format_sqlite_naive_utc(occurred_at);
    let upd_dt = state
        .pending_interaction_updated_at
        .as_deref()
        .and_then(parse_sqlite_utc)
        .unwrap_or(occurred_at);
    let upd_str = format_sqlite_naive_utc(upd_dt);
    let exp_str = proj_obj
        .get("expires_at")
        .and_then(|v| v.as_str())
        .and_then(parse_sqlite_utc)
        .map(format_sqlite_naive_utc);
    let row = InteractionRow {
        id,
        session_id: sid.clone(),
        runtime_key: state.runtime_key.clone(),
        run_id: proj_obj.get("run_id").and_then(|v| v.as_str()).map(str::to_string),
        provider: provider.to_string(),
        request_key: req_key.clone(),
        provider_request_id,
        source,
        reply_transport: transport,
        kind,
        status: "pending".to_string(),
        can_respond: if state.pending_interaction_can_respond != 0 { 1 } else { 0 },
        request_payload_json: Some("{}".to_string()),
        projection_json: Some(proj_str.clone()),
        response_payload_json: None,
        response_text: None,
        occurred_at: occ_str.clone(),
        last_seen_at: upd_str.clone(),
        resolved_at: None,
        expires_at: exp_str,
        created_at: occ_str,
        updated_at: upd_str,
    };
    if persist {
        upsert_interaction_row(conn, &row)?;
    }
    Ok(Some((row, !persist)))
}

pub(crate) fn touch_live_session_from_runtime_event(
    conn: &Connection,
    session_id: Option<&str>,
    provider: &str,
    device_id: Option<&str>,
    occurred_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let prov = clean_str(Some(provider))
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    let dev = clean_str(device_id);
    let occ_str = format_sqlite_naive_utc(occurred_at);

    let existing: Option<(String, Option<String>, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT state, device_id, last_seen_at, updated_at FROM live_sessions WHERE session_id = ?1",
            params![sid],
            |r| {
                Ok((
                    r.get("state")?,
                    r.get("device_id")?,
                    r.get("last_seen_at")?,
                    r.get("updated_at")?,
                ))
            },
        )
        .optional()
        .map_err(StoreError::from)?;
    match existing {
        None => {
            conn.execute(
                "INSERT INTO live_sessions \
                 (session_id, provider, device_id, state, started_at, last_seen_at, updated_at) \
                 VALUES (?1, ?2, ?3, 'observed', ?4, ?4, ?4)",
                params![sid, prov, dev, occ_str],
            )
            .map_err(StoreError::from)?;
        }
        Some((mut state_str, cur_dev, cur_seen, cur_upd)) => {
            let mut revived = false;
            if matches!(state_str.as_str(), "missing" | "ended" | "unknown") {
                let state_obs = cur_upd.as_deref().and_then(parse_sqlite_utc);
                if state_obs.map_or(false, |so| occurred_at <= so) {
                    return Ok(());
                }
                state_str = "observed".to_string();
                revived = true;
            }
            let next_dev = if cur_dev.as_deref().map(str::is_empty).unwrap_or(true) {
                dev.map(str::to_string).or(cur_dev)
            } else {
                cur_dev
            };
            let advanced = cur_seen
                .as_deref()
                .and_then(parse_sqlite_utc)
                .map_or(true, |ls| occurred_at > ls);
            let next_seen = if advanced {
                Some(occ_str.clone())
            } else {
                cur_seen
            };
            let next_upd = if advanced || revived {
                occ_str
            } else {
                cur_upd.unwrap_or(occ_str)
            };
            conn.execute(
                "UPDATE live_sessions SET state = ?1, device_id = ?2, last_seen_at = ?3, updated_at = ?4 \
                 WHERE session_id = ?5",
                params![state_str, next_dev, next_seen, next_upd, sid],
            )
            .map_err(StoreError::from)?;
        }
    }
    Ok(())
}

fn terminal_run_from_row(
    r: &Row<'_>,
) -> rusqlite::Result<(String, String, Option<String>, Option<String>)> {
    Ok((
        r.get("run_id")?,
        r.get("run_thread_id")?,
        r.get("run_ended_at")?,
        r.get("run_started_at")?,
    ))
}

pub(crate) fn live_run_for_terminal(
    conn: &Connection,
    session_id: Option<&str>,
    thread_id: Option<&str>,
    run_id: Option<&str>,
    provider: &str,
    occurred_at: DateTime<Utc>,
) -> Result<Option<(String, String, Option<String>)>, StoreError> {
    let Some(sid) = session_id else { return Ok(None) };
    let occ_str = format_sqlite_naive_utc(occurred_at);
    let mut rows: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    if let Some(rid) = run_id {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.id AS run_id, r.thread_id AS run_thread_id, \
                        r.ended_at AS run_ended_at, r.started_at AS run_started_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND r.id = ?4 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![sid, provider, occ_str, rid], terminal_run_from_row)
            .map_err(StoreError::from)?;
        for r in mapped {
            rows.push(r.map_err(StoreError::from)?);
        }
    } else if let Some(tid) = thread_id {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.id AS run_id, r.thread_id AS run_thread_id, \
                        r.ended_at AS run_ended_at, r.started_at AS run_started_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND r.thread_id = ?4 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![sid, provider, occ_str, tid], terminal_run_from_row)
            .map_err(StoreError::from)?;
        for r in mapped {
            rows.push(r.map_err(StoreError::from)?);
        }
    } else {
        let mut stmt = conn
            .prepare_cached(
                "SELECT r.id AS run_id, r.thread_id AS run_thread_id, \
                        r.ended_at AS run_ended_at, r.started_at AS run_started_at \
                 FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE t.session_id = ?1 AND r.provider = ?2 AND r.started_at <= ?3 AND t.is_primary = 1 \
                 ORDER BY r.started_at DESC LIMIT 2",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map(params![sid, provider, occ_str], terminal_run_from_row)
            .map_err(StoreError::from)?;
        for r in mapped {
            rows.push(r.map_err(StoreError::from)?);
        }
    }
    if rows.is_empty() || (rows.len() > 1 && rows[0].3 == rows[1].3) {
        return Ok(None);
    }
    let (id, tid, ended_at, _) = rows.remove(0);
    Ok(Some((id, tid, ended_at)))
}

pub(crate) fn apply_run_terminal_event(
    conn: &Connection,
    session_id: Option<&str>,
    thread_id: Option<&str>,
    run_id: Option<&str>,
    provider: &str,
    payload: &Map<String, Value>,
    occurred_at: DateTime<Utc>,
) -> Result<Option<String>, StoreError> {
    let Some((rid, _tid, run_ended_at)) =
        live_run_for_terminal(conn, session_id, thread_id, run_id, provider, occurred_at)?
    else {
        return Ok(None);
    };
    let terminal_state = val_clean_str(payload.get("terminal_state"))
        .unwrap_or_else(|| "finished".to_string());
    let mut changed = false;
    let conn_released_at = if run_ended_at.is_none() {
        let exit_status = exit_status_for_terminal(&terminal_state, payload);
        let occ_str = format_sqlite_naive_utc(occurred_at);
        conn.execute(
            "UPDATE live_session_runs SET ended_at = ?1, exit_status = ?2 WHERE id = ?3",
            params![occ_str, exit_status, rid],
        )
        .map_err(StoreError::from)?;
        changed = true;
        occ_str
    } else {
        run_ended_at.unwrap()
    };
    let updated_conns = conn
        .execute(
            "UPDATE live_session_connections SET \
                state = 'ended', released_at = ?1, last_health_at = ?1, \
                can_send_input = 0, can_interrupt = 0, can_terminate = 0, \
                can_tail_output = 0, can_resume = 0 \
             WHERE run_id = ?2 AND state IN ('attached', 'degraded', 'detached')",
            params![conn_released_at, rid],
        )
        .map_err(StoreError::from)?;
    if updated_conns > 0 {
        changed = true;
    }
    Ok(if changed { Some(rid) } else { None })
}

pub(crate) struct InteractionEventArgs<'a> {
    pub kind: &'a str, // "pause_request" or "pause_resolution"
    pub runtime_key: &'a str,
    pub session_id: Option<&'a str>,
    pub run_id: Option<&'a str>,
    pub provider: &'a str,
    pub device_id: Option<&'a str>,
    pub source: &'a str,
    pub tool_name: Option<&'a str>,
    pub dedupe_key: &'a str,
    pub occurred_at: DateTime<Utc>,
    pub payload: &'a Map<String, Value>,
}

pub(crate) fn apply_live_interaction_event(
    conn: &Connection,
    args: &InteractionEventArgs<'_>,
) -> Result<bool, StoreError> {
    let state = ensure_runtime_state_for_interaction(
        conn,
        args.runtime_key,
        args.session_id,
        None,
        args.run_id,
        args.provider,
        args.device_id,
        args.occurred_at,
    )?;
    let provider_req_id = val_clean_str(args.payload.get("provider_request_id"))
        .or_else(|| val_clean_str(args.payload.get("request_id")));
    let request_key = val_clean_str(args.payload.get("request_key")).unwrap_or_else(|| {
        make_pause_request_key(
            Some(args.provider),
            Some(args.runtime_key),
            provider_req_id.as_deref(),
            Some(args.dedupe_key),
        )
    });

    let sql = format!(
        "SELECT {INTERACTION_COLS} FROM live_interaction_requests WHERE request_key = ?1"
    );
    let mut existing = conn
        .query_row(&sql, params![request_key], interaction_from_row)
        .optional()
        .map_err(StoreError::from)?;

    if args.kind == "pause_resolution" {
        if existing.is_none() && state.pending_interaction_id.as_deref() == Some(request_key.as_str())
        {
            if let Some((mat, _)) = materialize_live_interaction(conn, &state, false)? {
                existing = Some(mat);
            }
        }
        let Some(mut row) = existing else {
            // Early resolution without opening
            if let (Some(sid), Some(prid)) = (args.session_id, provider_req_id.as_deref()) {
                let provider_ref = args
                    .payload
                    .get("provider_ref")
                    .or_else(|| args.payload.get("provider_ref_json"))
                    .and_then(|v| v.as_object());
                let mut proj = build_pause_runtime_projection(
                    sid,
                    args.runtime_key,
                    args.run_id,
                    args.provider,
                    args.tool_name,
                    args.occurred_at,
                    &request_key,
                    args.payload,
                );
                let term_status = normalize_terminal_status(
                    args.payload
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("resolved"),
                );
                proj.insert("run_id".to_string(), json!(args.run_id));
                proj.insert("status".to_string(), json!(term_status));
                proj.insert(
                    "resolved_at".to_string(),
                    json!(format_python_utc_iso(args.occurred_at)),
                );
                let req_payload = extract_request_payload(args.payload);
                let occ_str = format_sqlite_naive_utc(args.occurred_at);
                let exp_str = proj
                    .get("expires_at")
                    .and_then(|v| v.as_str())
                    .and_then(parse_sqlite_utc)
                    .map(format_sqlite_naive_utc);
                let row = InteractionRow {
                    id: proj
                        .get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| pause_request_id(&request_key)),
                    session_id: sid.to_string(),
                    runtime_key: clean_str(Some(args.runtime_key)).unwrap_or("").to_string(),
                    run_id: args.run_id.map(str::to_string),
                    provider: clean_str(Some(args.provider)).unwrap_or("unknown").to_string(),
                    request_key,
                    provider_request_id: Some(prid.to_string()),
                    source: provider_ref
                        .and_then(|m| val_clean_str(m.get("source")))
                        .or_else(|| clean_str(Some(args.source)).map(str::to_string)),
                    reply_transport: provider_ref
                        .and_then(|m| val_clean_str(m.get("reply_transport"))),
                    kind: val_clean_str(args.payload.get("kind"))
                        .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string()),
                    status: term_status.to_string(),
                    can_respond: 0,
                    request_payload_json: Some(Value::Object(req_payload).to_string()),
                    projection_json: Some(Value::Object(proj).to_string()),
                    response_payload_json: None,
                    response_text: val_clean_str(args.payload.get("response_text"))
                        .or_else(|| val_clean_str(args.payload.get("message"))),
                    occurred_at: occ_str.clone(),
                    last_seen_at: occ_str.clone(),
                    resolved_at: Some(occ_str.clone()),
                    expires_at: exp_str,
                    created_at: occ_str.clone(),
                    updated_at: occ_str,
                };
                upsert_interaction_row(conn, &row)?;
            }
            return Ok(false);
        };
        let last_seen = parse_sqlite_utc(&row.last_seen_at);
        if row.status != "pending" || last_seen.map_or(false, |ls| ls > args.occurred_at) {
            return Ok(false);
        }
        let term_status = normalize_terminal_status(
            args.payload
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("resolved"),
        );
        let resp_payload = args
            .payload
            .get("response_payload")
            .or_else(|| args.payload.get("response_payload_json"))
            .and_then(|v| v.as_object())
            .filter(|m| !m.is_empty())
            .map(|m| Value::Object(m.clone()).to_string());
        let occ_str = format_sqlite_naive_utc(args.occurred_at);
        row.status = term_status.to_string();
        row.can_respond = 0;
        row.response_payload_json = resp_payload;
        row.response_text = val_clean_str(args.payload.get("response_text"))
            .or_else(|| val_clean_str(args.payload.get("message")));
        row.resolved_at = Some(occ_str.clone());
        row.last_seen_at = occ_str.clone();
        row.updated_at = occ_str;
        upsert_interaction_row(conn, &row)?;
        clear_live_interaction_pointer(conn, &row.runtime_key, &request_key, args.occurred_at)?;
        return Ok(true);
    }

    // pause_request
    let Some(sid) = args.session_id else {
        return Ok(false);
    };
    if let Some(ref ex) = existing {
        let last_seen = parse_sqlite_utc(&ex.last_seen_at);
        if ex.status != "pending" || last_seen.map_or(false, |ls| ls >= args.occurred_at) {
            return Ok(false);
        }
    }

    let mut run_id = args.run_id.map(str::to_string);
    if run_id.is_none() {
        if let Some(ref s_rid) = state.run_id {
            let run_started: Option<String> = conn
                .query_row(
                    "SELECT started_at FROM live_session_runs WHERE id = ?1",
                    params![s_rid],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let started_ok = run_started
                .as_deref()
                .and_then(parse_sqlite_utc)
                .map_or(true, |st| st <= args.occurred_at);
            let term_ok = state
                .terminal_at
                .as_deref()
                .and_then(parse_sqlite_utc)
                .map_or(true, |ta| args.occurred_at <= ta);
            if started_ok && term_ok {
                run_id = Some(s_rid.clone());
            }
        }
    }

    let mut proj = build_pause_runtime_projection(
        sid,
        args.runtime_key,
        run_id.as_deref(),
        args.provider,
        args.tool_name,
        args.occurred_at,
        &request_key,
        args.payload,
    );
    proj.insert("run_id".to_string(), json!(run_id));
    let provider_ref = args
        .payload
        .get("provider_ref")
        .or_else(|| args.payload.get("provider_ref_json"))
        .and_then(|v| v.as_object());
    let req_payload = extract_request_payload(args.payload);
    let occ_str = format_sqlite_naive_utc(args.occurred_at);
    let exp_str = proj
        .get("expires_at")
        .and_then(|v| v.as_str())
        .and_then(parse_sqlite_utc)
        .map(format_sqlite_naive_utc);
    let proj_json = Value::Object(proj).to_string();

    let mut row = InteractionRow {
        id: existing
            .as_ref()
            .map(|e| e.id.clone())
            .unwrap_or_else(|| pause_request_id(&request_key)),
        session_id: sid.to_string(),
        runtime_key: args.runtime_key.to_string(),
        run_id,
        provider: args.provider.to_string(),
        request_key: request_key.clone(),
        provider_request_id: provider_req_id,
        source: provider_ref
            .and_then(|m| val_clean_str(m.get("source")))
            .or_else(|| Some(args.source.to_string())),
        reply_transport: provider_ref.and_then(|m| val_clean_str(m.get("reply_transport"))),
        kind: val_clean_str(args.payload.get("kind"))
            .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string()),
        status: "pending".to_string(),
        can_respond: if val_bool(args.payload.get("can_respond")) { 1 } else { 0 },
        request_payload_json: Some(Value::Object(req_payload).to_string()),
        projection_json: Some(proj_json.clone()),
        response_payload_json: existing.as_ref().and_then(|e| e.response_payload_json.clone()),
        response_text: existing.as_ref().and_then(|e| e.response_text.clone()),
        occurred_at: occ_str.clone(),
        last_seen_at: occ_str.clone(),
        resolved_at: existing.as_ref().and_then(|e| e.resolved_at.clone()),
        expires_at: exp_str,
        created_at: existing
            .as_ref()
            .map(|e| e.created_at.clone())
            .unwrap_or_else(|| occ_str.clone()),
        updated_at: occ_str.clone(),
    };
    upsert_interaction_row(conn, &row)?;

    let mut reason = live_interaction_terminal_reason(conn, &row)?;
    let watermark = state
        .pending_interaction_updated_at
        .as_deref()
        .and_then(parse_sqlite_utc);
    if reason.is_none()
        && watermark.map_or(false, |wm| args.occurred_at <= wm)
        && is_execution_owned_interaction(&row.kind, row.reply_transport.as_deref())
    {
        reason = Some("Superseded by a newer provider interaction");
    }
    if let Some(r) = reason {
        expire_live_interaction(conn, &mut row, args.occurred_at, r)?;
        return Ok(true);
    }

    let single_active = args
        .payload
        .get("single_active")
        .filter(|v| !v.is_null())
        .map(|v| val_bool(Some(v)))
        .unwrap_or(true);
    if single_active {
        let prev_sql = format!(
            "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
             WHERE runtime_key = ?1 AND request_key != ?2 AND status = 'pending' AND last_seen_at <= ?3"
        );
        let prev_rows: Vec<InteractionRow> = {
            let mut stmt = conn.prepare_cached(&prev_sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(
                    params![args.runtime_key, request_key, occ_str],
                    interaction_from_row,
                )
                .map_err(StoreError::from)?;
            let mut out = Vec::new();
            for r in mapped {
                out.push(r.map_err(StoreError::from)?);
            }
            out
        };
        let row_exec_owned =
            is_execution_owned_interaction(&row.kind, row.reply_transport.as_deref());
        for mut prev in prev_rows {
            if prev.kind == row.kind
                && is_execution_owned_interaction(&prev.kind, prev.reply_transport.as_deref())
                    == row_exec_owned
            {
                expire_live_interaction(
                    conn,
                    &mut prev,
                    args.occurred_at,
                    "Superseded by a newer provider interaction",
                )?;
            }
        }
    }

    if watermark.map_or(false, |wm| args.occurred_at <= wm) {
        return Ok(true);
    }

    let next_upd = state
        .updated_at
        .as_deref()
        .and_then(parse_sqlite_utc)
        .map_or(args.occurred_at, |p| p.max(args.occurred_at));
    conn.execute(
        "UPDATE live_runtime_state SET \
            pending_interaction_id = ?1, \
            pending_interaction_kind = ?2, \
            pending_interaction_opened_at = ?3, \
            pending_interaction_updated_at = ?3, \
            pending_interaction_can_respond = ?4, \
            pending_interaction_projection_json = ?5, \
            runtime_version = COALESCE(runtime_version, 0) + 1, \
            updated_at = ?6 \
         WHERE runtime_key = ?7",
        params![
            request_key,
            row.kind,
            occ_str,
            row.can_respond,
            proj_json,
            format_sqlite_naive_utc(next_upd),
            args.runtime_key,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(true)
}

// =========================================================================
// CatalogWriteStore RPC methods
// =========================================================================

impl CatalogWriteStore {
    /// Mirrors `InteractionsMixin.register_interaction`.
    pub fn register_interaction(
        &self,
        interaction: &Map<String, Value>,
        occurred_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Value, StoreError> {
        let session_id = interaction["session_id"].as_str().unwrap_or("");
        let runtime_key = interaction["runtime_key"].as_str().unwrap_or("");
        let provider = interaction["provider"].as_str().unwrap_or("");
        let device_id = interaction.get("device_id").and_then(|v| v.as_str());
        let source = interaction
            .get("source")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("interaction_api");
        let request_key = interaction["request_key"].as_str().unwrap_or("");
        let tool_name = interaction.get("tool_name").and_then(|v| v.as_str());

        let mut payload = Map::new();
        payload.insert("request_key".to_string(), json!(request_key));
        payload.insert(
            "provider_request_id".to_string(),
            interaction
                .get("provider_request_id")
                .cloned()
                .unwrap_or(Value::Null),
        );
        payload.insert(
            "provider_ref".to_string(),
            json!({
                "source": interaction.get("source").cloned().unwrap_or(Value::Null),
                "reply_transport": interaction.get("reply_transport").cloned().unwrap_or(Value::Null),
            }),
        );
        payload.insert("kind".to_string(), interaction["kind"].clone());
        payload.insert(
            "tool_name".to_string(),
            interaction.get("tool_name").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "title".to_string(),
            interaction.get("title").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "summary".to_string(),
            interaction.get("summary").cloned().unwrap_or(Value::Null),
        );
        payload.insert(
            "request_payload".to_string(),
            interaction
                .get("request_payload")
                .cloned()
                .unwrap_or_else(|| json!({})),
        );
        payload.insert("can_respond".to_string(), interaction["can_respond"].clone());
        payload.insert(
            "expires_at".to_string(),
            expires_at
                .map(|dt| Value::String(format_python_utc_iso(dt)))
                .unwrap_or(Value::Null),
        );
        payload.insert("single_active".to_string(), interaction["single_active"].clone());

        let dedupe_key = format!("interaction:{request_key}");

        self.with_write_tx(|conn| {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM live_session_catalog WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if exists.is_none() {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found_session": false,
                    "interaction": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                }));
            }

            apply_live_interaction_event(
                conn,
                &InteractionEventArgs {
                    kind: "pause_request",
                    runtime_key,
                    session_id: Some(session_id),
                    run_id: None,
                    provider,
                    device_id,
                    source,
                    tool_name,
                    dedupe_key: &dedupe_key,
                    occurred_at,
                    payload: &payload,
                },
            )?;
            touch_live_session_from_runtime_event(
                conn,
                Some(session_id),
                provider,
                device_id,
                occurred_at,
            )?;

            let sql = format!(
                "SELECT {INTERACTION_COLS} FROM live_interaction_requests WHERE request_key = ?1"
            );
            let row = conn
                .query_row(&sql, params![request_key], interaction_from_row)
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, occurred_at)?;
            Ok(json!({
                "found_session": true,
                "interaction": interaction_dto(&row),
                "accepted": 1,
                "duplicates": 0,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Mirrors `InteractionsMixin.expire_due_interactions`.
    pub fn expire_due_interactions(
        &self,
        now: DateTime<Utc>,
        session_id: Option<&str>,
        dry_run: bool,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            if dry_run {
                conn.execute_batch("SAVEPOINT sp_expire_dry")
                    .map_err(StoreError::from)?;
            }

            let mut repairs: Vec<Value> = Vec::new();
            let mut run_repairs: Vec<Value> = Vec::new();
            let mut legacy_interactions: Vec<InteractionRow> = Vec::new();

            let runtime_rows: Vec<RuntimeInteractionStateRow> = {
                let sql = if session_id.is_some() {
                    format!(
                        "SELECT {RUNTIME_INTERACTION_COLS} FROM live_runtime_state \
                         WHERE session_id = ?1 AND ( \
                             pending_interaction_id IS NOT NULL OR ( \
                                 terminal_state IN ('session_ended', 'process_gone', 'run_completed', 'run_failed', 'run_cancelled') \
                                 AND EXISTS ( \
                                     SELECT 1 FROM live_session_runs r \
                                     JOIN live_session_threads t ON t.id = r.thread_id \
                                     WHERE t.session_id = live_runtime_state.session_id \
                                       AND r.ended_at IS NULL \
                                       AND r.started_at <= live_runtime_state.terminal_at \
                                 ) \
                             ) \
                         )"
                    )
                } else {
                    format!(
                        "SELECT {RUNTIME_INTERACTION_COLS} FROM live_runtime_state \
                         WHERE pending_interaction_id IS NOT NULL OR ( \
                             terminal_state IN ('session_ended', 'process_gone', 'run_completed', 'run_failed', 'run_cancelled') \
                             AND EXISTS ( \
                                 SELECT 1 FROM live_session_runs r \
                                 JOIN live_session_threads t ON t.id = r.thread_id \
                                 WHERE t.session_id = live_runtime_state.session_id \
                                   AND r.ended_at IS NULL \
                                   AND r.started_at <= live_runtime_state.terminal_at \
                             ) \
                         )"
                    )
                };
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let mut out = Vec::new();
                if let Some(sid) = session_id {
                    let mapped = stmt
                        .query_map(params![sid], runtime_state_from_row)
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                } else {
                    let mapped = stmt
                        .query_map([], runtime_state_from_row)
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                }
                out
            };

            for rt in &runtime_rows {
                if let Some((mat, is_new)) = materialize_live_interaction(conn, rt, false)? {
                    if is_new {
                        legacy_interactions.push(mat);
                    }
                }
                let ts_str = rt.terminal_state.as_deref().unwrap_or("");
                let term_at = rt.terminal_at.as_deref().and_then(parse_sqlite_utc);
                if !matches!(
                    ts_str,
                    "session_ended" | "process_gone" | "run_completed" | "run_failed" | "run_cancelled"
                ) || term_at.is_none()
                    || rt.session_id.is_none()
                {
                    continue;
                }
                let term_at = term_at.unwrap();
                let mut payload = Map::new();
                payload.insert("terminal_state".to_string(), json!(ts_str));
                payload.insert("terminal_reason".to_string(), json!(rt.terminal_reason));
                if let Some(repaired_rid) = apply_run_terminal_event(
                    conn,
                    rt.session_id.as_deref(),
                    rt.thread_id.as_deref(),
                    rt.run_id.as_deref(),
                    &rt.provider,
                    &payload,
                    term_at,
                )? {
                    run_repairs.push(json!({
                        "session_id": rt.session_id.as_deref().unwrap_or(""),
                        "run_id": repaired_rid,
                        "ended_at": format_python_utc_iso(term_at),
                    }));
                }
            }

            let mut pending_rows: Vec<InteractionRow> = {
                let sql = if session_id.is_some() {
                    format!(
                        "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
                         WHERE status = 'pending' AND session_id = ?1"
                    )
                } else {
                    format!(
                        "SELECT {INTERACTION_COLS} FROM live_interaction_requests WHERE status = 'pending'"
                    )
                };
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                let mut out = Vec::new();
                if let Some(sid) = session_id {
                    let mapped = stmt
                        .query_map(params![sid], interaction_from_row)
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                } else {
                    let mapped = stmt
                        .query_map([], interaction_from_row)
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                }
                out
            };
            pending_rows.extend(legacy_interactions);

            for mut row in pending_rows {
                let mut reason = live_interaction_terminal_reason(conn, &row)?;
                if reason.is_none() && row.kind == PAUSE_KIND_PERMISSION_PROMPT {
                    if let Some(exp) = row.expires_at.as_deref().and_then(parse_sqlite_utc) {
                        if exp <= now {
                            reason = Some("Approval deadline expired");
                        }
                    }
                }
                let Some(reason) = reason else { continue };
                repairs.push(json!({
                    "session_id": row.session_id,
                    "interaction_id": row.id,
                    "reason": reason,
                }));
                expire_live_interaction(conn, &mut row, now, reason)?;
            }

            // Repair pointers left behind by older terminalization paths
            let ptr_rows: Vec<(String, String)> = {
                let sql = if session_id.is_some() {
                    "SELECT runtime_key, pending_interaction_id FROM live_runtime_state \
                     WHERE pending_interaction_id IS NOT NULL AND session_id = ?1"
                } else {
                    "SELECT runtime_key, pending_interaction_id FROM live_runtime_state \
                     WHERE pending_interaction_id IS NOT NULL"
                };
                let mut stmt = conn.prepare(sql).map_err(StoreError::from)?;
                let mut out = Vec::new();
                if let Some(sid) = session_id {
                    let mapped = stmt
                        .query_map(params![sid], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                } else {
                    let mapped = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        out.push(r.map_err(StoreError::from)?);
                    }
                }
                out
            };
            for (rk, pid) in ptr_rows {
                let row_info: Option<(String, String, String)> = conn
                    .query_row(
                        "SELECT id, session_id, status FROM live_interaction_requests WHERE request_key = ?1",
                        params![pid],
                        |r| Ok((r.get("id")?, r.get("session_id")?, r.get("status")?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some((iid, sid, st)) = row_info {
                    if st != "pending" && clear_live_interaction_pointer(conn, &rk, &pid, now)? {
                        repairs.push(json!({
                            "session_id": sid,
                            "interaction_id": iid,
                            "reason": "Terminal interaction pointer",
                        }));
                    }
                }
            }

            if dry_run {
                conn.execute_batch("ROLLBACK TO sp_expire_dry; RELEASE sp_expire_dry")
                    .map_err(StoreError::from)?;
            }
            let commit_seq = if !dry_run && (!repairs.is_empty() || !run_repairs.is_empty()) {
                Self::advance_commit_seq(conn, now)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({
                "expired_count": if dry_run { 0 } else { repairs.len() },
                "candidate_count": repairs.len(),
                "run_repair_count": if dry_run { 0 } else { run_repairs.len() },
                "dry_run": dry_run,
                "interactions": repairs,
                "runs": run_repairs,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Mirrors `InteractionsMixin.list_interactions` (caller expires due first).
    pub fn list_interactions(
        &self,
        session_id: &str,
        status: Option<&str>,
        limit: i64,
        now: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let now_str = format_sqlite_naive_utc(now);
        self.with_write_tx(|conn| {
            let mut rows: Vec<InteractionRow> = Vec::new();
            let (sql, use_status, use_now) = match status {
                Some("pending") => (
                    format!(
                        "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
                         WHERE session_id = ?1 AND status = ?2 \
                           AND (expires_at IS NULL OR expires_at > ?3) \
                         ORDER BY last_seen_at DESC, occurred_at DESC, id DESC LIMIT ?4"
                    ),
                    true,
                    true,
                ),
                Some(_) => (
                    format!(
                        "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
                         WHERE session_id = ?1 AND status = ?2 \
                         ORDER BY last_seen_at DESC, occurred_at DESC, id DESC LIMIT ?3"
                    ),
                    true,
                    false,
                ),
                None => (
                    format!(
                        "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
                         WHERE session_id = ?1 \
                         ORDER BY last_seen_at DESC, occurred_at DESC, id DESC LIMIT ?2"
                    ),
                    false,
                    false,
                ),
            };
            {
                let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
                if use_status && use_now {
                    let mapped = stmt
                        .query_map(
                            params![session_id, status.unwrap(), now_str, limit],
                            interaction_from_row,
                        )
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        rows.push(r.map_err(StoreError::from)?);
                    }
                } else if use_status {
                    let mapped = stmt
                        .query_map(
                            params![session_id, status.unwrap(), limit],
                            interaction_from_row,
                        )
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        rows.push(r.map_err(StoreError::from)?);
                    }
                } else {
                    let mapped = stmt
                        .query_map(params![session_id, limit], interaction_from_row)
                        .map_err(StoreError::from)?;
                    for r in mapped {
                        rows.push(r.map_err(StoreError::from)?);
                    }
                }
            }

            let mut result: Vec<Value> = rows.iter().map(interaction_dto).collect();
            if result.is_empty() && matches!(status, None | Some("pending")) {
                let rt_sql = format!(
                    "SELECT {RUNTIME_INTERACTION_COLS} FROM live_runtime_state \
                     WHERE session_id = ?1 ORDER BY updated_at DESC, runtime_version DESC LIMIT 1"
                );
                let rt = conn
                    .query_row(&rt_sql, params![session_id], runtime_state_from_row)
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(ref rt) = rt {
                    if let Some(fb) = runtime_interaction_dto(rt) {
                        result.push(fb);
                    }
                }
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "interactions": result,
                "total": result.len(),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Mirrors `InteractionsMixin.resolve_interaction`.
    pub fn resolve_interaction(
        &self,
        session_id: &str,
        interaction_id: &str,
        status: &str,
        response_payload: &Map<String, Value>,
        response_text: Option<&str>,
        resolved_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let sql = format!(
                "SELECT {INTERACTION_COLS} FROM live_interaction_requests \
                 WHERE id = ?1 AND session_id = ?2"
            );
            let mut row = conn
                .query_row(&sql, params![interaction_id, session_id], interaction_from_row)
                .optional()
                .map_err(StoreError::from)?;
            if row.is_none() {
                let rt_sql = format!(
                    "SELECT {RUNTIME_INTERACTION_COLS} FROM live_runtime_state \
                     WHERE session_id = ?1 ORDER BY updated_at DESC, runtime_version DESC LIMIT 1"
                );
                let rt = conn
                    .query_row(&rt_sql, params![session_id], runtime_state_from_row)
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(ref rt) = rt {
                    if let Some(fb) = runtime_interaction_dto(rt) {
                        if fb.get("id").and_then(|v| v.as_str()) == Some(interaction_id) {
                            if let Some((mat, _)) = materialize_live_interaction(conn, rt, true)? {
                                row = Some(mat);
                            }
                        }
                    }
                }
            }
            let Some(mut row) = row else {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "resolved": false,
                    "reason": "not_found",
                    "interaction": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                }));
            };
            if row.status == "pending" {
                if let Some(term_reason) = live_interaction_terminal_reason(conn, &row)? {
                    expire_live_interaction(conn, &mut row, resolved_at, term_reason)?;
                    let commit_seq = Self::advance_commit_seq(conn, resolved_at)?;
                    return Ok(json!({
                        "found": true,
                        "resolved": false,
                        "reason": "not_pending",
                        "interaction": interaction_dto(&row),
                        "commit_seq": commit_seq.to_string(),
                    }));
                }
            }
            if row.status != "pending" {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": true,
                    "resolved": false,
                    "reason": "not_pending",
                    "interaction": interaction_dto(&row),
                    "commit_seq": commit_seq.to_string(),
                }));
            }
            if row.can_respond == 0 {
                let commit_seq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": true,
                    "resolved": false,
                    "reason": "not_answerable",
                    "interaction": interaction_dto(&row),
                    "commit_seq": commit_seq.to_string(),
                }));
            }

            let expired_before_response = row
                .expires_at
                .as_deref()
                .and_then(parse_sqlite_utc)
                .map_or(false, |exp| exp <= resolved_at && status != "expired");
            let event_status = if expired_before_response {
                "expired"
            } else {
                status
            };
            let mut event_payload = Map::new();
            event_payload.insert("request_key".to_string(), json!(row.request_key));
            event_payload.insert(
                "provider_request_id".to_string(),
                json!(row.provider_request_id),
            );
            event_payload.insert("status".to_string(), json!(event_status));
            if expired_before_response {
                event_payload.insert(
                    "response_payload".to_string(),
                    json!({
                        "permissionDecision": "deny",
                        "permissionDecisionReason": "Approval deadline expired",
                    }),
                );
                event_payload.insert(
                    "response_text".to_string(),
                    json!("Approval deadline expired"),
                );
            } else {
                event_payload.insert(
                    "response_payload".to_string(),
                    Value::Object(response_payload.clone()),
                );
                event_payload.insert("response_text".to_string(), json!(response_text));
            }
            let dedupe_key = format!("interaction-resolution:{interaction_id}:{event_status}");
            apply_live_interaction_event(
                conn,
                &InteractionEventArgs {
                    kind: "pause_resolution",
                    runtime_key: &row.runtime_key,
                    session_id: Some(session_id),
                    run_id: row.run_id.as_deref(),
                    provider: &row.provider,
                    device_id: None,
                    source: "interaction_response",
                    tool_name: None,
                    dedupe_key: &dedupe_key,
                    occurred_at: resolved_at,
                    payload: &event_payload,
                },
            )?;
            touch_live_session_from_runtime_event(
                conn,
                Some(session_id),
                &row.provider,
                None,
                resolved_at,
            )?;

            let reloaded = conn
                .query_row(&sql, params![interaction_id, session_id], interaction_from_row)
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, resolved_at)?;
            Ok(json!({
                "found": true,
                "resolved": !expired_before_response,
                "reason": if expired_before_response { Value::String("not_pending".into()) } else { Value::Null },
                "interaction": interaction_dto(&reloaded),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Mirrors `InteractionsMixin.read_interaction_decision`.
    pub fn read_interaction_decision(
        &self,
        session_id: &str,
        interaction_id: Option<&str>,
        request_key: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let decision_from_row = |r: &Row<'_>| {
                Ok((
                    r.get("status")?,
                    r.get("expires_at")?,
                    r.get("response_payload_json")?,
                    r.get("response_text")?,
                ))
            };
            let row: Option<(String, Option<String>, Option<String>, Option<String>)> =
                if let Some(iid) = interaction_id {
                    conn.query_row(
                        "SELECT status, expires_at, response_payload_json, response_text \
                         FROM live_interaction_requests \
                         WHERE session_id = ?1 AND kind = 'permission_prompt' \
                           AND source IN ('claude_permission_gate', 'cursor_permission_gate') \
                           AND id = ?2",
                        params![session_id, iid],
                        decision_from_row,
                    )
                    .optional()
                    .map_err(StoreError::from)?
                } else {
                    conn.query_row(
                        "SELECT status, expires_at, response_payload_json, response_text \
                         FROM live_interaction_requests \
                         WHERE session_id = ?1 AND kind = 'permission_prompt' \
                           AND source IN ('claude_permission_gate', 'cursor_permission_gate') \
                           AND request_key = ?2",
                        params![session_id, request_key.unwrap_or("")],
                        decision_from_row,
                    )
                    .optional()
                    .map_err(StoreError::from)?
                };

            let commit_seq = Self::current_commit_seq(conn)?;
            let Some((status, expires_at, resp_json, resp_text)) = row else {
                return Ok(json!({
                    "found": false,
                    "resolved": false,
                    "decision": Value::Null,
                    "reason": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                }));
            };
            let expired = status == "pending"
                && expires_at
                    .as_deref()
                    .and_then(parse_sqlite_utc)
                    .map_or(false, |exp| exp <= now);
            if expired {
                return Ok(json!({
                    "found": true,
                    "resolved": true,
                    "decision": "deny",
                    "reason": "Approval deadline expired",
                    "commit_seq": commit_seq.to_string(),
                }));
            }
            if status == "pending" {
                return Ok(json!({
                    "found": true,
                    "resolved": false,
                    "decision": Value::Null,
                    "reason": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                }));
            }
            let resp_obj = resp_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let raw_dec = resp_obj
                .get("permissionDecision")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let reason = resp_obj
                .get("permissionDecisionReason")
                .and_then(|v| if v.is_null() { None } else { Some(v.clone()) })
                .or_else(|| resp_text.map(Value::String))
                .unwrap_or(Value::Null);
            Ok(json!({
                "found": true,
                "resolved": true,
                "decision": if raw_dec == "allow" { "allow" } else { "deny" },
                "reason": reason,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
