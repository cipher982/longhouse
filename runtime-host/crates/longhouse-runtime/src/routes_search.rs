//! Phase 3d in-process search, recall-context, and worklog HTTP handlers for `longhouse-runtime`:
//! - `GET /api/agents/recall/context` (0 UDS hops via in-process `longhouse-searchd`)
//! - `GET /api/agents/worklog/day` (0 UDS hops via in-process `longhouse-catalogd` + `longhouse-searchd`)

use std::collections::HashMap;

use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Offset, TimeZone, Utc};
use chrono_tz::Tz;
use serde::Deserialize;
use serde_json::{json, Value};

use longhouse_catalog_core::turn_index::format_timestamp_us;
use longhouse_search_core::recall::{
    decode_recall_ref, fit_recall_context_response, RecallContextPayload, RecallExpandedTurn,
    RECALL_CONTEXT_MAX_TURN_BYTES, RECALL_CONTEXT_TOTAL_BYTES, WORKLOG_DAY_V2_SOURCE,
};

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::{proxy_fallback, AppState};

const WORKLOG_MAX_PAGES: usize = 256;
const WORKLOG_RPC_PAGE_SIZE: usize = 200;

#[derive(Debug, Deserialize)]
pub struct WorklogDayQuery {
    pub date: Option<String>,
    pub timezone: Option<String>,
    pub include_test: Option<String>,
}

fn parse_lenient_bool(raw: Option<&str>) -> Result<bool, &'static str> {
    let Some(s) = raw else {
        return Ok(false);
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
        _ => Err("include_test must be a boolean"),
    }
}

fn format_utc_z(us: i64) -> String {
    let iso = format_timestamp_us(us);
    if let Some(prefix) = iso.strip_suffix("+00:00") {
        format!("{prefix}Z")
    } else {
        iso
    }
}

fn coerce_utc_z(raw: Option<&str>, fallback_us: i64) -> String {
    if let Some(s) = raw.filter(|s| !s.is_empty()) {
        if let Some(dt) = longhouse_catalog_core::time::parse_sqlite_utc(s) {
            return format_utc_z(dt.timestamp_micros());
        }
    }
    format_utc_z(fallback_us)
}

pub async fn recall_context_handler(
    State(state): State<AppState>,
    Query(raw_params): Query<HashMap<String, String>>,
    req: Request,
) -> Response {
    if !state.search.is_enabled() {
        return proxy_fallback(State(state), req).await;
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    recall_context_for_owner(&state, principal.owner_id, raw_params).await
}

/// Shared recall-context execution for both `/api/agents/recall/context` and
/// `/api/timeline/recall/context` after caller authentication.
pub(crate) async fn recall_context_for_owner(
    state: &AppState,
    owner_id: i64,
    raw_params: HashMap<String, String>,
) -> Response {
    if !state.search.is_enabled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("Retry-After", "5")],
            Json(json!({"detail": {
                "code": "search_unavailable",
                "message": "The derived search index is unavailable.",
            }})),
        )
            .into_response();
    }

    const ALLOWED: &[&str] = &["ref", "before", "after", "max_content_bytes"];
    let mut unknown: Vec<String> = raw_params
        .keys()
        .filter(|k| !ALLOWED.contains(&k.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": {"code": "unknown_query_parameters", "parameters": unknown}})),
        )
            .into_response();
    }

    let Some(ref_str) = raw_params.get("ref") else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "ref query parameter is required"})),
        )
            .into_response();
    };
    let before: usize = match raw_params.get("before") {
        None => 2,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n <= 5 => n,
            _ => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": "before must be an integer between 0 and 5"})),
                )
                    .into_response();
            }
        },
    };
    let after: usize = match raw_params.get("after") {
        None => 2,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if n <= 5 => n,
            _ => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": "after must be an integer between 0 and 5"})),
                )
                    .into_response();
            }
        },
    };
    let max_content_bytes: usize = match raw_params.get("max_content_bytes") {
        None => 1_200,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if (200..=RECALL_CONTEXT_MAX_TURN_BYTES).contains(&n) => n,
            _ => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": format!("max_content_bytes must be between 200 and {RECALL_CONTEXT_MAX_TURN_BYTES}")})),
                )
                    .into_response();
            }
        },
    };

    let locator = match decode_recall_ref(ref_str) {
        Ok(loc) => loc,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": {"code": "invalid_recall_ref", "message": msg}})),
            )
                .into_response();
        }
    };

    let turn_count = before + after + 1;
    let applied_max = max_content_bytes.min(RECALL_CONTEXT_TOTAL_BYTES / turn_count);
    let content_budget = applied_max * turn_count;

    let mut rpc_params = json!({
        "owner_id": owner_id.to_string(),
        "session_id": locator.session_id,
        "generation_id": locator.generation_id,
        "before_turns": before,
        "after_turns": after,
        "max_content_bytes": applied_max,
    });
    if let Some(seid) = locator.search_event_id {
        rpc_params["search_event_id"] = json!(seid);
    }
    if let Some(us) = locator.start_order_time_us {
        rpc_params["start_order_time_us"] = json!(us);
    }

    let raw = match state.search.call("search.context.v2", rpc_params).await {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {
                    "code": "search_evidence_unavailable",
                    "message": "Recall evidence is unavailable.",
                    "reason": err,
                }})),
            )
                .into_response();
        }
    };

    if raw.get("context").and_then(Value::as_array).is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Recall context anchor not found"})),
        )
            .into_response();
    }

    let anchor_event_id = raw.get("anchor_event_id").and_then(Value::as_i64);
    let context_arr = raw
        .get("context")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut turns: Vec<RecallExpandedTurn> = Vec::with_capacity(context_arr.len());
    for item in &context_arr {
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let content_text = item
            .get("content_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let seid = item.get("search_event_id").and_then(Value::as_i64);
        let is_match = anchor_event_id.is_some() && seid == anchor_event_id;
        let tool_name = item
            .get("tool_name")
            .and_then(Value::as_str)
            .map(String::from);
        let truncated = item
            .get("content_text_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let full_bytes = item
            .get("content_text_full_bytes")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        turns.push(RecallExpandedTurn {
            role,
            content_text,
            is_match,
            tool_name,
            content_text_truncated: truncated,
            content_text_full_bytes: full_bytes,
        });
    }
    let returned_bytes: usize = turns.iter().map(|t| t.content_text.len()).sum();
    let total_events = raw.get("total_events").and_then(Value::as_i64).unwrap_or(0);
    let evidence_status = raw
        .get("evidence_status")
        .and_then(Value::as_str)
        .unwrap_or("complete")
        .to_string();
    let evidence_reason = raw
        .get("evidence_reason")
        .and_then(Value::as_str)
        .map(String::from);

    let candidate = RecallContextPayload {
        ref_token: ref_str.clone(),
        session_id: locator.session_id,
        turns,
        total_events,
        content_byte_budget: content_budget,
        content_bytes_returned: returned_bytes,
        max_content_bytes_applied: applied_max,
        evidence_status,
        evidence_reason,
    };
    let fitted = fit_recall_context_response(candidate);
    (StatusCode::OK, Json(fitted)).into_response()
}

fn resolve_local_midnight(day: NaiveDate, tz: Tz) -> Result<DateTime<Tz>, String> {
    let naive = day
        .and_hms_opt(0, 0, 0)
        .ok_or_else(|| "invalid date".to_string())?;
    if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
        return Ok(dt);
    }
    // Spring-forward skipped midnight (e.g. America/Santiago, America/Havana):
    // match Python's datetime.combine(day, time.min, tzinfo=tz) by using the
    // pre-transition offset from 12 hours earlier.
    let probe_utc = naive - Duration::hours(12);
    let pre_offset = tz.offset_from_utc_datetime(&probe_utc).fix();
    let utc_dt = naive - Duration::seconds(i64::from(pre_offset.local_minus_utc()));
    Ok(Utc.from_utc_datetime(&utc_dt).with_timezone(&tz))
}

fn format_local_day_window(
    day: NaiveDate,
    tz: Tz,
) -> Result<(DateTime<Tz>, DateTime<Tz>, i64, i64), String> {
    let start_local = resolve_local_midnight(day, tz)?;
    let end_local = resolve_local_midnight(day + Duration::days(1), tz)?;
    let start_us = start_local.with_timezone(&Utc).timestamp_micros();
    let end_us = end_local.with_timezone(&Utc).timestamp_micros();
    Ok((start_local, end_local, start_us, end_us))
}

fn revision_text(val: Option<&Value>, field: &str) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("catalog returned invalid {field}"));
    };
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("catalog returned invalid {field}"));
    }
    Ok(s.to_string())
}

async fn collect_worklog_pages(
    state: &AppState,
    owner_id: &str,
    window_start_us: i64,
    window_end_us: i64,
    include_test: bool,
    section: &str,
    mut snapshot_id: Option<String>,
) -> Result<(Vec<Value>, String), (&'static str, String)> {
    let mut offset: usize = 0;
    let mut rows: Vec<Value> = Vec::new();
    for _ in 0..WORKLOG_MAX_PAGES {
        let result = state
            .search
            .call(
                "worklog.day.v2",
                json!({
                    "owner_id": owner_id,
                    "window_start_us": window_start_us,
                    "window_end_us": window_end_us,
                    "include_test": include_test,
                    "section": section,
                    "snapshot_id": snapshot_id,
                    "offset": offset,
                    "limit": WORKLOG_RPC_PAGE_SIZE,
                }),
            )
            .await
            .map_err(|e| ("worklog_projection_unavailable", e))?;

        let Some(res_snap) = result.get("snapshot_id").and_then(Value::as_str) else {
            return Err((
                "invalid_search_response",
                "searchd returned missing worklog snapshot_id".to_string(),
            ));
        };
        if let Some(ref prev) = snapshot_id {
            if prev != res_snap {
                return Err((
                    "invalid_search_response",
                    "searchd changed the worklog snapshot identity".to_string(),
                ));
            }
        }
        snapshot_id = Some(res_snap.to_string());

        let Some(items) = result.get("items").and_then(Value::as_array) else {
            return Err((
                "invalid_search_response",
                "searchd returned an invalid worklog page".to_string(),
            ));
        };
        if items.iter().any(|it| !it.is_object()) {
            return Err((
                "invalid_search_response",
                "searchd returned a non-object worklog item".to_string(),
            ));
        }
        let item_count = items.len();
        rows.extend(items.iter().cloned());
        if result.get("has_more").and_then(Value::as_bool) != Some(true) {
            return Ok((rows, snapshot_id.unwrap()));
        }
        let Some(next_offset) = result.get("next_offset").and_then(Value::as_u64) else {
            return Err((
                "invalid_search_response",
                "searchd returned a non-advancing worklog offset".to_string(),
            ));
        };
        let next_offset = next_offset as usize;
        if next_offset <= offset || item_count == 0 {
            return Err((
                "invalid_search_response",
                "searchd returned a non-advancing worklog offset".to_string(),
            ));
        }
        offset = next_offset;
    }
    Err((
        "export_too_large",
        "worklog export exceeds the bounded compatibility response".to_string(),
    ))
}

fn optional_us_iso(val: Option<&Value>) -> Result<Value, String> {
    match val {
        None | Some(Value::Null) => Ok(Value::Null),
        Some(v) => match v.as_i64() {
            Some(us) => Ok(Value::String(format_utc_z(us))),
            None => Err("searchd returned an invalid worklog timestamp".to_string()),
        },
    }
}

pub async fn worklog_day_handler(
    State(state): State<AppState>,
    Query(query): Query<WorklogDayQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !state.search.is_enabled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": {"code": "worklog_projection_unavailable", "message": "The derived worklog projection is temporarily unavailable."}})),
        )
            .into_response();
    }

    let Some(date_str) = query.date.as_deref() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "date query parameter is required (YYYY-MM-DD)"})),
        )
            .into_response();
    };
    let strict_date =
        date_str.len() == 10 && date_str.as_bytes()[4] == b'-' && date_str.as_bytes()[7] == b'-';
    let day = match NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
        Ok(d) if strict_date && d.year() >= 1 => d,
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "date must be YYYY-MM-DD"})),
            )
                .into_response();
        }
    };
    let tz_name = query
        .timezone
        .unwrap_or_else(|| "America/New_York".to_string());
    let tz: Tz = match tz_name.parse() {
        Ok(t) => t,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": format!("Unknown timezone: {tz_name}")})),
            )
                .into_response();
        }
    };
    let include_test = match parse_lenient_bool(query.include_test.as_deref()) {
        Ok(b) => b,
        Err(msg) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": msg})),
            )
                .into_response();
        }
    };

    let (window_start, window_end, window_start_us, window_end_us) =
        match format_local_day_window(day, tz) {
            Ok(w) => w,
            Err(msg) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"detail": msg}))).into_response();
            }
        };

    let lag = match state
        .catalog
        .call(
            "projector.state.list_lag.v2",
            json!({"projector": "search-v2", "after_session_id": Value::Null, "limit": 1}),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {
                    "code": "worklog_projection_unavailable",
                    "message": "The derived worklog projection is temporarily unavailable.",
                    "reason": err.code,
                }})),
            )
                .into_response();
        }
    };

    let desired_through = match revision_text(lag.get("commit_seq"), "commit_seq") {
        Ok(s) => s,
        Err(msg) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": "invalid_projection_status", "message": msg}})),
            )
                .into_response();
        }
    };
    let indexed_through = match revision_text(lag.get("indexed_through"), "indexed_through") {
        Ok(s) => s,
        Err(msg) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": "invalid_projection_status", "message": msg}})),
            )
                .into_response();
        }
    };
    let Some(lag_count) = lag
        .get("lag_count")
        .and_then(Value::as_i64)
        .filter(|&n| n >= 0)
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": {
                "code": "invalid_projection_status",
                "message": "catalog returned an invalid search projection status",
            }})),
        )
            .into_response();
    };

    let owner_str = principal.owner_id.to_string();
    let (session_rows, snap_id) = match collect_worklog_pages(
        &state,
        &owner_str,
        window_start_us,
        window_end_us,
        include_test,
        "sessions",
        None,
    )
    .await
    {
        Ok(r) => r,
        Err((code, msg)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": code, "message": msg}})),
            )
                .into_response();
        }
    };

    let event_res = collect_worklog_pages(
        &state,
        &owner_str,
        window_start_us,
        window_end_us,
        include_test,
        "events",
        Some(snap_id.clone()),
    )
    .await;

    // Always release snapshot best-effort.
    let _ = state
        .search
        .call(
            "worklog.snapshot.release.v2",
            json!({"snapshot_id": snap_id, "owner_id": owner_str}),
        )
        .await;

    let (event_rows, _) = match event_res {
        Ok(r) => r,
        Err((code, msg)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": code, "message": msg}})),
            )
                .into_response();
        }
    };

    let fallback_utc = format_utc_z(window_start_us);

    // Derive per-session message counts and first message timestamps from event_rows
    // as a fallback when searchd session rows omit them.
    let mut msg_counts_by_sid: HashMap<String, i64> = HashMap::new();
    let mut first_msg_us_by_sid: HashMap<String, i64> = HashMap::new();
    for erow in &event_rows {
        if let Some(sid) = erow.get("session_id").and_then(Value::as_str) {
            *msg_counts_by_sid.entry(sid.to_string()).or_insert(0) += 1;
            if let Some(us) = erow.get("order_time_us").and_then(Value::as_i64) {
                first_msg_us_by_sid
                    .entry(sid.to_string())
                    .and_modify(|cur| {
                        if us < *cur {
                            *cur = us;
                        }
                    })
                    .or_insert(us);
            }
        }
    }

    let mut sessions = Vec::with_capacity(session_rows.len());
    let mut total_event_count: i64 = 0;
    for row in &session_rows {
        let sid_str = row.get("session_id").and_then(Value::as_str).unwrap_or("");
        let first_event_at = match optional_us_iso(
            row.get("first_event_us")
                .or_else(|| row.get("first_order_us")),
        ) {
            Ok(v) => v,
            Err(msg) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": {"code": "invalid_search_response", "message": msg}})),
                )
                    .into_response();
            }
        };
        let last_event_at = match optional_us_iso(
            row.get("last_event_us")
                .or_else(|| row.get("last_order_us")),
        ) {
            Ok(v) => v,
            Err(msg) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": {"code": "invalid_search_response", "message": msg}})),
                )
                    .into_response();
            }
        };
        let first_message_at = match row.get("first_message_us") {
            Some(v) => {
                match optional_us_iso(Some(v)) {
                    Ok(iso) => iso,
                    Err(msg) => {
                        return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"detail": {"code": "invalid_search_response", "message": msg}})),
                    )
                        .into_response();
                    }
                }
            }
            None => first_msg_us_by_sid
                .get(sid_str)
                .map(|&us| Value::String(format_utc_z(us)))
                .unwrap_or(Value::Null),
        };
        let ev_count = row
            .get("day_event_count")
            .or_else(|| row.get("window_event_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let msg_count = row
            .get("message_count")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| msg_counts_by_sid.get(sid_str).copied().unwrap_or(0));
        total_event_count += ev_count;
        let started_at = coerce_utc_z(
            row.get("started_at").and_then(Value::as_str),
            window_start_us,
        );
        sessions.push(json!({
            "id": sid_str,
            "project": row.get("project").cloned().unwrap_or(Value::Null),
            "provider": row.get("provider").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("unknown"),
            "git_repo": row.get("git_repo").cloned().unwrap_or(Value::Null),
            "cwd": row.get("cwd").cloned().unwrap_or(Value::Null),
            "started_at": started_at,
            "user_messages": row.get("user_messages").or_else(|| row.get("window_user_messages")).and_then(Value::as_i64).unwrap_or(0),
            "assistant_messages": row.get("assistant_messages").and_then(Value::as_i64).unwrap_or(0),
            "tool_calls": row.get("tool_calls").and_then(Value::as_i64).unwrap_or(0),
            "is_sidechain": row.get("is_sidechain").and_then(Value::as_bool).unwrap_or(false),
            "first_event_at": first_event_at,
            "last_event_at": last_event_at,
            "first_message_at": first_message_at,
            "message_count": msg_count,
            "event_count": ev_count,
        }));
    }

    let mut events = Vec::with_capacity(event_rows.len());
    for row in &event_rows {
        let ts = match optional_us_iso(row.get("order_time_us")) {
            Ok(Value::String(s)) => s,
            Ok(_) => fallback_utc.clone(),
            Err(msg) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": {"code": "invalid_search_response", "message": msg}})),
                )
                    .into_response();
            }
        };
        events.push(json!({
            "session_id": row.get("session_id").and_then(Value::as_str).unwrap_or(""),
            "role": row.get("role").and_then(Value::as_str).unwrap_or(""),
            "content_text": row.get("content_text").and_then(Value::as_str).unwrap_or(""),
            "timestamp": ts,
        }));
    }

    (
        StatusCode::OK,
        Json(json!({
            "date": day.format("%Y-%m-%d").to_string(),
            "timezone": tz_name,
            "window_start": window_start.to_rfc3339(),
            "window_end": window_end.to_rfc3339(),
            "source": WORKLOG_DAY_V2_SOURCE,
            "sessions": sessions,
            "events": events,
            "stats": {
                "session_count": sessions.len(),
                "message_count": events.len(),
                "event_count": total_event_count,
            },
            "projection_lag": lag_count > 0,
            "indexed_through": indexed_through,
            "desired_through": desired_through,
        })),
    )
        .into_response()
}
