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
use std::sync::Arc;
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

#[derive(Clone)]
pub enum SearchBackend {
    InProcess {
        state: Arc<SearchDaemonState>,
        _lock: Arc<fs::File>,
        req_seq: Arc<AtomicU64>,
        default_timeout: Duration,
    },
    Uds {
        client: CatalogClient,
    },
    Disabled,
}

impl SearchBackend {
    /// Open `longhouse-searchd` directly in-process against `db_path` (0 UDS hops).
    pub fn open_inprocess(db_path: PathBuf, objects_root: PathBuf) -> Result<Self> {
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
        std::thread::Builder::new()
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

        let e2e_reset = std::env::var("ENVIRONMENT").unwrap_or_default().trim() == "test:e2e"
            && matches!(
                std::env::var("TESTING")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "1" | "true" | "yes" | "on"
            );

        // Periodic background FTS5 merge task (matching longhouse-searchd).
        let merge_tx = writer_tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                interval.tick().await;
                let tx = merge_tx.clone();
                let _ = tx
                    .send(Box::new(|store: &mut SearchStore| {
                        if let Ok(Some(st)) = store.fts_structure() {
                            if st.merging {
                                let _ = store.merge_fts_step(64, false);
                            } else if fts_full_merge_due(&st) {
                                let _ = store.merge_fts_step(64, true);
                            }
                        }
                    }))
                    .await;
            }
        });

        let state = Arc::new(SearchDaemonState::new(
            writer_tx,
            readers,
            worklog_reader,
            dense,
            store_id.clone(),
            schema_generation,
            e2e_reset,
        ));
        tracing::info!(
            database = %db_path.display(),
            store_id = %store_id,
            "longhouse-runtime opened in-process searchd (0 UDS hops)"
        );
        Ok(Self::InProcess {
            state,
            _lock: Arc::new(lock_file),
            req_seq: Arc::new(AtomicU64::new(1)),
            default_timeout: Duration::from_secs(10),
        })
    }

    pub fn connect_uds(socket_path: &Path) -> Self {
        Self::Uds {
            client: CatalogClient::new(socket_path, None, Duration::from_secs(10)),
        }
    }

    pub fn mode_label(&self) -> &'static str {
        match self {
            Self::InProcess { .. } => "inprocess",
            Self::Uds { .. } => "uds",
            Self::Disabled => "disabled",
        }
    }

    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::InProcess {
                state,
                req_seq,
                default_timeout,
                ..
            } => {
                let seq = req_seq.fetch_add(1, Ordering::Relaxed);
                let deadline: u128 =
                    u128::from(monotonic_ns_now()).saturating_add(default_timeout.as_nanos());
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
