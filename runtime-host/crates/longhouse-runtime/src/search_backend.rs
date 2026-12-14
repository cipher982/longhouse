//! Unified search backend for `longhouse-runtime`.
//!
//! Links `longhouse-searchd` (`SearchDaemonState` + `SearchStore` + `ResidentDenseIndex`)
//! directly in-process when `--search-database` is given (**0 UDS hops**), or falls back
//! to UDS LHR2 when `--search-socket` is given.

use anyhow::{anyhow, Context, Result};
use longhouse_core::catalog_rpc::{
    monotonic_ns_now, CatalogClient, CatalogRpcRequest, PROTOCOL_VERSION,
};
use longhouse_search_core::episodes::{ACTIVE_EMBEDDING_DIMS, ACTIVE_EMBEDDING_MODEL};
use longhouse_search_core::fts_structure::fts_full_merge_due;
use longhouse_searchd::db::{open_reader_database, open_writer_database};
use longhouse_searchd::dense::ResidentDenseIndex;
use longhouse_searchd::rpc::SearchDaemonState;
use longhouse_searchd::store::SearchStore;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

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
    _lock: fs::File,
    req_seq: AtomicU64,
    default_timeout: Duration,
}

impl InProcessSearchHandle {
    fn shutdown(&self) {
        if let Some(task) = self.merge_task.lock().ok().and_then(|mut g| g.take()) {
            task.abort();
        }
        // Drop SearchDaemonState outside any other lock so `writer_tx` closes
        // immediately and `runtime-search-sqlite` exits.
        let dropped_state = self.state.lock().ok().and_then(|mut g| g.take());
        drop(dropped_state);
        // Take the JoinHandle out of the mutex BEFORE joining so no lock is held during join.
        let thread = self.writer_thread.lock().ok().and_then(|mut g| g.take());
        if let Some(thread) = thread {
            let _ = thread.join();
        }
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
    Uds {
        client: CatalogClient,
    },
    Disabled,
}

impl SearchBackend {
    /// Open `longhouse-searchd` directly in-process against `db_path` (0 UDS hops),
    /// resolving e2e reset flag from process env.
    pub fn open_inprocess(db_path: PathBuf, objects_root: PathBuf) -> Result<Self> {
        let e2e_reset = std::env::var("ENVIRONMENT").unwrap_or_default().trim() == "test:e2e"
            && matches!(
                std::env::var("TESTING")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            );
        Self::open_inprocess_with_config(db_path, objects_root, e2e_reset)
    }

    /// Open `longhouse-searchd` directly in-process from explicit typed configuration
    /// (zero environment reads, cleanly droppable and re-openable in the same process).
    pub fn open_inprocess_with_config(
        db_path: PathBuf,
        objects_root: PathBuf,
        e2e_reset: bool,
    ) -> Result<Self> {
        let lock_path = PathBuf::from(format!("{}.searchd.lock", db_path.display()));
        let lock_file = acquire_search_flock(&lock_path)?;

        let writer_conn = open_writer_database(&db_path)
            .with_context(|| format!("open search writer db {}", db_path.display()))?;
        let mut writer_store = SearchStore::new(writer_conn, objects_root.clone());
        writer_store
            .startup_maintenance()
            .context("searchd startup_maintenance")?;
        let _ = writer_store.prune_inactive_embedding_spaces(ACTIVE_EMBEDDING_MODEL);
        let ping = writer_store.ping().context("searchd initial ping")?;
        let store_id = ping["store_id"].as_str().unwrap_or("").to_string();
        let schema_generation = ping["schema_generation"].as_str().unwrap_or("").to_string();

        let dense = Arc::new(ResidentDenseIndex::new(
            ACTIVE_EMBEDDING_MODEL,
            ACTIVE_EMBEDDING_DIMS,
        ));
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
            _lock: lock_file,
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

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::InProcess(handle) => {
                let state = handle
                    .state
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .ok_or_else(|| "search backend shut down".to_string())?;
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
                    return Err(format!("{}: {}", err.code, err.message));
                }
                Ok(resp.result.unwrap_or(Value::Null))
            }
            Self::Uds { client } => client.call(method, params).await.map_err(|e| e.to_string()),
            Self::Disabled => Err("search backend is not configured".to_string()),
        }
    }
}
