//! Separation of host-wide infrastructure (`HostContext`) from explicit, droppable
//! per-tenant runtime contexts (`TenantContext`).
//!
//! Architectural invariants:
//! - Host-wide shared infrastructure (`reqwest::Client`, `BuildInfo`, static frontend
//!   distribution paths, shared public JWKS verifiers) lives in [`HostContext`].
//! - All tenant-scoped state (SQLite catalog & search handles, object/data paths,
//!   bounded caches & rate limiters, auth continuation state, control registry, SSE
//!   limiters, and cancellable background tasks) lives in [`TenantContext`].
//! - Environment variables are resolved ONCE at startup into typed config structs
//!   (`HostContextConfig`, `TenantConfig`), never inside request handlers.
//! - Dropping a [`TenantContext`] (and any [`AppState`] clones created from it)
//!   cancels its [`TenantCancel`] token, marks admission draining, aborts background
//!   maintenance loops, shuts down in-process SQLite writer threads, and releases
//!   database file locks so the tenant can be reopened cleanly in the same process.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use longhouse_catalog_core::writer_policy::{
    CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT, CATALOG_WRITER_MAX_DEPTH_DEFAULT,
};
use longhouse_catalogd::dispatch_writer::env_e2e_reset_enabled;
use tokio::sync::watch;

use crate::agent_auth::{DeviceTokenCache, TokenRateLimiter};
use crate::auth::AuthConfig;
use crate::catalog_backend::CatalogBackend;
use crate::control_channel::{ControlRegistry, RuntimeAdmission, SseStreamLimiter};
use crate::control_dispatch::ConsoleTurnDispatcher;
use crate::cp_jwks::{resolve_data_dir, GoogleJwksVerifier};
use crate::embedder::{EmbedderConfig, HostEmbedder};
use crate::normalizer_pool::{NormalizerPool, NormalizerPoolConfig};
use crate::projectors::{ProjectorsConfig, ProjectorsRuntimeState};
use crate::routes_auth::AuthRuntimeState;
use crate::routes_health::{load_build_info, resolve_frontend_dist_dir, BuildInfo, HealthCaches};
use crate::routes_ingest::IngestRuntimeState;
use crate::routes_session_chat::SessionChatRuntimeState;
use crate::routes_streams::ClientWsHub;
use crate::routes_utility::{UtilityConfig, UtilityRuntimeState};
use crate::search_backend::SearchBackend;
use crate::{AppState, RuntimeMetrics};

// ---------------------------------------------------------------------------
// Tenant-owned cooperative cancellation token (zero extra crate deps)
// ---------------------------------------------------------------------------

/// Cooperative cancellation signal owned by a [`TenantContext`].
///
/// Every tenant-scoped background loop subscribes to this token and exits promptly
/// when the tenant shuts down or is dropped.
#[derive(Clone)]
pub struct TenantCancel {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for TenantCancel {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantCancel {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    #[allow(dead_code)]
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    #[allow(dead_code)]
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Host-wide infrastructure (shared across all tenants in one process)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HostContextConfig {
    pub build_info: BuildInfo,
    pub frontend_dist_dir: Option<PathBuf>,
    pub static_dir: Option<PathBuf>,
    pub normalizer: NormalizerPoolConfig,
    pub embedder: EmbedderConfig,
}

impl HostContextConfig {
    /// Resolve host-wide configuration once at process startup.
    pub fn from_env() -> Self {
        let static_dir = std::env::var("LONGHOUSE_STATIC_DIR")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                [PathBuf::from("/app/static"), PathBuf::from("static")]
                    .into_iter()
                    .find(|p| p.is_dir())
            });
        Self {
            build_info: load_build_info().clone(),
            frontend_dist_dir: resolve_frontend_dist_dir(),
            static_dir,
            normalizer: NormalizerPoolConfig::from_env(),
            embedder: EmbedderConfig::from_env(),
        }
    }
}

/// Process-wide shared infrastructure with zero tenant-specific mutable state.
pub struct HostContext {
    pub http: reqwest::Client,
    pub build_info: BuildInfo,
    pub frontend_dist_dir: Option<PathBuf>,
    #[allow(dead_code)]
    pub static_dir: Option<PathBuf>,
    pub google_jwks: Arc<GoogleJwksVerifier>,
    pub normalizer: Arc<NormalizerPool>,
    pub embedder: Arc<HostEmbedder>,
}

impl HostContext {
    pub fn new(config: HostContextConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .pool_idle_timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        let embedder = Arc::new(HostEmbedder::new(config.embedder, http.clone()));
        Ok(Self {
            http,
            build_info: config.build_info,
            frontend_dist_dir: config.frontend_dist_dir,
            static_dir: config.static_dir,
            google_jwks: Arc::new(GoogleJwksVerifier::default()),
            normalizer: Arc::new(NormalizerPool::new(config.normalizer)),
            embedder,
        })
    }

    pub fn from_env() -> Result<Self> {
        Self::new(HostContextConfig::from_env())
    }
}

// ---------------------------------------------------------------------------
// Typed per-tenant configuration (resolved once at startup or passed explicitly)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum CatalogConfig {
    InProcess {
        database_path: PathBuf,
        runtime_boot_id: Option<String>,
        embedding_projector_id: Option<String>,
        writer_max_depth: usize,
        writer_derived_max_depth: usize,
        e2e_reset_enabled: bool,
    },
    Uds {
        catalog_socket: PathBuf,
        reader_socket: Option<PathBuf>,
    },
}

#[derive(Debug, Clone)]
pub enum SearchConfig {
    InProcess {
        database_path: PathBuf,
        objects_root: PathBuf,
        e2e_reset_enabled: bool,
    },
    Uds {
        socket_path: PathBuf,
    },
    Disabled,
}

#[derive(Debug, Clone)]
pub struct TenantConfig {
    pub tenant_id: String,
    pub catalog: CatalogConfig,
    pub search: SearchConfig,
    pub objects_root: PathBuf,
    pub data_dir: PathBuf,
    pub upstream: Option<String>,
    pub auth: AuthConfig,
    pub agents_rate_limit_max_requests: usize,
    pub default_list_days_back: i64,
    pub internal_api_secret: Option<String>,
    pub public_origin_configured: bool,
    pub projectors: ProjectorsConfig,
    pub utility: UtilityConfig,
}

impl TenantConfig {
    /// Resolve env-backed defaults for single-tenant CLI boot once at process startup.
    #[allow(clippy::too_many_arguments)]
    pub fn from_cli_and_env(
        database: Option<PathBuf>,
        catalog_socket: Option<PathBuf>,
        reader_socket: Option<PathBuf>,
        search_database: Option<PathBuf>,
        search_socket: Option<PathBuf>,
        objects_root: Option<PathBuf>,
        upstream: Option<String>,
        runtime_boot_id: Option<String>,
        auth: AuthConfig,
    ) -> Result<Self> {
        let writer_max_depth = std::env::var("CATALOGD_WRITER_MAX_DEPTH")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(CATALOG_WRITER_MAX_DEPTH_DEFAULT)
            .max(1);
        let writer_derived_max_depth = std::env::var("CATALOGD_WRITER_DERIVED_MAX_DEPTH")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT)
            .max(1);
        let e2e_reset_enabled = env_e2e_reset_enabled();

        let catalog = if let Some(database_path) = database.clone() {
            CatalogConfig::InProcess {
                database_path,
                runtime_boot_id,
                embedding_projector_id: None,
                writer_max_depth,
                writer_derived_max_depth,
                e2e_reset_enabled,
            }
        } else if let Some(catalog_socket) = catalog_socket {
            CatalogConfig::Uds {
                catalog_socket,
                reader_socket,
            }
        } else {
            anyhow::bail!("specify either --database (in-process) or --catalog-socket (UDS)");
        };

        let data_dir = resolve_data_dir();
        let resolved_objects_root = objects_root
            .or_else(|| {
                for key in [
                    "LONGHOUSE_OBJECTS_ROOT",
                    "LONGHOUSE_STORAGE_V2_ROOT",
                    "LONGHOUSE_STORAGE_OBJECTS_DIR",
                ] {
                    if let Ok(val) = std::env::var(key) {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            return Some(PathBuf::from(trimmed));
                        }
                    }
                }
                None
            })
            .or_else(|| {
                search_database
                    .as_deref()
                    .and_then(|p| p.parent())
                    .map(|p| p.join("objects-v2"))
            })
            .or_else(|| {
                database
                    .as_deref()
                    .and_then(|p| p.parent())
                    .map(|p| p.join("objects-v2"))
            })
            .unwrap_or_else(|| data_dir.join("objects-v2"));

        let search_e2e_reset = std::env::var("ENVIRONMENT").unwrap_or_default().trim()
            == "test:e2e"
            && env_is_truthy("TESTING");

        let search = if let Some(database_path) = search_database {
            SearchConfig::InProcess {
                database_path,
                objects_root: resolved_objects_root.clone(),
                e2e_reset_enabled: search_e2e_reset,
            }
        } else if let Some(socket_path) = search_socket {
            SearchConfig::Uds { socket_path }
        } else {
            SearchConfig::Disabled
        };

        let agents_rate_limit_max_requests = std::env::var("AGENTS_RATE_LIMIT_MAX_REQUESTS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(600);
        let default_list_days_back =
            if env_is_truthy("DEMO_MODE") || env_is_truthy("LONGHOUSE_DEMO_CORPUS") {
                3650
            } else {
                14
            };
        let internal_api_secret = std::env::var("INTERNAL_API_SECRET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let public_origin_configured = ["PUBLIC_SITE_URL", "APP_PUBLIC_URL", "PUBLIC_API_URL"]
            .iter()
            .any(|name| {
                std::env::var(name)
                    .ok()
                    .is_some_and(|v| !v.trim().is_empty())
            });
        let tenant_id = std::env::var("INSTANCE_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "local".to_string());

        Ok(Self {
            tenant_id,
            catalog,
            search,
            objects_root: resolved_objects_root,
            data_dir,
            upstream,
            auth,
            agents_rate_limit_max_requests,
            default_list_days_back,
            internal_api_secret,
            public_origin_configured,
            projectors: ProjectorsConfig::from_env(),
            utility: UtilityConfig::from_env(),
        })
    }
}

fn env_is_truthy(name: &str) -> bool {
    std::env::var(name).ok().is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

// ---------------------------------------------------------------------------
// Droppable TenantLifecycle & TenantContext
// ---------------------------------------------------------------------------

/// Lifecycle guard held by [`TenantContext`] and cloned into its [`AppState`].
///
/// Dropping the last reference cancels background tasks, begins admission drain,
/// and shuts down in-process SQLite catalog and search backends cleanly.
pub struct TenantLifecycle {
    pub tenant_id: String,
    pub cancel: TenantCancel,
    admission: Arc<RuntimeAdmission>,
    catalog: CatalogBackend,
    search: SearchBackend,
}

impl TenantLifecycle {
    pub fn shutdown(&self) {
        self.cancel.cancel();
        self.admission.begin_drain();
        self.catalog.shutdown();
        self.search.shutdown();
    }
}

impl Drop for TenantLifecycle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Explicitly constructible and droppable runtime context for a single tenant.
///
/// Multiple independent [`TenantContext`] instances can coexist inside one process
/// sharing a single [`HostContext`], even when their SQLite databases have overlapping
/// local IDs (`owner_id = 1`, identical session UUIDs, etc.).
pub struct TenantContext {
    state: AppState,
}

impl TenantContext {
    pub fn open(host: Arc<HostContext>, config: TenantConfig) -> Result<Self> {
        let catalog = match config.catalog {
            CatalogConfig::InProcess {
                database_path,
                runtime_boot_id,
                embedding_projector_id,
                writer_max_depth,
                writer_derived_max_depth,
                e2e_reset_enabled,
            } => CatalogBackend::open_inprocess_with_config(
                database_path,
                runtime_boot_id,
                embedding_projector_id,
                writer_max_depth,
                writer_derived_max_depth,
                e2e_reset_enabled,
            )?,
            CatalogConfig::Uds {
                catalog_socket,
                reader_socket,
            } => CatalogBackend::connect_uds(&catalog_socket, reader_socket.as_deref()),
        };

        let search = match config.search {
            SearchConfig::InProcess {
                database_path,
                objects_root,
                e2e_reset_enabled,
            } => SearchBackend::open_inprocess_with_config(
                database_path,
                objects_root,
                e2e_reset_enabled,
            )?,
            SearchConfig::Uds { socket_path } => SearchBackend::connect_uds(&socket_path),
            SearchConfig::Disabled => SearchBackend::Disabled,
        };

        let admission = Arc::new(RuntimeAdmission::new());
        let cancel = TenantCancel::new();
        let lifecycle = Arc::new(TenantLifecycle {
            tenant_id: config.tenant_id,
            cancel,
            admission: Arc::clone(&admission),
            catalog: catalog.clone(),
            search: search.clone(),
        });
        let auth_runtime = Arc::new(AuthRuntimeState::with_shared_verifiers(
            config.data_dir.clone(),
            Arc::clone(&host.google_jwks),
        ));
        let http = host.http.clone();

        let state = AppState {
            host,
            catalog,
            search,
            objects_root: config.objects_root,
            data_dir: config.data_dir,
            upstream: config.upstream,
            auth: config.auth,
            auth_runtime,
            device_token_cache: DeviceTokenCache::default(),
            rate_limiter: TokenRateLimiter::with_max_requests(
                config.agents_rate_limit_max_requests,
            ),
            admission,
            control_registry: Arc::new(ControlRegistry::default()),
            console_dispatcher: Arc::new(ConsoleTurnDispatcher::new()),
            session_chat: Arc::new(SessionChatRuntimeState::default()),
            client_ws_hub: Arc::new(ClientWsHub::from_env()),
            sse_limiter: Arc::new(SseStreamLimiter::default()),
            http,
            health_caches: Arc::new(HealthCaches::default()),
            import_rate_tracker: Arc::new(crate::routes_workspace::ImportRateTracker::default()),
            ingest: Arc::new(IngestRuntimeState::default()),
            projectors: Arc::new(ProjectorsRuntimeState::new(config.projectors)),
            utility: Arc::new(UtilityRuntimeState::new(config.utility)),
            metrics: Arc::new(RuntimeMetrics::default()),
            lifecycle,
            internal_api_secret: config.internal_api_secret,
            public_origin_configured: config.public_origin_configured,
            default_list_days_back: config.default_list_days_back,
        };

        Ok(Self { state })
    }

    pub fn app_state(&self) -> AppState {
        self.state.clone()
    }

    pub fn shutdown(&self) {
        self.state.lifecycle.shutdown();
    }
}

impl Drop for TenantContext {
    fn drop(&mut self) {
        // Deterministically cancel tasks, drain admission, and shut down in-process
        // SQLite catalog/search backends even if an in-flight handler or router still
        // briefly holds an `AppState` clone, releasing database locks promptly.
        self.state.lifecycle.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Method, Request, StatusCode};
    use serde_json::{json, Value};
    use std::path::Path;
    use tower::ServiceExt;

    fn make_tenant_config(root: &Path, tenant_id: &str) -> TenantConfig {
        let dir = root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        std::fs::create_dir_all(&objects_root).unwrap();
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = dir.join("live.db");
        let search_db_path = dir.join("search.db");
        TenantConfig {
            tenant_id: tenant_id.to_string(),
            catalog: CatalogConfig::InProcess {
                database_path: db_path,
                runtime_boot_id: Some(format!("boot-{tenant_id}")),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::InProcess {
                database_path: search_db_path,
                objects_root: objects_root.clone(),
                e2e_reset_enabled: false,
            },
            objects_root,
            data_dir,
            upstream: None,
            auth: AuthConfig {
                auth_disabled: true,
                jwt_secret: Some(format!("jwt-secret-{tenant_id}-0123456789")),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some(format!("internal-{tenant_id}-secret")),
            public_origin_configured: false,
            projectors: ProjectorsConfig::default(),
            utility: UtilityConfig::default(),
        }
    }

    fn seed_overlapping_session(
        db_path: &Path,
        session_id: &str,
        project: &str,
        cwd: &str,
        email: &str,
    ) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S.000000").to_string();
        let thread_id = uuid::Uuid::new_v4().hyphenated().to_string();
        let run_id = uuid::Uuid::new_v4().hyphenated().to_string();
        conn.execute(
            "INSERT OR REPLACE INTO users (id, email, is_active, created_at) VALUES (1, ?1, 1, ?2)",
            rusqlite::params![email, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions \
             (session_id, tenant_id, owner_id, provider, machine_id, environment, project, cwd, \
              render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
             VALUES (?1, 'default', '1', 'claude', 'dev-a', 'production', ?2, ?3, 'ready', 1, ?4, ?4, 1, ?4, ?4)",
            rusqlite::params![session_id, project, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_catalog \
             (session_id, provider, environment, device_id, project, cwd, primary_thread_id, origin_kind, \
              user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) \
             VALUES (?1, 'claude', 'production', 'dev-a', ?2, ?3, ?4, 'managed', 1, ?5, ?5, ?5, 0)",
            rusqlite::params![session_id, project, cwd, thread_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_timeline_cards \
             (session_id, provider, environment, device_id, project, cwd, parser_revision, \
              user_messages, started_at, last_activity_at, updated_at) \
             VALUES (?1, 'claude', 'production', 'dev-a', ?2, ?3, 'v1', 1, ?4, ?4, ?4)",
            rusqlite::params![session_id, project, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_sessions \
             (session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) \
             VALUES (?1, '1', 'claude', 'dev-a', 'running', ?2, ?2, ?2)",
            rusqlite::params![session_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_threads \
             (id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) \
             VALUES (?1, ?2, 'claude', 'dev-a', ?3, 1, ?4, ?4)",
            rusqlite::params![thread_id, session_id, cwd, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, 'claude', 'dev-a', ?3, 'managed', ?4)",
            rusqlite::params![run_id, thread_id, cwd, now],
        )
        .unwrap();
    }

    async fn get_json(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
        (status, body)
    }

    #[tokio::test]
    async fn two_independent_tenants_operate_drop_and_reopen_without_interference() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-multi-tenant-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp_root).unwrap();

        let host = Arc::new(
            HostContext::new(HostContextConfig {
                build_info: BuildInfo {
                    version: "0.2.0-test".to_string(),
                    commit: "12345678".to_string(),
                    commit_short: "12345678".to_string(),
                    dirty: false,
                    built_at: "2026-12-14T12:00:00Z".to_string(),
                    channel: "dev".to_string(),
                },
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: NormalizerPoolConfig::default(),
                embedder: EmbedderConfig::default(),
            })
            .unwrap(),
        );

        let cfg_a = make_tenant_config(&tmp_root, "tenant-a");
        let cfg_b = make_tenant_config(&tmp_root, "tenant-b");
        let db_a = tmp_root.join("tenant-a").join("live.db");
        let db_b = tmp_root.join("tenant-b").join("live.db");

        // Deliberately use the EXACT SAME owner_id=1 and session UUID in both tenants.
        let shared_session_id = "11111111-1111-4111-8111-111111111111";

        let tenant_a = TenantContext::open(Arc::clone(&host), cfg_a.clone()).unwrap();
        let tenant_b = TenantContext::open(Arc::clone(&host), cfg_b).unwrap();

        seed_overlapping_session(
            &db_a,
            shared_session_id,
            "alpha-proj",
            "/work/alpha",
            "alpha@test.local",
        );
        seed_overlapping_session(
            &db_b,
            shared_session_id,
            "beta-proj",
            "/work/beta",
            "beta@test.local",
        );

        let router_a = crate::build_router(tenant_a.app_state(), false);
        let router_b = crate::build_router(tenant_b.app_state(), false);

        // Both tenants serve concurrently with overlapping IDs and zero cross-leakage.
        let (st_a, tl_a) = get_json(&router_a, "/api/timeline/sessions").await;
        let (st_b, tl_b) = get_json(&router_b, "/api/timeline/sessions").await;
        assert_eq!(st_a, StatusCode::OK, "tl_a={tl_a}");
        assert_eq!(st_b, StatusCode::OK, "tl_b={tl_b}");
        assert_eq!(tl_a["sessions"][0]["head"]["project"], "alpha-proj");
        assert_eq!(tl_a["sessions"][0]["head"]["cwd"], "/work/alpha");
        assert_eq!(tl_b["sessions"][0]["head"]["project"], "beta-proj");
        assert_eq!(tl_b["sessions"][0]["head"]["cwd"], "/work/beta");

        let (st_da, det_a) =
            get_json(&router_a, &format!("/api/timeline/sessions/{shared_session_id}")).await;
        let (st_db, det_b) =
            get_json(&router_b, &format!("/api/timeline/sessions/{shared_session_id}")).await;
        assert_eq!(st_da, StatusCode::OK, "det_a={det_a}");
        assert_eq!(st_db, StatusCode::OK, "det_b={det_b}");
        assert_eq!(det_a["cwd"], "/work/alpha");
        assert_eq!(det_b["cwd"], "/work/beta");

        let (st_ua, user_a) = get_json(&router_a, "/api/users/me").await;
        let (st_ub, user_b) = get_json(&router_b, "/api/users/me").await;
        assert_eq!(st_ua, StatusCode::OK);
        assert_eq!(st_ub, StatusCode::OK);
        assert_eq!(user_a["email"], "alpha@test.local");
        assert_eq!(user_b["email"], "beta@test.local");

        // Verify TenantCancel fires when tenant A is dropped.
        let cancel_a = tenant_a.app_state().lifecycle.cancel.clone();
        assert!(!cancel_a.is_cancelled());

        // Drop tenant A and its router completely (releasing tasks, threads, DB conns, flocks).
        drop(router_a);
        drop(tenant_a);
        assert!(cancel_a.is_cancelled());

        // Tenant B keeps serving unaffected.
        let (st_b2, tl_b2) = get_json(&router_b, "/api/timeline/sessions").await;
        assert_eq!(st_b2, StatusCode::OK);
        assert_eq!(tl_b2["sessions"][0]["head"]["project"], "beta-proj");
        let (st_hb, _) = get_json(&router_b, "/api/readyz").await;
        assert_eq!(st_hb, StatusCode::OK);

        // Reopen Tenant A on the exact same DB & search DB paths — succeeds immediately
        // only if the prior drop cleanly released both SQLite writer threads and flocks.
        let tenant_a_reopened = TenantContext::open(Arc::clone(&host), cfg_a).unwrap();
        let router_a2 = crate::build_router(tenant_a_reopened.app_state(), false);
        let (st_a2, tl_a2) = get_json(&router_a2, "/api/timeline/sessions").await;
        assert_eq!(st_a2, StatusCode::OK);
        assert_eq!(tl_a2["sessions"][0]["head"]["project"], "alpha-proj");

        drop(router_a2);
        drop(tenant_a_reopened);
        drop(router_b);
        drop(tenant_b);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }
}
