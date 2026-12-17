//! Observability checks (session titles, push deliveries, machine health) and
//! Prometheus `/metrics` endpoint with access control.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{self, HeaderValue};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration as ChronoDuration, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::{json_err, peer_from_extensions};
use crate::routes_auth::authenticate_user;
use crate::routes_workspace::{derive_machine_health, DerivedMachineHealth};
use crate::AppState;

use super::config::{DEFAULT_HEARTBEAT_RECENT_HOURS, DEFAULT_HEARTBEAT_STALE_SECS};
use super::{ct_eq_secret, is_direct_loopback_request, require_single_tenant_cfg};

// ---------------------------------------------------------------------------
// Section 5: Observability Routes (3)
// ---------------------------------------------------------------------------

pub(super) fn parse_health_window(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 {
        return Err("Window must look like 15m, 1h, or 7d.");
    }
    let unit = trimmed
        .chars()
        .last()
        .map(|c| c.to_ascii_lowercase())
        .ok_or("Window must look like 15m, 1h, or 7d.")?;
    let mult: i64 = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        _ => return Err("Window must look like 15m, 1h, or 7d."),
    };
    let count_str = trimmed[..trimmed.len() - 1].trim();
    if count_str.is_empty() || !count_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Window must look like 15m, 1h, or 7d.");
    }
    let count = count_str
        .parse::<i64>()
        .map_err(|_| "Window must be between 1 minute and 7 days.")?;
    let total_secs = count.saturating_mul(mult);
    if total_secs <= 0 || total_secs > 7 * 86_400 {
        return Err("Window must be between 1 minute and 7 days.");
    }
    Ok(format!("{count}{unit}"))
}

#[derive(Debug, Deserialize)]
pub(super) struct SessionTitlesCheckQuery {
    window: Option<String>,
}

/// `GET /api/agents/observability/checks/session_titles`
pub(super) async fn observability_session_titles_handler(
    State(state): State<AppState>,
    Query(query): Query<SessionTitlesCheckQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(AgentAuthError::Http(code, body)) = verify_agents_caller(&headers, &state).await {
        return (code, Json(body)).into_response();
    }

    let window_label = match parse_health_window(query.window.as_deref().unwrap_or("15m")) {
        Ok(w) => w,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };
    let generated_at = Utc::now().to_rfc3339();

    if !state.utility.config.ai_titles_enabled {
        return (
            StatusCode::OK,
            Json(json!({
                "check": "session_titles",
                "verdict": "ok",
                "coverage": "full",
                "window": window_label,
                "generated_at": generated_at,
                "headline": "Session titles are off here; titles fall back to the first prompt.",
                "signals": {
                    "titles_off_reason": "ai_titles_disabled",
                },
            })),
        )
            .into_response();
    }

    let health = match state
        .catalog
        .call("storage.session.title.dependency.health.v2", json!({}))
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::OK,
                Json(json!({
                    "check": "session_titles",
                    "verdict": "unknown",
                    "coverage": "none",
                    "window": window_label,
                    "generated_at": generated_at,
                    "headline": "Session title dependency health is unavailable.",
                    "signals": Value::Null,
                })),
            )
                .into_response();
        }
    };

    let deps = health.get("dependencies").and_then(Value::as_array);
    if deps.is_none_or(|d| d.is_empty()) {
        return (
            StatusCode::OK,
            Json(json!({
                "check": "session_titles",
                "verdict": "unknown",
                "coverage": "none",
                "window": window_label,
                "generated_at": generated_at,
                "headline": "Session title dependency has not reported yet.",
                "signals": Value::Null,
            })),
        )
            .into_response();
    }
    let deps = deps.unwrap();

    let blocked = health
        .get("blocked_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let opened = health
        .get("open_dependencies")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let open_deps: Vec<&Value> = deps
        .iter()
        .filter(|d| d.get("state").and_then(Value::as_str).unwrap_or("") != "healthy")
        .collect();
    let open_avail = open_deps
        .iter()
        .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("availability"))
        .count();
    let open_auth = open_deps
        .iter()
        .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("authentication"))
        .count();
    let open_unclassified = open_deps.len().saturating_sub(open_avail + open_auth);
    let terminal = health
        .get("terminal_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let pending = health
        .get("pending_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let overdue = health
        .get("overdue_sessions")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let degraded = health.get("status").and_then(Value::as_str) == Some("degraded");

    let (verdict, headline) = if opened > 0 {
        (
            "degraded",
            format!(
                "Session title generation is degraded; {blocked} session{} blocked.",
                if blocked == 1 { "" } else { "s" }
            ),
        )
    } else if terminal > 0 {
        (
            "degraded",
            format!(
                "Session title generation has {terminal} terminal obligation{}.",
                if terminal == 1 { "" } else { "s" }
            ),
        )
    } else if degraded {
        if overdue > 0 {
            (
                "degraded",
                format!(
                    "Session title generation is behind; {overdue} obligation{} overdue.",
                    if overdue == 1 { "" } else { "s" }
                ),
            )
        } else {
            (
                "degraded",
                format!(
                    "Session title generation is behind; {pending} obligation{} pending.",
                    if pending == 1 { "" } else { "s" }
                ),
            )
        }
    } else {
        (
            "ok",
            "Session title generation dependency is healthy.".to_string(),
        )
    };

    let mut signals = Map::new();
    signals.insert("open_dependencies".to_string(), json!(opened));
    signals.insert(
        "open_availability_dependencies".to_string(),
        json!(open_avail),
    );
    signals.insert(
        "open_authentication_dependencies".to_string(),
        json!(open_auth),
    );
    signals.insert(
        "open_unclassified_dependencies".to_string(),
        json!(open_unclassified),
    );
    signals.insert("blocked_sessions".to_string(), json!(blocked));
    signals.insert("pending_sessions".to_string(), json!(pending));
    signals.insert("overdue_sessions".to_string(), json!(overdue));
    signals.insert("terminal_sessions".to_string(), json!(terminal));
    signals.insert(
        "terminal_shared_failure_sessions".to_string(),
        json!(health
            .get("terminal_shared_failure_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    signals.insert(
        "oldest_pending_age_seconds".to_string(),
        health
            .get("oldest_pending_age_seconds")
            .cloned()
            .unwrap_or(Value::Null),
    );
    signals.insert(
        "oldest_overdue_age_seconds".to_string(),
        health
            .get("oldest_overdue_age_seconds")
            .cloned()
            .unwrap_or(Value::Null),
    );
    signals.insert(
        "backlog_degraded_after_seconds".to_string(),
        json!(health
            .get("backlog_degraded_after_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(0)),
    );
    let scheduler = state.projectors.title_health_snapshot();
    if let Some(sched_obj) = scheduler.as_object() {
        for (k, v) in sched_obj {
            signals.insert(k.clone(), v.clone());
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "check": "session_titles",
            "verdict": verdict,
            "coverage": "full",
            "window": window_label,
            "generated_at": generated_at,
            "headline": headline,
            "signals": Value::Object(signals),
        })),
    )
        .into_response()
}

/// `GET /api/agents/observability/sessions/{session_id}/pushes`
pub(super) async fn observability_session_pushes_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    if let Err(AgentAuthError::Http(code, body)) = verify_agents_caller(&headers, &state).await {
        return (code, Json(body)).into_response();
    }
    let session_id = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };
    let pushes = state.projectors.recent_pushes(&session_id);
    (
        StatusCode::OK,
        Json(json!({
            "session_id": session_id,
            "pushes": pushes,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct ObservabilityMachinesHealthQuery {
    device_id: Option<String>,
    status: Option<String>,
    limit: Option<usize>,
    stale_after_seconds: Option<i64>,
    recent_within_hours: Option<i64>,
}

fn derived_machine_health_to_json(h: &DerivedMachineHealth) -> Value {
    json!({
        "device_id": h.device_id,
        "version": h.version,
        "last_heartbeat_at": h.last_heartbeat_at.to_rfc3339(),
        "heartbeat_age_seconds": h.heartbeat_age_seconds,
        "stale_after_seconds": h.stale_after_seconds,
        "is_stale": h.is_stale,
        "status": h.status,
        "status_reason": h.status_reason,
        "status_summary": h.status_summary,
        "reasons": h.reasons,
        "suggested_action_ids": h.suggested_action_ids,
        "last_ship_at": h.last_ship_at,
        "last_ship_attempt_at": h.last_ship_attempt_at,
        "last_ship_result": h.last_ship_result,
        "last_ship_latency_ms": h.last_ship_latency_ms,
        "last_ship_http_status": h.last_ship_http_status,
        "last_ship_error_kind": h.last_ship_error_kind,
        "last_ship_error_message": h.last_ship_error_message,
        "ship_attempts_1h": h.ship_attempts_1h,
        "ship_successes_1h": h.ship_successes_1h,
        "ship_success_rate_1h": h.ship_success_rate_1h,
        "ship_rate_limited_1h": h.ship_rate_limited_1h,
        "ship_server_errors_1h": h.ship_server_errors_1h,
        "ship_payload_rejections_1h": h.ship_payload_rejections_1h,
        "ship_payload_too_large_1h": h.ship_payload_too_large_1h,
        "ship_retryable_client_errors_1h": h.ship_retryable_client_errors_1h,
        "ship_connect_errors_1h": h.ship_connect_errors_1h,
        "ship_latency_p50_ms_1h": h.ship_latency_p50_ms_1h,
        "ship_latency_p95_ms_1h": h.ship_latency_p95_ms_1h,
        "ship_attempts_10m": h.ship_attempts_10m,
        "ship_successes_10m": h.ship_successes_10m,
        "ship_rate_limited_10m": h.ship_rate_limited_10m,
        "ship_server_errors_10m": h.ship_server_errors_10m,
        "ship_retryable_client_errors_10m": h.ship_retryable_client_errors_10m,
        "ship_connect_errors_10m": h.ship_connect_errors_10m,
        "spool_pending": h.spool_pending,
        "spool_dead": h.spool_dead,
        "archive_repair": h.archive_repair,
        "runtime_event_outbox": h.runtime_event_outbox,
        "history_import": h.history_import,
        "resource_usage": h.resource_usage,
        "parse_errors_1h": h.parse_errors_1h,
        "disk_free_bytes": h.disk_free_bytes.unwrap_or(0),
        "is_offline": h.is_offline,
    })
}

/// `GET /api/observability/machines/health`
pub(super) async fn observability_machines_health_handler(
    State(state): State<AppState>,
    Query(query): Query<ObservabilityMachinesHealthQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 100",
        );
    }
    let stale_after = query
        .stale_after_seconds
        .unwrap_or(DEFAULT_HEARTBEAT_STALE_SECS);
    if !(60..=86_400).contains(&stale_after) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "stale_after_seconds must be between 60 and 86400",
        );
    }
    let recent_hours = query
        .recent_within_hours
        .unwrap_or(DEFAULT_HEARTBEAT_RECENT_HOURS);
    if !(1..=24 * 30).contains(&recent_hours) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "recent_within_hours must be between 1 and 720",
        );
    }

    let now = Utc::now();
    let recent_after = (now - ChronoDuration::hours(recent_hours)).to_rfc3339();
    let payload = match state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": caller.owner_id,
                "device_id": query.device_id,
                "recent_after": recent_after,
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": err.code,
                        "message": err.message,
                    }
                })),
            )
                .into_response();
        }
    };

    let mut derived: Vec<DerivedMachineHealth> = payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| derive_machine_health(row, stale_after, now))
        .filter(|h| {
            query
                .status
                .as_deref()
                .map(|s| s.trim().eq_ignore_ascii_case(&h.status))
                .unwrap_or(true)
        })
        .collect();

    derived.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "broken" => 0,
            "degraded" => 1,
            "offline" => 2,
            "healthy" => 3,
            _ => 4,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| b.last_heartbeat_at.cmp(&a.last_heartbeat_at))
    });

    let total = derived.len();
    let machines: Vec<Value> = derived
        .iter()
        .take(limit)
        .map(derived_machine_health_to_json)
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "machines": machines,
            "total": total,
        })),
    )
        .into_response()
}



pub(crate) fn metrics_access_allowed(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
) -> bool {
    if !state.public_origin_configured && is_direct_loopback_request(headers, peer) {
        return true;
    }
    if let Some(expected_tok) = state.utility.config.metrics_token.as_deref() {
        let x_metrics = headers
            .get("x-metrics-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bearer = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| {
                let (scheme, rest) = raw.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
            })
            .filter(|s| !s.is_empty());
        let presented = x_metrics.or(bearer);
        if ct_eq_secret(presented, Some(expected_tok)) {
            return true;
        }
    }
    let internal = headers
        .get("x-internal-token")
        .and_then(|v| v.to_str().ok());
    ct_eq_secret(internal, state.internal_api_secret.as_deref())
}

fn prom_escape_label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// `GET /metrics`
pub(super) async fn prometheus_metrics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if !metrics_access_allowed(&headers, peer_from_extensions(&ext), &state) {
        // Deny with 404 to hide existence, matching server/zerg/routers/metrics.py.
        return StatusCode::NOT_FOUND.into_response();
    }

    let now_ts = Utc::now().timestamp() as f64;
    let build = &state.host.build_info;
    let embed = state.host.embedder.status_snapshot();
    let storage_tel = state.projectors.storage_telemetry_snapshot();
    let io_ledger = state.projectors.io_ledger_snapshot();

    let mut out = String::with_capacity(2048);

    out.push_str(
        "# HELP build_identity_info Build identity metadata for this Longhouse runtime.\n",
    );
    out.push_str("# TYPE build_identity_info gauge\n");
    out.push_str(&format!(
        "build_identity_info{{version=\"{}\",commit=\"{}\",channel=\"{}\",dirty=\"{}\"}} 1\n",
        prom_escape_label(&build.version),
        prom_escape_label(&build.commit),
        prom_escape_label(&build.channel),
        if build.dirty { "true" } else { "false" },
    ));

    out.push_str("# HELP telemetry_health Component health flag (1 = ok, 0 = degraded).\n");
    out.push_str("# TYPE telemetry_health gauge\n");
    out.push_str("telemetry_health{component=\"metrics_export\"} 1\n");
    out.push_str("telemetry_health{component=\"build_identity\"} 1\n");

    out.push_str(
        "# HELP telemetry_last_success_timestamp_seconds Last successful telemetry refresh unix timestamp.\n",
    );
    out.push_str("# TYPE telemetry_last_success_timestamp_seconds gauge\n");
    out.push_str(&format!(
        "telemetry_last_success_timestamp_seconds{{component=\"metrics_export\"}} {now_ts:.0}\n"
    ));
    out.push_str(&format!(
        "telemetry_last_success_timestamp_seconds{{component=\"build_identity\"}} {now_ts:.0}\n"
    ));

    out.push_str("# HELP longhouse_runtime_requests_total Total HTTP requests handled.\n");
    out.push_str("# TYPE longhouse_runtime_requests_total counter\n");
    out.push_str(&format!(
        "longhouse_runtime_requests_total{{lane=\"rust\"}} {}\n",
        state.host.metrics.rust_requests_total.load(Ordering::Relaxed)
    ));
    out.push_str("# HELP longhouse_runtime_responses_total HTTP responses by status class.\n");
    out.push_str("# TYPE longhouse_runtime_responses_total counter\n");
    for (i, count) in state.host.metrics.responses_by_class.iter().enumerate() {
        out.push_str(&format!(
            "longhouse_runtime_responses_total{{class=\"{}xx\"}} {}\n",
            i + 1,
            count.load(Ordering::Relaxed)
        ));
    }

    let tl_calls = state.host.metrics.rust_timeline_calls.load(Ordering::Relaxed);
    let tl_us = state.host.metrics.rust_timeline_total_us.load(Ordering::Relaxed);
    out.push_str("# HELP longhouse_timeline_calls_total Native Rust timeline page reads.\n");
    out.push_str("# TYPE longhouse_timeline_calls_total counter\n");
    out.push_str(&format!("longhouse_timeline_calls_total {tl_calls}\n"));
    out.push_str("# HELP longhouse_timeline_duration_seconds_sum Total seconds spent in native timeline reads.\n");
    out.push_str("# TYPE longhouse_timeline_duration_seconds_sum counter\n");
    out.push_str(&format!(
        "longhouse_timeline_duration_seconds_sum {:.6}\n",
        (tl_us as f64) / 1_000_000.0
    ));

    out.push_str(
        "# HELP longhouse_embedder_ready Local embedder readiness (1 = ready, 0 = not ready).\n",
    );
    out.push_str("# TYPE longhouse_embedder_ready gauge\n");
    out.push_str(&format!(
        "longhouse_embedder_ready{{mode=\"{}\",model=\"{}\"}} {}\n",
        prom_escape_label(&format!("{}", embed.mode)),
        prom_escape_label(&format!("{}", embed.model)),
        if embed.ready { 1 } else { 0 }
    ));

    out.push_str(
        "# HELP longhouse_storage_telemetry_available Storage telemetry snapshot availability.\n",
    );
    out.push_str("# TYPE longhouse_storage_telemetry_available gauge\n");
    out.push_str(&format!(
        "longhouse_storage_telemetry_available {}\n",
        if storage_tel.is_some() { 1 } else { 0 }
    ));
    if let Some(ref st) = storage_tel {
        if let Some(total_bytes) = st.get("total_bytes").and_then(Value::as_u64) {
            out.push_str(
                "# HELP longhouse_storage_bytes_total Total bytes tracked by storage telemetry.\n",
            );
            out.push_str("# TYPE longhouse_storage_bytes_total gauge\n");
            out.push_str(&format!("longhouse_storage_bytes_total {total_bytes}\n"));
        }
    }

    let io_entries = io_ledger
        .get("entries")
        .and_then(Value::as_array)
        .map(Vec::len)
        .or_else(|| {
            io_ledger
                .get("total")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
        })
        .unwrap_or(0);
    out.push_str("# HELP longhouse_io_ledger_entries Recorded IO ledger entries.\n");
    out.push_str("# TYPE longhouse_io_ledger_entries gauge\n");
    out.push_str(&format!("longhouse_io_ledger_entries {io_entries}\n"));

    {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.render_beacons_total.is_empty() {
            out.push_str("# HELP event_render_beacons_total Client render beacons received.\n");
            out.push_str("# TYPE event_render_beacons_total counter\n");
            for ((surface, outcome), count) in &guard.render_beacons_total {
                out.push_str(&format!(
                    "event_render_beacons_total{{surface=\"{}\",outcome=\"{}\"}} {count}\n",
                    prom_escape_label(surface),
                    prom_escape_label(outcome)
                ));
            }
        }
        if !guard.canary_observations_total.is_empty() {
            out.push_str("# HELP canary_observations_total Canary observations recorded.\n");
            out.push_str("# TYPE canary_observations_total counter\n");
            for ((hop, outcome), count) in &guard.canary_observations_total {
                out.push_str(&format!(
                    "canary_observations_total{{hop=\"{}\",outcome=\"{}\"}} {count}\n",
                    prom_escape_label(hop),
                    prom_escape_label(outcome)
                ));
            }
        }
        if !guard.canary_seq_last_seen.is_empty() {
            out.push_str("# HELP canary_seq_last_seen Last canary sequence observed per hop.\n");
            out.push_str("# TYPE canary_seq_last_seen gauge\n");
            for (hop, seq) in &guard.canary_seq_last_seen {
                out.push_str(&format!(
                    "canary_seq_last_seen{{hop=\"{}\"}} {seq}\n",
                    prom_escape_label(hop)
                ));
            }
        }
        if !guard.web_vitals_counts.is_empty() {
            out.push_str("# HELP web_vitals_samples_total Web vitals beacons received.\n");
            out.push_str("# TYPE web_vitals_samples_total counter\n");
            for ((name, page), count) in &guard.web_vitals_counts {
                out.push_str(&format!(
                    "web_vitals_samples_total{{name=\"{}\",page=\"{}\"}} {count}\n",
                    prom_escape_label(name),
                    prom_escape_label(page)
                ));
            }
        }
    }

    let mut resp = Response::new(Body::from(out));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    resp
}
