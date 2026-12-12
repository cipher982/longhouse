//! `longhouse-catalogd` — Rust catalog daemon (`--reader` read-only lane and `--writer` single-writer lane).

use clap::Parser;
use longhouse_catalog_core::is_projector_reader_method;
use longhouse_catalog_core::schema_fence::{FenceVerdict, SchemaFenceState};
use longhouse_catalog_core::writer_policy::{
    CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT, CATALOG_WRITER_MAX_DEPTH_DEFAULT,
    EMBEDDING_PROJECTOR_ID,
};
use longhouse_catalogd::dispatch::{dispatch_reader_request, error_response, handle_ping};
use longhouse_catalogd::dispatch_writer::{dispatch_writer_request, WriterContext};
use longhouse_catalogd::store::CatalogReadStore;
use longhouse_catalogd::writer_runtime::{CatalogFileLock, CatalogWriteStore, WriterExecutor};
use longhouse_core::catalog_rpc::{
    monotonic_ns_now, read_request_frame, write_response_frame, CatalogRpcClientError,
};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "longhouse-catalogd", about = "Longhouse Rust catalog daemon")]
struct Args {
    /// Path to longhouse-live.db
    #[arg(long)]
    database: PathBuf,

    /// Unix domain socket path to listen on
    #[arg(long)]
    socket: PathBuf,

    /// Runtime boot ID echoed in ping.v2
    #[arg(long, default_value = "")]
    runtime_boot_id: String,

    /// Run as the read-only background reader lane (reader.sock)
    #[arg(long, default_value_t = false)]
    reader: bool,

    /// Run as the single-writer catalog daemon (catalogd.sock)
    #[arg(long, default_value_t = false)]
    writer: bool,

    /// Active embedding projector ID (overrides default from longhouse-catalog-core)
    #[arg(long)]
    embedding_projector_id: Option<String>,

    /// How often (in seconds) to re-check schema_version and catalog_id (--reader mode)
    #[arg(long, default_value_t = 1.0)]
    fence_poll_seconds: f64,

    /// Bounded concurrent projector read workers
    #[arg(long, default_value_t = 2)]
    projector_workers: usize,

    /// Bounded concurrent control/interactive read workers
    #[arg(long, default_value_t = 16)]
    interactive_workers: usize,

    /// Max primary writer queue depth (--writer mode)
    #[arg(long)]
    writer_max_depth: Option<usize>,

    /// Max derived writer queue depth (--writer mode)
    #[arg(long)]
    writer_derived_max_depth: Option<usize>,

    /// Slow writer warning threshold in ms (--writer mode)
    #[arg(long, default_value_t = 250.0)]
    writer_slow_ms: f64,

    /// Periodic passive WAL checkpoint and maintenance interval in seconds (--writer mode; 0 disables)
    #[arg(long, default_value_t = 30.0)]
    checkpoint_interval_seconds: f64,
}

struct ReaderState {
    store: CatalogReadStore,
    catalog_id: String,
    runtime_boot_id: String,
    fence_broken: AtomicBool,
    socket_path: PathBuf,
    projector_permits: Semaphore,
    interactive_permits: Semaphore,
}

fn cleanup_socket(path: &PathBuf) {
    let _ = std::fs::remove_file(path);
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .max(1)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args = Args::parse();
    if args.reader && args.writer {
        error!("cannot pass both --reader and --writer");
        std::process::exit(2);
    }
    if args.writer {
        run_writer(args).await;
    } else if args.reader {
        run_reader(args).await;
    } else {
        error!("specify either --reader or --writer");
        std::process::exit(2);
    }
}

async fn run_writer(args: Args) {
    let _file_lock = match CatalogFileLock::acquire(&args.database) {
        Ok(lock) => lock,
        Err(err) => {
            error!("{err}");
            std::process::exit(1);
        }
    };

    let read_store = match CatalogReadStore::open_readonly(args.database.clone()) {
        Ok(s) => s,
        Err(err) => {
            error!("failed to open catalog read pool: {:?}", err);
            std::process::exit(1);
        }
    };

    let fence = SchemaFenceState::default();
    let initial_meta = match read_store.read_fence_meta() {
        Ok(meta) => meta,
        Err(err) => {
            error!("catalog schema check failed at startup: {:?}", err);
            std::process::exit(3);
        }
    };
    match fence.evaluate(&initial_meta) {
        FenceVerdict::Compatible => {}
        FenceVerdict::SchemaMismatch { reason } => {
            error!("catalog schema incompatible at startup: {reason}");
            std::process::exit(3);
        }
        FenceVerdict::CatalogIdentityChanged { expected, observed } => {
            error!("catalog identity changed at startup: {expected} -> {observed}");
            std::process::exit(3);
        }
    }

    let embedding_id = args
        .embedding_projector_id
        .clone()
        .unwrap_or_else(|| EMBEDDING_PROJECTOR_ID.to_string());
    let write_store = match CatalogWriteStore::open(&args.database, Some(embedding_id.clone())) {
        Ok(s) => s,
        Err(err) => {
            error!("failed to open catalog write connection: {:?}", err);
            std::process::exit(1);
        }
    };

    let max_depth = args
        .writer_max_depth
        .unwrap_or_else(|| env_usize("CATALOGD_WRITER_MAX_DEPTH", CATALOG_WRITER_MAX_DEPTH_DEFAULT));
    let derived_max_depth = args.writer_derived_max_depth.unwrap_or_else(|| {
        env_usize(
            "CATALOGD_WRITER_DERIVED_MAX_DEPTH",
            CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT,
        )
    });
    let writer = WriterExecutor::spawn(
        write_store,
        Some(max_depth),
        Some(derived_max_depth),
        args.writer_slow_ms,
    );

    if let Some(parent) = args.socket.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            error!("failed to create socket parent dir: {err}");
            std::process::exit(1);
        }
    }
    cleanup_socket(&args.socket);
    let listener = match UnixListener::bind(&args.socket) {
        Ok(l) => l,
        Err(err) => {
            error!("failed to bind socket {}: {err}", args.socket.display());
            std::process::exit(1);
        }
    };
    let _ = std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o600));

    let runtime_boot_id = if args.runtime_boot_id.is_empty() {
        None
    } else {
        Some(args.runtime_boot_id.clone())
    };
    let ctx = Arc::new(WriterContext {
        read_store,
        writer,
        runtime_boot_id,
        embedding_projector_id: embedding_id,
    });

    info!(
        socket = %args.socket.display(),
        database = %args.database.display(),
        catalog_id = %initial_meta.catalog_id,
        "longhouse-catalogd --writer listening"
    );

    // Spawn periodic passive WAL checkpoint + maintenance loop (off the writer thread for WAL).
    let maint_handle = if args.checkpoint_interval_seconds > 0.0 {
        let maint_ctx = Arc::clone(&ctx);
        let maint_db = args.database.clone();
        let interval_s = args.checkpoint_interval_seconds;
        let wal_trim_s = interval_s.min(5.0);
        Some(tokio::spawn(async move {
            let mut wal_tick = tokio::time::interval(Duration::from_secs_f64(wal_trim_s));
            wal_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            wal_tick.tick().await;
            let mut full_tick = tokio::time::interval(Duration::from_secs_f64(interval_s));
            full_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            full_tick.tick().await;
            loop {
                tokio::select! {
                    _ = wal_tick.tick() => {
                        let db_path = maint_db.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(conn) = rusqlite::Connection::open(&db_path) {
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
        }))
    } else {
        None
    };

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let conn_ctx = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            handle_writer_connection(stream, conn_ctx).await;
                        });
                    }
                    Err(err) => {
                        warn!("accept error: {err}");
                    }
                }
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("SIGTERM received, shutting down catalogd writer");
                if let Some(h) = maint_handle {
                    h.abort();
                }
                cleanup_socket(&args.socket);
                break;
            }
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("SIGINT received, shutting down catalogd writer");
                if let Some(h) = maint_handle {
                    h.abort();
                }
                cleanup_socket(&args.socket);
                break;
            }
        }
    }
}

async fn handle_writer_connection(mut stream: UnixStream, ctx: Arc<WriterContext>) {
    loop {
        let request = match read_request_frame(&mut stream).await {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(CatalogRpcClientError::FrameTooLarge) => {
                let resp = error_response(
                    String::new(),
                    "invalid_request",
                    "request frame exceeds 8 MiB limit",
                    false,
                    None,
                );
                let _ = write_response_frame(&mut stream, &resp).await;
                break;
            }
            Err(err) => {
                let resp = error_response(
                    String::new(),
                    "invalid_request",
                    err.to_string(),
                    false,
                    None,
                );
                let _ = write_response_frame(&mut stream, &resp).await;
                break;
            }
        };

        let deadline_mono_ns = match request.deadline_mono_ns.parse::<u128>() {
            Ok(ns) => Some(ns),
            Err(_) => {
                let resp = error_response(
                    request.id,
                    "invalid_request",
                    "deadline_mono_ns must be a non-negative integer string",
                    false,
                    None,
                );
                if write_response_frame(&mut stream, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        };

        if let Some(dl) = deadline_mono_ns {
            if u128::from(monotonic_ns_now()) >= dl {
                let resp = error_response(
                    request.id,
                    "deadline_exceeded",
                    "request deadline already expired",
                    true,
                    None,
                );
                if write_response_frame(&mut stream, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        }

        let response = dispatch_writer_request(Arc::clone(&ctx), request, deadline_mono_ns).await;
        if write_response_frame(&mut stream, &response).await.is_err() {
            break;
        }
    }
}

async fn run_reader(args: Args) {
    let store = match CatalogReadStore::open_readonly(args.database.clone()) {
        Ok(s) => s,
        Err(err) => {
            error!("failed to open catalog database readonly: {:?}", err);
            std::process::exit(1);
        }
    };

    let mut fence = SchemaFenceState::default();
    let initial_meta = match store.read_fence_meta() {
        Ok(meta) => meta,
        Err(err) => {
            error!("catalog schema check failed at startup: {:?}", err);
            std::process::exit(3);
        }
    };
    match fence.evaluate(&initial_meta) {
        FenceVerdict::Compatible => {
            fence.pin_catalog_id(initial_meta.catalog_id.clone());
        }
        FenceVerdict::SchemaMismatch { reason } => {
            error!("catalog schema incompatible at startup: {reason}");
            std::process::exit(3);
        }
        FenceVerdict::CatalogIdentityChanged { expected, observed } => {
            error!("catalog identity changed at startup: {expected} -> {observed}");
            std::process::exit(3);
        }
    }

    if let Some(parent) = args.socket.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            error!("failed to create socket parent dir: {err}");
            std::process::exit(1);
        }
    }
    cleanup_socket(&args.socket);
    let listener = match UnixListener::bind(&args.socket) {
        Ok(l) => l,
        Err(err) => {
            error!("failed to bind socket {}: {err}", args.socket.display());
            std::process::exit(1);
        }
    };
    let _ = std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o600));

    let state = Arc::new(ReaderState {
        store,
        catalog_id: initial_meta.catalog_id.clone(),
        runtime_boot_id: args.runtime_boot_id.clone(),
        fence_broken: AtomicBool::new(false),
        socket_path: args.socket.clone(),
        projector_permits: Semaphore::new(args.projector_workers.max(1)),
        interactive_permits: Semaphore::new(args.interactive_workers.max(1)),
    });

    info!(
        socket = %args.socket.display(),
        database = %args.database.display(),
        catalog_id = %initial_meta.catalog_id,
        "longhouse-catalogd --reader listening"
    );

    // Periodic schema-fence watcher: exits immediately with code 3 on drift/identity change
    // without waiting to drain unread client buffers.
    let fence_state = Arc::clone(&state);
    let poll_interval = Duration::from_secs_f64(args.fence_poll_seconds.clamp(0.1, 60.0));
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(poll_interval);
        interval.tick().await;
        loop {
            interval.tick().await;
            let st = Arc::clone(&fence_state);
            let meta_res = tokio::task::spawn_blocking(move || st.store.read_fence_meta()).await;
            let incompatible = match meta_res {
                Ok(Ok(meta)) => match fence.evaluate(&meta) {
                    FenceVerdict::Compatible => None,
                    FenceVerdict::SchemaMismatch { reason } => Some(reason),
                    FenceVerdict::CatalogIdentityChanged { expected, observed } => {
                        Some(format!("catalog_id changed: {expected} -> {observed}"))
                    }
                },
                Ok(Err(err)) => Some(format!("fence read error: {err:?}")),
                Err(err) => Some(format!("fence task join error: {err}")),
            };
            if let Some(reason) = incompatible {
                warn!("schema fence triggered exit 3: {reason}");
                fence_state.fence_broken.store(true, Ordering::SeqCst);
                cleanup_socket(&fence_state.socket_path);
                std::process::exit(3);
            }
        }
    });

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let conn_state = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_reader_connection(stream, conn_state).await;
                        });
                    }
                    Err(err) => {
                        warn!("accept error: {err}");
                    }
                }
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("SIGTERM received, shutting down catalogd reader");
                cleanup_socket(&args.socket);
                break;
            }
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                info!("SIGINT received, shutting down catalogd reader");
                cleanup_socket(&args.socket);
                break;
            }
        }
    }
}

async fn handle_reader_connection(mut stream: UnixStream, state: Arc<ReaderState>) {
    loop {
        let request = match read_request_frame(&mut stream).await {
            Ok(Some(req)) => req,
            Ok(None) => break,
            Err(CatalogRpcClientError::FrameTooLarge) => {
                let resp = error_response(
                    String::new(),
                    "invalid_request",
                    "request frame exceeds 8 MiB limit",
                    false,
                    None,
                );
                let _ = write_response_frame(&mut stream, &resp).await;
                break;
            }
            Err(err) => {
                let resp = error_response(
                    String::new(),
                    "invalid_request",
                    err.to_string(),
                    false,
                    None,
                );
                let _ = write_response_frame(&mut stream, &resp).await;
                break;
            }
        };

        if state.fence_broken.load(Ordering::SeqCst) {
            let resp = error_response(
                request.id,
                "schema_incompatible",
                "catalog schema or identity changed",
                true,
                None,
            );
            let _ = write_response_frame(&mut stream, &resp).await;
            break;
        }

        let deadline_mono_ns = match request.deadline_mono_ns.parse::<u128>() {
            Ok(ns) => Some(ns),
            Err(_) => {
                let resp = error_response(
                    request.id,
                    "invalid_request",
                    "deadline_mono_ns must be a non-negative integer string",
                    false,
                    None,
                );
                if write_response_frame(&mut stream, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        };

        if let Some(dl) = deadline_mono_ns {
            if u128::from(monotonic_ns_now()) >= dl {
                let resp = error_response(
                    request.id,
                    "deadline_exceeded",
                    "request deadline already expired",
                    true,
                    None,
                );
                if write_response_frame(&mut stream, &resp).await.is_err() {
                    break;
                }
                continue;
            }
        }

        let response = if request.method == "ping.v2" {
            handle_ping(&request, &state.catalog_id, &state.runtime_boot_id)
        } else {
            let sem = if is_projector_reader_method(&request.method) {
                &state.projector_permits
            } else {
                &state.interactive_permits
            };
            let permit = match sem.acquire().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let st = Arc::clone(&state);
            let req_id = request.id.clone();
            let res = tokio::task::spawn_blocking(move || {
                dispatch_reader_request(&st.store, &request, deadline_mono_ns)
            })
            .await;
            drop(permit);
            match res {
                Ok(resp) => resp,
                Err(err) => error_response(req_id, "internal", err.to_string(), false, None),
            }
        };

        if write_response_frame(&mut stream, &response).await.is_err() {
            break;
        }
    }
}
