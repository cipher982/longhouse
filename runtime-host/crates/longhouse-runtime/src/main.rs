#![recursion_limit = "256"]
//! Longhouse Rust Runtime Host (`longhouse-server`).
//!
//! Speaks `catalogd` / `reader` / `searchd` in-process (or over pooled `LHR2`
//! Unix domain sockets):
//! - Direct native Rust serving for all Runtime Host API, stream, WebSocket,
//!   and frontend SPA routes
//! - Live telemetry at `GET /_rust/metrics`

mod agent_auth;
mod auth;
mod catalog_backend;
mod cli;
mod context;
mod control_channel;
mod control_dispatch;
mod embedder;
mod env_config;
mod funnel;
mod google_jwks;
mod host_guard;
mod http_util;
mod live_preview;
mod normalizer_pool;
mod object_store;
mod projectors;
#[cfg(test)]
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
mod tenant_manager;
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
use search_backend::SearchBackend;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[derive(Default)]
pub struct RuntimeMetrics {
    pub rust_requests_total: AtomicU64,
    /// Responses by status class: index 0 = 1xx .. 4 = 5xx.
    pub responses_by_class: [AtomicU64; 5],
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
    pub auth: AuthConfig,
    pub auth_runtime: Arc<routes_auth::AuthRuntimeState>,
    pub device_token_cache: DeviceTokenCache,
    pub rate_limiter: TokenRateLimiter,
    pub admission: Arc<control_channel::RuntimeAdmission>,
    pub control_registry: Arc<control_channel::ControlRegistry>,
    pub console_dispatcher: Arc<control_dispatch::ConsoleTurnDispatcher>,
    pub session_chat: Arc<routes_session_chat::SessionChatRuntimeState>,
    pub preview_hub: Arc<live_preview::LivePreviewHub>,
    pub client_ws_hub: Arc<routes_streams::ClientWsHub>,
    pub sse_limiter: Arc<control_channel::SseStreamLimiter>,
    pub http: reqwest::Client,
    pub health_caches: Arc<routes_health::HealthCaches>,
    pub import_rate_tracker: Arc<routes_workspace::ImportRateTracker>,
    pub render_object_cache: Arc<routes_workspace::RenderObjectCache>,
    pub ingest: Arc<routes_ingest::IngestRuntimeState>,
    pub projectors: Arc<projectors::ProjectorsRuntimeState>,
    pub utility: Arc<routes_utility::UtilityRuntimeState>,
    pub lifecycle: Arc<context::TenantLifecycle>,
    pub internal_api_secret: Option<String>,
    pub public_origin_configured: bool,
    pub default_list_days_back: i64,
    pub frontend_config: routes_frontend::FrontendConfig,
    pub storage: routes_storage::StorageConfig,
}

async fn metrics_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    ext: axum::http::Extensions,
) -> Response {
    let peer = http_util::peer_from_extensions(&ext);
    if !routes_utility::metrics_access_allowed(&headers, peer, &state) {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    let calls = state
        .host
        .metrics
        .rust_timeline_calls
        .load(Ordering::Relaxed);
    let rust_us = state
        .host
        .metrics
        .rust_timeline_total_us
        .load(Ordering::Relaxed);
    Json(json!({
        "catalog_mode": state.catalog.mode_label(),
        "search_mode": state.search.mode_label(),
        "rust_requests_total": state.host.metrics.rust_requests_total.load(Ordering::Relaxed),
        "rust_timeline_calls": calls,
        "rust_timeline_mean_ms": if calls > 0 { (rust_us as f64) / (calls as f64) / 1000.0 } else { 0.0 },
    }))
    .into_response()
}

/// Extract up to the first 4 `/`-delimited segments of an `/api/...` path with zero allocations.
/// Returns `None` for non-`/api/` paths so static assets and SPA routes skip latency bucketing.
fn extract_api_route_group(path: &str) -> Option<&str> {
    if !path.starts_with("/api/") {
        return None;
    }
    let mut slashes = 0usize;
    for (idx, b) in path.bytes().enumerate() {
        if b == b'/' {
            slashes += 1;
            if slashes == 4 {
                return Some(&path[..idx]);
            }
        }
    }
    Some(path)
}

/// Inline stack buffer for carrying an API route label across `.await` without heap allocation.
enum RouteGroupBuf {
    Stack { buf: [u8; 128], len: usize },
    Heap(String),
}

impl RouteGroupBuf {
    fn from_slice(s: &str) -> Self {
        if s.len() <= 128 {
            let mut buf = [0u8; 128];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self::Stack { buf, len: s.len() }
        } else {
            let mut out = String::with_capacity(s.len());
            out.push_str(s);
            Self::Heap(out)
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Stack { buf, len } => std::str::from_utf8(&buf[..*len]).unwrap_or("other"),
            Self::Heap(s) => s.as_str(),
        }
    }
}

async fn request_metrics_middleware(
    State((metrics, projectors, lifecycle)): State<(
        Arc<RuntimeMetrics>,
        Arc<projectors::ProjectorsRuntimeState>,
        Arc<context::TenantLifecycle>,
    )>,
    req: Request,
    next: Next,
) -> Response {
    let _in_flight = lifecycle.acquire_in_flight();
    let route_group = extract_api_route_group(req.uri().path()).map(RouteGroupBuf::from_slice);
    let started = Instant::now();
    let method = req.method().clone();
    let path = route_group.as_ref().map(|g| g.as_str().to_owned());
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if let Some(group) = &route_group {
        projectors.record_request_latency(group.as_str(), elapsed_ms, status);
    }
    metrics.rust_requests_total.fetch_add(1, Ordering::Relaxed);
    let class = usize::from(status / 100).clamp(1, 5) - 1;
    metrics.responses_by_class[class].fetch_add(1, Ordering::Relaxed);
    if status >= 500 {
        tracing::warn!(
            %method,
            route = path.as_deref().unwrap_or("non-api"),
            status,
            elapsed_ms = elapsed_ms.round() as u64,
            "request failed"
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
    let metrics = state.host.metrics.clone();
    let projectors_state = state.projectors.clone();
    let lifecycle = state.lifecycle.clone();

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
        .route("/_rust/metrics", get(metrics_handler))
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
        .fallback(routes_frontend::spa_fallback_handler)
        .layer(axum::middleware::from_fn(auth::probe_read_only));
    if state.utility.config.funnel_facts_enabled {
        router = router.layer(axum::middleware::from_fn_with_state(
            state.utility.funnel.clone(), funnel::observe,
        ));
    }
    router.with_state(state)
        .layer(axum::middleware::from_fn_with_state(
            (metrics, projectors_state, lifecycle),
            request_metrics_middleware,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_api_route_group_skips_non_api_and_truncates_to_four_segments() {
        assert_eq!(extract_api_route_group("/"), None);
        assert_eq!(extract_api_route_group("/assets/index-ABC.js"), None);
        assert_eq!(extract_api_route_group("/_rust/metrics"), None);
        assert_eq!(extract_api_route_group("/api"), None);
        assert_eq!(extract_api_route_group("/api/health"), Some("/api/health"));
        assert_eq!(
            extract_api_route_group("/api/timeline/sessions"),
            Some("/api/timeline/sessions")
        );
        assert_eq!(
            extract_api_route_group("/api/timeline/sessions/1234-5678/events"),
            Some("/api/timeline/sessions")
        );
        assert_eq!(
            extract_api_route_group("/api/timeline/sessions/"),
            Some("/api/timeline/sessions")
        );

        let stack_buf = RouteGroupBuf::from_slice("/api/timeline/sessions");
        assert_eq!(stack_buf.as_str(), "/api/timeline/sessions");

        let long_path = format!("/api/a/{}", "x".repeat(200));
        let heap_buf = RouteGroupBuf::from_slice(&long_path);
        assert_eq!(heap_buf.as_str(), long_path);
    }
}
