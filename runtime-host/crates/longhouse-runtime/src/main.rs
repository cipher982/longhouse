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
use auth::{authenticate_headers, AuthConfig, AuthOutcome};
use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use catalog_backend::CatalogBackend;
use chrono::Utc;
use clap::Parser;
use longhouse_core::state_projector::project_catalog_session_facts;
pub use proxy::proxy_fallback;
use search_backend::SearchBackend;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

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
    #[arg(long, env = "LONGHOUSE_OWNER_ID", default_value_t = 1)]
    owner_id: i64,
    #[arg(long, env = "AUTH_DISABLED", default_value_t = false, value_parser = clap::builder::BoolishValueParser::new())]
    auth_disabled: bool,
    #[arg(long, env = "LONGHOUSE_ALLOW_PUBLIC_NO_AUTH", default_value_t = false, value_parser = clap::builder::BoolishValueParser::new())]
    allow_public_no_auth: bool,
    #[arg(long, env = "JWT_SECRET")]
    jwt_secret: Option<String>,
    #[arg(long, env = "CONTROL_PLANE_URL")]
    control_plane_url: Option<String>,
}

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

async fn metrics_handler(State(state): State<AppState>) -> impl IntoResponse {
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
        "days_back": params.days_back.unwrap_or(state.default_list_days_back).clamp(1, 3650),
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
        AuthOutcome::DeviceToken(raw_tok) => {
            match agent_auth::resolve_device_token_raw(&raw_tok, &state).await {
                Ok(p) => p.owner_id,
                Err((code, body)) => return (code, Json(body)).into_response(),
            }
        }
        AuthOutcome::DelegateToUpstream => {
            return proxy_fallback(State(state), req).await;
        }
        AuthOutcome::Unauthorized(reason) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": format!("Not authenticated ({reason})")})),
            )
                .into_response();
        }
    };

    if query.query.as_deref().is_some_and(|q| !q.trim().is_empty())
        || query.sort.as_deref().is_some_and(|s| !s.trim().is_empty())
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

async fn runtime_header_middleware(
    State((metrics, projectors)): State<(Arc<RuntimeMetrics>, Arc<projectors::ProjectorsRuntimeState>)>,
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
            .route("/api/health/served", get(routes_health::health_served_handler))
            .route("/api/health/db", get(routes_health::health_db_handler))
            .route("/api/readyz", get(routes_health::readyz_handler))
            .route("/api/timeline/sessions", get(timeline_sessions_handler))
            .route(
                "/api/agents/runtime/events/batch",
                post(routes_agents::runtime_events_batch_handler),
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
        .layer(axum::extract::DefaultBodyLimit::disable())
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
    tracing_subscriber::fmt::init();
    let cli = Cli::parse();
    if cli.auth_disabled && !cli.bind.ip().is_loopback() && !cli.allow_public_no_auth {
        anyhow::bail!(
            "refusing to bind {} with AUTH_DISABLED=true without LONGHOUSE_ALLOW_PUBLIC_NO_AUTH=1",
            cli.bind
        );
    }
    // With auth disabled, answer only localhost and IP-literal Host names
    // unless the operator opted into public no-auth serving.
    let enforce_local_host = cli.auth_disabled && !cli.allow_public_no_auth;
    let host = Arc::new(context::HostContext::from_env()?);
    let tenant_cfg = context::TenantConfig::from_cli_and_env(
        cli.database,
        cli.catalog_socket,
        cli.reader_socket,
        cli.search_database,
        cli.search_socket,
        cli.objects_root,
        cli.upstream,
        cli.runtime_boot_id,
        AuthConfig {
            auth_disabled: cli.auth_disabled,
            jwt_secret: cli.jwt_secret,
            default_owner_id: cli.owner_id,
            control_plane_auth: cli
                .control_plane_url
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty()),
        },
    )?;
    let tenant = context::TenantContext::open(Arc::clone(&host), tenant_cfg)?;
    let state = tenant.app_state();
    let _console_bg = if state.upstream.is_none() {
        if host.embedder.config().remote_url.is_some() {
            let embedder = Arc::clone(&host.embedder);
            tokio::spawn(async move {
                if let Err(err) = embedder.warm().await {
                    tracing::warn!(error = %err, "remote embedder startup warm failed (will retry lazily)");
                }
            });
        }
        projectors::spawn_tenant_projectors(state.clone());
        Some(control_dispatch::spawn_background_loops(state.clone()))
    } else {
        None
    };
    let shutdown_state = state.clone();
    let app = build_router(state, enforce_local_host);

    let listener = tokio::net::TcpListener::bind(cli.bind).await?;
    tracing::info!(bind = %cli.bind, "longhouse-runtime listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        shutdown_signal().await;
        shutdown_state.lifecycle.cancel.cancel();
        shutdown_state.admission.begin_drain();
        shutdown_state
            .control_registry
            .broadcast_lifecycle(shutdown_state.admission.host_lifecycle_frame())
            .await;
        shutdown_state.client_ws_hub.close_all(1012, "host.lifecycle");
    })
    .await?;
    tenant.shutdown();
    host.embedder.shutdown();
    host.normalizer.shutdown();
    Ok(())
}
