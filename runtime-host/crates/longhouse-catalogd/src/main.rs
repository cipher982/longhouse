//! `longhouse-catalogd` — Rust catalog daemon (Phase 2a: `--reader` read-only UDS lane).

mod dispatch;
mod dto;
mod store;
mod store_control;
mod store_reads_extra;
mod store_transcript;

use clap::Parser;
use longhouse_catalog_core::is_projector_reader_method;
use longhouse_catalog_core::schema_fence::{FenceVerdict, SchemaFenceState};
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

use crate::dispatch::{dispatch_reader_request, error_response, handle_ping};
use crate::store::CatalogReadStore;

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

    /// How often (in seconds) to re-check schema_version and catalog_id
    #[arg(long, default_value_t = 1.0)]
    fence_poll_seconds: f64,

    /// Bounded concurrent projector read workers
    #[arg(long, default_value_t = 2)]
    projector_workers: usize,

    /// Bounded concurrent control/interactive read workers
    #[arg(long, default_value_t = 16)]
    interactive_workers: usize,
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
    if !args.reader {
        error!("longhouse-catalogd currently supports --reader mode only (Phase 2a)");
        std::process::exit(2);
    }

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

    // Accept loop + SIGINT/SIGTERM graceful shutdown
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
                            handle_connection(stream, conn_state).await;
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

async fn handle_connection(mut stream: UnixStream, state: Arc<ReaderState>) {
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
