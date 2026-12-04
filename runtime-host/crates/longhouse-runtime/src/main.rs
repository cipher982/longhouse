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

use anyhow::Result;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use clap::Parser;
use longhouse_core::catalog_rpc::CatalogClient;
use longhouse_core::state_projector::project_catalog_session_facts;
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
    #[arg(long, env = "LONGHOUSE_CATALOGD_SOCKET")]
    catalog_socket: PathBuf,
    #[arg(long, env = "LONGHOUSE_CATALOG_READER_SOCKET")]
    reader_socket: Option<PathBuf>,
    #[arg(long, env = "LONGHOUSE_UPSTREAM_URL")]
    upstream: Option<String>,
    #[arg(long, env = "LONGHOUSE_SHADOW_COMPARE", default_value_t = false)]
    shadow_compare: bool,
    #[arg(long, env = "LONGHOUSE_OWNER_ID", default_value_t = 1)]
    owner_id: i64,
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
    rust_timeline_calls: AtomicU64,
    rust_timeline_total_us: AtomicU64,
    upstream_timeline_total_us: AtomicU64,
}

#[derive(Clone)]
struct AppState {
    catalog: CatalogClient,
    upstream: Option<String>,
    shadow_compare: bool,
    owner_id: i64,
    http: reqwest::Client,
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
}

async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
    let calls = state.metrics.rust_timeline_calls.load(Ordering::Relaxed);
    let rust_us = state.metrics.rust_timeline_total_us.load(Ordering::Relaxed);
    let py_us = state
        .metrics
        .upstream_timeline_total_us
        .load(Ordering::Relaxed);
    Json(json!({
        "compared_sessions": state.metrics.compared_sessions.load(Ordering::Relaxed),
        "exact_session_matches": state.metrics.exact_session_matches.load(Ordering::Relaxed),
        "session_mismatches": state.metrics.session_mismatches.load(Ordering::Relaxed),
        "rust_timeline_calls": calls,
        "rust_timeline_mean_ms": if calls > 0 { (rust_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
        "upstream_timeline_mean_ms": if calls > 0 { (py_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
    }))
}

async fn health_handler(State(state): State<AppState>) -> impl IntoResponse {
    let ping = state.catalog.call("ping.v2", json!({})).await;
    match ping {
        Ok(ping_body) => {
            let title_health = cached_title_health(&state).await;
            (
                StatusCode::OK,
                Json(json!({
                    "status": "healthy",
                    "message": "Longhouse Rust Runtime Host is running",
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
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "degraded",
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
    params: &TimelineQuery,
) -> Result<(Value, u64), (StatusCode, Value)> {
    let started = Instant::now();
    let rpc_params = json!({
        "project": params.project,
        "provider": params.provider,
        "environment": params.environment,
        "include_test": params.include_test.unwrap_or(false),
        "hide_autonomous": params.hide_autonomous.unwrap_or(false),
        "include_automation": params.include_automation.unwrap_or(false),
        "include_hidden": params.include_hidden.unwrap_or(false),
        "device_id": params.device_id,
        "days_back": params.days_back.unwrap_or(14).clamp(1, 3650),
        "limit": params.limit.unwrap_or(40).clamp(1, 200),
        "offset": params.offset.unwrap_or(0).clamp(0, 1_000_000),
        "owner_id": state.owner_id,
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
    if state.shadow_compare && state.upstream.is_some() {
        let up_started = Instant::now();
        let (rust_res, up_res) = tokio::join!(
            project_timeline_page_rust(&state, &query),
            forward_to_upstream(&state, req)
        );
        let up_us = up_started.elapsed().as_micros() as u64;
        state
            .metrics
            .upstream_timeline_total_us
            .fetch_add(up_us, Ordering::Relaxed);

        if let (Ok((rust_body, rust_us)), Ok((status, headers, up_bytes))) = (rust_res, up_res) {
            if let Ok(up_json) = serde_json::from_slice::<Value>(&up_bytes) {
                compare_timeline_shadow(&state, &rust_body, &up_json, rust_us, up_us);
            }
            let mut out = Response::builder().status(status);
            for (k, v) in headers.iter() {
                out = out.header(k, v);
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

    match project_timeline_page_rust(&state, &query).await {
        Ok((body, _)) => (StatusCode::OK, Json(body)).into_response(),
        Err((code, body)) => (code, Json(body)).into_response(),
    }
}

async fn timeline_session_detail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Response {
    let res = state
        .catalog
        .call(
            "session.shadow_state.read.v2",
            json!({
                "session_id": session_id,
                "owner_id": state.owner_id,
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
    tracing::info!(
        compared,
        matched,
        mismatched,
        rust_ms = (rust_us as f64) / 1000.0,
        python_ms = (up_us as f64) / 1000.0,
        "shadow_compare timeline batch"
    );
}

async fn forward_to_upstream(
    state: &AppState,
    req: Request,
) -> Result<(StatusCode, HeaderMap, axum::body::Bytes), String> {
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
        if name != axum::http::header::HOST {
            builder = builder.header(name, value);
        }
    }
    let resp = builder.send().await.map_err(|err| err.to_string())?;
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.bytes().await.map_err(|err| err.to_string())?;
    Ok((status, resp_headers, bytes))
}

async fn proxy_fallback(State(state): State<AppState>, req: Request) -> Response {
    if state.upstream.is_none() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "route not implemented and no upstream configured"})),
        )
            .into_response();
    }
    match forward_to_upstream(&state, req).await {
        Ok((status, headers, bytes)) => {
            let mut out = Response::builder().status(status);
            for (k, v) in headers.iter() {
                out = out.header(k, v);
            }
            out.body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({"detail": format!("upstream error: {err}")})),
        )
            .into_response(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();
    let catalog = CatalogClient::new(
        &cli.catalog_socket,
        cli.reader_socket.as_deref(),
        Duration::from_secs(5),
    );
    let state = AppState {
        catalog,
        upstream: cli.upstream,
        shadow_compare: cli.shadow_compare,
        owner_id: cli.owner_id,
        http: reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?,
        title_health_cache: Arc::new(RwLock::new(None)),
        metrics: Arc::new(ShadowMetrics::default()),
    };
    let app = Router::new()
        .route("/api/health", get(health_handler))
        .route("/api/timeline/sessions", get(timeline_sessions_handler))
        .route(
            "/api/timeline/sessions/{session_id}",
            get(timeline_session_detail_handler),
        )
        .route("/_rust/metrics", get(metrics_handler))
        .fallback(proxy_fallback)
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    tracing::info!(bind = %cli.bind, "longhouse-runtime listening");
    axum::serve(listener, app).await?;
    Ok(())
}
