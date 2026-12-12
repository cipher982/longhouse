//! SQLite helpers for live interactions (`live_interaction_requests`),
//! live previews (`live_session_live_previews`), and `live_sessions` liveness
//! touches during `session.runtime.apply.v2`.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::interactions::EXECUTION_OWNED_REPLY_TRANSPORTS;
use longhouse_catalog_core::runtime_events::{
    build_pause_runtime_projection, candidate_should_replace, clean_opt_str,
    is_execution_terminal, parse_bool_loose, pause_interaction_id, pause_runtime_request_key,
    request_payload_from_event_payload, terminal_interaction_status, LivePreviewCandidate,
    RuntimeEventInput, EVENT_ORIGIN_LIVE_PROVISIONAL, PAUSE_KIND_PERMISSION_PROMPT,
    PAUSE_KIND_STRUCTURED_QUESTION, REPLY_TRANSPORT_CLAUDE_PULL, REPLY_TRANSPORT_CURSOR_POLL,
    REPLY_TRANSPORT_MANAGED_PUSH,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso as format_iso_utc, format_sqlite_naive_utc,
    parse_sqlite_utc as parse_iso_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::store::StoreError;

/// In-memory view of one `live_runtime_state` row for interaction/reducer updates.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeStateRow {
    pub runtime_key: String,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub run_id: Option<String>,
    pub provider: String,
    pub device_id: Option<String>,
    pub phase: String,
    pub phase_source: String,
    pub active_tool: Option<String>,
    pub phase_started_at: Option<DateTime<Utc>>,
    pub execution_started_at: Option<DateTime<Utc>>,
    pub last_runtime_signal_at: Option<DateTime<Utc>>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub last_live_at: Option<DateTime<Utc>>,
    pub timeline_anchor_at: Option<DateTime<Utc>>,
    pub freshness_expires_at: Option<DateTime<Utc>>,
    pub terminal_state: Option<String>,
    pub terminal_reason: Option<String>,
    pub terminal_source: Option<String>,
    pub terminal_at: Option<DateTime<Utc>>,
    pub runtime_version: i64,
    pub last_asserted_at: Option<DateTime<Utc>>,
    pub pending_interaction_id: Option<String>,
    pub pending_interaction_kind: Option<String>,
    pub pending_interaction_opened_at: Option<DateTime<Utc>>,
    pub pending_interaction_updated_at: Option<DateTime<Utc>>,
    pub pending_interaction_can_respond: i64,
    pub pending_interaction_projection_json: Option<Value>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
struct InteractionRow {
    id: String,
    session_id: String,
    runtime_key: String,
    run_id: Option<String>,
    provider: String,
    request_key: String,
    provider_request_id: Option<String>,
    source: Option<String>,
    reply_transport: Option<String>,
    kind: String,
    status: String,
    can_respond: i64,
    request_payload_json: Option<Value>,
    projection_json: Option<Value>,
    response_payload_json: Option<Value>,
    response_text: Option<String>,
    occurred_at: Option<DateTime<Utc>>,
    resolved_at: Option<DateTime<Utc>>,
    last_seen_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
    created_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
}

fn execution_owned_interaction(row: &InteractionRow) -> bool {
    row.kind == PAUSE_KIND_PERMISSION_PROMPT
        || row
            .reply_transport
            .as_deref()
            .is_some_and(|t| EXECUTION_OWNED_REPLY_TRANSPORTS.contains(&t))
}

fn decode_json_opt(raw: Option<String>) -> Option<Value> {
    raw.and_then(|s| serde_json::from_str(&s).ok())
}

fn encode_json_opt(val: &Option<Value>) -> Option<String> {
    val.as_ref().and_then(|v| serde_json::to_string(v).ok())
}

fn fmt_opt(dt: Option<DateTime<Utc>>) -> Option<String> {
    dt.map(format_sqlite_naive_utc)
}

fn parse_opt(s: Option<String>) -> Option<DateTime<Utc>> {
    s.as_deref().and_then(parse_sqlite_utc)
}

pub(crate) fn load_runtime_state(
    conn: &Connection,
    runtime_key: &str,
) -> Result<Option<RuntimeStateRow>, StoreError> {
    conn.query_row(
        "SELECT runtime_key, session_id, thread_id, run_id, provider, device_id, \
                phase, phase_source, active_tool, phase_started_at, execution_started_at, \
                last_runtime_signal_at, last_progress_at, last_live_at, timeline_anchor_at, \
                freshness_expires_at, terminal_state, terminal_reason, terminal_source, \
                terminal_at, runtime_version, last_asserted_at, \
                pending_interaction_id, pending_interaction_kind, \
                pending_interaction_opened_at, pending_interaction_updated_at, \
                pending_interaction_can_respond, pending_interaction_projection_json, \
                updated_at \
         FROM live_runtime_state WHERE runtime_key = ?1",
        [runtime_key],
        |r| {
            Ok(RuntimeStateRow {
                runtime_key: r.get(0)?,
                session_id: r.get(1)?,
                thread_id: r.get(2)?,
                run_id: r.get(3)?,
                provider: r.get(4)?,
                device_id: r.get(5)?,
                phase: r.get(6)?,
                phase_source: r.get(7)?,
                active_tool: r.get(8)?,
                phase_started_at: parse_opt(r.get(9)?),
                execution_started_at: parse_opt(r.get(10)?),
                last_runtime_signal_at: parse_opt(r.get(11)?),
                last_progress_at: parse_opt(r.get(12)?),
                last_live_at: parse_opt(r.get(13)?),
                timeline_anchor_at: parse_opt(r.get(14)?),
                freshness_expires_at: parse_opt(r.get(15)?),
                terminal_state: r.get(16)?,
                terminal_reason: r.get(17)?,
                terminal_source: r.get(18)?,
                terminal_at: parse_opt(r.get(19)?),
                runtime_version: r.get::<_, Option<i64>>(20)?.unwrap_or(0),
                last_asserted_at: parse_opt(r.get(21)?),
                pending_interaction_id: r.get(22)?,
                pending_interaction_kind: r.get(23)?,
                pending_interaction_opened_at: parse_opt(r.get(24)?),
                pending_interaction_updated_at: parse_opt(r.get(25)?),
                pending_interaction_can_respond: r.get::<_, Option<i64>>(26)?.unwrap_or(0),
                pending_interaction_projection_json: decode_json_opt(r.get(27)?),
                updated_at: parse_opt(r.get(28)?),
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

pub(crate) fn save_runtime_state(
    conn: &Connection,
    s: &RuntimeStateRow,
    now_ts: &str,
) -> Result<(), StoreError> {
    let upd_ts = s.updated_at.map(format_sqlite_naive_utc).unwrap_or_else(|| now_ts.to_string());
    conn.execute(
        "INSERT INTO live_runtime_state ( \
            runtime_key, session_id, thread_id, run_id, provider, device_id, \
            phase, phase_source, active_tool, phase_started_at, execution_started_at, \
            last_runtime_signal_at, last_progress_at, last_live_at, timeline_anchor_at, \
            freshness_expires_at, terminal_state, terminal_reason, terminal_source, \
            terminal_at, runtime_version, last_asserted_at, \
            pending_interaction_id, pending_interaction_kind, \
            pending_interaction_opened_at, pending_interaction_updated_at, \
            pending_interaction_can_respond, pending_interaction_projection_json, \
            updated_at \
         ) VALUES ( \
            ?1, ?2, ?3, ?4, ?5, ?6, \
            ?7, ?8, ?9, ?10, ?11, \
            ?12, ?13, ?14, ?15, \
            ?16, ?17, ?18, ?19, \
            ?20, ?21, ?22, \
            ?23, ?24, ?25, ?26, ?27, ?28, ?29 \
         ) ON CONFLICT(runtime_key) DO UPDATE SET \
            session_id = excluded.session_id, \
            thread_id = excluded.thread_id, \
            run_id = excluded.run_id, \
            provider = excluded.provider, \
            device_id = excluded.device_id, \
            phase = excluded.phase, \
            phase_source = excluded.phase_source, \
            active_tool = excluded.active_tool, \
            phase_started_at = excluded.phase_started_at, \
            execution_started_at = excluded.execution_started_at, \
            last_runtime_signal_at = excluded.last_runtime_signal_at, \
            last_progress_at = excluded.last_progress_at, \
            last_live_at = excluded.last_live_at, \
            timeline_anchor_at = excluded.timeline_anchor_at, \
            freshness_expires_at = excluded.freshness_expires_at, \
            terminal_state = excluded.terminal_state, \
            terminal_reason = excluded.terminal_reason, \
            terminal_source = excluded.terminal_source, \
            terminal_at = excluded.terminal_at, \
            runtime_version = excluded.runtime_version, \
            last_asserted_at = excluded.last_asserted_at, \
            pending_interaction_id = excluded.pending_interaction_id, \
            pending_interaction_kind = excluded.pending_interaction_kind, \
            pending_interaction_opened_at = excluded.pending_interaction_opened_at, \
            pending_interaction_updated_at = excluded.pending_interaction_updated_at, \
            pending_interaction_can_respond = excluded.pending_interaction_can_respond, \
            pending_interaction_projection_json = excluded.pending_interaction_projection_json, \
            updated_at = excluded.updated_at",
        params![
            s.runtime_key,
            s.session_id,
            s.thread_id,
            s.run_id,
            s.provider,
            s.device_id,
            s.phase,
            s.phase_source,
            s.active_tool,
            fmt_opt(s.phase_started_at),
            fmt_opt(s.execution_started_at),
            fmt_opt(s.last_runtime_signal_at),
            fmt_opt(s.last_progress_at),
            fmt_opt(s.last_live_at),
            fmt_opt(s.timeline_anchor_at),
            fmt_opt(s.freshness_expires_at),
            s.terminal_state,
            s.terminal_reason,
            s.terminal_source,
            fmt_opt(s.terminal_at),
            s.runtime_version,
            fmt_opt(s.last_asserted_at),
            s.pending_interaction_id,
            s.pending_interaction_kind,
            fmt_opt(s.pending_interaction_opened_at),
            fmt_opt(s.pending_interaction_updated_at),
            s.pending_interaction_can_respond,
            encode_json_opt(&s.pending_interaction_projection_json),
            upd_ts,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn load_interaction_by_request_key(
    conn: &Connection,
    request_key: &str,
) -> Result<Option<InteractionRow>, StoreError> {
    conn.query_row(
        "SELECT id, session_id, runtime_key, run_id, provider, request_key, \
                provider_request_id, source, reply_transport, kind, status, \
                can_respond, request_payload_json, projection_json, \
                response_payload_json, response_text, occurred_at, resolved_at, \
                last_seen_at, expires_at, created_at, updated_at \
         FROM live_interaction_requests WHERE request_key = ?1",
        [request_key],
        |r| {
            Ok(InteractionRow {
                id: r.get(0)?,
                session_id: r.get(1)?,
                runtime_key: r.get(2)?,
                run_id: r.get(3)?,
                provider: r.get(4)?,
                request_key: r.get(5)?,
                provider_request_id: r.get(6)?,
                source: r.get(7)?,
                reply_transport: r.get(8)?,
                kind: r.get(9)?,
                status: r.get(10)?,
                can_respond: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                request_payload_json: decode_json_opt(r.get(12)?),
                projection_json: decode_json_opt(r.get(13)?),
                response_payload_json: decode_json_opt(r.get(14)?),
                response_text: r.get(15)?,
                occurred_at: parse_opt(r.get(16)?),
                resolved_at: parse_opt(r.get(17)?),
                last_seen_at: parse_opt(r.get(18)?),
                expires_at: parse_opt(r.get(19)?),
                created_at: parse_opt(r.get(20)?),
                updated_at: parse_opt(r.get(21)?),
            })
        },
    )
    .optional()
    .map_err(StoreError::from)
}

fn save_interaction(conn: &Connection, row: &InteractionRow) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO live_interaction_requests ( \
            id, session_id, runtime_key, run_id, provider, request_key, \
            provider_request_id, source, reply_transport, kind, status, \
            can_respond, request_payload_json, projection_json, \
            response_payload_json, response_text, occurred_at, resolved_at, \
            last_seen_at, expires_at, created_at, updated_at \
         ) VALUES ( \
            ?1, ?2, ?3, ?4, ?5, ?6, \
            ?7, ?8, ?9, ?10, ?11, \
            ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
            ?19, ?20, ?21, ?22 \
         ) ON CONFLICT(id) DO UPDATE SET \
            session_id = excluded.session_id, \
            runtime_key = excluded.runtime_key, \
            run_id = excluded.run_id, \
            provider = excluded.provider, \
            request_key = excluded.request_key, \
            provider_request_id = excluded.provider_request_id, \
            source = excluded.source, \
            reply_transport = excluded.reply_transport, \
            kind = excluded.kind, \
            status = excluded.status, \
            can_respond = excluded.can_respond, \
            request_payload_json = excluded.request_payload_json, \
            projection_json = excluded.projection_json, \
            response_payload_json = excluded.response_payload_json, \
            response_text = excluded.response_text, \
            occurred_at = excluded.occurred_at, \
            resolved_at = excluded.resolved_at, \
            last_seen_at = excluded.last_seen_at, \
            expires_at = excluded.expires_at, \
            updated_at = excluded.updated_at",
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
            encode_json_opt(&row.request_payload_json),
            encode_json_opt(&row.projection_json),
            encode_json_opt(&row.response_payload_json),
            row.response_text,
            fmt_opt(row.occurred_at),
            fmt_opt(row.resolved_at),
            fmt_opt(row.last_seen_at),
            fmt_opt(row.expires_at),
            fmt_opt(row.created_at),
            fmt_opt(row.updated_at),
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn clear_live_interaction_pointer(
    state: &mut RuntimeStateRow,
    request_key: &str,
    occurred_at: DateTime<Utc>,
) -> bool {
    if state.pending_interaction_id.as_deref() != Some(request_key) {
        return false;
    }
    state.pending_interaction_id = None;
    state.pending_interaction_kind = None;
    state.pending_interaction_opened_at = None;
    state.pending_interaction_projection_json = None;
    state.pending_interaction_can_respond = 0;
    state.pending_interaction_updated_at = Some(
        state
            .pending_interaction_updated_at
            .map(|p| p.max(occurred_at))
            .unwrap_or(occurred_at),
    );
    state.runtime_version += 1;
    state.updated_at = Some(
        state
            .updated_at
            .map(|p| p.max(occurred_at))
            .unwrap_or(occurred_at),
    );
    true
}

fn live_interaction_terminal_reason(
    conn: &Connection,
    row: &InteractionRow,
    state_override: Option<&RuntimeStateRow>,
) -> Result<Option<&'static str>, StoreError> {
    if !execution_owned_interaction(row) {
        return Ok(None);
    }
    if let Some(ref run_id) = row.run_id {
        let run_row: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT thread_id, ended_at FROM live_session_runs WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        if let Some((thread_id, ended_at)) = run_row {
            if ended_at.is_some() {
                let thread_sid: Option<String> = conn
                    .query_row(
                        "SELECT session_id FROM live_session_threads WHERE id = ?1",
                        [&thread_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if thread_sid.as_deref() == Some(row.session_id.as_str()) {
                    return Ok(Some("Owning execution ended"));
                }
            }
        }
    }
    let loaded_state;
    let state = match state_override {
        Some(s) => s,
        None => {
            loaded_state = load_runtime_state(conn, &row.runtime_key)?;
            match loaded_state.as_ref() {
                Some(s) => s,
                None => return Ok(None),
            }
        }
    };
    if state.session_id.as_deref() != Some(row.session_id.as_str()) {
        return Ok(None);
    }
    let is_exec_transport = row
        .reply_transport
        .as_deref()
        .is_some_and(|t| EXECUTION_OWNED_REPLY_TRANSPORTS.contains(&t));
    if is_exec_transport && state.phase == "idle" {
        if let (Some(resumed_at), Some(last_seen_at), Some(progress_at)) =
            (state.execution_started_at, row.last_seen_at, state.last_progress_at)
        {
            let run_matches = row.run_id.is_none()
                || state.run_id.is_none()
                || row.run_id == state.run_id;
            if resumed_at > last_seen_at && progress_at >= resumed_at && run_matches {
                return Ok(Some("Provider continued after the interaction"));
            }
        }
    }
    let Some(ref tstate) = state.terminal_state else {
        return Ok(None);
    };
    if !is_execution_terminal(tstate) {
        return Ok(None);
    }
    if row.run_id.is_some() && state.run_id.is_some() {
        return Ok(if row.run_id == state.run_id {
            Some("Owning execution ended")
        } else {
            None
        });
    }
    if let (Some(term_at), Some(last_seen)) = (state.terminal_at, row.last_seen_at) {
        if last_seen <= term_at {
            return Ok(Some("Owning execution ended"));
        }
    }
    Ok(None)
}

fn expire_live_interaction(
    conn: &Connection,
    row: &mut InteractionRow,
    state_opt: Option<&mut RuntimeStateRow>,
    occurred_at: DateTime<Utc>,
    reason: &str,
    now_ts: &str,
) -> Result<(), StoreError> {
    row.status = "expired".to_string();
    row.can_respond = 0;
    row.resolved_at = Some(occurred_at);
    row.last_seen_at = Some(row.last_seen_at.map(|p| p.max(occurred_at)).unwrap_or(occurred_at));
    row.updated_at = Some(occurred_at);
    row.response_payload_json = Some(json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }));
    row.response_text = Some(reason.to_string());
    save_interaction(conn, row)?;
    if let Some(st) = state_opt {
        if clear_live_interaction_pointer(st, &row.request_key, occurred_at) {
            save_runtime_state(conn, st, now_ts)?;
        }
    } else if let Some(mut st) = load_runtime_state(conn, &row.runtime_key)? {
        if clear_live_interaction_pointer(&mut st, &row.request_key, occurred_at) {
            save_runtime_state(conn, &st, now_ts)?;
        }
    }
    Ok(())
}

fn materialize_live_interaction(
    conn: &Connection,
    state: &RuntimeStateRow,
) -> Result<Option<InteractionRow>, StoreError> {
    let Some(ref pending_id) = state.pending_interaction_id else {
        return Ok(None);
    };
    let Some(ref session_id) = state.session_id else {
        return Ok(None);
    };
    if let Some(existing) = load_interaction_by_request_key(conn, pending_id)? {
        return Ok(Some(existing));
    }
    let Some(Value::Object(ref proj)) = state.pending_interaction_projection_json else {
        return Ok(None);
    };
    let Some(occurred_at) = state.pending_interaction_opened_at else {
        return Ok(None);
    };
    let provider = state.provider.clone();
    let kind = state
        .pending_interaction_kind
        .clone()
        .or_else(|| proj.get("kind").and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string());
    let (source, transport) = if kind == PAUSE_KIND_PERMISSION_PROMPT {
        match provider.as_str() {
            "claude" => (Some("claude_permission_gate".to_string()), Some(REPLY_TRANSPORT_CLAUDE_PULL.to_string())),
            "cursor" => (Some("cursor_permission_gate".to_string()), Some(REPLY_TRANSPORT_CURSOR_POLL.to_string())),
            "opencode" => (Some("opencode_bridge".to_string()), Some(REPLY_TRANSPORT_MANAGED_PUSH.to_string())),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    let prefix = format!("{provider}:{}:", state.runtime_key);
    let provider_req_id = pending_id.strip_prefix(&prefix).map(str::to_string);
    let id = proj
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| pause_interaction_id(pending_id));
    let last_seen = state.pending_interaction_updated_at.unwrap_or(occurred_at);
    let expires_at = proj
        .get("expires_at")
        .and_then(|v| v.as_str())
        .and_then(parse_iso_utc);
    Ok(Some(InteractionRow {
        id,
        session_id: session_id.clone(),
        runtime_key: state.runtime_key.clone(),
        run_id: proj.get("run_id").and_then(|v| v.as_str()).map(str::to_string),
        provider,
        request_key: pending_id.clone(),
        provider_request_id: provider_req_id,
        source,
        reply_transport: transport,
        kind,
        status: "pending".to_string(),
        can_respond: if state.pending_interaction_can_respond != 0 { 1 } else { 0 },
        request_payload_json: Some(Value::Object(Map::new())),
        projection_json: Some(Value::Object(proj.clone())),
        response_payload_json: None,
        response_text: None,
        occurred_at: Some(occurred_at),
        resolved_at: None,
        last_seen_at: Some(last_seen),
        expires_at,
        created_at: Some(occurred_at),
        updated_at: Some(last_seen),
    }))
}

pub(crate) fn expire_live_interactions_for_terminal(
    conn: &Connection,
    event: &RuntimeEventInput,
    now_ts: &str,
) -> Result<usize, StoreError> {
    let tstate = event
        .payload
        .get("terminal_state")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if !is_execution_terminal(tstate) {
        return Ok(0);
    }
    let state = load_runtime_state(conn, &event.runtime_key)?;
    let materialized = match state.as_ref() {
        Some(st) => materialize_live_interaction(conn, st)?,
        None => None,
    };
    let mut rows: Vec<InteractionRow> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, session_id, runtime_key, run_id, provider, request_key, \
                        provider_request_id, source, reply_transport, kind, status, \
                        can_respond, request_payload_json, projection_json, \
                        response_payload_json, response_text, occurred_at, resolved_at, \
                        last_seen_at, expires_at, created_at, updated_at \
                 FROM live_interaction_requests \
                 WHERE runtime_key = ?1 AND status = 'pending'",
            )
            .map_err(StoreError::from)?;
        let mapped = stmt
            .query_map([&event.runtime_key], |r| {
                Ok(InteractionRow {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    runtime_key: r.get(2)?,
                    run_id: r.get(3)?,
                    provider: r.get(4)?,
                    request_key: r.get(5)?,
                    provider_request_id: r.get(6)?,
                    source: r.get(7)?,
                    reply_transport: r.get(8)?,
                    kind: r.get(9)?,
                    status: r.get(10)?,
                    can_respond: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                    request_payload_json: decode_json_opt(r.get(12)?),
                    projection_json: decode_json_opt(r.get(13)?),
                    response_payload_json: decode_json_opt(r.get(14)?),
                    response_text: r.get(15)?,
                    occurred_at: parse_opt(r.get(16)?),
                    resolved_at: parse_opt(r.get(17)?),
                    last_seen_at: parse_opt(r.get(18)?),
                    expires_at: parse_opt(r.get(19)?),
                    created_at: parse_opt(r.get(20)?),
                    updated_at: parse_opt(r.get(21)?),
                })
            })
            .map_err(StoreError::from)?;
        for r in mapped {
            rows.push(r.map_err(StoreError::from)?);
        }
    }
    if let Some(mat) = materialized {
        if mat.status == "pending" && !rows.iter().any(|r| r.request_key == mat.request_key) {
            rows.push(mat);
        }
    }
    let mut expired = 0usize;
    for mut row in rows {
        let Some(reason) = live_interaction_terminal_reason(conn, &row, state.as_ref())? else {
            continue;
        };
        if let Some(ref esid) = event.session_id {
            if esid != &row.session_id {
                continue;
            }
        }
        expire_live_interaction(conn, &mut row, None, event.occurred_at, reason, now_ts)?;
        expired += 1;
    }
    Ok(expired)
}

pub(crate) fn maybe_expire_pending_interaction_after_phase_or_progress(
    conn: &Connection,
    event: &RuntimeEventInput,
    now_ts: &str,
) -> Result<(), StoreError> {
    let Some(state) = load_runtime_state(conn, &event.runtime_key)? else {
        return Ok(());
    };
    let Some(ref pending_id) = state.pending_interaction_id else {
        return Ok(());
    };
    let Some(mut interaction) = load_interaction_by_request_key(conn, pending_id)? else {
        return Ok(());
    };
    if interaction.status != "pending" {
        return Ok(());
    }
    if let Some(reason) = live_interaction_terminal_reason(conn, &interaction, Some(&state))? {
        expire_live_interaction(conn, &mut interaction, None, event.occurred_at, reason, now_ts)?;
    }
    Ok(())
}

pub(crate) fn apply_live_interaction_event(
    conn: &Connection,
    event: &RuntimeEventInput,
    state: &mut RuntimeStateRow,
    now_ts: &str,
) -> Result<bool, StoreError> {
    let request_key = pause_runtime_request_key(event);
    let occurred_at = event.occurred_at;
    let mut row_opt = load_interaction_by_request_key(conn, &request_key)?;

    if event.kind == "pause_resolution" {
        if row_opt.is_none() && state.pending_interaction_id.as_deref() == Some(request_key.as_str()) {
            row_opt = materialize_live_interaction(conn, state)?;
        }
        let Some(mut row) = row_opt else {
            // Early resolution without request: record terminal tombstone if provider_request_id present.
            let provider_req_id = clean_opt_str(event.payload.get("provider_request_id"))
                .or_else(|| clean_opt_str(event.payload.get("request_id")));
            if let (Some(sid), Some(preq)) = (event.session_id.as_deref(), provider_req_id) {
                let provider_ref = event
                    .payload
                    .get("provider_ref")
                    .or_else(|| event.payload.get("provider_ref_json"))
                    .and_then(|v| v.as_object());
                let mut proj = build_pause_runtime_projection(event);
                let status = terminal_interaction_status(
                    event
                        .payload
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("resolved"),
                );
                proj.insert("run_id".to_string(), json!(event.run_id));
                proj.insert("status".to_string(), json!(status));
                proj.insert("resolved_at".to_string(), json!(format_iso_utc(occurred_at)));
                let id = proj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| pause_interaction_id(&request_key));
                let expires_at = proj
                    .get("expires_at")
                    .and_then(|v| v.as_str())
                    .and_then(parse_iso_utc);
                let tombstone = InteractionRow {
                    id,
                    session_id: sid.to_string(),
                    runtime_key: event.runtime_key.trim().to_string(),
                    run_id: event.run_id.clone(),
                    provider: {
                        let p = event.provider.trim();
                        if p.is_empty() { "unknown".to_string() } else { p.to_string() }
                    },
                    request_key: request_key.clone(),
                    provider_request_id: Some(preq),
                    source: provider_ref
                        .and_then(|m| clean_opt_str(m.get("source")))
                        .or_else(|| {
                            let s = event.source.trim();
                            if s.is_empty() { None } else { Some(s.to_string()) }
                        }),
                    reply_transport: provider_ref.and_then(|m| clean_opt_str(m.get("reply_transport"))),
                    kind: clean_opt_str(event.payload.get("kind"))
                        .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string()),
                    status: status.to_string(),
                    can_respond: 0,
                    request_payload_json: Some(Value::Object(request_payload_from_event_payload(
                        &event.payload,
                    ))),
                    projection_json: Some(Value::Object(proj)),
                    response_payload_json: None,
                    response_text: clean_opt_str(event.payload.get("response_text"))
                        .or_else(|| clean_opt_str(event.payload.get("message"))),
                    occurred_at: Some(occurred_at),
                    resolved_at: Some(occurred_at),
                    last_seen_at: Some(occurred_at),
                    expires_at,
                    created_at: Some(occurred_at),
                    updated_at: Some(occurred_at),
                };
                save_interaction(conn, &tombstone)?;
            }
            return Ok(false);
        };
        if row.status != "pending"
            || row.last_seen_at.is_some_and(|ls| ls > occurred_at)
        {
            return Ok(false);
        }
        row.status = terminal_interaction_status(
            event
                .payload
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("resolved"),
        )
        .to_string();
        row.can_respond = 0;
        row.response_payload_json = event
            .payload
            .get("response_payload")
            .or_else(|| event.payload.get("response_payload_json"))
            .and_then(|v| v.as_object())
            .filter(|m| !m.is_empty())
            .map(|m| Value::Object(m.clone()));
        row.response_text = clean_opt_str(event.payload.get("response_text"))
            .or_else(|| clean_opt_str(event.payload.get("message")));
        row.resolved_at = Some(occurred_at);
        row.last_seen_at = Some(occurred_at);
        row.updated_at = Some(occurred_at);
        save_interaction(conn, &row)?;
        clear_live_interaction_pointer(state, &request_key, occurred_at);
        save_runtime_state(conn, state, now_ts)?;
        return Ok(true);
    }

    // pause_request
    let Some(ref session_id) = event.session_id else {
        return Ok(false);
    };
    if let Some(ref existing) = row_opt {
        if existing.status != "pending"
            || existing.last_seen_at.is_some_and(|ls| ls >= occurred_at)
        {
            return Ok(false);
        }
    }
    let mut projection = build_pause_runtime_projection(event);
    let provider_ref = event
        .payload
        .get("provider_ref")
        .or_else(|| event.payload.get("provider_ref_json"))
        .and_then(|v| v.as_object());
    let mut run_id = event.run_id.clone();
    if run_id.is_none() {
        if let Some(ref srun) = state.run_id {
            let run_started: Option<DateTime<Utc>> = conn
                .query_row(
                    "SELECT started_at FROM live_session_runs WHERE id = ?1",
                    [srun],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(StoreError::from)?
                .flatten()
                .as_deref()
                .and_then(parse_sqlite_utc);
            let started_ok = run_started.is_none_or(|st| st <= occurred_at);
            let terminal_ok = state.terminal_at.is_none_or(|ta| occurred_at <= ta);
            if started_ok && terminal_ok {
                run_id = Some(srun.clone());
            }
        }
    }
    projection.insert("run_id".to_string(), json!(run_id));
    let id = row_opt
        .as_ref()
        .map(|r| r.id.clone())
        .or_else(|| projection.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_else(|| pause_interaction_id(&request_key));
    let created_at = row_opt
        .as_ref()
        .and_then(|r| r.created_at)
        .unwrap_or(occurred_at);
    let expires_at = projection
        .get("expires_at")
        .and_then(|v| v.as_str())
        .and_then(parse_iso_utc);
    let kind = clean_opt_str(event.payload.get("kind"))
        .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string());
    let can_respond = if parse_bool_loose(event.payload.get("can_respond")) { 1 } else { 0 };
    let mut row = InteractionRow {
        id,
        session_id: session_id.clone(),
        runtime_key: event.runtime_key.clone(),
        run_id,
        provider: event.provider.clone(),
        request_key: request_key.clone(),
        provider_request_id: clean_opt_str(event.payload.get("provider_request_id"))
            .or_else(|| clean_opt_str(event.payload.get("request_id"))),
        source: provider_ref
            .and_then(|m| clean_opt_str(m.get("source")))
            .or_else(|| Some(event.source.clone())),
        reply_transport: provider_ref.and_then(|m| clean_opt_str(m.get("reply_transport"))),
        kind: kind.clone(),
        status: "pending".to_string(),
        can_respond,
        request_payload_json: Some(Value::Object(request_payload_from_event_payload(
            &event.payload,
        ))),
        projection_json: Some(Value::Object(projection.clone())),
        response_payload_json: None,
        response_text: None,
        occurred_at: Some(occurred_at),
        resolved_at: None,
        last_seen_at: Some(occurred_at),
        expires_at,
        created_at: Some(created_at),
        updated_at: Some(occurred_at),
    };
    save_interaction(conn, &row)?;
    let mut reason = live_interaction_terminal_reason(conn, &row, Some(state))?;
    let watermark = state.pending_interaction_updated_at;
    if reason.is_none()
        && watermark.is_some_and(|w| occurred_at <= w)
        && execution_owned_interaction(&row)
    {
        reason = Some("Superseded by a newer provider interaction");
    }
    if let Some(r) = reason {
        expire_live_interaction(conn, &mut row, Some(state), occurred_at, r, now_ts)?;
        return Ok(true);
    }
    let single_active = event
        .payload
        .get("single_active")
        .map(|v| parse_bool_loose(Some(v)))
        .unwrap_or(true);
    if single_active {
        let occurred_ts = format_sqlite_naive_utc(occurred_at);
        let mut prev_rows: Vec<InteractionRow> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, runtime_key, run_id, provider, request_key, \
                            provider_request_id, source, reply_transport, kind, status, \
                            can_respond, request_payload_json, projection_json, \
                            response_payload_json, response_text, occurred_at, resolved_at, \
                            last_seen_at, expires_at, created_at, updated_at \
                     FROM live_interaction_requests \
                     WHERE runtime_key = ?1 AND request_key != ?2 \
                       AND status = 'pending' AND last_seen_at <= ?3",
                )
                .map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params![&event.runtime_key, &request_key, &occurred_ts], |r| {
                    Ok(InteractionRow {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        runtime_key: r.get(2)?,
                        run_id: r.get(3)?,
                        provider: r.get(4)?,
                        request_key: r.get(5)?,
                        provider_request_id: r.get(6)?,
                        source: r.get(7)?,
                        reply_transport: r.get(8)?,
                        kind: r.get(9)?,
                        status: r.get(10)?,
                        can_respond: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                        request_payload_json: decode_json_opt(r.get(12)?),
                        projection_json: decode_json_opt(r.get(13)?),
                        response_payload_json: decode_json_opt(r.get(14)?),
                        response_text: r.get(15)?,
                        occurred_at: parse_opt(r.get(16)?),
                        resolved_at: parse_opt(r.get(17)?),
                        last_seen_at: parse_opt(r.get(18)?),
                        expires_at: parse_opt(r.get(19)?),
                        created_at: parse_opt(r.get(20)?),
                        updated_at: parse_opt(r.get(21)?),
                    })
                })
                .map_err(StoreError::from)?;
            for pr in mapped {
                prev_rows.push(pr.map_err(StoreError::from)?);
            }
        }
        for mut prev in prev_rows {
            if prev.kind == row.kind
                && execution_owned_interaction(&prev) == execution_owned_interaction(&row)
            {
                expire_live_interaction(
                    conn,
                    &mut prev,
                    Some(state),
                    occurred_at,
                    "Superseded by a newer provider interaction",
                    now_ts,
                )?;
            }
        }
    }
    if watermark.is_some_and(|w| occurred_at <= w) {
        return Ok(true);
    }
    state.pending_interaction_id = Some(request_key);
    state.pending_interaction_kind = Some(row.kind);
    state.pending_interaction_opened_at = Some(occurred_at);
    state.pending_interaction_updated_at = Some(occurred_at);
    state.pending_interaction_can_respond = row.can_respond;
    state.pending_interaction_projection_json = row.projection_json;
    state.runtime_version += 1;
    state.updated_at = Some(
        state
            .updated_at
            .map(|p| p.max(occurred_at))
            .unwrap_or(occurred_at),
    );
    save_runtime_state(conn, state, now_ts)?;
    Ok(true)
}

/// Mirrors `upsert_live_session_live_preview`.
pub(crate) fn upsert_live_session_live_preview(
    conn: &Connection,
    cand: &LivePreviewCandidate,
    now_ts: &str,
) -> Result<bool, StoreError> {
    if cand.kind == "thinking" {
        return Ok(false);
    }
    let existing: Option<(
        String,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = conn
        .query_row(
            "SELECT turn_key, seq, preview_observed_at, last_observation_id, superseded_at, \
                    tool_name, tool_input_json, tool_output_text \
             FROM live_session_live_previews WHERE session_id = ?1",
            [&cand.session_id],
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

    let cand_obs_ts = format_sqlite_naive_utc(cand.preview_observed_at);
    let cand_tool_input = cand
        .tool_input_json
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok());
    let complete_i64 = if cand.provisional_complete { 1i64 } else { 0i64 };

    let Some((
        ex_turn_key,
        ex_seq,
        ex_obs_raw,
        ex_last_obs_id,
        ex_superseded_raw,
        ex_tool_name,
        ex_tool_input,
        ex_tool_output,
    )) = existing
    else {
        conn.execute(
            "INSERT INTO live_session_live_previews ( \
                session_id, thread_id, turn_key, seq, preview_text, preview_role, \
                tool_name, tool_input_json, tool_output_text, tool_call_id, tool_call_state, \
                provisional_cursor, provisional_complete, event_origin, \
                preview_observed_at, preview_updated_at, source, last_observation_id \
             ) VALUES ( \
                ?1, ?2, ?3, ?4, ?5, ?6, \
                ?7, ?8, ?9, ?10, ?11, \
                ?12, ?13, ?14, \
                ?15, ?16, ?17, ?18 \
             )",
            params![
                cand.session_id,
                cand.thread_id,
                cand.turn_key,
                cand.seq,
                cand.preview_text,
                cand.preview_role,
                cand.tool_name,
                cand_tool_input,
                cand.tool_output_text,
                cand.tool_call_id,
                cand.tool_call_state,
                cand.provisional_cursor,
                complete_i64,
                EVENT_ORIGIN_LIVE_PROVISIONAL,
                cand_obs_ts,
                now_ts,
                cand.source,
                cand.last_observation_id,
            ],
        )
        .map_err(StoreError::from)?;
        return Ok(true);
    };

    if ex_last_obs_id.as_deref() == Some(cand.last_observation_id.as_str()) {
        return Ok(false);
    }
    if let Some(sup_dt) = ex_superseded_raw.as_deref().and_then(parse_sqlite_utc) {
        if cand.turn_key == ex_turn_key {
            return Ok(false);
        }
        if cand.preview_observed_at <= sup_dt {
            return Ok(false);
        }
    }
    let ex_obs_dt = ex_obs_raw
        .as_deref()
        .and_then(parse_sqlite_utc)
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    if !candidate_should_replace(
        &cand.turn_key,
        cand.seq,
        cand.preview_observed_at,
        &ex_turn_key,
        ex_seq,
        ex_obs_dt,
    ) {
        return Ok(false);
    }

    let same_turn = cand.turn_key == ex_turn_key;
    let new_tool_name = if cand.tool_name.is_some() || !same_turn {
        cand.tool_name.clone()
    } else {
        ex_tool_name
    };
    let new_tool_input = if cand_tool_input.is_some() {
        cand_tool_input
    } else if !same_turn {
        None
    } else {
        ex_tool_input
    };
    let new_tool_output = if cand.tool_output_text.is_some() || !same_turn {
        cand.tool_output_text.clone()
    } else {
        ex_tool_output
    };

    conn.execute(
        "UPDATE live_session_live_previews SET \
            thread_id = ?1, turn_key = ?2, seq = ?3, preview_text = ?4, preview_role = ?5, \
            tool_name = ?6, tool_input_json = ?7, tool_output_text = ?8, \
            tool_call_id = ?9, tool_call_state = ?10, \
            provisional_cursor = ?11, provisional_complete = ?12, event_origin = ?13, \
            preview_observed_at = ?14, preview_updated_at = ?15, source = ?16, \
            last_observation_id = ?17, superseded_at = NULL, superseded_by_event_id = NULL, \
            superseded_reason = NULL \
         WHERE session_id = ?18",
        params![
            cand.thread_id,
            cand.turn_key,
            cand.seq,
            cand.preview_text,
            cand.preview_role,
            new_tool_name,
            new_tool_input,
            new_tool_output,
            cand.tool_call_id,
            cand.tool_call_state,
            cand.provisional_cursor,
            complete_i64,
            EVENT_ORIGIN_LIVE_PROVISIONAL,
            cand_obs_ts,
            now_ts,
            cand.source,
            cand.last_observation_id,
            cand.session_id,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(true)
}

/// Mirrors `zerg.services.live_session_state.touch_live_sessions_from_runtime_events`.
pub(crate) fn touch_live_sessions_from_runtime_events(
    conn: &Connection,
    events: &[&RuntimeEventInput],
    seen_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let seen_ts = format_sqlite_naive_utc(seen_at);
    for event in events {
        let Some(ref sid) = event.session_id else {
            continue;
        };
        let occurred_at = event.occurred_at;
        let occurred_ts = format_sqlite_naive_utc(occurred_at);
        let provider = {
            let p = event.provider.trim().to_ascii_lowercase();
            if p.is_empty() { "unknown".to_string() } else { p }
        };
        let device_id = event
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let existing: Option<(String, Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT state, device_id, last_seen_at, updated_at FROM live_sessions WHERE session_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(StoreError::from)?;

        let Some((mut cur_state, mut cur_device, cur_last_seen_raw, cur_updated_raw)) = existing else {
            conn.execute(
                "INSERT INTO live_sessions ( \
                    session_id, provider, device_id, state, started_at, last_seen_at, updated_at \
                 ) VALUES (?1, ?2, ?3, 'observed', ?4, ?4, ?5)",
                params![sid, provider, device_id, occurred_ts, seen_ts],
            )
            .map_err(StoreError::from)?;
            continue;
        };

        let mut revived = false;
        if matches!(cur_state.as_str(), "missing" | "ended" | "unknown") {
            let state_obs = cur_updated_raw.as_deref().and_then(parse_sqlite_utc);
            if state_obs.is_some_and(|so| occurred_at <= so) {
                continue;
            }
            cur_state = "observed".to_string();
            revived = true;
        }
        if let Some(ref dev) = device_id {
            if cur_device.as_deref().unwrap_or("").is_empty() {
                cur_device = Some(dev.clone());
            }
        }
        let cur_last_seen = cur_last_seen_raw.as_deref().and_then(parse_sqlite_utc);
        let advanced = cur_last_seen.is_none_or(|ls| occurred_at > ls);
        let new_last_seen = if advanced {
            occurred_ts
        } else {
            cur_last_seen_raw.unwrap_or(occurred_ts)
        };
        let new_updated = if advanced || revived {
            seen_ts.clone()
        } else {
            cur_updated_raw.unwrap_or_else(|| seen_ts.clone())
        };
        conn.execute(
            "UPDATE live_sessions SET state = ?1, device_id = ?2, last_seen_at = ?3, updated_at = ?4 \
             WHERE session_id = ?5",
            params![cur_state, cur_device, new_last_seen, new_updated, sid],
        )
        .map_err(StoreError::from)?;
    }
    Ok(())
}
