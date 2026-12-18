//! `longhouse-searchd`: isolated Rust derived-index daemon speaking LHR2 over UDS.

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use longhouse_core::catalog_rpc::{read_request_frame, write_response_frame};
use longhouse_search_core::episodes::{ACTIVE_EMBEDDING_DIMS, ACTIVE_EMBEDDING_MODEL};
use longhouse_search_core::fts_structure::fts_full_merge_due;
use longhouse_searchd::db::{open_reader_database, open_writer_database};
use longhouse_searchd::dense::ResidentDenseIndex;
use longhouse_searchd::rpc::SearchDaemonState;
use longhouse_searchd::store::SearchStore;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(
    name = "longhouse-searchd",
    about = "Isolated Longhouse search daemon (Rust)"
)]
struct Cli {
    #[arg(long)]
    database: PathBuf,
    #[arg(long)]
    socket: PathBuf,
    #[arg(long, env = "LONGHOUSE_OBJECTS_ROOT")]
    objects_root: Option<PathBuf>,
}

fn acquire_flock(lock_path: &Path) -> Result<fs::File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("open lock {}", lock_path.display()))?;
    // Wait up to 30s for a departing searchd owner to release its flock.
    for _ in 0..600 {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Err(anyhow!(
        "timed out acquiring searchd lock {}",
        lock_path.display()
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let db_path = cli.database;
    let sock_path = cli.socket;
    let objects_root = cli.objects_root.unwrap_or_else(|| {
        if let Ok(v2) = std::env::var("LONGHOUSE_STORAGE_V2_ROOT") {
            let trimmed = v2.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Ok(dd) = std::env::var("DATA_DIR") {
            let trimmed = dd.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("objects-v2");
            }
        }
        db_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("objects-v2")
    });

    if let Some(parent) = sock_path.parent() {
        fs::create_dir_all(parent)?;
        let meta = fs::symlink_metadata(parent)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(anyhow!("searchd socket parent is unsafe"));
        }
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }

    let lock_path = PathBuf::from(format!("{}.searchd.lock", db_path.display()));
    let _lock_file = acquire_flock(&lock_path)?;

    let writer_conn = open_writer_database(&db_path)?;
    let mut writer_store = SearchStore::new(writer_conn, objects_root.clone());
    writer_store.startup_maintenance()?;
    let _ = writer_store.prune_inactive_embedding_spaces(ACTIVE_EMBEDDING_MODEL);
    let ping = writer_store.ping()?;
    let store_id = ping["store_id"].as_str().unwrap_or("").to_string();
    let schema_generation = ping["schema_generation"].as_str().unwrap_or("").to_string();

    let dense = Arc::new(ResidentDenseIndex::new(
        ACTIVE_EMBEDDING_MODEL,
        ACTIVE_EMBEDDING_DIMS,
    ));

    // Dedicated single FIFO writer OS thread
    let (writer_tx, mut writer_rx) =
        mpsc::channel::<Box<dyn FnOnce(&mut SearchStore) + Send + 'static>>(256);
    let dense_boot = Arc::clone(&dense);
    std::thread::Builder::new()
        .name("searchd-sqlite".into())
        .spawn(move || {
            // Load initial dense snapshot asynchronously after socket bind (queued first on writer lane)
            let _ = dense_boot.refresh_from_db(&writer_store.conn);
            while let Some(job) = writer_rx.blocking_recv() {
                job(&mut writer_store);
            }
        })?;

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
    let worklog_reader = SearchStore::new(open_reader_database(&db_path)?, objects_root.clone());

    let e2e_reset = std::env::var("ENVIRONMENT").unwrap_or_default().trim() == "test:e2e"
        && matches!(
            std::env::var("TESTING")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );

    let state = Arc::new(SearchDaemonState::new(
        writer_tx.clone(),
        readers,
        worklog_reader,
        Arc::clone(&dense),
        store_id,
        schema_generation,
        e2e_reset,
    ));

    // Atomic socket publication (0o600 temp -> rename)
    let tmp_sock = sock_path.with_file_name(format!(
        ".{}.tmp.{}",
        sock_path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp_sock);
    let listener =
        UnixListener::bind(&tmp_sock).with_context(|| format!("bind {}", tmp_sock.display()))?;
    fs::set_permissions(&tmp_sock, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp_sock, &sock_path)?;

    // Periodic background FTS5 merge task. Merges run on the writer lane in
    // 64-page slices (never one `optimize` transaction, which held the writer
    // for 126 s) so publications interleave, and an open merge is resumed
    // rather than restarted (see `fts_full_merge_due`).
    let merge_tx = writer_tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            interval.tick().await;
            let _ = merge_tx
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

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    loop {
        tokio::select! {
            _ = sigterm.recv() => break,
            _ = sigint.recv() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((mut stream, _)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            while let Ok(Some(req)) = read_request_frame(&mut stream).await {
                                let resp = st.dispatch(req).await;
                                if write_response_frame(&mut stream, &resp).await.is_err() {
                                    break;
                                }
                            }
                        });
                    }
                    Err(_) => break,
                }
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    Ok(())
}
