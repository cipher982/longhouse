#![recursion_limit = "256"]
//! Longhouse Rust Runtime Host front-end.
//!
//! Speaks `catalogd` / `reader` / `searchd` in-process (single-binary mode) or over
//! pooled `LHR2` Unix domain sockets (strangler mode in front of Python upstream):
//! - Direct native Rust serving for verified read, search, recall, worklog, and
//!   storage-v2 / presence routes (`X-Longhouse-Runtime: rust`)
//! - Transparent HTTP/SSE/WebSocket reverse proxy for all remaining routes
//!   (`X-Longhouse-Runtime: proxy`)
//! - Live telemetry at `GET /_rust/metrics`

mod agent_auth;
mod auth;
mod catalog_backend;
mod cli;
mod context;
mod control_channel;
mod control_dispatch;
mod cp_jwks;
mod embedder;
mod host_guard;
mod normalizer_pool;
mod object_store;
mod projectors;
mod proxy;
mod route_inventory;
mod routes_agents;
mod routes_auth;
mod routes_devices;
mod routes_frontend;
mod routes_health;
mod routes_ingest;
mod routes_read;
mod routes_recall;
mod routes_search;
mod routes_session_chat;
mod routes_storage;
mod routes_streams;
mod routes_utility;
mod routes_workspace;
mod search_backend;
mod transcript_render;

use agent_auth::{DeviceTokenCache, TokenRateLimiter};
use anyhow::Result;
use auth::AuthConfig;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use catalog_backend::CatalogBackend;
pub use proxy::proxy_fallback;
use search_backend::SearchBackend;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Default)]
pub struct RuntimeMetrics {
    pub rust_requests_total: AtomicU64,
    pub proxied_requests_total: AtomicU64,
    pub proxied_ws_total: AtomicU64,
    pub rust_timeline_calls: AtomicU64,
    pub rust_timeline_total_us: AtomicU64,
}

#[derive(Clone)]
pub struct AppState {
    pub host: Arc<context::HostContext>,
    pub catalog: CatalogBackend,
    pub search: SearchBackend,
    pub objects_root: PathBuf,
    #[allow(dead_code)]
    pub data_dir: PathBuf,
    pub upstream: Option<String>,
    pub auth: AuthConfig,
    pub auth_runtime: Arc<routes_auth::AuthRuntimeState>,
    pub device_token_cache: DeviceTokenCache,
    pub rate_limiter: TokenRateLimiter,
    pub admission: Arc<control_channel::RuntimeAdmission>,
    pub control_registry: Arc<control_channel::ControlRegistry>,
    pub console_dispatcher: Arc<control_dispatch::ConsoleTurnDispatcher>,
    pub session_chat: Arc<routes_session_chat::SessionChatRuntimeState>,
    pub client_ws_hub: Arc<routes_streams::ClientWsHub>,
    pub sse_limiter: Arc<control_channel::SseStreamLimiter>,
    pub http: reqwest::Client,
    pub health_caches: Arc<routes_health::HealthCaches>,
    pub import_rate_tracker: Arc<routes_workspace::ImportRateTracker>,
    pub ingest: Arc<routes_ingest::IngestRuntimeState>,
    pub projectors: Arc<projectors::ProjectorsRuntimeState>,
    pub utility: Arc<routes_utility::UtilityRuntimeState>,
    pub metrics: Arc<RuntimeMetrics>,
    pub lifecycle: Arc<context::TenantLifecycle>,
    pub internal_api_secret: Option<String>,
    pub public_origin_configured: bool,
    pub default_list_days_back: i64,
}

async fn metrics_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    ext: axum::http::Extensions,
) -> Response {
    let peer = ext
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0);
    if !routes_utility::metrics_access_allowed(&headers, peer, &state) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let calls = state.metrics.rust_timeline_calls.load(Ordering::Relaxed);
    let rust_us = state.metrics.rust_timeline_total_us.load(Ordering::Relaxed);
    Json(json!({
        "catalog_mode": state.catalog.mode_label(),
        "search_mode": state.search.mode_label(),
        "strangler_mode": state.upstream.is_some(),
        "rust_requests_total": state.metrics.rust_requests_total.load(Ordering::Relaxed),
        "proxied_requests_total": state.metrics.proxied_requests_total.load(Ordering::Relaxed),
        "proxied_ws_total": state.metrics.proxied_ws_total.load(Ordering::Relaxed),
        "rust_timeline_calls": calls,
        "rust_timeline_mean_ms": if calls > 0 { (rust_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
    }))
    .into_response()
}

async fn runtime_header_middleware(
    State((metrics, projectors)): State<(
        Arc<RuntimeMetrics>,
        Arc<projectors::ProjectorsRuntimeState>,
    )>,
    req: Request,
    next: Next,
) -> Response {
    let route_group = req
        .uri()
        .path()
        .split('/')
        .take(4)
        .collect::<Vec<_>>()
        .join("/");
    let started = Instant::now();
    let mut resp = next.run(req).await;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    projectors.record_request_latency(&route_group, elapsed_ms, resp.status().as_u16());
    if !resp.headers().contains_key(&proxy::RUNTIME_HEADER_NAME) {
        metrics.rust_requests_total.fetch_add(1, Ordering::Relaxed);
        resp.headers_mut().insert(
            proxy::RUNTIME_HEADER_NAME.clone(),
            proxy::RUNTIME_HEADER_RUST.clone(),
        );
    }
    resp
}

pub(crate) async fn shutdown_signal() {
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

pub(crate) fn build_router(state: AppState, enforce_local_host: bool) -> Router {
    let single_binary = state.upstream.is_none();
    let metrics = state.metrics.clone();
    let projectors_state = state.projectors.clone();

    // Wire-verified routes served natively by Rust in both strangler and single-binary modes.
    let mut router = Router::new()
        .route(
            "/api/timeline/sessions/summary",
            get(routes_read::timeline_sessions_summary_handler),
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
        .route("/_rust/metrics", get(metrics_handler));

    // In single-binary mode (no Python upstream), Rust owns health, auth, devices/users,
    // full timeline/workspace/machine read path, frontend SPA/root routes, runtime events,
    // SSE stream, and machine control WebSocket. In strangler mode these fall through to
    // `proxy_fallback` until cutover.
    if single_binary {
        router = router
            .route("/api/livez", get(routes_health::livez_handler))
            .route("/api/health", get(routes_health::health_handler))
            .route(
                "/api/health/served",
                get(routes_health::health_served_handler),
            )
            .route("/api/health/db", get(routes_health::health_db_handler))
            .route("/api/readyz", get(routes_health::readyz_handler))
            .route(
                "/api/timeline/sessions",
                get(routes_workspace::timeline_sessions_handler),
            )
            .route(
                "/api/agents/runtime/events/batch",
                post(routes_agents::runtime_events_batch_handler)
                    .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
            )
            .route(
                "/api/agents/sessions/stream",
                get(control_channel::agent_sessions_stream_handler),
            )
            .route(
                "/api/agents/control/ws",
                get(control_channel::control_ws_handler),
            )
            .merge(routes_auth::router())
            .merge(routes_devices::router())
            .merge(routes_ingest::router())
            .merge(control_dispatch::router())
            .merge(routes_session_chat::router())
            .merge(routes_streams::router())
            .merge(routes_recall::router())
            .merge(routes_utility::router())
            .merge(routes_workspace::router())
            .merge(routes_frontend::frontend_routes())
            .fallback(routes_frontend::spa_fallback_handler);
    } else {
        // Forward non-matching methods (e.g. OPTIONS CORS preflight, DELETE/PATCH on shared
        // paths) cleanly to upstream instead of returning 405.
        router = router
            .method_not_allowed_fallback(proxy_fallback)
            .fallback(proxy_fallback);
    }

    router
        .with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            (metrics, projectors_state),
            runtime_header_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            enforce_local_host,
            host_guard::host_guard,
        ))
}

#[tokio::main]
async fn main() -> Result<()> {
    cli::run().await
}
