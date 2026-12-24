//! Unified search backend for `longhouse-runtime`.
//!
//! Links `longhouse-searchd` (`SearchDaemonState` + `SearchStore` + `ResidentDenseIndex`)
//! directly in-process when `--search-database` is given (**0 UDS hops**), or falls back
//! to UDS LHR2 when `--search-socket` is given.

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use futures_util::future::join_all;
use longhouse_core::catalog_rpc::{
    monotonic_ns_now, CatalogClient, CatalogRpcRequest, PROTOCOL_VERSION,
};
use longhouse_search_core::fts_structure::fts_full_merge_due;
use longhouse_search_core::visibility::SessionScopeFilter;
use longhouse_searchd::db::{open_reader_database, open_writer_database};
use longhouse_searchd::dense::ResidentDenseIndex;
use longhouse_searchd::rpc::{RecallContextBatchItem, SearchDaemonState};
use longhouse_searchd::store::SearchStore;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::env_config::{env_is_truthy, env_trimmed};

/// Typed error returned by [`SearchBackend`] operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum SearchBackendError {
    #[error("search backend is not configured")]
    Disabled,
    #[error("search backend unavailable: {0}")]
    Unavailable(String),
    #[error("{code}: {message}")]
    Rpc { code: String, message: String },
    #[allow(dead_code)]
    #[error("search protocol error: {0}")]
    Protocol(String),
}

impl SearchBackendError {
    /// Machine-readable error code for structured HTTP responses and telemetry.
    pub fn code(&self) -> &str {
        match self {
            Self::Disabled | Self::Unavailable(_) => "searchd_unavailable",
            Self::Rpc { code, .. } => code.as_str(),
            Self::Protocol(_) => "invalid_search_response",
        }
    }
}

/// Parameters for [`SearchBackend::dense_search_direct`].
///
/// In `InProcess` mode, `query_vec` is passed directly as `&[f32]` to
/// `SearchDaemonState::dense_search_direct` without base64 round-tripping.
#[derive(Debug, Clone)]
pub struct DenseSearchParams<'a> {
    pub model: &'a str,
    pub dims: usize,
    pub query_vec: &'a [f32],
    pub owner_id: &'a str,
    pub device_id: Option<&'a str>,
    pub project: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub environment: Option<&'a str>,
    pub exclude_environments: Option<&'a [String]>,
    pub since_iso: Option<&'a str>,
    pub include_origin_hidden: bool,
    pub include_test: bool,
    pub limit: usize,
}

fn acquire_search_flock(lock_path: &Path) -> Result<fs::File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("open search lock {}", lock_path.display()))?;
    for _ in 0..600 {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(anyhow!(
        "timed out acquiring searchd lock {}",
        lock_path.display()
    ))
}

pub struct InProcessSearchHandle {
    state: Mutex<Option<Arc<SearchDaemonState>>>,
    merge_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    writer_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    lock: Mutex<Option<fs::File>>,
    req_seq: AtomicU64,
    default_timeout: Duration,
}

impl InProcessSearchHandle {
    fn shutdown(&self) {
        if let Some(task) = self.merge_task.lock().take() {
            task.abort();
        }
        // Drop SearchDaemonState outside any other lock so `writer_tx` closes
        // immediately and `runtime-search-sqlite` exits.
        let dropped_state = self.state.lock().take();
        drop(dropped_state);
        // Take the JoinHandle out of the mutex BEFORE joining so no lock is held during join.
        let thread = self.writer_thread.lock().take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        self.lock.lock().take();
    }
}

impl Drop for InProcessSearchHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
pub enum SearchBackend {
    InProcess(Arc<InProcessSearchHandle>),
    Uds { client: CatalogClient },
    Disabled,
}

impl SearchBackend {
    /// Open `longhouse-searchd` directly in-process against `db_path` (0 UDS hops),
    /// resolving e2e reset flag from process env.
    #[allow(dead_code)]
    pub fn open_inprocess(db_path: PathBuf, objects_root: PathBuf) -> Result<Self> {
        let e2e_reset = env_trimmed("ENVIRONMENT") == "test:e2e" && env_is_truthy("TESTING");
        Self::open_inprocess_with_config(db_path, objects_root, e2e_reset, false)
    }

    /// Open `longhouse-searchd` directly in-process from explicit typed configuration
    /// (zero environment reads, cleanly droppable and re-openable in the same process).
    pub fn open_inprocess_with_config(
        db_path: PathBuf,
        objects_root: PathBuf,
        e2e_reset: bool,
        embeddings_enabled: bool,
    ) -> Result<Self> {
        let lock_path = PathBuf::from(format!("{}.searchd.lock", db_path.display()));
        let lock_file = acquire_search_flock(&lock_path)?;

        let writer_conn = open_writer_database(&db_path)
            .with_context(|| format!("open search writer db {}", db_path.display()))?;
        let mut writer_store = SearchStore::new(writer_conn, objects_root.clone());
        writer_store
            .startup_maintenance()
            .context("searchd startup_maintenance")?;
        let dense = Arc::new(ResidentDenseIndex::for_store(&mut writer_store, embeddings_enabled));
        let ping = writer_store.ping().context("searchd initial ping")?;
        let store_id = ping["store_id"].as_str().unwrap_or("").to_string();
        let schema_generation = ping["schema_generation"].as_str().unwrap_or("").to_string();

        let (writer_tx, mut writer_rx) =
            mpsc::channel::<Box<dyn FnOnce(&mut SearchStore) + Send + 'static>>(256);
        let dense_boot = Arc::clone(&dense);
        let writer_thread = std::thread::Builder::new()
            .name("runtime-search-sqlite".into())
            .spawn(move || {
                let _ = dense_boot.refresh_from_db(&writer_store.conn);
                while let Some(job) = writer_rx.blocking_recv() {
                    job(&mut writer_store);
                }
            })
            .context("spawn runtime-search-sqlite thread")?;

        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(2);
        let reader_count = (cpus / 2).clamp(1, 2);
        let mut readers = Vec::with_capacity(reader_count);
        for _ in 0..reader_count {
            readers.push(SearchStore::new(
                open_reader_database(&db_path)?,
                objects_root.clone(),
            ));
        }
        let worklog_reader = SearchStore::new(open_reader_database(&db_path)?, objects_root);

        let state = Arc::new(SearchDaemonState::new(
            writer_tx,
            readers,
            worklog_reader,
            dense,
            store_id.clone(),
            schema_generation,
            e2e_reset,
        ));

        // Periodic background FTS5 merge task owned by this handle. Holds only a `Weak`
        // reference to `SearchDaemonState` across awaits so dropping `state` immediately
        // closes `writer_tx` and terminates `runtime-search-sqlite` without deadlock.
        let merge_task = if tokio::runtime::Handle::try_current().is_ok() {
            let weak_state = Arc::downgrade(&state);
            Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(30));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval.tick().await;
                loop {
                    interval.tick().await;
                    let Some(st) = weak_state.upgrade() else {
                        break;
                    };
                    let tx = st.writer_tx.clone();
                    drop(st);
                    if tx
                        .send(Box::new(|store: &mut SearchStore| {
                            if let Ok(Some(st)) = store.fts_structure() {
                                if st.merging {
                                    let _ = store.merge_fts_step(64, false);
                                } else if fts_full_merge_due(&st) {
                                    let _ = store.merge_fts_step(64, true);
                                }
                            }
                        }))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }))
        } else {
            None
        };
        tracing::info!(
            database = %db_path.display(),
            store_id = %store_id,
            "longhouse-runtime opened in-process searchd (0 UDS hops)"
        );
        Ok(Self::InProcess(Arc::new(InProcessSearchHandle {
            state: Mutex::new(Some(state)),
            merge_task: Mutex::new(merge_task),
            writer_thread: Mutex::new(Some(writer_thread)),
            lock: Mutex::new(Some(lock_file)),
            req_seq: AtomicU64::new(1),
            default_timeout: Duration::from_secs(10),
        })))
    }

    pub fn connect_uds(socket_path: &Path) -> Self {
        Self::Uds {
            client: CatalogClient::new(socket_path, None, Duration::from_secs(10)),
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::InProcess(_) => "inprocess",
            Self::Uds { .. } => "uds",
            Self::Disabled => "disabled",
        }
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub fn shutdown(&self) {
        if let Self::InProcess(handle) = self {
            handle.shutdown();
        }
    }

    /// Evict the resident dense index if idle for at least `idle_ttl`, returning reclaimed bytes.
    #[allow(dead_code)]
    pub fn evict_idle_dense_indexes(&self, idle_ttl: Duration) -> usize {
        match self {
            Self::InProcess(handle) => handle
                .state
                .lock()
                .as_ref()
                .map_or(0, |st| st.evict_idle_dense_indexes(idle_ttl)),
            Self::Uds { .. } | Self::Disabled => 0,
        }
    }

    /// Unconditionally evict the resident dense index, returning reclaimed bytes.
    #[allow(dead_code)]
    pub fn evict_all_dense_indexes(&self) -> usize {
        match self {
            Self::InProcess(handle) => handle
                .state
                .lock()
                .as_ref()
                .map_or(0, |st| st.evict_all_dense_indexes()),
            Self::Uds { .. } | Self::Disabled => 0,
        }
    }

    /// Release unused SQLite page-cache memory across in-process searchd connections.
    #[allow(dead_code)]
    pub async fn shrink_memory(&self) {
        if let Self::InProcess(handle) = self {
            let state = handle.state.lock().clone();
            if let Some(st) = state {
                st.shrink_memory().await;
            }
        }
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, SearchBackendError> {
        match self {
            Self::InProcess(handle) => {
                let state = handle
                    .state
                    .lock()
                    .clone()
                    .ok_or_else(|| SearchBackendError::Unavailable("search backend shut down".into()))?;
                let seq = handle.req_seq.fetch_add(1, Ordering::Relaxed);
                let deadline: u128 = u128::from(monotonic_ns_now())
                    .saturating_add(handle.default_timeout.as_nanos());
                let req = CatalogRpcRequest {
                    v: PROTOCOL_VERSION,
                    id: format!("search-inproc-{seq}"),
                    method: method.to_string(),
                    deadline_mono_ns: deadline.to_string(),
                    params,
                    request_id: None,
                };
                let resp = state.dispatch(req).await;
                if let Some(err) = resp.error {
                    return Err(SearchBackendError::Rpc {
                        code: err.code,
                        message: err.message,
                    });
                }
                Ok(resp.result.unwrap_or(Value::Null))
            }
            Self::Uds { client } => client
                .call(method, params)
                .await
                .map_err(|e| map_uds_error(&e.to_string())),
            Self::Disabled => Err(SearchBackendError::Disabled),
        }
    }

    /// Execute dense vector similarity search directly against `&[f32]` in `InProcess` mode
    /// (zero base64 roundtrip), falling back to `search.embedding.query.v2` over UDS.
    pub async fn dense_search_direct(
        &self,
        params: DenseSearchParams<'_>,
    ) -> Result<Value, SearchBackendError> {
        match self {
            Self::InProcess(handle) => {
                let state = handle
                    .state
                    .lock()
                    .clone()
                    .ok_or_else(|| SearchBackendError::Unavailable("search backend shut down".into()))?;
                let filter = SessionScopeFilter {
                    owner_id: params.owner_id,
                    device_id: params.device_id,
                    project: params.project,
                    provider: params.provider,
                    environment: params.environment,
                    exclude_environments: params.exclude_environments,
                    since_iso: params.since_iso,
                    include_origin_hidden: params.include_origin_hidden,
                    include_test: params.include_test,
                };
                state
                    .dense_search_direct(
                        params.model,
                        params.dims,
                        params.query_vec,
                        &filter,
                        params.limit,
                    )
                    .await
                    .map_err(|err| SearchBackendError::Rpc {
                        code: err.code,
                        message: err.message,
                    })
            }
            Self::Uds { .. } => {
                let mut vec_bytes = Vec::with_capacity(params.query_vec.len() * 4);
                for &v in params.query_vec {
                    vec_bytes.extend_from_slice(&v.to_le_bytes());
                }
                let query_embedding_b64 = B64.encode(vec_bytes);
                let exclude_val = match params.exclude_environments {
                    Some(envs) if !envs.is_empty() => json!(envs),
                    _ => Value::Null,
                };
                let rpc_params = json!({
                    "model": params.model,
                    "owner_id": params.owner_id,
                    "dims": params.dims,
                    "query_embedding": query_embedding_b64,
                    "limit": params.limit,
                    "project": params.project,
                    "provider": params.provider,
                    "environment": params.environment,
                    "device_id": params.device_id,
                    "exclude_environments": exclude_val,
                    "since_iso": params.since_iso,
                    "include_origin_hidden": params.include_origin_hidden,
                    "include_test": params.include_test,
                });
                self.call("search.embedding.query.v2", rpc_params).await
            }
            Self::Disabled => Err(SearchBackendError::Disabled),
        }
    }

    /// Hydrate a batch of recall context anchors in a single in-process SQLite reader call
    /// (or concurrent `search.context.v2` RPCs in UDS mode).
    pub async fn recall_context_batch(
        &self,
        items: Vec<RecallContextBatchItem>,
        timeout: Duration,
    ) -> Vec<Result<Value, SearchBackendError>> {
        if items.is_empty() {
            return Vec::new();
        }
        match self {
            Self::InProcess(handle) => {
                let Some(state) = handle.state.lock().clone() else {
                    return (0..items.len())
                        .map(|_| {
                            Err(SearchBackendError::Unavailable(
                                "search backend shut down".into(),
                            ))
                        })
                        .collect();
                };
                let count = items.len();
                let deadline_ns = monotonic_ns_now().saturating_add(
                    u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX / 2),
                );
                match tokio::time::timeout(timeout, state.recall_context_batch(items, deadline_ns))
                    .await
                {
                    Ok(results) => results
                        .into_iter()
                        .map(|res| {
                            res.map_err(|err| SearchBackendError::Rpc {
                                code: err.code,
                                message: err.message,
                            })
                        })
                        .collect(),
                    Err(_) => (0..count)
                        .map(|_| {
                            Err(SearchBackendError::Rpc {
                                code: "deadline_exceeded".into(),
                                message: "recall hydration timed out".into(),
                            })
                        })
                        .collect(),
                }
            }
            Self::Uds { .. } => {
                let futs = items.into_iter().map(|item| async move {
                    let mut rpc_params = json!({
                        "owner_id": item.owner_id,
                        "session_id": item.session_id,
                        "generation_id": item.generation_id,
                        "before_turns": item.before_turns,
                        "after_turns": item.after_turns,
                        "max_content_bytes": item.max_content_bytes,
                    });
                    if let Some(ev_id) = item.search_event_id {
                        rpc_params["search_event_id"] = json!(ev_id);
                        if let Some(query) = item.preview_query {
                            rpc_params["preview_query"] = json!(query);
                        }
                    } else if let Some(us) = item.start_order_time_us {
                        rpc_params["start_order_time_us"] = json!(us);
                    }
                    match tokio::time::timeout(timeout, self.call("search.context.v2", rpc_params))
                        .await
                    {
                        Ok(res) => res,
                        Err(_) => Err(SearchBackendError::Rpc {
                            code: "deadline_exceeded".into(),
                            message: "recall hydration timed out".into(),
                        }),
                    }
                });
                join_all(futs).await
            }
            Self::Disabled => (0..items.len())
                .map(|_| Err(SearchBackendError::Disabled))
                .collect(),
        }
    }
}

fn map_uds_error(raw: &str) -> SearchBackendError {
    if let Some((code, msg)) = raw.split_once(": ") {
        let trimmed_code = code.trim();
        if !trimmed_code.is_empty()
            && trimmed_code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return SearchBackendError::Rpc {
                code: trimmed_code.to_string(),
                message: msg.trim().to_string(),
            };
        }
    }
    SearchBackendError::Unavailable(raw.to_string())
}
