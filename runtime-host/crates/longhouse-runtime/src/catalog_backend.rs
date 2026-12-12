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
use longhouse_catalogd::dispatch_writer::{dispatch_writer_request, WriterContext};
use longhouse_catalogd::store::CatalogReadStore;
use longhouse_catalogd::writer_runtime::{CatalogFileLock, CatalogWriteStore, WriterExecutor};
use longhouse_core::catalog_rpc::{monotonic_ns_now, CatalogClient, CatalogRpcRequest, PROTOCOL_VERSION};
use serde_json::Value;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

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

#[derive(Clone)]
pub enum CatalogBackend {
    InProcess {
        ctx: Arc<WriterContext>,
        _lock: Arc<CatalogFileLock>,
        req_seq: Arc<AtomicU64>,
        default_timeout: Duration,
    },
    Uds {
        client: CatalogClient,
    },
}

impl CatalogBackend {
    /// Open `longhouse-catalogd` directly in-process against `database_path` (0 UDS hops).
    pub fn open_inprocess(
        database_path: PathBuf,
        runtime_boot_id: Option<String>,
        embedding_projector_id: Option<String>,
    ) -> Result<Self> {
        let lock = CatalogFileLock::acquire(&database_path)
            .map_err(|e| anyhow!("acquire catalog flock {}: {e}", database_path.display()))?;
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
        let write_store = CatalogWriteStore::open(&database_path, Some(emb_id.clone()))
            .map_err(|e| anyhow!("open catalog write store: {e:?}"))?;
        let max_depth = std::env::var("CATALOGD_WRITER_MAX_DEPTH")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(CATALOG_WRITER_MAX_DEPTH_DEFAULT)
            .max(1);
        let derived_max_depth = std::env::var("CATALOGD_WRITER_DERIVED_MAX_DEPTH")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT)
            .max(1);
        let writer = WriterExecutor::spawn(
            write_store,
            Some(max_depth),
            Some(derived_max_depth),
            250.0,
        );
        let ctx = Arc::new(WriterContext {
            read_store,
            writer,
            runtime_boot_id,
            embedding_projector_id: emb_id,
        });

        // Spawn periodic passive WAL checkpoint + maintenance loop (matching longhouse-catalogd --writer).
        let maint_ctx = Arc::clone(&ctx);
        let maint_db = database_path.clone();
        tokio::spawn(async move {
            let mut wal_tick = tokio::time::interval(Duration::from_secs(5));
            wal_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            wal_tick.tick().await;
            let mut full_tick = tokio::time::interval(Duration::from_secs(30));
            full_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            full_tick.tick().await;
            loop {
                tokio::select! {
                    _ = wal_tick.tick() => {
                        let db_p = maint_db.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(conn) = rusqlite::Connection::open(&db_p) {
                                let _ = conn.busy_timeout(Duration::from_millis(250));
                                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                            }
                        }).await;
                    }
                    _ = full_tick.tick() => {
                        let now = chrono::Utc::now();
                        let _ = maint_ctx
                            .writer
                            .submit(
                                "maintenance.expire_interactions",
                                longhouse_catalog_core::writer_policy::WriterLane::Derived,
                                None,
                                move |store| store.expire_due_interactions(now, None, false),
                            )
                            .await;
                        let _ = maint_ctx
                            .writer
                            .submit(
                                "maintenance.reap_control_ops",
                                longhouse_catalog_core::writer_policy::WriterLane::Derived,
                                None,
                                move |store| store.reap_stale_control_operations(now),
                            )
                            .await;
                        for _ in 0..10 {
                            let res = maint_ctx
                                .writer
                                .submit(
                                    "maintenance.prune_heartbeats",
                                    longhouse_catalog_core::writer_policy::WriterLane::Derived,
                                    None,
                                    move |store| store.prune_heartbeat_stamps(now, 500),
                                )
                                .await;
                            match res {
                                Ok(true) => tokio::task::yield_now().await,
                                _ => break,
                            }
                        }
                    }
                }
            }
        });

        tracing::info!(
            database = %database_path.display(),
            catalog_id = %initial_meta.catalog_id,
            "longhouse-runtime opened in-process catalogd (0 UDS hops)"
        );
        Ok(Self::InProcess {
            ctx,
            _lock: Arc::new(lock),
            req_seq: Arc::new(AtomicU64::new(1)),
            default_timeout: Duration::from_secs(5),
        })
    }

    /// Connect to an external `catalogd` / `reader` over LHR2 Unix domain sockets.
    pub fn connect_uds(catalog_socket: &Path, reader_socket: Option<&Path>) -> Self {
        Self::Uds {
            client: CatalogClient::new(catalog_socket, reader_socket, Duration::from_secs(5)),
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::InProcess { .. } => "inprocess",
            Self::Uds { .. } => "uds",
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, CatalogBackendError> {
        match self {
            Self::InProcess {
                ctx,
                req_seq,
                default_timeout,
                ..
            } => {
                let seq = req_seq.fetch_add(1, Ordering::Relaxed);
                let deadline: u128 = u128::from(monotonic_ns_now())
                    .saturating_add(default_timeout.as_nanos());
                let req = CatalogRpcRequest {
                    v: PROTOCOL_VERSION,
                    id: format!("inproc-{seq}"),
                    method: method.to_string(),
                    deadline_mono_ns: deadline.to_string(),
                    params,
                    request_id: None,
                };
                let resp = dispatch_writer_request(Arc::clone(ctx), req, Some(deadline)).await;
                if let Some(err) = resp.error {
                    return Err(CatalogBackendError {
                        code: err.code,
                        message: err.message,
                        retryable: err.retryable,
                        details: if err.details.is_null() { None } else { Some(err.details) },
                    });
                }
                Ok(resp.result.unwrap_or(Value::Null))
            }
            Self::Uds { client } => client.call(method, params).await.map_err(|e| {
                CatalogBackendError {
                    code: "catalog_unavailable".to_string(),
                    message: e.to_string(),
                    retryable: true,
                    details: None,
                }
            }),
        }
    }
}
