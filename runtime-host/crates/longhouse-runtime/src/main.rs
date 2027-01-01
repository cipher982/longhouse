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
mod launch_folders;
mod live_preview;
mod normalizer_pool;
mod object_store;
mod projectors;
mod provider_contract;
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
mod shape_canary;
mod shared_host;
mod speed_slos;
mod tenant_manager;
mod transcript_latency;
mod transcript_render;

use agent_auth::{DeviceTokenCache, TokenRateLimiter};
use anyhow::Result;
use auth::AuthConfig;
use axum::extract::{MatchedPath, Request, State};
use axum::http::header;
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
pub(crate) struct RuntimeMetrics {
    pub(crate) rust_requests_total: AtomicU64,
    /// Responses by status class: index 0 = 1xx .. 4 = 5xx.
    pub(crate) responses_by_class: [AtomicU64; 5],
    pub(crate) rust_timeline_calls: AtomicU64,
    pub(crate) rust_timeline_total_us: AtomicU64,
}

// `pub(crate)`, never `pub`: a public type at the crate root counts as exported, and the compiler
// then stops reporting unused methods on everything it holds.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) stored_bytes_ceiling: u64,
    pub(crate) host: Arc<context::HostContext>,
    pub(crate) catalog: CatalogBackend,
    pub(crate) search: SearchBackend,
    pub(crate) objects_root: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) auth: AuthConfig,
    pub(crate) auth_runtime: Arc<routes_auth::AuthRuntimeState>,
    pub(crate) device_token_cache: DeviceTokenCache,
    pub(crate) rate_limiter: TokenRateLimiter,
    pub(crate) admission: Arc<control_channel::RuntimeAdmission>,
    pub(crate) control_registry: Arc<control_channel::ControlRegistry>,
    pub(crate) console_dispatcher: Arc<control_dispatch::ConsoleTurnDispatcher>,
    pub(crate) session_chat: Arc<routes_session_chat::SessionChatRuntimeState>,
    pub(crate) preview_hub: Arc<live_preview::LivePreviewHub>,
    pub(crate) canary_markers: Arc<routes_streams::CanaryMarkers>,
    pub(crate) timeline_reads: Arc<routes_streams::TimelineReads>,
    pub(crate) sse_limiter: Arc<control_channel::SseStreamLimiter>,
    pub(crate) http: reqwest::Client,
    pub(crate) health_caches: Arc<routes_health::HealthCaches>,
    pub(crate) import_rate_tracker: Arc<routes_workspace::ImportRateTracker>,
    pub(crate) render_object_cache: Arc<routes_workspace::RenderObjectCache>,
    pub(crate) ingest: Arc<routes_ingest::IngestRuntimeState>,
    pub(crate) projectors: Arc<projectors::ProjectorsRuntimeState>,
    pub(crate) utility: Arc<routes_utility::UtilityRuntimeState>,
    pub(crate) lifecycle: Arc<context::TenantLifecycle>,
    pub(crate) internal_api_secret: Option<String>,
    pub(crate) public_origin_configured: bool,
    pub(crate) default_list_days_back: i64,
    pub(crate) frontend_config: routes_frontend::FrontendConfig,
    pub(crate) storage: routes_storage::StorageConfig,
    /// How many of the host's transcript parsers this tenant's live messages may hold at once.
    pub(crate) parser_share: Arc<tokio::sync::Semaphore>,
}

impl AppState {
    /// Parse one live envelope in the host-wide pool, within this tenant's share of it.
    pub(crate) async fn normalize_raw_envelope(
        &self,
        request: &serde_json::Value,
    ) -> Result<serde_json::Value, normalizer_pool::NormalizerError> {
        let _share = self.parser_share.acquire().await;
        self.host.normalizer.normalize_raw_envelope(request).await
    }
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
    let api = req.uri().path().starts_with("/api/");
    let matched = req.extensions().get::<MatchedPath>().cloned();
    let method = req.method().clone();
    let started = Instant::now();
    let resp = next.run(req).await;
    let status = resp.status().as_u16();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    // Timed under the route template, never the raw path. Server-sent event
    // responses are long-lived: their latency is stream_push_seconds.
    let route = matched
        .as_ref()
        .map_or(speed_slos::UNMATCHED_ROUTE, MatchedPath::as_str);
    let event_stream = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream"));
    if api && !event_stream {
        projectors.record_request_latency(method.as_str(), route, elapsed_ms, status);
    }
    metrics.rust_requests_total.fetch_add(1, Ordering::Relaxed);
    let class = usize::from(status / 100).clamp(1, 5) - 1;
    metrics.responses_by_class[class].fetch_add(1, Ordering::Relaxed);
    if status >= 500 {
        tracing::warn!(
            %method,
            route,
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
        .layer(axum::middleware::from_fn(auth::probe_read_only))
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::same_origin_writes));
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
        // Outermost, so it covers a rejection from any layer or handler.
        .layer(axum::middleware::from_fn(http_util::close_when_body_unread))
}

#[tokio::main]
async fn main() -> Result<()> {
    cli::run().await
}
