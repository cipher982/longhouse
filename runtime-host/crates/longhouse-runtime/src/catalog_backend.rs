//! Unified catalog backend for `longhouse-runtime`.
//!
//! Supports two modes behind one interface:
//! - `InProcess`: links `longhouse-catalogd` (`CatalogReadStore` + `WriterExecutor` +
//!   `dispatch_writer_request`) directly inside `longhouse-runtime` — **0 UDS hops,
//!   0 socket framing, 0 extra process**.
//! - `Uds`: speaks LHR2 over Unix domain sockets to an external `catalogd` / `reader`
//!   process (for strangler / `--shadow-compare` rollouts).

use anyhow::{anyhow, Result};
use longhouse_catalog_core::schema_fence::{FenceVerdict, SchemaFenceState};
use longhouse_catalog_core::writer_policy::{
    CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT, CATALOG_WRITER_MAX_DEPTH_DEFAULT,
    EMBEDDING_PROJECTOR_ID,
};
use longhouse_catalogd::dispatch_writer::{
    dispatch_writer_request, env_e2e_reset_enabled, WriterContext,
};
use longhouse_catalogd::store::CatalogReadStore;
use longhouse_catalogd::writer_runtime::{CatalogFileLock, CatalogWriteStore, WriterExecutor};
use longhouse_core::catalog_rpc::{
    monotonic_ns_now, CatalogClient, CatalogRpcRequest, PROTOCOL_VERSION,
};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::env_config::env_parse_or;

/// Budget for managed-local launch writes. The Machine Agent's recovery
/// deadline is sized around this value, so keep the two in step.
pub const MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS: u64 = 10;

#[derive(Debug, Clone)]
pub struct CatalogBackendError {
    pub code: String,
    pub message: String,
    #[allow(dead_code)]
    pub retryable: bool,
    #[allow(dead_code)]
    pub details: Option<Value>,
}

impl fmt::Display for CatalogBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for CatalogBackendError {}

pub struct InProcessCatalogHandle {
    ctx: Arc<WriterContext>,
    maintenance_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    lock: Mutex<Option<CatalogFileLock>>,
    req_seq: AtomicU64,
    default_timeout: Duration,
}

impl InProcessCatalogHandle {
    fn shutdown(&self) {
        if let Some(handle) = self.maintenance_task.lock().take() {
            handle.abort();
        }
        self.ctx.writer.shutdown();
        // The writer thread is gone, so the database can open again even while a
        // request that is being cancelled still holds this handle.
        self.lock.lock().take();
    }
}

impl Drop for InProcessCatalogHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
pub enum CatalogBackend {
    InProcess(Arc<InProcessCatalogHandle>),
    Uds {
        client: CatalogClient,
    },
}

impl CatalogBackend {
    /// Open `longhouse-catalogd` directly in-process against `database_path` (0 UDS hops),
    /// reading writer depth & e2e reset defaults from process env.
    #[allow(dead_code)]
    pub fn open_inprocess(
        database_path: PathBuf,
        runtime_boot_id: Option<String>,
        embedding_projector_id: Option<String>,
    ) -> Result<Self> {
        let max_depth =
            env_parse_or("CATALOGD_WRITER_MAX_DEPTH", CATALOG_WRITER_MAX_DEPTH_DEFAULT).max(1);
        let derived_max_depth = env_parse_or(
            "CATALOGD_WRITER_DERIVED_MAX_DEPTH",
            CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT,
        )
        .max(1);
        Self::open_inprocess_with_config(
            database_path,
            runtime_boot_id,
            embedding_projector_id,
            max_depth,
            derived_max_depth,
            env_e2e_reset_enabled(),
        )
    }

    /// Open `longhouse-catalogd` directly in-process from explicit typed configuration
    /// (zero environment reads, cleanly droppable and re-openable in the same process).
    pub fn open_inprocess_with_config(
        database_path: PathBuf,
        runtime_boot_id: Option<String>,
        embedding_projector_id: Option<String>,
        writer_max_depth: usize,
        writer_derived_max_depth: usize,
        e2e_reset_enabled: bool,
    ) -> Result<Self> {
        let lock = CatalogFileLock::acquire(&database_path)
            .map_err(|e| anyhow!("acquire catalog flock {}: {e}", database_path.display()))?;
        longhouse_catalogd::schema::initialize_catalog_schema(&database_path)
            .map_err(|e| anyhow!("initialize catalog schema: {e:?}"))?;
        let read_store = CatalogReadStore::open_readonly(database_path.clone())
            .map_err(|e| anyhow!("open catalog read pool: {e:?}"))?;
        let fence = SchemaFenceState::default();
        let initial_meta = read_store
            .read_fence_meta()
            .map_err(|e| anyhow!("catalog schema check failed: {e:?}"))?;
        match fence.evaluate(&initial_meta) {
            FenceVerdict::Compatible => {}
            FenceVerdict::SchemaMismatch { reason } => {
                anyhow::bail!("catalog schema incompatible: {reason}");
            }
            FenceVerdict::CatalogIdentityChanged { expected, observed } => {
                anyhow::bail!("catalog identity changed: {expected} -> {observed}");
            }
        }
        let emb_id = embedding_projector_id.unwrap_or_else(|| EMBEDDING_PROJECTOR_ID.to_string());
        let mut write_store = CatalogWriteStore::open(&database_path, Some(emb_id.clone()))
            .map_err(|e| anyhow!("open catalog write store: {e:?}"))?;
        write_store
            .close_links_of_the_last_process(chrono::Utc::now())
            .map_err(|e| anyhow!("close the last process's machine links: {e:?}"))?;
        let writer = WriterExecutor::spawn(
            write_store,
            Some(writer_max_depth.max(1)),
            Some(writer_derived_max_depth.max(1)),
            250.0,
        );
        let ctx = Arc::new(WriterContext {
            read_store,
            writer,
            events: longhouse_catalogd::events::CatalogEventBus::default(),
            runtime_boot_id,
            embedding_projector_id: emb_id,
            e2e_reset_enabled,
        });

        // Spawn periodic WAL checkpoint/reclaim + catalog maintenance loop owned by this handle.
        let maintenance_task = if tokio::runtime::Handle::try_current().is_ok() {
            Some(
                longhouse_catalogd::writer_runtime::spawn_catalog_maintenance_loop(
                    Arc::clone(&ctx),
                    database_path.clone(),
                    30.0,
                ),
            )
        } else {
            None
        };

        tracing::info!(
            database = %database_path.display(),
            catalog_id = %initial_meta.catalog_id,
            "longhouse-runtime opened in-process catalogd (0 UDS hops)"
        );
        Ok(Self::InProcess(Arc::new(InProcessCatalogHandle {
            ctx,
            maintenance_task: Mutex::new(maintenance_task),
            lock: Mutex::new(Some(lock)),
            req_seq: AtomicU64::new(1),
            default_timeout: Duration::from_secs(5),
        })))
    }

    /// Connect to an external `catalogd` / `reader` over LHR2 Unix domain sockets.
    pub fn connect_uds(catalog_socket: &Path, reader_socket: Option<&Path>) -> Self {
        Self::Uds {
            client: CatalogClient::new(catalog_socket, reader_socket, Duration::from_secs(5)),
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::InProcess(_) => "inprocess",
            Self::Uds { .. } => "uds",
        }
    }

    /// Subscribe to writer-driven catalog commit events when running in-process.
    #[allow(dead_code)]
    pub fn subscribe_events(&self) -> Option<longhouse_catalogd::events::CatalogEventStream> {
        match self {
            Self::InProcess(handle) => Some(handle.ctx.events.subscribe()),
            Self::Uds { .. } => None,
        }
    }

    pub fn shutdown(&self) {
        if let Self::InProcess(handle) = self {
            handle.shutdown();
        }
    }

    /// Release unused SQLite page-cache memory across in-process catalog connections.
    #[allow(dead_code)]
    pub async fn shrink_memory(&self) {
        if let Self::InProcess(handle) = self {
            let ctx = Arc::clone(&handle.ctx);
            let _ = tokio::task::spawn_blocking(move || {
                ctx.read_store.shrink_memory();
            })
            .await;
            let _ = handle
                .ctx
                .writer
                .submit(
                    "maintenance.shrink_memory",
                    longhouse_catalog_core::writer_policy::WriterLane::Derived,
                    None,
                    |store| {
                        store.shrink_memory();
                        Ok(())
                    },
                )
                .await;
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, CatalogBackendError> {
        self.call_with_timeout(method, params, None).await
    }

    pub async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, CatalogBackendError> {
        match self {
            Self::InProcess(handle) => {
                let seq = handle.req_seq.fetch_add(1, Ordering::Relaxed);
                let budget = timeout.unwrap_or(handle.default_timeout);
                let deadline: u128 = u128::from(monotonic_ns_now())
                    .saturating_add(budget.as_nanos());
                let req = CatalogRpcRequest {
                    v: PROTOCOL_VERSION,
                    id: format!("inproc-{seq}"),
                    method: method.to_string(),
                    deadline_mono_ns: deadline.to_string(),
                    params,
                    request_id: None,
                };
                let resp =
                    dispatch_writer_request(Arc::clone(&handle.ctx), req, Some(deadline)).await;
                if let Some(err) = resp.error {
                    return Err(CatalogBackendError {
                        code: err.code,
                        message: err.message,
                        retryable: err.retryable,
                        details: if err.details.is_null() {
                            None
                        } else {
                            Some(err.details)
                        },
                    });
                }
                Ok(resp.result.unwrap_or(Value::Null))
            }
            Self::Uds { client } => {
                client
                    .call(method, params)
                    .await
                    .map_err(|e| CatalogBackendError {
                        code: "catalog_unavailable".to_string(),
                        message: e.to_string(),
                        retryable: true,
                        details: None,
                    })
            }
        }
    }

    /// Invoke a catalog RPC and deserialize its result into a strongly typed struct.
    #[allow(dead_code)]
    pub async fn call_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, CatalogBackendError> {
        let val = self.call(method, params).await?;
        serde_json::from_value(val).map_err(|e| CatalogBackendError {
            code: "invalid_catalog_response".to_string(),
            message: format!("{method} response decode error: {e}"),
            retryable: false,
            details: None,
        })
    }

    /// Health ping against `catalogd` (`ping.v2`).
    #[allow(dead_code)]
    pub async fn ping(&self) -> Result<Value, CatalogBackendError> {
        self.call("ping.v2", json!({})).await
    }

    /// Read projection coverage status (`projector.coverage.read.v2`).
    pub async fn read_projector_coverage(
        &self,
        projector: &str,
    ) -> Result<Value, CatalogBackendError> {
        self.call("projector.coverage.read.v2", json!({ "projector": projector }))
            .await
    }

    /// Batch-read shadow session state (`session.shadow_state.read.batch.v2`).
    pub async fn read_shadow_state_batch(
        &self,
        owner_id: i64,
        session_ids: &[String],
    ) -> Result<Value, CatalogBackendError> {
        self.call(
            "session.shadow_state.read.batch.v2",
            json!({
                "session_ids": session_ids,
                "owner_id": owner_id,
            }),
        )
        .await
    }
}
