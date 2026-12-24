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

use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use longhouse_catalog_core::writer_policy::{
    CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT, CATALOG_WRITER_MAX_DEPTH_DEFAULT,
};
use longhouse_catalogd::dispatch_writer::env_e2e_reset_enabled;
use parking_lot::Mutex;
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::agent_auth::{DeviceTokenCache, TokenRateLimiter};
use crate::auth::AuthConfig;
use crate::catalog_backend::CatalogBackend;
use crate::control_channel::{ControlRegistry, RuntimeAdmission, SseStreamLimiter};
use crate::control_dispatch::ConsoleTurnDispatcher;
use crate::embedder::{EmbedderConfig, HostEmbedder};
use crate::env_config::{env_is_truthy, env_nonempty, env_parse_or, env_trimmed};
use crate::google_jwks::{resolve_data_dir, GoogleJwksVerifier};
use crate::normalizer_pool::{NormalizerPool, NormalizerPoolConfig};
use crate::projectors::{ProjectorsConfig, ProjectorsRuntimeState};
use crate::routes_auth::{AuthRuntimeConfig, AuthRuntimeState};
use crate::routes_frontend::FrontendConfig;
use crate::routes_health::{load_build_info, resolve_frontend_dist_dir, BuildInfo, HealthCaches};
use crate::routes_ingest::IngestRuntimeState;
use crate::routes_session_chat::SessionChatRuntimeState;
use crate::routes_storage::StorageConfig;
use crate::routes_streams::{ClientWsHub, ClientWsHubConfig};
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
        let static_dir = env_nonempty("LONGHOUSE_STATIC_DIR")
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
            // Hosted images include a local model and may advertise a shared socket.
            // Neither is permission to warm the model or process tenant data.
            embedder: if longhouse_searchd::dense::embeddings_enabled_from_env() {
                EmbedderConfig::from_env()
            } else {
                EmbedderConfig {
                    projector_disabled: true,
                    ..EmbedderConfig::default()
                }
            },
        }
    }
}

/// Process-wide shared infrastructure with zero tenant-specific mutable state.
pub struct HostContext {
    pub http: reqwest::Client,
    pub build_info: BuildInfo,
    pub frontend_dist_dir: Option<PathBuf>,
    pub static_dir: Option<PathBuf>,
    pub google_jwks: Arc<GoogleJwksVerifier>,
    pub normalizer: Arc<NormalizerPool>,
    pub embedder: Arc<HostEmbedder>,
    pub metrics: Arc<RuntimeMetrics>,
    pub started_at: Instant,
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
            metrics: Arc::new(RuntimeMetrics::default()),
            started_at: Instant::now(),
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
    /// Other tenants use this process too, so this one leaves them a transcript parser.
    pub shares_process: bool,
    pub stored_bytes_ceiling: u64,
    pub tenant_id: String,
    pub catalog: CatalogConfig,
    pub search: SearchConfig,
    pub objects_root: PathBuf,
    pub data_dir: PathBuf,
    pub auth: AuthConfig,
    pub auth_runtime: AuthRuntimeConfig,
    pub agents_rate_limit_max_requests: usize,
    pub default_list_days_back: i64,
    pub internal_api_secret: Option<String>,
    pub public_origin_configured: bool,
    pub projectors: ProjectorsConfig,
    pub utility: UtilityConfig,
    pub frontend: FrontendConfig,
    pub storage: StorageConfig,
    pub client_ws_hub: ClientWsHubConfig,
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
        runtime_boot_id: Option<String>,
        auth: AuthConfig,
    ) -> Result<Self> {
        let writer_max_depth =
            env_parse_or("CATALOGD_WRITER_MAX_DEPTH", CATALOG_WRITER_MAX_DEPTH_DEFAULT).max(1);
        let writer_derived_max_depth = env_parse_or(
            "CATALOGD_WRITER_DERIVED_MAX_DEPTH",
            CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT,
        )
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
                    if let Some(trimmed) = env_nonempty(key) {
                        return Some(PathBuf::from(trimmed));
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

        let search_e2e_reset =
            env_trimmed("ENVIRONMENT") == "test:e2e" && env_is_truthy("TESTING");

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

        let agents_rate_limit_max_requests = env_parse_or("AGENTS_RATE_LIMIT_MAX_REQUESTS", 600);
        let default_list_days_back =
            if env_is_truthy("DEMO_MODE") || env_is_truthy("LONGHOUSE_DEMO_CORPUS") {
                3650
            } else {
                14
            };
        let internal_api_secret = env_nonempty("INTERNAL_API_SECRET");
        let public_origin_configured = ["PUBLIC_SITE_URL", "APP_PUBLIC_URL", "PUBLIC_API_URL"]
            .iter()
            .any(|name| env_nonempty(name).is_some());
        let tenant_id = env_nonempty("INSTANCE_ID").unwrap_or_else(|| "local".to_string());
        let frontend = FrontendConfig::from_env_with_auth(&auth);

        Ok(Self {
            shares_process: false,
            tenant_id,
            stored_bytes_ceiling: env_nonempty("LONGHOUSE_TENANT_STORED_BYTES_CEILING")
                .map(|value| value.parse::<u64>())
                .transpose()?
                .unwrap_or(0),
            catalog,
            search,
            objects_root: resolved_objects_root,
            data_dir,
            auth,
            auth_runtime: AuthRuntimeConfig::from_env(),
            agents_rate_limit_max_requests,
            default_list_days_back,
            internal_api_secret,
            public_origin_configured,
            projectors: ProjectorsConfig::from_env(),
            utility: UtilityConfig::from_env(),
            frontend,
            storage: StorageConfig::from_env(),
            client_ws_hub: ClientWsHubConfig::from_env(),
        })
    }
}

// ---------------------------------------------------------------------------
// Droppable TenantTasks, InFlightGuard, TenantLifecycle & TenantContext
// ---------------------------------------------------------------------------

/// Owned set of Tokio background tasks scoped to a single [`TenantContext`].
///
/// Dropping or shutting down the tenant closes this set so no new tasks can spawn
/// and aborts/joins every tracked task deterministically.
pub struct TenantTasks {
    inner: Mutex<Option<JoinSet<()>>>,
}

impl Default for TenantTasks {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantTasks {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Some(JoinSet::new())),
        }
    }

    /// Spawn a background task into this tenant's [`JoinSet`].
    ///
    /// Safe no-op if the tenant has already shut down or if called outside a Tokio runtime.
    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let mut guard = self.inner.lock();
        if let Some(set) = guard.as_mut() {
            // Reap any already-completed short-lived tasks so the JoinSet stays bounded.
            while set.try_join_next().is_some() {}
            set.spawn(fut);
        }
    }

    /// Abort all tracked tasks and close the set so future `spawn` calls are no-ops.
    pub fn abort_all(&self) {
        if let Some(mut set) = self.inner.lock().take() {
            set.abort_all();
        }
    }

    /// Close the set, wait cooperatively for cancelled tasks to exit up to half of
    /// `timeout`, abort any stragglers, and await completion within `timeout`.
    pub async fn shutdown_and_join(&self, timeout: Duration) {
        let Some(mut set) = self.inner.lock().take() else {
            return;
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let grace = timeout / 2;
        let cooperative = async {
            while set.join_next().await.is_some() {}
        };
        if tokio::time::timeout(grace, cooperative).await.is_err() {
            set.abort_all();
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = tokio::time::timeout(remaining, async {
                while set.join_next().await.is_some() {}
            })
            .await;
        }
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.inner.lock().as_ref().map_or(0, JoinSet::len)
    }
}

#[inline]
fn monotonic_offset_ms(origin: Instant) -> u64 {
    origin.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// RAII guard tracking an active HTTP request or operation against a tenant.
///
/// Increments `in_flight` on creation and decrements `in_flight` while bumping
/// `last_activity_ms` on drop, ensuring idle eviction never races with active work.
pub struct InFlightGuard {
    in_flight: Arc<AtomicUsize>,
    last_activity_ms: Arc<AtomicU64>,
    origin: Instant,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        // Bump activity timestamp BEFORE releasing in_flight so any concurrent idle check
        // that observes in_flight == 0 is guaranteed to see the fresh timestamp.
        self.last_activity_ms
            .store(monotonic_offset_ms(self.origin), Ordering::Release);
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lifecycle guard held by [`TenantContext`] and cloned into its [`AppState`].
///
/// Dropping the last reference cancels background tasks, begins admission drain,
/// aborts tracked tasks, and shuts down in-process SQLite catalog and search backends cleanly.
pub struct TenantLifecycle {
    pub tenant_id: String,
    pub cancel: TenantCancel,
    pub tasks: TenantTasks,
    in_flight: Arc<AtomicUsize>,
    last_activity_ms: Arc<AtomicU64>,
    origin: Instant,
    admission: Arc<RuntimeAdmission>,
    catalog: CatalogBackend,
    search: SearchBackend,
}

impl TenantLifecycle {
    pub fn spawn_task<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.tasks.spawn(fut);
    }

    pub fn abort_all_tasks(&self) {
        self.tasks.abort_all();
    }

    pub fn acquire_in_flight(&self) -> InFlightGuard {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        self.touch_activity();
        InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            last_activity_ms: Arc::clone(&self.last_activity_ms),
            origin: self.origin,
        }
    }

    #[allow(dead_code)]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn touch_activity(&self) {
        self.last_activity_ms
            .store(monotonic_offset_ms(self.origin), Ordering::Release);
    }

    #[allow(dead_code)]
    pub fn idle_duration(&self) -> Duration {
        let now_ms = monotonic_offset_ms(self.origin);
        let last_ms = self.last_activity_ms.load(Ordering::Acquire);
        Duration::from_millis(now_ms.saturating_sub(last_ms))
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
        self.admission.begin_drain();
        self.abort_all_tasks();
        self.catalog.shutdown();
        self.search.shutdown();
    }

    pub async fn shutdown_and_join(&self, timeout: Duration) {
        self.cancel.cancel();
        self.admission.begin_drain();
        self.tasks.shutdown_and_join(timeout).await;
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
    pub shared_router: tokio::sync::OnceCell<axum::Router>,
    state: AppState,
}

impl TenantContext {
    pub fn open(host: Arc<HostContext>, config: TenantConfig) -> Result<Self> {
        let funnel_path = match &config.catalog {
            CatalogConfig::InProcess { database_path, .. } => database_path.with_file_name("funnel-facts.sqlite3"),
            _ => config.data_dir.join("funnel-facts.sqlite3"),
        };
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
                host.embedder.is_configured(),
            )?,
            SearchConfig::Uds { socket_path } => SearchBackend::connect_uds(&socket_path),
            SearchConfig::Disabled => SearchBackend::Disabled,
        };

        let admission = Arc::new(RuntimeAdmission::new());
        let cancel = TenantCancel::new();
        let origin = host.started_at;
        let initial_activity_ms = monotonic_offset_ms(origin);
        let lifecycle = Arc::new(TenantLifecycle {
            tenant_id: config.tenant_id,
            cancel,
            tasks: TenantTasks::new(),
            in_flight: Arc::new(AtomicUsize::new(0)),
            last_activity_ms: Arc::new(AtomicU64::new(initial_activity_ms)),
            origin,
            admission: Arc::clone(&admission),
            catalog: catalog.clone(),
            search: search.clone(),
        });
        let auth_runtime = Arc::new(AuthRuntimeState::new(
            Arc::clone(&host.google_jwks),
            config.auth_runtime,
        ));
        let http = host.http.clone();
        let frontend_config = FrontendConfig {
            embeddings_available: host.embedder.is_configured(),
            ..config.frontend
        };

        let parsers = host.normalizer.max_workers();
        let parser_share = if config.shares_process {
            parsers.saturating_sub(1).max(1)
        } else {
            parsers
        };
        let state = AppState {
            parser_share: Arc::new(tokio::sync::Semaphore::new(parser_share)),
            stored_bytes_ceiling: config.stored_bytes_ceiling,
            host,
            catalog,
            search,
            objects_root: config.objects_root,
            data_dir: config.data_dir,
            // Auth-disabled hosts are loopback dev and test hosts with one
            // caller; the old Python server never rate limited them either.
            rate_limiter: TokenRateLimiter::with_max_requests(if config.auth.auth_disabled {
                0
            } else {
                config.agents_rate_limit_max_requests
            }),
            auth: config.auth,
            auth_runtime,
            device_token_cache: DeviceTokenCache::default(),
            admission,
            control_registry: Arc::new(ControlRegistry::default()),
            console_dispatcher: Arc::new(ConsoleTurnDispatcher::new()),
            session_chat: Arc::new(SessionChatRuntimeState::default()),
            preview_hub: Arc::new(crate::live_preview::LivePreviewHub::new()),
            client_ws_hub: Arc::new(ClientWsHub::with_config(config.client_ws_hub)),
            timeline_reads: Arc::default(),
            sse_limiter: Arc::new(SseStreamLimiter::default()),
            http,
            health_caches: Arc::new(HealthCaches::default()),
            import_rate_tracker: Arc::new(crate::routes_workspace::ImportRateTracker::default()),
            render_object_cache: Arc::new(crate::routes_workspace::RenderObjectCache::default()),
            ingest: Arc::new(IngestRuntimeState::with_tenant_id(
                config.storage.archive_tenant_id.clone(),
            )),
            projectors: Arc::new(ProjectorsRuntimeState::new(config.projectors)),
            utility: Arc::new(UtilityRuntimeState::new(config.utility, funnel_path)),
            lifecycle,
            internal_api_secret: config.internal_api_secret,
            public_origin_configured: config.public_origin_configured,
            default_list_days_back: config.default_list_days_back,
            frontend_config,
            storage: config.storage,
        };

        Ok(Self {
            state,
            shared_router: tokio::sync::OnceCell::new(),
        })
    }

    pub fn app_state(&self) -> AppState {
        self.state.clone()
    }

    #[allow(dead_code)]
    pub fn lifecycle(&self) -> &Arc<TenantLifecycle> {
        &self.state.lifecycle
    }

    #[allow(dead_code)]
    pub fn shutdown(&self) {
        self.state.lifecycle.shutdown();
    }

    pub async fn shutdown_and_join(&self, timeout: Duration) {
        self.state.lifecycle.shutdown_and_join(timeout).await;
    }

    /// End every stream and refuse new work, telling connected machines to reconnect.
    pub async fn begin_drain(&self) {
        let state = &self.state;
        state.lifecycle.cancel.cancel();
        state.admission.begin_drain();
        state.client_ws_hub.close_all(1012, "host.lifecycle");
        state
            .control_registry
            .broadcast_lifecycle(state.admission.host_lifecycle_frame())
            .await;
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
            shares_process: false,
            tenant_id: tenant_id.to_string(),
            stored_bytes_ceiling: 0,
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
            auth: AuthConfig {
                auth_disabled: true,
                jwt_secret: Some(format!("jwt-secret-{tenant_id}-0123456789")),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            auth_runtime: AuthRuntimeConfig::default(),
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some(format!("internal-{tenant_id}-secret")),
            public_origin_configured: false,
            projectors: ProjectorsConfig::default(),
            utility: UtilityConfig::default(),
            frontend: FrontendConfig::default(),
            storage: StorageConfig::default(),
            client_ws_hub: ClientWsHubConfig::default(),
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

    #[test]
    fn tenant_context_seeds_ingest_tenant_identity_from_storage_config() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-ingest-tenant-test-{}",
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
        let mut cfg = make_tenant_config(&tmp_root, "release-canary-a");
        cfg.search = SearchConfig::Disabled;
        cfg.storage.archive_tenant_id = "release-canary-a".to_string();
        let tenant = TenantContext::open(host, cfg).unwrap();
        assert_eq!(
            tenant.app_state().ingest.archive_tenant_id,
            "release-canary-a"
        );
        tenant.shutdown();
        let _ = std::fs::remove_dir_all(&tmp_root);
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

        // Verify host-wide metrics aggregate requests across both tenants.
        assert_eq!(
            host.metrics.rust_requests_total.load(Ordering::Relaxed),
            6,
            "host-wide RuntimeMetrics must aggregate requests across all tenants"
        );
        assert_eq!(
            host.metrics.rust_timeline_calls.load(Ordering::Relaxed),
            2,
            "host-wide timeline counter must aggregate across both tenants"
        );
        assert_eq!(tenant_a.lifecycle().in_flight_count(), 0);
        assert_eq!(tenant_b.lifecycle().in_flight_count(), 0);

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
