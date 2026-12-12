//! Longhouse Rust Runtime Host front-end (Wave 4 strangler server).
//!
//! Speaks `catalogd` / `reader` over pooled `LHR2` Unix domain sockets with
//! zero SQLite single-owner violations. Supports:
//! - Direct fast-path read serving (`/api/health`, `/api/timeline/sessions`,
//!   `/api/timeline/sessions/{session_id}`) using `longhouse_core::state_projector`
//! - Live `--shadow-compare` mode against a Python `--upstream <url>` that diffs
//!   Rust `session_state` & `timeline_anchor_at` against Python responses and
//!   exposes live parity + latency telemetry at `GET /_rust/metrics`
//! - Transparent fallback reverse proxy for all unmigrated routes

mod agent_auth;
mod auth;
mod catalog_backend;
mod control_channel;
mod host_guard;
mod routes_agents;
mod routes_read;
mod routes_search;
mod routes_storage;
mod search_backend;

use agent_auth::{DeviceTokenCache, TokenRateLimiter};
use anyhow::Result;
use auth::{authenticate_headers, AuthConfig, AuthOutcome};
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use catalog_backend::CatalogBackend;
use chrono::Utc;
use clap::Parser;
use futures_util::TryStreamExt;
use longhouse_core::state_projector::project_catalog_session_facts;
use search_backend::SearchBackend;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

#[derive(Debug, Parser)]
#[command(name = "longhouse-runtime", about = "Longhouse Rust Runtime Host")]
struct Cli {
    #[arg(long, env = "LONGHOUSE_SERVER_BIND", default_value = "127.0.0.1:8088")]
    bind: SocketAddr,
    /// Open longhouse-catalogd directly in-process against this SQLite DB (0 UDS hops)
    #[arg(long, env = "LONGHOUSE_CATALOG_DATABASE")]
    database: Option<PathBuf>,
    /// External catalogd LHR2 Unix socket (strangler mode when --database is unset)
    #[arg(long, env = "LONGHOUSE_CATALOGD_SOCKET")]
    catalog_socket: Option<PathBuf>,
    #[arg(long, env = "LONGHOUSE_CATALOG_READER_SOCKET")]
    reader_socket: Option<PathBuf>,
    /// Open longhouse-searchd directly in-process against this SQLite DB (0 UDS hops)
    #[arg(long, env = "LONGHOUSE_SEARCH_DATABASE")]
    search_database: Option<PathBuf>,
    /// External searchd LHR2 Unix socket (when --search-database is unset)
    #[arg(long, env = "LONGHOUSE_SEARCHD_SOCKET")]
    search_socket: Option<PathBuf>,
    /// Root directory for v2 storage objects (used by in-process searchd hydration)
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    objects_root: Option<PathBuf>,
    #[arg(long, env = "LONGHOUSE_RUNTIME_BOOT_ID")]
    runtime_boot_id: Option<String>,
    #[arg(long, env = "LONGHOUSE_UPSTREAM_URL")]
    upstream: Option<String>,
    #[arg(long, env = "LONGHOUSE_SHADOW_COMPARE", default_value_t = false)]
    shadow_compare: bool,
    #[arg(long, env = "LONGHOUSE_OWNER_ID", default_value_t = 1)]
    owner_id: i64,
    #[arg(long, env = "AUTH_DISABLED", default_value_t = false)]
    auth_disabled: bool,
    #[arg(long, env = "LONGHOUSE_ALLOW_PUBLIC_NO_AUTH", default_value_t = false)]
    allow_public_no_auth: bool,
    #[arg(long, env = "JWT_SECRET")]
    jwt_secret: Option<String>,
}

struct CachedTitleHealth {
    fetched_at: Instant,
    value: Value,
}

#[derive(Default)]
struct ShadowMetrics {
    compared_sessions: AtomicU64,
    exact_session_matches: AtomicU64,
    session_mismatches: AtomicU64,
    skipped_console_sessions: AtomicU64,
    rust_timeline_calls: AtomicU64,
    rust_timeline_total_us: AtomicU64,
    upstream_timeline_total_us: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub catalog: CatalogBackend,
    pub search: SearchBackend,
    pub upstream: Option<String>,
    pub shadow_compare: bool,
    pub auth: AuthConfig,
    pub device_token_cache: DeviceTokenCache,
    pub rate_limiter: TokenRateLimiter,
    pub admission: Arc<control_channel::RuntimeAdmission>,
    pub control_registry: Arc<control_channel::ControlRegistry>,
    pub sse_limiter: Arc<control_channel::SseStreamLimiter>,
    pub http: reqwest::Client,
    title_health_cache: Arc<RwLock<Option<CachedTitleHealth>>>,
    metrics: Arc<ShadowMetrics>,
}

#[derive(Debug, Deserialize)]
struct TimelineQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    days_back: Option<i64>,
    provider: Option<String>,
    project: Option<String>,
    environment: Option<String>,
    device_id: Option<String>,
    include_test: Option<bool>,
    hide_autonomous: Option<bool>,
    include_automation: Option<bool>,
    include_hidden: Option<bool>,
    query: Option<String>,
    sort: Option<String>,
    #[allow(dead_code)]
    context_mode: Option<String>,
}

pub fn default_list_days_back() -> i64 {
    let demo = std::env::var("DEMO_MODE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    if demo { 3650 } else { 14 }
}

async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
    let calls = state.metrics.rust_timeline_calls.load(Ordering::Relaxed);
    let rust_us = state.metrics.rust_timeline_total_us.load(Ordering::Relaxed);
    let py_us = state
        .metrics
        .upstream_timeline_total_us
        .load(Ordering::Relaxed);
    Json(json!({
        "catalog_mode": state.catalog.mode_label(),
        "search_mode": state.search.mode_label(),
        "compared_sessions": state.metrics.compared_sessions.load(Ordering::Relaxed),
        "exact_session_matches": state.metrics.exact_session_matches.load(Ordering::Relaxed),
        "session_mismatches": state.metrics.session_mismatches.load(Ordering::Relaxed),
        "skipped_console_sessions": state.metrics.skipped_console_sessions.load(Ordering::Relaxed),
        "rust_timeline_calls": calls,
        "rust_timeline_mean_ms": if calls > 0 { (rust_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
        "upstream_timeline_mean_ms": if calls > 0 { (py_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
    }))
}

async fn readyz_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.catalog.call("ping.v2", json!({})).await {
        Ok(ping_body)
            if ping_body
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false) =>
        {
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ready",
                    "catalog_ready": true,
                })),
            )
        }
        Ok(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "catalog_ready": false,
            })),
        ),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "error": err.to_string(),
            })),
        ),
    }
}

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let ping = state.catalog.call("ping.v2", json!({})).await;
    match ping {
        Ok(ping_body) => {
            let title_health = cached_title_health(&state).await;
            let connected_machines = state.control_registry.connected_count().await;
            (
                StatusCode::OK,
                Json(json!({
                    "status": "healthy",
                    "message": "Longhouse Rust Runtime Host is running",
                    "catalog_mode": state.catalog.mode_label(),
                    "search_mode": state.search.mode_label(),
                    "admission": state.admission.admission_str(),
                    "runtime_epoch": state.admission.runtime_epoch,
                    "connected_machines": connected_machines,
                    "catalog": {
                        "ready": ping_body.get("ready").and_then(Value::as_bool).unwrap_or(true),
                        "schema_version": ping_body.get("schema_version"),
                        "schema_generation": ping_body.get("schema_generation"),
                    },
                    "title_health": title_health,
                })),
            )
        }
        Err(err) => (
            // Python /api/health always returns 200 (unlike /api/readyz and /api/health/served).
            StatusCode::OK,
            Json(json!({
                "status": "degraded",
                "admission": state.admission.admission_str(),
                "runtime_epoch": state.admission.runtime_epoch,
                "error": err.to_string(),
            })),
        ),
    }
}

async fn health_served_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.catalog.call("ping.v2", json!({})).await {
        Ok(ping_body)
            if ping_body
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false) =>
        {
            (
                StatusCode::OK,
                Json(json!({
                    "status": "ok",
                    "served": true,
                    "admission": state.admission.admission_str(),
                    "runtime_epoch": state.admission.runtime_epoch,
                    "catalog_ready": true,
                })),
            )
        }
        Ok(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "degraded",
                "served": false,
                "catalog_ready": false,
            })),
        ),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "degraded",
                "served": false,
                "error": err.to_string(),
            })),
        ),
    }
}

async fn cached_title_health(state: &AppState) -> Value {
    const TTL: Duration = Duration::from_secs(120);
    {
        let guard = state.title_health_cache.read().await;
        if let Some(entry) = guard.as_ref() {
            if entry.fetched_at.elapsed() < TTL {
                return entry.value.clone();
            }
        }
    }
    match state
        .catalog
        .call("storage.session.title.dependency.health.v2", json!({}))
        .await
    {
        Ok(val) => {
            let mut guard = state.title_health_cache.write().await;
            *guard = Some(CachedTitleHealth {
                fetched_at: Instant::now(),
                value: val.clone(),
            });
            val
        }
        Err(err) => json!({"error": err.to_string()}),
    }
}

async fn project_timeline_page_rust(
    state: &AppState,
    owner_id: i64,
    params: &TimelineQuery,
) -> Result<(Value, u64), (StatusCode, Value)> {
    let started = Instant::now();
    let rpc_params = json!({
        "project": params.project,
        "provider": params.provider,
        "environment": params.environment,
        "include_test": params.include_test.unwrap_or(false),
        "hide_autonomous": params.hide_autonomous.unwrap_or(true),
        "include_automation": params.include_automation.unwrap_or(false),
        "include_hidden": params.include_hidden.unwrap_or(false),
        "device_id": params.device_id,
        "days_back": params.days_back.unwrap_or_else(default_list_days_back).clamp(1, 3650),
        "limit": params.limit.unwrap_or(20).clamp(1, 100),
        "offset": params.offset.unwrap_or(0).clamp(0, 1_000_000),
        "owner_id": owner_id,
        "include_state_heads": true,
    });
    let snapshot = state
        .catalog
        .call("session.timeline.list.v2", rpc_params)
        .await
        .map_err(|err| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": format!("catalogd timeline read failed: {err}")}),
            )
        })?;

    let commit_seq = snapshot
        .get("commit_seq")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let observed_at = snapshot
        .get("observed_at")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| Utc::now().to_rfc3339());

    let empty = Vec::new();
    let raw_rows = snapshot
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);

    let mut projected_cards = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        let proj = project_catalog_session_facts(row, commit_seq, &observed_at);
        let catalog = row.pointer("/facts/catalog");
        let card = row.pointer("/facts/card");
        let sid = catalog
            .and_then(|c| c.get("session_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let thread_id = row.get("thread_id").and_then(Value::as_str).unwrap_or(sid);
        let environment = catalog.and_then(|c| c.get("environment"));
        let head = json!({
            "id": sid,
            "thread_root_session_id": sid,
            "provider": catalog.and_then(|c| c.get("provider")),
            "origin_kind": catalog.and_then(|c| c.get("origin_kind")),
            "project": catalog.and_then(|c| c.get("project")),
            "device_id": catalog.and_then(|c| c.get("device_id")),
            "environment": environment,
            "cwd": catalog.and_then(|c| c.get("cwd")),
            "git_repo": catalog.and_then(|c| c.get("git_repo")),
            "git_branch": catalog.and_then(|c| c.get("git_branch")),
            "started_at": catalog.and_then(|c| c.get("started_at")),
            "ended_at": catalog.and_then(|c| c.get("ended_at")),
            "last_activity_at": proj.last_activity_at,
            "timeline_anchor_at": proj.timeline_anchor_at,
            "summary_title": card.and_then(|c| c.get("summary_title")).or_else(|| catalog.and_then(|c| c.get("summary_title"))),
            "anchor_title": catalog.and_then(|c| c.get("anchor_title")),
            "user_messages": card.and_then(|c| c.get("user_messages")).or_else(|| catalog.and_then(|c| c.get("user_messages"))).unwrap_or(&json!(0)),
            "assistant_messages": card.and_then(|c| c.get("assistant_messages")).or_else(|| catalog.and_then(|c| c.get("assistant_messages"))).unwrap_or(&json!(0)),
            "tool_calls": card.and_then(|c| c.get("tool_calls")).or_else(|| catalog.and_then(|c| c.get("tool_calls"))).unwrap_or(&json!(0)),
            "session_state": proj.session_state,
        });
        projected_cards.push(json!({
            "thread_id": thread_id,
            "timeline_anchor_at": proj.timeline_anchor_at,
            "head": head,
            "continuation_count": 1,
            "started_origin_label": environment,
            "head_origin_label": environment,
        }));
    }

    let elapsed_us = started.elapsed().as_micros() as u64;
    state
        .metrics
        .rust_timeline_calls
        .fetch_add(1, Ordering::Relaxed);
    state
        .metrics
        .rust_timeline_total_us
        .fetch_add(elapsed_us, Ordering::Relaxed);

    Ok((
        json!({
            "sessions": projected_cards,
            "total": snapshot.get("total").unwrap_or(&json!(raw_rows.len())),
            "has_real_sessions": snapshot.get("has_real_sessions").unwrap_or(&json!(!raw_rows.is_empty())),
        }),
        elapsed_us,
    ))
}

async fn timeline_sessions_handler(
    State(state): State<AppState>,
    Query(query): Query<TimelineQuery>,
    req: Request,
) -> Response {
    let owner_id = match authenticate_headers(req.headers(), &state.auth) {
        AuthOutcome::Authenticated { owner_id } => owner_id,
        AuthOutcome::DelegateToUpstream => {
            return proxy_fallback(State(state), req).await;
        }
        AuthOutcome::Unauthorized(reason) => {
            if state.shadow_compare && state.upstream.is_some() {
                return proxy_fallback(State(state), req).await;
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": format!("Not authenticated ({reason})")})),
            )
                .into_response();
        }
    };

    if state.shadow_compare && state.upstream.is_some() {
        let up_started = Instant::now();
        let up_res = forward_to_upstream_buffered(&state, req).await;
        let up_us = up_started.elapsed().as_micros() as u64;
        state
            .metrics
            .upstream_timeline_total_us
            .fetch_add(up_us, Ordering::Relaxed);

        if let Ok((status, headers, up_bytes)) = up_res {
            // Run shadow projection & parity comparison off the client's critical path.
            let bg_state = state.clone();
            let bg_bytes = up_bytes.clone();
            tokio::spawn(async move {
                if let (Ok((rust_body, rust_us)), Ok(up_json)) = (
                    project_timeline_page_rust(&bg_state, owner_id, &query).await,
                    serde_json::from_slice::<Value>(&bg_bytes),
                ) {
                    compare_timeline_shadow(&bg_state, &rust_body, &up_json, rust_us, up_us);
                }
            });
            let mut out = Response::builder().status(status);
            for (k, v) in headers.iter() {
                if !is_hop_by_hop(k.as_str()) {
                    out = out.header(k, v);
                }
            }
            return out
                .body(Body::from(up_bytes))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response());
        }
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": "shadow upstream failed"})),
        )
            .into_response();
    }

    if query
        .query
        .as_deref()
        .is_some_and(|q| !q.trim().is_empty())
        || query
            .sort
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        if state.upstream.is_some() {
            return proxy_fallback(State(state), req).await;
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Timeline search/sort query requires search backend"})),
        )
            .into_response();
    }

    match project_timeline_page_rust(&state, owner_id, &query).await {
        Ok((body, _)) => {
            let mut resp = (StatusCode::OK, Json(body)).into_response();
            resp.headers_mut().insert(
                axum::http::header::HeaderName::from_static("x-limit-cap"),
                axum::http::HeaderValue::from_static("100"),
            );
            resp
        }
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}

async fn timeline_session_detail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authenticate_headers(req.headers(), &state.auth) {
        AuthOutcome::Authenticated { owner_id } => owner_id,
        AuthOutcome::DelegateToUpstream => {
            return proxy_fallback(State(state), req).await;
        }
        AuthOutcome::Unauthorized(reason) => {
            if state.shadow_compare && state.upstream.is_some() {
                return proxy_fallback(State(state), req).await;
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": format!("Not authenticated ({reason})")})),
            )
                .into_response();
        }
    };

    if state.shadow_compare && state.upstream.is_some() {
        return proxy_fallback(State(state), req).await;
    }

    let res = state
        .catalog
        .call(
            "session.shadow_state.read.v2",
            json!({
                "session_id": session_id,
                "owner_id": owner_id,
            }),
        )
        .await;
    match res {
        Ok(snapshot) => {
            let found = snapshot
                .get("found")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(legacy_facts) = snapshot.get("legacy_facts").filter(|v| !v.is_null()) else {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"detail": format!("Session {session_id} not found")})),
                )
                    .into_response();
            };
            if !found {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"detail": format!("Session {session_id} not found")})),
                )
                    .into_response();
            }
            let commit_seq = snapshot
                .get("commit_seq")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })
                .unwrap_or(0);
            let observed_at = snapshot
                .get("observed_at")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            let row = json!({
                "facts": legacy_facts,
                "heads_truncated": snapshot.get("heads_truncated").cloned().unwrap_or(json!(false)),
                "heads": snapshot.get("heads").cloned().unwrap_or(json!([])),
            });
            let proj = project_catalog_session_facts(&row, commit_seq, &observed_at);
            (
                StatusCode::OK,
                Json(json!({
                    "id": session_id,
                    "last_activity_at": proj.last_activity_at,
                    "timeline_anchor_at": proj.timeline_anchor_at,
                    "session_state": proj.session_state,
                })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": err.to_string()})),
        )
            .into_response(),
    }
}

fn compare_timeline_shadow(
    state: &AppState,
    rust_body: &Value,
    up_body: &Value,
    rust_us: u64,
    up_us: u64,
) {
    let mut up_by_id: HashMap<&str, &Value> = HashMap::new();
    if let Some(arr) = up_body.get("sessions").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item
                .pointer("/head/id")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
            {
                up_by_id.insert(id, item);
            }
        }
    }
    let mut compared = 0u64;
    let mut matched = 0u64;
    let mut mismatched = 0u64;
    let mut skipped_console = 0u64;
    if let Some(arr) = rust_body.get("sessions").and_then(Value::as_array) {
        for r_item in arr {
            let Some(id) = r_item
                .pointer("/head/id")
                .or_else(|| r_item.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(u_item) = up_by_id.get(id) else {
                continue;
            };
            // Console control action gates currently depend on Python's in-process
            // MachineControlChannelRegistry; exclude console rows until those
            // presence booleans are published into the catalog snapshot.
            if r_item.pointer("/head/origin_kind").and_then(Value::as_str) == Some("console") {
                skipped_console += 1;
                continue;
            }
            compared += 1;
            let r_state = r_item
                .pointer("/head/session_state")
                .or_else(|| r_item.get("session_state"));
            let u_state = u_item
                .pointer("/head/session_state")
                .or_else(|| u_item.get("session_state"));
            if r_state == u_state {
                matched += 1;
            } else {
                mismatched += 1;
                tracing::warn!(
                    session_id = id,
                    "shadow_compare session_state mismatch between Rust and Python"
                );
            }
        }
    }
    state
        .metrics
        .compared_sessions
        .fetch_add(compared, Ordering::Relaxed);
    state
        .metrics
        .exact_session_matches
        .fetch_add(matched, Ordering::Relaxed);
    state
        .metrics
        .session_mismatches
        .fetch_add(mismatched, Ordering::Relaxed);
    state
        .metrics
        .skipped_console_sessions
        .fetch_add(skipped_console, Ordering::Relaxed);
    tracing::info!(
        compared,
        matched,
        mismatched,
        skipped_console,
        rust_ms = (rust_us as f64) / 1000.0,
        python_ms = (up_us as f64) / 1000.0,
        "shadow_compare timeline batch"
    );
}

fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailers"
            | "transfer-encoding"
            | "upgrade"
    )
}

async fn send_upstream_request(
    state: &AppState,
    req: Request,
) -> Result<reqwest::Response, String> {
    let upstream = state
        .upstream
        .as_deref()
        .ok_or_else(|| "no upstream configured".to_string())?;
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let url = format!("{}{}", upstream.trim_end_matches('/'), path_and_query);
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body_bytes = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
        .await
        .map_err(|err| err.to_string())?;
    let mut builder = state.http.request(method, url).body(body_bytes);
    for (name, value) in headers.iter() {
        if name != axum::http::header::HOST && !is_hop_by_hop(name.as_str()) {
            builder = builder.header(name, value);
        }
    }
    builder.send().await.map_err(|err| err.to_string())
}

async fn forward_to_upstream_buffered(
    state: &AppState,
    req: Request,
) -> Result<(StatusCode, HeaderMap, axum::body::Bytes), String> {
    let resp = send_upstream_request(state, req).await?;
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.bytes().await.map_err(|err| err.to_string())?;
    Ok((status, resp_headers, bytes))
}

pub async fn proxy_fallback(State(state): State<AppState>, req: Request) -> Response {
    if state.upstream.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "route not implemented and no upstream configured"})),
        )
            .into_response();
    }
    match send_upstream_request(&state, req).await {
        Ok(resp) => {
            let status = resp.status();
            let headers = resp.headers().clone();
            let stream = resp.bytes_stream().map_err(std::io::Error::other);
            let mut out = Response::builder().status(status);
            for (k, v) in headers.iter() {
                if !is_hop_by_hop(k.as_str()) && !k.as_str().eq_ignore_ascii_case("content-length")
                {
                    out = out.header(k, v);
                }
            }
            out.body(Body::from_stream(stream))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": format!("upstream error: {err}")})),
        )
            .into_response(),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn build_router(state: AppState, enforce_local_host: bool) -> Router {
    let single_binary = state.upstream.is_none();
    let mut router = Router::new()
        .route("/api/health", get(health_handler))
        .route("/api/health/served", get(health_served_handler))
        .route("/api/readyz", get(readyz_handler))
        .route("/api/timeline/sessions", get(timeline_sessions_handler))
        .route(
            "/api/timeline/sessions/summary",
            get(routes_read::timeline_sessions_summary_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}",
            get(timeline_session_detail_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/turn-index",
            get(routes_read::timeline_turn_index_handler),
        )
        .route(
            "/api/timeline/filters",
            get(routes_read::timeline_filters_handler),
        )
        .route(
            "/api/timeline/machines/{device_id}/workspaces",
            get(routes_read::timeline_machine_workspaces_handler),
        )
        .route(
            "/api/agents/machines/{device_id}/workspaces",
            get(routes_read::agents_machine_workspaces_handler),
        )
        .route(
            "/api/agents/sessions/archive-manifest",
            get(routes_read::archive_manifest_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/turn-index",
            get(routes_read::agents_turn_index_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/subagents",
            get(routes_agents::session_subagents_handler),
        )
        .route(
            "/api/agents/search/coverage",
            get(routes_agents::search_coverage_handler),
        )
        .route(
            "/api/agents/recall/context",
            get(routes_search::recall_context_handler),
        )
        .route(
            "/api/agents/worklog/day",
            get(routes_search::worklog_day_handler),
        )
        .route(
            "/api/agents/runtime/events/batch",
            post(routes_agents::runtime_events_batch_handler),
        )
        .route(
            "/api/agents/storage/v2/capabilities",
            get(routes_storage::storage_v2_capabilities_handler),
        )
        .route(
            "/api/agents/storage/v2/sources/resume",
            post(routes_storage::storage_v2_source_resume_handler),
        )
        .route(
            "/api/agents/storage/v2/source-epochs/{source_epoch}/manifest",
            get(routes_storage::storage_v2_source_epoch_manifest_handler),
        )
        .route(
            "/api/agents/machine-presence/policy",
            get(routes_storage::machine_presence_policy_handler),
        )
        .route(
            "/api/agents/machine-presence",
            post(routes_storage::machine_presence_update_handler),
        )
        .route(
            "/api/agents/machine-sleeps",
            post(routes_storage::machine_sleeps_handler),
        )
        .route(
            "/api/agents/sessions/stream",
            get(control_channel::agent_sessions_stream_handler),
        )
        .route("/_rust/metrics", get(metrics_handler));

    // Only own the machine control WebSocket in single-binary mode (no Python upstream).
    if single_binary {
        router = router.route(
            "/api/agents/control/ws",
            get(control_channel::control_ws_handler),
        );
    }

    router
        .fallback(proxy_fallback)
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            enforce_local_host,
            host_guard::host_guard,
        ))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();
    if cli.auth_disabled && !cli.bind.ip().is_loopback() && !cli.allow_public_no_auth {
        anyhow::bail!(
            "refusing to bind {} with AUTH_DISABLED=true without LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1",
            cli.bind
        );
    }
    if cli.database.is_some() && cli.shadow_compare {
        anyhow::bail!(
            "cannot combine --database (in-process exclusive flock) with --shadow-compare; use --catalog-socket for shadow-compare"
        );
    }
    // With auth disabled, answer only localhost and IP-literal Host names
    // unless the operator opted into public no-auth serving.
    let enforce_local_host = cli.auth_disabled && !cli.allow_public_no_auth;
    let catalog = if let Some(db_path) = cli.database {
        CatalogBackend::open_inprocess(db_path, cli.runtime_boot_id.clone(), None)?
    } else if let Some(sock) = cli.catalog_socket {
        CatalogBackend::connect_uds(&sock, cli.reader_socket.as_deref())
    } else {
        anyhow::bail!("specify either --database (in-process) or --catalog-socket (UDS)");
    };

    let search = if let Some(search_db) = cli.search_database {
        let objects_root = cli.objects_root.unwrap_or_else(|| {
            search_db
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."))
                .join("objects-v2")
        });
        SearchBackend::open_inprocess(search_db, objects_root)?
    } else if let Some(search_sock) = cli.search_socket {
        SearchBackend::connect_uds(&search_sock)
    } else {
        SearchBackend::Disabled
    };

    let state = AppState {
        catalog,
        search,
        upstream: cli.upstream,
        shadow_compare: cli.shadow_compare,
        auth: AuthConfig {
            auth_disabled: cli.auth_disabled,
            jwt_secret: cli.jwt_secret,
            default_owner_id: cli.owner_id,
        },
        device_token_cache: DeviceTokenCache::default(),
        rate_limiter: TokenRateLimiter::default(),
        admission: Arc::new(control_channel::RuntimeAdmission::new()),
        control_registry: Arc::new(control_channel::ControlRegistry::default()),
        sse_limiter: Arc::new(control_channel::SseStreamLimiter::default()),
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?,
        title_health_cache: Arc::new(RwLock::new(None)),
        metrics: Arc::new(ShadowMetrics::default()),
    };
    let shutdown_state = state.clone();
    let post_shutdown_catalog = state.catalog.clone();
    let app = build_router(state, enforce_local_host);

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    tracing::info!(bind = %cli.bind, "longhouse-runtime listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown_state.admission.begin_drain();
            shutdown_state
                .control_registry
                .broadcast_lifecycle(shutdown_state.admission.host_lifecycle_frame())
                .await;
        })
        .await?;
    post_shutdown_catalog.shutdown();
    Ok(())
}
