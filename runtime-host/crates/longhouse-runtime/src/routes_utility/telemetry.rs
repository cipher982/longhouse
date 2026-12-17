//! Client diagnostics, render telemetry, timeline paint, transcript latency,
//! usage beacons, web vitals, canary observations, and ops beacons/errors.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::http_util::{json_err, peer_from_extensions};
use crate::routes_auth::{authenticate_user, get_client_ip, refuse_device_credential};
use crate::speed_slos::TIMELINE_PAINT_SECONDS;
use crate::AppState;

use super::config::{
    RenderLatencySample, TimelinePaintRecord, MAX_CLIENT_AT_MS, MAX_CLOCK_SKEW_MS, MAX_LATENCY_S,
    MAX_LIVE_DELIVERY_MS, OPS_BEACON_MAX_BODY_BYTES, WEB_ACTIONS, WEB_VITAL_PAGES,
};
use super::{escape_log_control, percentile_ms, require_admin_caller, require_canary_token};

// ---------------------------------------------------------------------------
// Section 3: Telemetry Routes (11)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub(super) struct CanaryObservationReq {
    canary_seq: u64,
    hop: String,
    #[serde(default = "default_canary_surface")]
    surface: String,
    latency_ms: u64,
}

fn default_canary_surface() -> String {
    "server".to_string()
}

/// `POST /api/telemetry/canary-observation`
pub(super) async fn canary_observation_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(obs): Json<CanaryObservationReq>,
) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    if !matches!(obs.hop.as_str(), "ingest" | "sse" | "render")
        || obs.surface.len() > 32
        || obs.latency_ms > 600_000
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid canary observation fields",
        );
    }
    {
        let mut guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.record_canary(
            obs.canary_seq,
            &obs.hop,
            &obs.surface,
            obs.latency_ms,
            Instant::now(),
        );
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "hop": obs.hop, "seq": obs.canary_seq })),
    )
        .into_response()
}

/// `GET /api/telemetry/canary-session`
pub(super) async fn canary_session_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    let result = match state
        .catalog
        .call(
            "storage.session.canary.lookup.v2",
            json!({
                "observed_at": Utc::now().to_rfc3339(),
                "max_age_seconds": 300,
            }),
        )
        .await
    {
        Ok(v) if v.is_object() => v,
        Ok(_) | Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "catalog_unavailable",
                        "message": "Canary session lookup catalog is unavailable.",
                    }
                })),
            )
                .into_response();
        }
    };

    match result.get("session_id") {
        None | Some(Value::Null) => {
            (StatusCode::OK, Json(json!({"session_id": Value::Null}))).into_response()
        }
        Some(Value::String(s)) => match Uuid::parse_str(s) {
            Ok(u) if u.hyphenated().to_string() == *s => {
                (StatusCode::OK, Json(json!({"session_id": s}))).into_response()
            }
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "catalog_unavailable",
                        "message": "Canary session lookup returned an invalid session_id.",
                    }
                })),
            )
                .into_response(),
        },
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": {
                    "code": "catalog_unavailable",
                    "message": "Canary session lookup returned an invalid session_id.",
                }
            })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct ClientDiagnosticEntryReq {
    at_ms: i64,
    stage: String,
    #[serde(default)]
    detail: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ClientDiagnosticsBatchReq {
    surface: String,
    #[serde(default)]
    device_label: Option<String>,
    #[serde(default)]
    app_build: Option<String>,
    entries: Vec<ClientDiagnosticEntryReq>,
}

/// `POST /api/telemetry/client-diagnostics`
pub(super) async fn client_diagnostics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<ClientDiagnosticsBatchReq>,
) -> Response {
    if !matches!(batch.surface.as_str(), "web" | "ios")
        || batch.device_label.as_deref().is_some_and(|s| s.len() > 64)
        || batch.app_build.as_deref().is_some_and(|s| s.len() > 64)
        || batch.entries.len() > 200
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid client diagnostics batch",
        );
    }
    for entry in &batch.entries {
        if !(0..=MAX_CLIENT_AT_MS).contains(&entry.at_ms)
            || entry.stage.len() > 64
            || entry.detail.as_deref().is_some_and(|s| s.len() > 512)
            || entry.session_id.as_deref().is_some_and(|s| s.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid client diagnostic entry",
            );
        }
    }

    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, Instant::now()) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let safe_device = batch.device_label.as_deref().map(escape_log_control);
    let safe_build = batch.app_build.as_deref().map(escape_log_control);
    for entry in &batch.entries {
        let safe_stage = escape_log_control(&entry.stage);
        let safe_detail = entry.detail.as_deref().map(escape_log_control);
        let safe_session = entry.session_id.as_deref().map(escape_log_control);
        tracing::info!(
            target: "longhouse.client_diag",
            surface = %batch.surface,
            device = ?safe_device,
            build = ?safe_build,
            session = ?safe_session,
            at_ms = entry.at_ms,
            stage = %safe_stage,
            detail = ?safe_detail,
            "client_diag"
        );
        guard.push_client_diagnostic(json!({
            "surface": batch.surface,
            "device_label": safe_device,
            "app_build": safe_build,
            "session_id": safe_session,
            "at_ms": entry.at_ms,
            "stage": safe_stage,
            "detail": safe_detail,
        }));
    }
    (
        StatusCode::OK,
        Json(json!({ "accepted": batch.entries.len() })),
    )
        .into_response()
}

#[derive(Debug, Deserialize, Serialize)]
struct WebKitRenderDiagnostics {
    stage: String,
    payload_byte_size: u64,
    row_count: u64,
    #[serde(default)]
    latest_item_id: Option<String>,
    #[serde(default)]
    payload_fingerprint: Option<String>,
    #[serde(default)]
    render_duration_ms: Option<u64>,
    render_sequence: u64,
    js_failure_count: u64,
    should_stick_to_bottom: bool,
    web_view_loaded: bool,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct RenderBeaconReq {
    event_id: String,
    #[serde(default)]
    session_id: Option<String>,
    surface: String,
    #[serde(default = "default_render_kind")]
    render_kind: String,
    #[serde(default)]
    managed: bool,
    emitted_at_ms: i64,
    rendered_at_ms: i64,
    #[serde(default)]
    clock_skew_ms: i64,
    #[serde(default)]
    server_fanout_at_ms: Option<i64>,
    #[serde(default)]
    client_received_at_ms: Option<i64>,
    #[serde(default)]
    pubsub_seq: Option<i64>,
    #[serde(default)]
    state_commit_seq: Option<i64>,
    #[serde(default)]
    state_phase: Option<String>,
    #[serde(default)]
    state_observed_at_ms: Option<i64>,
    #[serde(default)]
    webkit: Option<WebKitRenderDiagnostics>,
}

fn default_render_kind() -> String {
    "event".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum SingleOrBatch<T> {
    Single(T),
    Batch(Vec<T>),
}

/// `POST /api/telemetry/client-render`
pub(super) async fn client_render_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(payload): Json<SingleOrBatch<RenderBeaconReq>>,
) -> Response {
    let beacons = match payload {
        SingleOrBatch::Single(b) => vec![b],
        SingleOrBatch::Batch(v) => v,
    };
    for b in &beacons {
        if b.event_id.len() > 128
            || b.session_id.as_deref().is_some_and(|s| s.len() > 128)
            || !matches!(b.surface.as_str(), "web" | "ios")
            || !matches!(b.render_kind.as_str(), "event" | "state")
            || b.state_phase.as_deref().is_some_and(|s| s.len() > 64)
            || b.state_commit_seq.is_some_and(|v| v < 0)
        {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid render beacon");
        }
        if let Some(ref wk) = b.webkit {
            if !matches!(
                wk.stage.as_str(),
                "queued" | "rendered" | "failed" | "duplicate"
            ) || wk.payload_byte_size > 5_000_000
                || wk.row_count > 50_000
            {
                return json_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid webkit render diagnostics",
                );
            }
        }
    }

    let now_mono = Instant::now();
    let now_utc = Utc::now().to_rfc3339();
    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, now_mono) {
        guard.inc_render_beacon("web", "rate_limited");
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let mut accepted = 0usize;
    let mut dropped_skew = 0usize;
    let mut dropped_range = 0usize;

    for b in beacons {
        if b.clock_skew_ms.abs() > MAX_CLOCK_SKEW_MS {
            dropped_skew += 1;
            guard.inc_render_beacon(&b.surface, "skewed");
            continue;
        }
        let mut latency_ms = (b.rendered_at_ms - b.clock_skew_ms) - b.emitted_at_ms;
        if latency_ms < 0 {
            if latency_ms > -500 {
                latency_ms = 0;
            } else {
                dropped_range += 1;
                guard.inc_render_beacon(&b.surface, "negative");
                continue;
            }
        }
        let latency_s = (latency_ms as f64) / 1000.0;
        let observed_at = DateTime::from_timestamp_millis(b.rendered_at_ms - b.clock_skew_ms)
            .map(|dt| dt.to_rfc3339());
        let record = json!({
            "session_id": b.session_id,
            "event_id": b.event_id,
            "surface": b.surface,
            "managed": b.managed,
            "latency_ms": latency_ms,
            "emitted_at_ms": b.emitted_at_ms,
            "rendered_at_ms": b.rendered_at_ms,
            "clock_skew_ms": b.clock_skew_ms,
            "server_fanout_at_ms": b.server_fanout_at_ms,
            "client_received_at_ms": b.client_received_at_ms,
            "pubsub_seq": b.pubsub_seq,
            "render_kind": b.render_kind,
            "state_commit_seq": b.state_commit_seq,
            "state_phase": b.state_phase,
            "state_observed_at_ms": b.state_observed_at_ms,
            "webkit": b.webkit,
            "observed_at": observed_at,
            "received_at": now_utc,
        });

        if latency_s > MAX_LATENCY_S {
            dropped_range += 1;
            guard.inc_render_beacon(&b.surface, "stale");
            if b.webkit.is_some() {
                guard.push_recent_render_beacon(record);
                accepted += 1;
            }
            continue;
        }

        let delivery_ms = match (b.server_fanout_at_ms, b.client_received_at_ms) {
            (Some(fanout), Some(recv)) if fanout > 0 => Some((recv - b.clock_skew_ms) - fanout),
            _ => None,
        };
        let not_live = match delivery_ms {
            None => Some("unanchored"),
            Some(d) if d > MAX_LIVE_DELIVERY_MS => Some("replayed"),
            _ => None,
        };
        if b.webkit.as_ref().is_some_and(|w| w.stage == "failed") {
            guard.inc_render_beacon(&b.surface, "render_failed");
        } else if let Some(reason) = not_live {
            guard.inc_render_beacon(&b.surface, reason);
        } else {
            guard.inc_render_beacon(&b.surface, "ok");
            if b.render_kind == "event" {
                guard.push_render_sample(RenderLatencySample {
                    at: now_mono,
                    surface: b.surface.clone(),
                    managed: b.managed,
                    latency_s,
                });
            }
        }
        guard.push_recent_render_beacon(record);
        accepted += 1;
    }

    (
        StatusCode::OK,
        Json(json!({
            "accepted": accepted,
            "dropped_skew": dropped_skew,
            "dropped_range": dropped_range,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct RecentRenderQuery {
    session_id: Option<String>,
    event_id: Option<String>,
    limit: Option<usize>,
}

/// `GET /api/telemetry/client-render/recent`
pub(super) async fn recent_client_render_handler(
    State(state): State<AppState>,
    Query(query): Query<RecentRenderQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let normalized_sid = if let Some(ref sid) = query.session_id {
        match Uuid::parse_str(sid.trim()) {
            Ok(u) => Some(u.hyphenated().to_string()),
            Err(_) => return (StatusCode::OK, Json(json!({ "items": [] }))).into_response(),
        }
    } else {
        None
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let items: Vec<Value> = guard
        .recent_render_beacons
        .iter()
        .rev()
        .filter(|item| {
            if let Some(ref sid) = normalized_sid {
                if item.get("session_id").and_then(Value::as_str) != Some(sid.as_str()) {
                    return false;
                }
            }
            if let Some(ref eid) = query.event_id {
                if item.get("event_id").and_then(Value::as_str) != Some(eid.as_str()) {
                    return false;
                }
            }
            true
        })
        .take(limit)
        .cloned()
        .collect();
    (StatusCode::OK, Json(json!({ "items": items }))).into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct WindowQuery {
    window_s: Option<i64>,
}

/// `GET /api/telemetry/latency-summary`
pub(super) async fn latency_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<WindowQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let raw_window = query.window_s.unwrap_or(900);
    let eff_window = raw_window.clamp(30, 3600) as u64;
    let now = Instant::now();
    let cutoff = now
        .checked_sub(Duration::from_secs(eff_window))
        .unwrap_or(now);

    let mut groups: BTreeMap<(String, bool), Vec<f64>> = BTreeMap::new();
    {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for s in &guard.render_samples {
            if s.at >= cutoff {
                groups
                    .entry((s.surface.clone(), s.managed))
                    .or_default()
                    .push(s.latency_s);
            }
        }
    }

    let summary: Vec<Value> = groups
        .into_iter()
        .map(|((surface, managed), vals)| {
            json!({
                "surface": surface,
                "managed": managed,
                "count": vals.len(),
                "p50_ms": percentile_ms(&vals, 50.0),
                "p95_ms": percentile_ms(&vals, 95.0),
                "p99_ms": percentile_ms(&vals, 99.0),
            })
        })
        .collect();

    (
        StatusCode::OK,
        Json(json!({
            "window_s": raw_window,
            "groups": summary,
        })),
    )
        .into_response()
}

/// `GET /api/telemetry/selfcheck`
pub(super) async fn telemetry_selfcheck_handler(
    State(state): State<AppState>,
    Query(query): Query<WindowQuery>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_canary_token(&headers, &state.utility.config) {
        return resp;
    }
    let window_s = query.window_s.unwrap_or(900);
    let mut result = {
        let guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.canary_selfcheck(window_s, Instant::now())
    };

    // The longest catalog write in the minutes after this process opened
    // admission, keyed by runtime epoch; longhouse-deploy-calm joins it to the
    // deploy attempt that started this process.
    let stats = state.catalog.call("writer.stats.v2", json!({})).await.ok();
    let writer_after_open = match stats.as_ref().and_then(|s| s.pointer("/writer/after_open")) {
        Some(Value::Object(current)) => {
            let mut row = current.clone();
            row.insert("runtime_epoch".into(), json!(state.admission.runtime_epoch));
            json!({"available": true, "current": current, "recent": [row]})
        }
        _ => json!({"available": false}),
    };

    let unserved_rows = match state
        .catalog
        .call("storage.render.unserved.health.v2", json!({}))
        .await
    {
        Ok(mut v) => {
            let ok = v.get("session_count").and_then(Value::as_i64) == Some(0);
            if let Some(obj) = v.as_object_mut() {
                obj.insert("ok".to_string(), json!(ok));
                obj.insert("available".to_string(), json!(true));
            }
            v
        }
        Err(_) => json!({"ok": Value::Null, "available": false}),
    };

    let storage_churn = match state
        .catalog
        .call("storage.churn.health.v2", json!({}))
        .await
    {
        Ok(mut v) => {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("available".to_string(), json!(true));
            }
            v
        }
        Err(_) => json!({"ok": Value::Null, "available": false}),
    };

    if let Some(obj) = result.as_object_mut() {
        obj.insert("speed".to_string(), state.projectors.speed_selfcheck());
        obj.insert("unserved_rows".to_string(), unserved_rows);
        obj.insert("storage_churn".to_string(), storage_churn);
        obj.insert("writer_after_open".to_string(), writer_after_open);
    }

    (StatusCode::OK, Json(result)).into_response()
}

#[derive(Debug, Deserialize)]
struct TimelinePaintSampleReq {
    view: String,
    #[serde(default)]
    session_id: Option<String>,
    arrival_to_paint_ms: f64,
    #[serde(default)]
    server_now_ms: Option<i64>,
    #[serde(default)]
    painted_at_ms: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub(super) struct TimelinePaintBatchReq {
    #[serde(default = "default_web_surface")]
    surface: String,
    #[serde(default)]
    clock_skew_ms: i64,
    samples: Vec<TimelinePaintSampleReq>,
}

fn default_web_surface() -> String {
    "web".to_string()
}

/// `POST /api/telemetry/timeline-paint`
pub(super) async fn timeline_paint_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<TimelinePaintBatchReq>,
) -> Response {
    if !matches!(batch.surface.as_str(), "web" | "ios") || batch.samples.len() > 100 {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid timeline paint batch",
        );
    }
    for s in &batch.samples {
        if !matches!(s.view.as_str(), "rail" | "timeline")
            || !(0.0..=600_000.0).contains(&s.arrival_to_paint_ms)
            || s.session_id.as_deref().is_some_and(|v| v.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid timeline paint sample",
            );
        }
    }

    let now = Instant::now();
    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, now) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let mut accepted = 0usize;
    let paint = |hop: &str, view: &str, ms: f64| {
        state.projectors.record_speed_sample(
            TIMELINE_PAINT_SECONDS,
            &[("hop", hop), ("view", view), ("surface", &batch.surface)],
            ms,
        );
    };
    for s in batch.samples {
        paint("arrival", &s.view, s.arrival_to_paint_ms);
        guard.push_timeline_paint(TimelinePaintRecord {
            at: now,
            surface: batch.surface.clone(),
            view: s.view.clone(),
            hop: "arrival".to_string(),
            latency_s: s.arrival_to_paint_ms / 1000.0,
        });
        accepted += 1;
        if let (Some(server_now), Some(painted)) = (s.server_now_ms, s.painted_at_ms) {
            if batch.clock_skew_ms.abs() <= MAX_CLOCK_SKEW_MS {
                let server_ms = (painted - batch.clock_skew_ms) - server_now;
                if server_ms >= -500 && (server_ms as f64) <= MAX_LATENCY_S * 1000.0 {
                    paint("server", &s.view, server_ms.max(0) as f64);
                    guard.push_timeline_paint(TimelinePaintRecord {
                        at: now,
                        surface: batch.surface.clone(),
                        view: s.view,
                        hop: "server".to_string(),
                        latency_s: (server_ms.max(0) as f64) / 1000.0,
                    });
                }
            }
        }
    }
    (StatusCode::OK, Json(json!({ "accepted": accepted }))).into_response()
}

#[derive(Debug, Deserialize)]
struct TranscriptPaintSampleReq {
    #[serde(default)]
    session_id: Option<String>,
    /// The wake frame's `trace`, echoed (`transcript_latency::frame_trace`).
    #[serde(default)]
    trace: HashMap<String, Option<f64>>,
    #[allow(dead_code)]
    #[serde(default)]
    server_fanout_at_ms: Option<i64>,
    #[allow(dead_code)]
    #[serde(default)]
    frame_server_now_ms: Option<i64>,
    #[serde(default)]
    wake_to_delta_ms: Option<f64>,
    wake_to_rows_ms: f64,
    commit_to_paint_ms: f64,
    #[serde(default = "default_via_http")]
    via: String,
    #[serde(default)]
    reason: Option<String>,
}

fn default_via_http() -> String {
    "http".to_string()
}

#[derive(Debug, Deserialize)]
pub(super) struct TranscriptPaintBatchReq {
    #[serde(default = "default_web_surface")]
    surface: String,
    #[serde(default)]
    rtt_ms: Option<f64>,
    samples: Vec<TranscriptPaintSampleReq>,
}

/// `POST /api/telemetry/transcript-latency`
pub(super) async fn transcript_latency_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<TranscriptPaintBatchReq>,
) -> Response {
    let started = Instant::now();
    if !matches!(batch.surface.as_str(), "web" | "ios")
        || batch.rtt_ms.is_some_and(|r| !(0.0..=60_000.0).contains(&r))
        || batch.samples.len() > 50
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid transcript latency batch",
        );
    }
    for s in &batch.samples {
        if !matches!(s.via.as_str(), "wake" | "delta" | "http")
            || !(0.0..=600_000.0).contains(&s.wake_to_rows_ms)
            || !(0.0..=600_000.0).contains(&s.commit_to_paint_ms)
            || s.wake_to_delta_ms
                .is_some_and(|v| !(0.0..=600_000.0).contains(&v))
            || s.session_id.as_deref().is_some_and(|v| v.len() > 128)
        {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Invalid transcript latency sample",
            );
        }
        if let Some(ref reason) = s.reason {
            if reason.is_empty()
                || reason.len() > 64
                || !reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || matches!(b, b'_' | b':' | b'.'))
            {
                return json_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Invalid transcript latency reason",
                );
            }
        }
    }

    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, started) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    drop(guard);
    let count = batch.samples.len();
    for s in &batch.samples {
        state
            .utility
            .transcript_latency
            .note_paint(crate::transcript_latency::PaintSample {
                trace: (!s.trace.is_empty()).then_some(&s.trace),
                browser_rtt_ms: batch.rtt_ms,
                wake_to_delta_ms: s.wake_to_delta_ms,
                wake_to_rows_ms: s.wake_to_rows_ms,
                commit_to_paint_ms: s.commit_to_paint_ms,
                via: &s.via,
            });
    }

    let server_ms = format!("{:.1}", started.elapsed().as_secs_f64() * 1000.0);
    let mut resp = (StatusCode::OK, Json(json!({ "accepted": count }))).into_response();
    if let Ok(v) = HeaderValue::from_str(&server_ms) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-longhouse-server-ms"), v);
    }
    resp
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum UsageBeaconBody {
    Plain(String),
    Wrapped { action: String },
}

/// `POST /api/telemetry/usage`
pub(super) async fn usage_beacon_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<UsageBeaconBody>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "record web usage") {
        return resp;
    }
    if !state.utility.config.funnel_usage_enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let action = match body {
        UsageBeaconBody::Plain(s) => s,
        UsageBeaconBody::Wrapped { action } => action,
    };
    let Some(&action) = WEB_ACTIONS.iter().find(|&&item| item == action) else {
        return StatusCode::UNPROCESSABLE_ENTITY.into_response();
    };
    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let allowed = {
        let mut guard = state
            .utility
            .telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take_token(&ip, Instant::now())
    };
    if allowed && crate::funnel::is_browser(&headers) {
        state.utility.funnel.web(action);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Debug, Deserialize)]
struct WebVitalSampleReq {
    name: String,
    value: f64,
}

#[derive(Debug, Deserialize)]
pub(super) struct WebVitalsBatchReq {
    #[serde(default = "default_other_page")]
    page: String,
    vitals: Vec<WebVitalSampleReq>,
}

fn default_other_page() -> String {
    "other".to_string()
}

fn normalize_web_vital_page(pathname: &str) -> &'static str {
    let seg = pathname.trim_matches('/').split('/').next().unwrap_or("");
    if seg.is_empty() {
        return "root";
    }
    WEB_VITAL_PAGES
        .iter()
        .copied()
        .find(|&p| p == seg)
        .unwrap_or("other")
}

/// `POST /api/telemetry/web-vitals`
pub(super) async fn web_vitals_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(batch): Json<WebVitalsBatchReq>,
) -> Response {
    if batch.page.len() > 256 || batch.vitals.len() > 8 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid web vitals batch");
    }
    for v in &batch.vitals {
        if !matches!(v.name.as_str(), "LCP" | "INP" | "TTFB" | "CLS")
            || !(0.0..=600_000.0).contains(&v.value)
        {
            return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Invalid web vital sample");
        }
    }

    let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
    let mut guard = state
        .utility
        .telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if !guard.take_token(&ip, Instant::now()) {
        return json_err(StatusCode::TOO_MANY_REQUESTS, "Too many beacons");
    }

    let page = normalize_web_vital_page(&batch.page);
    for v in &batch.vitals {
        guard.record_web_vital(&v.name, page, v.value);
    }
    (
        StatusCode::OK,
        Json(json!({ "accepted": batch.vitals.len() })),
    )
        .into_response()
}


// ---------------------------------------------------------------------------
// Section 6: Ops Routes (2)
// ---------------------------------------------------------------------------

/// `POST /api/ops/beacon`
pub(super) async fn ops_beacon_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    body: Bytes,
) -> Response {
    if body.len() <= OPS_BEACON_MAX_BODY_BYTES {
        let ip = get_client_ip(
        &headers,
        peer_from_extensions(&ext),
        state.auth_runtime.config.trusted_proxy_hops,
    );
        let mut guard = state.utility.ops.lock().unwrap_or_else(|e| e.into_inner());
        if guard.check_rate_limit(&ip, Instant::now()) {
            if let Ok(Value::Object(mut map)) = serde_json::from_slice::<Value>(&body) {
                map.insert("ts".to_string(), json!(Utc::now().to_rfc3339()));
                map.insert("ip".to_string(), json!(ip));
                guard.push_error(Value::Object(map));
            }
        }
    }
    (StatusCode::OK, Json(json!({}))).into_response()
}

/// `GET /api/ops/errors`
pub(super) async fn ops_errors_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    if let Err(resp) = require_admin_caller(&headers, peer_from_extensions(&ext), &state).await {
        return resp;
    }
    let items = {
        let guard = state.utility.ops.lock().unwrap_or_else(|e| e.into_inner());
        guard.recent_errors(100)
    };
    (StatusCode::OK, Json(Value::Array(items))).into_response()
}
