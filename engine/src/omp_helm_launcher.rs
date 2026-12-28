//! Native OMP Helm launch and its launch-scoped extension channel.
//!
//! OMP owns the TUI and native JSONL. Longhouse owns only this process group,
//! the exact source binding, and the authenticated local control socket.
//!
//! Helm is the stock OMP TUI plus a launch-scoped extension (`-e`). Rejected:
//! a terminal emulator replacement, and ACP as a live-TUI attach path. There is
//! no provider fork, global extension install, implicit Shadow takeover or
//! live-terminal reattach; a cold resume starts a new owner only after the
//! prior owner is terminal. Fork, coordination and remote approval are separate
//! capabilities, not implied by Helm or Console support, and there is no
//! reload for a broken extension inside a running provider: report control
//! unavailable and keep the TUI. Remote permission answering stays
//! provider-local; Longhouse invents no approval UI.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, IsTerminal, Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::os::unix::process::CommandExt;
use uuid::Uuid;

use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use crate::managed_launch_lifecycle::{
    register_managed_launch_with_timeout, spawn_managed_registration_retry_with_hook,
    spawn_managed_resume_registration_retry, DeferredNotices, ManagedLaunchResponse,
    ManagedLaunchTransaction, FOREGROUND_REGISTRATION_TIMEOUT,
};
use crate::managed_launch_payload::{
    ManagedLaunchProvenance, ManagedLaunchRegistration, PermissionMode,
};
use crate::managed_terminal::{terminal_state_for_exit, ForegroundTerminal, ManagedTerminalEvent};
use crate::omp_helm_control::OMP_HELM_TRANSPORT;

const STATE_DIR_NAME: &str = "managed-local/omp-helm";
const EXTENSION_FILE_NAME: &str = "longhouse-omp-helm.ts";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(8);
/// A Helm launch is not adopted until OMP binds its native session identity.
/// Keep the wait bounded so a provider that never opens cannot leave a pending
/// launch looking live.
/// How long OMP has to load the Longhouse extension and report its session.
/// Past this the launch steps down instead of killing OMP (see
/// [`OmpHelmServer::abandon_control`]).
const OMP_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Tests shorten [`OMP_READY_TIMEOUT`] with this (milliseconds).
const OMP_READY_TIMEOUT_ENV: &str = "LONGHOUSE_OMP_READY_TIMEOUT_MS";

fn omp_ready_timeout() -> Duration {
    std::env::var(OMP_READY_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(OMP_READY_TIMEOUT)
}
const EXTENSION_NOT_LOADED: &str = "extension_not_loaded";
const COMMAND_TIMEOUT: Duration = crate::helm_control::LAUNCHER_ACK_TIMEOUT;
const NATIVE_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const TRANSITION_RECONCILE_GRACE: Duration = Duration::from_secs(5);
/// Why a launch's own session ended when its provider resumed another one.
const ADOPTED_TERMINAL_REASON: &str = "resumed_another_session";
const MAX_FRAME_BYTES: usize = 512 * 1024;
const DELEGATION_SNAPSHOT_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The UI shows live duration as elapsed time; keep its clock ticks out of the
/// gate, but include the final duration once progress has reached a terminal status.
const NATIVE_PROGRESS_SEMANTIC_FIELDS: [&str; 8] = [
    "status",
    "current_tool",
    "last_intent",
    "tool_count",
    "requests",
    "tokens",
    "context_tokens",
    "context_window",
];
const NATIVE_PROGRESS_FIELDS: [&str; 9] = [
    "status",
    "current_tool",
    "last_intent",
    "tool_count",
    "requests",
    "tokens",
    "context_tokens",
    "context_window",
    "duration_ms",
];
struct BackgroundSnapshotItemObservation<'a> {
    id: &'a str,
    kind: &'static str,
    status: &'a str,
    description: Option<&'a str>,
    registered_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
    native_child_id: Option<String>,
    native_child_source_path: Option<PathBuf>,
    native_progress: Option<NativeProgressObservation<'a>>,
}

#[derive(Clone, Copy)]
struct NativeProgressObservation<'a> {
    semantic_fields: [Option<&'a Value>; 8],
    duration_ms: Option<&'a Value>,
}
impl<'a> NativeProgressObservation<'a> {
    fn from_value(progress: &'a Value) -> Self {
        Self {
            semantic_fields: std::array::from_fn(|index| {
                progress.get(NATIVE_PROGRESS_SEMANTIC_FIELDS[index])
            }),
            duration_ms: progress.get("duration_ms"),
        }
    }

    fn output_fields(self) -> impl Iterator<Item = Option<&'a Value>> {
        self.semantic_fields
            .into_iter()
            .chain(std::iter::once(self.duration_ms))
    }
}

struct BackgroundSnapshotItemKey {
    id: String,
    kind: &'static str,
    status: String,
    description: Option<String>,
    registered_at_ms: Option<i64>,
    ended_at_ms: Option<i64>,
    native_child_id: Option<String>,
    native_child_source_path: Option<PathBuf>,
    native_progress: Option<NativeProgressKey>,
}
impl BackgroundSnapshotItemKey {
    fn from_observation(item: &BackgroundSnapshotItemObservation<'_>) -> Self {
        Self {
            id: item.id.to_owned(),
            kind: item.kind,
            status: item.status.to_owned(),
            description: item.description.map(str::to_owned),
            registered_at_ms: item.registered_at_ms,
            ended_at_ms: item.ended_at_ms,
            native_child_id: item.native_child_id.clone(),
            native_child_source_path: item.native_child_source_path.clone(),
            native_progress: item
                .native_progress
                .map(NativeProgressKey::from_observation),
        }
    }

    fn matches(&self, item: &BackgroundSnapshotItemObservation<'_>) -> bool {
        self.id == item.id
            && self.kind == item.kind
            && self.status == item.status
            && self.description.as_deref() == item.description
            && self.registered_at_ms == item.registered_at_ms
            && self.ended_at_ms == item.ended_at_ms
            && self.native_child_id.as_deref() == item.native_child_id.as_deref()
            && self.native_child_source_path.as_ref() == item.native_child_source_path.as_ref()
            && match (&self.native_progress, item.native_progress) {
                (Some(previous), Some(current)) => previous.matches(current),
                (None, None) => true,
                _ => false,
            }
    }
}

struct NativeProgressKey {
    semantic_fields: [Option<Value>; 8],
    duration_ms: Option<Value>,
}
impl NativeProgressKey {
    fn from_observation(progress: NativeProgressObservation<'_>) -> Self {
        Self {
            semantic_fields: std::array::from_fn(|index| progress.semantic_fields[index].cloned()),
            duration_ms: final_progress_duration(progress).cloned(),
        }
    }

    fn matches(&self, progress: NativeProgressObservation<'_>) -> bool {
        self.semantic_fields
            .iter()
            .zip(progress.semantic_fields)
            .all(|(previous, current)| previous.as_ref() == current)
            && self.duration_ms.as_ref() == final_progress_duration(progress)
    }
}
fn final_progress_duration<'a>(progress: NativeProgressObservation<'a>) -> Option<&'a Value> {
    if matches!(
        progress.semantic_fields[0].and_then(|status| status.as_str()),
        Some("completed" | "failed" | "cancelled" | "aborted")
    ) {
        progress.duration_ms
    } else {
        None
    }
}

struct BackgroundSnapshotIdentity {
    session_id: String,
    run_id: String,
    provider_session_id: String,
    connection_id: String,
    lease_generation: String,
}
impl BackgroundSnapshotIdentity {
    fn from_state(state: &OmpHelmStateFile) -> Self {
        Self {
            session_id: state.session_id.clone(),
            run_id: state.run_id.clone(),
            provider_session_id: state.native_session_id.clone(),
            connection_id: state.connection_id.clone(),
            lease_generation: state.lease_generation.clone(),
        }
    }

    fn matches_state(&self, state: &OmpHelmStateFile) -> bool {
        self.session_id == state.session_id
            && self.run_id == state.run_id
            && self.provider_session_id == state.native_session_id
            && self.connection_id == state.connection_id
            && self.lease_generation == state.lease_generation
    }
}

struct BackgroundSnapshotKey {
    items: Vec<BackgroundSnapshotItemKey>,
    recent_items: Vec<BackgroundSnapshotItemKey>,
}
impl BackgroundSnapshotKey {
    fn from_observations(
        items: &[BackgroundSnapshotItemObservation<'_>],
        recent_items: &[BackgroundSnapshotItemObservation<'_>],
    ) -> Self {
        Self {
            items: items
                .iter()
                .map(BackgroundSnapshotItemKey::from_observation)
                .collect(),
            recent_items: recent_items
                .iter()
                .map(BackgroundSnapshotItemKey::from_observation)
                .collect(),
        }
    }

    fn matches(
        &self,
        items: &[BackgroundSnapshotItemObservation<'_>],
        recent_items: &[BackgroundSnapshotItemObservation<'_>],
    ) -> bool {
        observations_match(&self.items, items)
            && observations_match(&self.recent_items, recent_items)
    }
}

fn observations_match(
    previous: &[BackgroundSnapshotItemKey],
    current: &[BackgroundSnapshotItemObservation<'_>],
) -> bool {
    previous.len() == current.len()
        && previous
            .iter()
            .zip(current)
            .all(|(previous, current)| previous.matches(current))
}

fn sort_background_snapshot_items(items: &mut [BackgroundSnapshotItemObservation<'_>]) {
    items.sort_unstable_by(|left, right| left.id.cmp(right.id));
}

pub(crate) struct NormalizedAsyncJob {
    pub(crate) kind: &'static str,
    pub(crate) status: &'static str,
    pub(crate) running: bool,
}

pub(crate) fn normalize_async_job(
    job_type: Option<&str>,
    agent_id: Option<&str>,
    status: Option<&str>,
    queued: bool,
) -> Option<NormalizedAsyncJob> {
    let running = status == Some("running");
    let status = match status? {
        "running" if queued => "queued",
        "running" => "running",
        "completed" => "completed",
        "failed" => "failed",
        "cancelled" => "cancelled",
        "aborted" => "aborted",
        _ => return None,
    };
    let kind = match (job_type, agent_id) {
        (Some("task"), Some(_)) => "subagent",
        (Some("bash"), _) => "shell",
        _ => "other",
    };
    Some(NormalizedAsyncJob {
        kind,
        status,
        running,
    })
}

struct BackgroundSnapshotEmission {
    identity: BackgroundSnapshotIdentity,
    snapshot: BackgroundSnapshotKey,
    emitted_at: Instant,
}

#[derive(Default)]
struct BackgroundSnapshotCoalescer {
    last: Option<BackgroundSnapshotEmission>,
}
impl BackgroundSnapshotCoalescer {
    fn should_publish(
        &self,
        state: &OmpHelmStateFile,
        items: &[BackgroundSnapshotItemObservation<'_>],
        recent_items: &[BackgroundSnapshotItemObservation<'_>],
        now: Instant,
    ) -> bool {
        let Some(last) = self.last.as_ref() else {
            return true;
        };
        !last.identity.matches_state(state)
            || !last.snapshot.matches(items, recent_items)
            || now.saturating_duration_since(last.emitted_at)
                >= DELEGATION_SNAPSHOT_REFRESH_INTERVAL
    }

    fn record_success(
        &mut self,
        state: &OmpHelmStateFile,
        items: &[BackgroundSnapshotItemObservation<'_>],
        recent_items: &[BackgroundSnapshotItemObservation<'_>],
        now: Instant,
    ) {
        self.last = Some(BackgroundSnapshotEmission {
            identity: BackgroundSnapshotIdentity::from_state(state),
            snapshot: BackgroundSnapshotKey::from_observations(items, recent_items),
            emitted_at: now,
        });
    }
}

const MAX_PENDING_COMMANDS: usize = 64;
/// Spacing between late native-identity reconciliation attempts.
///
/// A binding that fails leaves no committed identity, and nothing re-binds it
/// on its own: `extension_identity_matches_locked` reads an empty stored
/// identity as "no drift", so every later activity frame is accepted against
/// the identity the launcher never wrote. Observed on `cinder`: a busy archive
/// database failed the bind at session start, and two live sessions stayed
/// `degraded` with no native identity for the rest of their lives — unbound in
/// discovery and never granted their initial prompt. Retrying is spaced so a
/// database that stays unavailable cannot hold the activity channel.
const IDENTITY_RECONCILE_INTERVAL: Duration = Duration::from_secs(30);
/// How long a repair waits for the provider to materialize its session header.
///
/// The claim itself is a local file write, so the only shared resource left on
/// this path is the provider's own session file: a repair runs on the session's
/// activity reader thread and must not hold it while a provider is slow to
/// materialize its header.
const RECONCILE_HEADER_TIMEOUT: Duration = Duration::from_secs(1);

const EXTENSION_ASSET: &str = include_str!("../assets/longhouse-omp-helm.ts");

pub struct LaunchConfig {
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub model: Option<String>,
    pub profile: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub resume_session: Option<String>,
    pub omp_bin: Option<String>,
    pub url: Option<String>,
    pub token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct OmpHelmStateFile {
    schema_version: u64,
    session_id: String,
    run_id: String,
    provider: String,
    #[serde(default)]
    machine_name: Option<String>,
    model: Option<String>,
    profile: Option<String>,
    native_session_id: String,
    session_file: String,
    cwd: String,
    provider_binary: String,
    #[serde(default)]
    provider_binary_sha256: Option<String>,
    session_dir: String,
    socket_path: String,
    channel_token: String,
    connection_id: String,
    lease_generation: String,
    launcher_pid: u32,
    launcher_process_start_time: Option<String>,
    provider_pid: Option<u32>,
    provider_process_start_time: Option<String>,
    status: String,
    phase: String,
    tool_name: Option<String>,
    title: Option<String>,
    ready: bool,
    #[serde(default)]
    provider_session_started: bool,
    pending_transition: bool,
    #[serde(default)]
    initial_prompt_delivered: bool,
    #[serde(default)]
    agent_end_observed: bool,
    #[serde(default)]
    agent_end_is_terminal: Option<bool>,
    #[serde(default)]
    agent_end_will_continue: Option<bool>,
    #[serde(default)]
    agent_end_is_terminal_present: bool,
    #[serde(default)]
    agent_end_will_continue_present: bool,
    #[serde(default)]
    live_turn_seq: u64,
    #[serde(default)]
    live_message_seq: u64,
    terminal_state: Option<String>,
    terminal_reason: Option<String>,
    exit_code: Option<i32>,
    started_at: String,
    updated_at: String,
    /// Set on a launch whose provider resumed another managed session's
    /// transcript, and so became that session's run. The provider's
    /// environment still names this launch's id, so tools running inside it
    /// follow this pointer to the session that holds the conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by_session_id: Option<String>,
    /// On a session adopted by a running launch: the launch's original id,
    /// which its extension still sends because it read it from the
    /// environment at start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adopted_from_session_id: Option<String>,
}

struct SharedState {
    state: OmpHelmStateFile,
    extension_sender: Option<mpsc::Sender<Value>>,
    /// The current extension transport. Replacing the sender alone leaves an
    /// old reader/socket stranded when a provider worker reconnects.
    extension_socket: Option<std::os::unix::net::UnixStream>,
    extension_connection_id: Option<String>,
    pending: HashMap<String, mpsc::Sender<Value>>,
    /// Request id of an in-flight terminate. Native OMP `ctx.shutdown()` exits
    /// the process before it writes a command_result, so the channel closing is
    /// that command's success, not its failure.
    pending_terminate: Option<String>,
    live_assistant_text: String,
    live_text_seq: u64,
    /// OMP increments this when a new provider turn starts. If the start frame
    /// is lost during a channel outage, the reconnect snapshot still lets the
    /// launcher open the new turn without admitting old drain frames.
    observed_turn_generation: u64,
    live_turn_seq: u64,
    live_message_seq: u64,
    /// Earliest time a later activity frame may retry a native-identity binding
    /// that never succeeded. See `IDENTITY_RECONCILE_INTERVAL`.
    identity_retry_after: Option<Instant>,
    /// Native controls can be ready before OMP flushes its first history file.
    native_source_bound: bool,
    /// What OMP says is open now (`omp_live`), stated with every phase.
    live: crate::omp_live::OmpLive,
}

/// What a running launch needs to become another session's run: the machine
/// it registers from and how to register, both owned by the launcher that holds
/// the Runtime Host credentials.
#[derive(Clone)]
struct AdoptionContext {
    machine_name: String,
    register: Arc<dyn Fn(Value) + Send + Sync>,
}

/// A verified takeover of the managed session that owns a native identity.
struct Adoption {
    target: OmpHelmStateFile,
    /// The adopted session's launch lock, held for the rest of this launch so a
    /// cold Resume of the same session cannot start a second owner.
    lock: File,
    resume_attempt_id: String,
}

#[derive(Clone)]
struct OmpHelmServer {
    shared: Arc<Mutex<SharedState>>,
    socket_path: PathBuf,
    /// Keyed by session id, so it moves when this launch adopts a session.
    state_path: Arc<Mutex<PathBuf>>,
    adoption: Arc<Mutex<Option<AdoptionContext>>>,
    adopted_lock: Arc<Mutex<Option<File>>>,
    /// The launch's own degraded-registration retry, held here so adoption can
    /// stop it: a late success would re-register the ended session and hand
    /// this process that session's coordination token.
    launch_registration_retry:
        Arc<Mutex<Option<crate::managed_launch_lifecycle::ManagedRegistrationRetry>>>,
    persist_lock: Arc<Mutex<()>>,
    socket_dir: PathBuf,
    stop: Arc<AtomicBool>,
    terminate_requested: Arc<AtomicBool>,
    status: Arc<crate::status_slot::StatusPublisher>,
    background_snapshot_coalescer: Arc<Mutex<BackgroundSnapshotCoalescer>>,
    coordination_token: Arc<Mutex<Option<String>>>,
    discrete: Arc<Mutex<crate::status_slot::DiscreteLive>>,
}

impl OmpHelmServer {
    fn start(
        state: OmpHelmStateFile,
        socket_path: PathBuf,
        socket_dir: PathBuf,
        state_path: PathBuf,
    ) -> Result<Self> {
        ensure_private_owned_dir(&socket_dir)?;
        let _ = fs::remove_file(&socket_path);
        let listener = std::os::unix::net::UnixListener::bind(&socket_path)?;
        set_private_file(&socket_path)?;
        let native_source_bound = state.ready && !state.native_session_id.is_empty();
        let server = Self {
            shared: Arc::new(Mutex::new(SharedState {
                state,
                extension_sender: None,
                extension_connection_id: None,
                extension_socket: None,
                pending: HashMap::new(),
                pending_terminate: None,
                live_assistant_text: String::new(),
                live_text_seq: 0,
                observed_turn_generation: 0,
                live_turn_seq: 0,
                live_message_seq: 0,
                identity_retry_after: None,
                native_source_bound,
                live: Default::default(),
            })),
            socket_path,
            state_path: Arc::new(Mutex::new(state_path)),
            adoption: Arc::new(Mutex::new(None)),
            adopted_lock: Arc::new(Mutex::new(None)),
            launch_registration_retry: Arc::new(Mutex::new(None)),
            persist_lock: Arc::new(Mutex::new(())),
            socket_dir,
            stop: Arc::new(AtomicBool::new(false)),
            terminate_requested: Arc::new(AtomicBool::new(false)),
            status: Arc::new(crate::status_slot::StatusPublisher::for_provider(
                "omp",
                OMP_HELM_TRANSPORT,
            )),
            coordination_token: Arc::new(Mutex::new(None)),
            discrete: Arc::new(Mutex::new(crate::status_slot::DiscreteLive::default())),
            background_snapshot_coalescer: Arc::new(Mutex::new(
                BackgroundSnapshotCoalescer::default(),
            )),
        };
        server.persist_state()?;
        let acceptor = server.clone();
        thread::spawn(move || {
            for stream in listener.incoming() {
                if acceptor.stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let handler = acceptor.clone();
                thread::spawn(move || handler.handle_connection(stream));
            }
        });
        Ok(server)
    }

    fn persist_state(&self) -> Result<()> {
        let _lock = self.persist_lock.lock();
        let state = self.shared.lock().state.clone();
        write_json_private(&self.state_path(), &state)
    }

    fn state_path(&self) -> PathBuf {
        self.state_path.lock().clone()
    }

    fn take_launch_registration_retry(
        &self,
    ) -> Option<crate::managed_launch_lifecycle::ManagedRegistrationRetry> {
        self.launch_registration_retry.lock().take()
    }

    fn enable_adoption(&self, context: AdoptionContext) {
        *self.adoption.lock() = Some(context);
    }

    fn handle_connection(&self, stream: std::os::unix::net::UnixStream) {
        let _ = stream.set_read_timeout(Some(SOCKET_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_TIMEOUT));
        let Ok(clone) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let Ok(Some(frame)) = read_frame(&mut reader) else {
            return;
        };
        if frame.get("kind").and_then(Value::as_str) == Some("extension_hello") {
            // An unbounded read turns a silent channel into a permanent one: on
            // 2026-09-13 both live sessions' state files froze for nine hours
            // while the provider kept working, because a connected-but-silent
            // endpoint never produced an error and so never reconnected. An
            // extension that advertises a keepalive gets a deadline; one that
            // does not keeps today's behaviour, so a running old extension is
            // never disconnected by a newer launcher.
            let _ = reader
                .get_mut()
                .set_read_timeout(extension_read_timeout(&frame));
            self.handle_extension(clone, reader, frame);
        } else {
            let response = self.handle_remote_command(frame);
            let _ = clone
                .try_clone()
                .and_then(|mut writer| writer.write_all(format!("{}\n", response).as_bytes()));
        }
    }

    fn handle_extension(
        &self,
        mut writer: std::os::unix::net::UnixStream,
        mut reader: BufReader<std::os::unix::net::UnixStream>,
        hello: Value,
    ) {
        if !self.base_authority_matches(&hello) {
            let _ = writer.write_all(b"{\"ok\":false,\"error\":{\"code\":\"stale_channel\"}}\n");
            return;
        }
        let connection_id = Uuid::new_v4().to_string();
        let socket = match reader.get_ref().try_clone() {
            Ok(socket) => socket,
            Err(error) => {
                tracing::warn!("cannot retain OMP extension transport: {error}");
                return;
            }
        };
        let (sender, receiver) = mpsc::channel::<Value>();
        let previous_socket = {
            let mut state = self.shared.lock();
            fail_pending_locked(&mut state, "OMP extension connection replaced");
            let previous_socket = state.extension_socket.take();
            state.extension_socket = Some(socket);
            state.extension_sender = Some(sender);
            state.extension_connection_id = Some(connection_id.clone());
            // A new channel is a new authority: a window armed against the old
            // connection must not postpone this one's first reconcile attempt.
            state.identity_retry_after = None;
            state.state.connection_id = connection_id.clone();
            state.state.lease_generation = Uuid::new_v4().to_string();
            state.state.ready = false;
            state.state.status = "starting".into();
            state.state.updated_at = Utc::now().to_rfc3339();
            previous_socket
        };
        // Replacing the authority must also close the old transport. Otherwise
        // its reader remains blocked after the writer fails, and every worker
        // restart leaves another socket/thread behind.
        if let Some(previous_socket) = previous_socket {
            let _ = previous_socket.shutdown(Shutdown::Both);
        }
        let writer_connection = connection_id.clone();
        let writer_thread = thread::spawn(move || write_extension_frames(writer, receiver));
        self.send_extension_frame(
            &connection_id,
            json!({
                "kind": "extension_ready",
                "ok": true,
                "connection_id": connection_id,
                "lease_generation": self.current_state().lease_generation,
            }),
        );
        self.publish_coordination_token(&writer_connection);
        loop {
            let Ok(Some(frame)) = read_frame(&mut reader) else {
                break;
            };
            self.handle_extension_frame(&writer_connection, frame);
        }
        self.disconnect_extension(&writer_connection);
        let _ = writer_thread.join();
    }

    fn base_authority_matches(&self, frame: &Value) -> bool {
        let state = self.shared.lock();
        frame.get("auth_token").and_then(Value::as_str) == Some(state.state.channel_token.as_str())
            && frame_names_this_launch_locked(&state, frame)
    }
    fn extension_base_authority_matches(&self, connection_id: &str, frame: &Value) -> bool {
        let state = self.shared.lock();
        extension_base_authority_matches_locked(&state, connection_id, frame)
    }

    fn extension_identity_matches(&self, frame: &Value) -> bool {
        let state = self.shared.lock();
        extension_identity_matches_locked(&state, frame)
    }

    fn activity_identity_reconciliation_allowed(&self) -> bool {
        let state = self.shared.lock();
        !state.state.pending_transition
            && state.state.status != "stopped"
            && state.state.terminal_state.is_none()
            && state.state.terminal_reason.as_deref()
                != Some("native_session_transition_not_committed")
    }
    /// Whether this session's native identity has been committed to the source
    /// of truth. False means the launcher has nothing to attribute activity to.
    fn has_committed_identity(&self) -> bool {
        let state = self.shared.lock();
        !state.state.native_session_id.is_empty()
            && (state.native_source_bound || state.state.ready)
    }
    /// Guards shared by both identity-reconcile paths: a frame may only bind the
    /// session's source when it carries the base authority, the session can
    /// still change identity, and it offers a native identity to bind.
    fn identity_binding_allowed(&self, connection_id: &str, frame: &Value) -> bool {
        self.extension_base_authority_matches(connection_id, frame)
            && self.activity_identity_reconciliation_allowed()
            && has_native_session_identity(frame)
    }
    /// True when this frame should retry a binding that never committed, and
    /// arms the spacing window. Callers must establish that the frame is
    /// eligible to bind first, so an ineligible frame cannot postpone a retry.
    fn uncommitted_identity_needs_reconcile(&self, frame: &Value) -> bool {
        let mut state = self.shared.lock();
        let now = Instant::now();
        let retry_window_open = state
            .identity_retry_after
            .is_none_or(|deadline| deadline <= now);
        let pending_source_materialized = retry_window_open
            && !state.native_source_bound
            && !state.state.native_session_id.is_empty()
            && extension_identity_matches_locked(&state, frame)
            && has_native_session_identity(frame)
            && frame
                .get("session_file")
                .and_then(Value::as_str)
                .is_some_and(|source| Path::new(source).is_file());
        let due = pending_source_materialized
            || should_reconcile_uncommitted_identity(
                &state.state.native_session_id,
                frame,
                state.identity_retry_after,
                now,
            );
        if due {
            state.identity_retry_after = Some(now + IDENTITY_RECONCILE_INTERVAL);
        }
        due
    }
    fn terminal_turn_is_latched(&self) -> bool {
        self.shared.lock().state.agent_end_is_terminal == Some(true)
    }
    fn start_new_turn_locked(shared: &mut SharedState) {
        shared.live_turn_seq = shared.live_turn_seq.saturating_add(1);
        shared.live_message_seq = 0;
        shared.state.live_turn_seq = shared.live_turn_seq;
        shared.state.live_message_seq = 0;
        shared.state.agent_end_observed = false;
        shared.state.agent_end_is_terminal = None;
        shared.state.agent_end_will_continue = None;
        shared.state.agent_end_is_terminal_present = false;
        shared.state.agent_end_will_continue_present = false;
        shared.state.phase = "running".into();
        shared.state.tool_name = None;
        shared.live_assistant_text.clear();
        shared.live_text_seq = 0;
    }

    fn reconcile_turn_generation(&self, frame: &Value) {
        let Some(generation) = frame.get("turn_generation").and_then(Value::as_u64) else {
            return;
        };
        let mut shared = self.shared.lock();
        if shared.state.status == "stopped"
            || shared.state.terminal_state.is_some()
            || generation <= shared.observed_turn_generation
        {
            return;
        }
        shared.observed_turn_generation = generation;
        Self::start_new_turn_locked(&mut shared);
        drop(shared);
        // A new turn starts with no preview. Without this the next phase
        // snapshot carries the previous turn's text.
        self.status.clear_preview();
    }

    fn reconcile_terminal_snapshot(&self, frame: &Value) {
        let Some(terminal) = frame.get("agent_end_terminal").and_then(Value::as_bool) else {
            return;
        };
        let generation = frame.get("turn_generation").and_then(Value::as_u64);
        let mut shared = self.shared.lock();
        if shared.state.status == "stopped"
            || shared.state.terminal_state.is_some()
            || generation.is_some_and(|value| value < shared.observed_turn_generation)
        {
            return;
        }
        shared.state.agent_end_observed = true;
        shared.state.agent_end_is_terminal = Some(terminal);
    }

    fn extension_authority_matches(&self, connection_id: &str, frame: &Value) -> bool {
        let kind = frame
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let state = self.shared.lock();
        if !extension_base_authority_matches_locked(&state, connection_id, frame) {
            return false;
        }
        if matches!(kind, "session_start" | "session_reconnect") {
            return true;
        }
        if matches!(kind, "session_switch" | "session_branch") {
            return state.state.pending_transition;
        }
        if kind == "session_transition_cancelled" {
            // A cancellation must name this session's identity. While no
            // identity has been committed there is nothing to compare, and OMP
            // sends the real values, so requiring equality would reject the
            // frame that clears a transition the launcher itself started.
            let identity_matches = if state.state.native_session_id.is_empty() {
                has_native_session_identity(frame)
            } else {
                frame.get("native_session_id").and_then(Value::as_str)
                    == Some(state.state.native_session_id.as_str())
                    && frame.get("session_file").and_then(Value::as_str)
                        == Some(state.state.session_file.as_str())
            };
            return state.state.pending_transition && identity_matches;
        }
        extension_identity_matches_locked(&state, frame)
    }

    fn disconnect_extension(&self, connection_id: &str) {
        let socket = {
            let mut state = self.shared.lock();
            if state.extension_connection_id.as_deref() != Some(connection_id) {
                return;
            }
            settle_pending_terminate_locked(&mut state);
            fail_pending_locked(&mut state, "OMP extension channel disconnected");
            state.extension_sender = None;
            state.extension_connection_id = None;
            state.identity_retry_after = None;
            state.state.ready = false;
            if state.state.status != "stopped" {
                state.state.status = "degraded".into();
            }
            state.state.updated_at = Utc::now().to_rfc3339();
            state.extension_socket.take()
        };
        if let Some(socket) = socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = self.persist_state();
    }

    fn send_extension_frame(&self, connection_id: &str, frame: Value) {
        let state = self.shared.lock();
        if state.extension_connection_id.as_deref() == Some(connection_id) {
            if let Some(channel) = &state.extension_sender {
                let _ = channel.send(frame);
            }
        }
    }

    fn set_coordination_token(&self, token: &str) {
        let connection_id = {
            let mut authority = self.coordination_token.lock();
            *authority = Some(token.to_owned());
            self.shared.lock().extension_connection_id.clone()
        };
        if let Some(connection_id) = connection_id {
            self.publish_coordination_token(&connection_id);
        }
    }

    fn publish_coordination_token(&self, connection_id: &str) {
        let token = self.coordination_token.lock().clone();
        if let Some(token) = token {
            self.send_extension_frame(
                connection_id,
                json!({"kind": "coordination_authority", "token": token}),
            );
        }
    }

    fn update_identity(
        &self,
        connection_id: &str,
        frame: &Value,
        replacement: bool,
        attempt: BindingAttempt,
    ) -> Result<()> {
        let native_id = frame
            .get("native_session_id")
            .and_then(Value::as_str)
            .context("OMP extension frame has no native session id")?;
        let source = frame
            .get("session_file")
            .and_then(Value::as_str)
            .context("OMP extension frame has no native session file")?;
        let expected_frame_generation = frame
            .get("lease_generation")
            .and_then(Value::as_str)
            .context("OMP extension frame has no lease generation")?;
        let (
            session_id,
            previous,
            previous_source,
            expected_generation,
            expected_pending,
            launch_session_dir,
        ) = {
            let state = self.shared.lock();
            anyhow::ensure!(
                state.extension_connection_id.as_deref() == Some(connection_id),
                "OMP extension connection was replaced"
            );
            anyhow::ensure!(
                state.state.lease_generation == expected_frame_generation,
                "OMP extension lease generation was replaced"
            );
            anyhow::ensure!(
                state.state.pending_transition == replacement,
                "OMP native session transition state changed"
            );
            (
                state.state.session_id.clone(),
                state.state.native_session_id.clone(),
                state.state.session_file.clone(),
                state.state.lease_generation.clone(),
                state.state.pending_transition,
                state.state.session_dir.clone(),
            )
        };
        if !replacement {
            // OMP rewrites its transcript and, when it compacts or switches,
            // can report a different source or native id on a normal frame
            // without the `session_before_switch` fence. This frame is already
            // authenticated as this launch's extension connection under the
            // current lease generation, so a changed source is the provider
            // moving its own session. Refusing it marked a live session
            // degraded with no recovery path, and the Runtime Host then closed
            // a session whose terminal was still open.
            // A fresh launch has no recorded source or native id yet, so OMP's
            // first report is the session being created, not a move.
            let moved = (!previous_source.is_empty() && source != previous_source)
                || (!previous.is_empty() && previous != native_id);
            if moved {
                tracing::info!(
                    session_id = %session_id,
                    launched_source = %previous_source,
                    reported_source = %source,
                    launched_native_id = %previous,
                    reported_native_id = %native_id,
                    "OMP reported a new native session without a switch fence; following it"
                );
            }
        }
        let adoption = self.adoption_target(&session_id, Path::new(source), native_id)?;
        if previous.is_empty() && !replacement && adoption.is_none() {
            // The launch supplied no session flag or directory, and its
            // `autoResume` overlay keeps OMP from adopting an existing
            // transcript, so the first source OMP reports is the one it just
            // created. This keeps that source inside the archive root the
            // launch was configured with rather than trusting a path anywhere
            // on disk.
            anyhow::ensure!(
                crate::omp_session::session_file_path_in_session_dir(
                    Path::new(&launch_session_dir),
                    Path::new(source)
                ),
                "OMP fresh native source is outside its launch session root"
            );
        }
        let bind_session = adoption
            .as_ref()
            .map(|adoption| adoption.target.session_id.clone())
            .unwrap_or_else(|| session_id.clone());
        // Claim the exact replacement path before waiting for OMP to finish
        // materializing its header. Discovery then sees it claimed instead of
        // minting a Shadow session in this transition window. This is a local
        // file, so the archive database is not on the path to `ready` at all.
        {
            let state = self.shared.lock();
            identity_commit_authority_matches_locked(
                &state,
                connection_id,
                &expected_generation,
                expected_pending,
            )?;
        }
        let snapshot = self.current_state();
        crate::managed_source_claim::reserve(
            &bind_session,
            "omp",
            Path::new(source),
            Path::new(&snapshot.cwd),
            snapshot.provider_pid,
            snapshot.provider_process_start_time.clone(),
        )?;
        let provider_started = {
            let mut state = self.shared.lock();
            identity_commit_authority_matches_locked(
                &state,
                connection_id,
                &expected_generation,
                expected_pending,
            )?;
            if state.state.provider_session_started {
                false
            } else {
                state.state.provider_session_started = true;
                state.state.updated_at = Utc::now().to_rfc3339();
                true
            }
        };
        if provider_started {
            self.persist_state()?;
        }
        // A repair may not inherit the launch header budget: it runs on the
        // session's activity reader thread, so its whole operation is bounded.
        let header_budget = match attempt {
            BindingAttempt::Launch => SOCKET_TIMEOUT,
            BindingAttempt::Reconcile => RECONCILE_HEADER_TIMEOUT,
        };
        let deadline = Instant::now() + header_budget;
        let may_be_lazy = adoption.is_none()
            && crate::omp_session::session_file_path_in_session_dir(
                Path::new(&launch_session_dir),
                Path::new(source),
            )
            && {
                let state = self.shared.lock();
                previous.is_empty()
                    || !state.native_source_bound
                    || previous != native_id
                    || previous_source != source
            };
        let source_materialized = loop {
            match crate::omp_session::verify_session_header(
                Path::new(source),
                native_id,
                Some(&snapshot.cwd),
            ) {
                Ok(_) => break true,
                Err(error)
                    if may_be_lazy
                        && error.chain().any(|cause| {
                            cause
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                        }) =>
                {
                    break false;
                }
                Err(error)
                    if crate::omp_session::is_transient_header_error(&error)
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(25));
                    drop(error);
                }
                Err(error) => return Err(error).context("waiting for OMP native session header"),
            }
        };
        let mut state = self.shared.lock();
        identity_commit_authority_matches_locked(
            &state,
            connection_id,
            &expected_generation,
            expected_pending,
        )?;
        // The lease check and the final source bind share one state lock. A
        // timeout can therefore either revoke the lease first, or linearize
        // after this commit, but it cannot turn a late replacement ready.
        // `state` is held here, so read the fields directly rather than taking
        // the lock again (a std mutex is not reentrant).
        if source_materialized {
            crate::managed_source_claim::confirm_identity(
                &bind_session,
                "omp",
                Path::new(source),
                native_id,
                state.state.provider_pid,
                state.state.provider_process_start_time.clone(),
            )?;
        }
        let adopted_from = adoption.as_ref().map(|adoption| {
            let launch = Self::adopt_locked(&mut state, adoption);
            // Move the state file with the identity, under the same lock, so no
            // concurrent persist writes the adopted session under the old name.
            let mut path = self.state_path.lock();
            *path = path.with_file_name(format!("{}.json", adoption.target.session_id));
            launch
        });
        // A late reconcile repairs the degradation it recovered from:
        // `mark_degraded` left the bind error in `terminal_reason`, and a
        // session that is ready again must not keep advertising it.
        let recovered_from_degraded = state.state.status == "degraded";
        state.state.native_session_id = native_id.to_string();
        state.state.session_file = source.to_string();
        state.state.pending_transition = false;
        state.state.ready = true;
        state.state.status = "ready".into();
        state.identity_retry_after = None;
        state.native_source_bound = source_materialized;
        if recovered_from_degraded {
            state.state.terminal_reason = None;
        }
        if previous != native_id {
            state.live_assistant_text.clear();
            state.live_text_seq = 0;
        }
        if replacement {
            state.state.agent_end_observed = false;
            state.state.agent_end_is_terminal = None;
            state.state.agent_end_will_continue = None;
            state.state.agent_end_is_terminal_present = false;
            state.state.agent_end_will_continue_present = false;
            state.state.live_message_seq = 0;
            state.live_message_seq = 0;
            state.live_assistant_text.clear();
            state.live_text_seq = 0;
        }
        state.state.updated_at = Utc::now().to_rfc3339();
        drop(state);
        if let (Some(launch), Some(adoption)) = (adopted_from, adoption) {
            self.finish_adoption(connection_id, launch, adoption)?;
        }
        self.persist_state()?;
        if source_materialized {
            self.publish_binding(Path::new(source), native_id, previous != native_id)?;
        }
        Ok(())
    }

    fn identity_failure_is_current(
        &self,
        connection_id: &str,
        frame: &Value,
        replacement: bool,
    ) -> bool {
        let Some(expected_generation) = frame.get("lease_generation").and_then(Value::as_str)
        else {
            return false;
        };
        let state = self.shared.lock();
        state.extension_connection_id.as_deref() == Some(connection_id)
            && state.state.lease_generation == expected_generation
            && state.state.pending_transition == replacement
    }

    /// The managed OMP session that already owns `native_id`, when this launch
    /// may become its run.
    ///
    /// A user who relaunches after a crash and picks the old conversation in
    /// OMP's own resume menu is resuming that session's transcript, and the
    /// identity kernel says the same transcript is the same session with a new
    /// run. Binding it to this launch instead split the conversation: the old
    /// launcher's claim refused the path, the transition timed out, and the
    /// live process sat `degraded` under an empty session while its transcript
    /// kept landing in the old one.
    ///
    /// Adoption requires the old session's launcher and provider to be gone, so
    /// one session still has one execution owner, and its launch lock, so a
    /// concurrent cold Resume cannot start a second one.
    fn adoption_target(
        &self,
        own_session: &str,
        source: &Path,
        native_id: &str,
    ) -> Result<Option<Adoption>> {
        if self.adoption.lock().is_none() {
            return Ok(None);
        }
        let state_path = self.state_path();
        let dir = state_path.parent().context("OMP state has no parent")?;
        let Some(target) = owner_of_native_session(dir, own_session, native_id) else {
            return Ok(None);
        };
        let stable = crate::storage_v2_shipper::stable_source_path;
        anyhow::ensure!(
            stable(Path::new(&target.session_file)) == stable(source),
            "OMP native session {native_id} belongs to managed session {} under a different source",
            target.session_id
        );
        let own_cwd = self.current_state().cwd;
        anyhow::ensure!(
            fs::canonicalize(&target.cwd).ok() == fs::canonicalize(&own_cwd).ok(),
            "OMP native session {native_id} belongs to managed session {} in another workspace",
            target.session_id
        );
        let facts = crate::process_identity::try_collect_process_facts_by_pid()
            .context("OMP cannot verify the previous owner of a resumed session")?;
        verify_resume_owner(
            &facts,
            "launcher",
            Some(target.launcher_pid),
            target.launcher_process_start_time.as_deref(),
            true,
        )?;
        verify_resume_owner(
            &facts,
            "provider",
            target.provider_pid,
            target.provider_process_start_time.as_deref(),
            false,
        )?;
        let lock = launch_lock_in(dir, &target.session_id)?;
        Ok(Some(Adoption {
            target,
            lock,
            resume_attempt_id: Uuid::new_v4().to_string(),
        }))
    }

    /// Become the adopted session's run. Runs inside the identity commit, under
    /// the state lock, and returns the launch's own state as it was.
    fn adopt_locked(state: &mut SharedState, adoption: &Adoption) -> OmpHelmStateFile {
        let launch = state.state.clone();
        let target = &adoption.target;
        state.state.session_id = target.session_id.clone();
        state.state.run_id = resume_run_id(&target.session_id, &adoption.resume_attempt_id);
        state.state.adopted_from_session_id = Some(launch.session_id.clone());
        // The Runtime Host holds an adapter connection id to one run, and the
        // launch's own run still holds this one, so the adopted run needs its
        // own. The extension learns both from `extension_generation`.
        state.state.connection_id = Uuid::new_v4().to_string();
        state.state.lease_generation = Uuid::new_v4().to_string();
        state.state.title = target.title.clone();
        state.state.terminal_state = None;
        state.state.terminal_reason = None;
        state.state.exit_code = None;
        state.state.started_at = Utc::now().to_rfc3339();
        launch
    }

    /// Settle everything the launch's own session held, then register the new
    /// run. The launch's session ends here: its run is over and its claim is
    /// released, but its state file stays with a pointer to the adopted session
    /// for the tools that still carry its id.
    fn finish_adoption(
        &self,
        extension_connection: &str,
        launch: OmpHelmStateFile,
        adoption: Adoption,
    ) -> Result<()> {
        let adopted = self.current_state();
        self.send_extension_frame(
            extension_connection,
            json!({"kind": "extension_generation", "connection_id": adopted.connection_id, "lease_generation": adopted.lease_generation}),
        );
        let dir = self
            .state_path()
            .parent()
            .context("OMP state has no parent")?
            .to_path_buf();
        *self.adopted_lock.lock() = Some(adoption.lock);
        drop(self.take_launch_registration_retry());

        let mut ended = launch;
        ended.status = "stopped".into();
        ended.ready = false;
        ended.pending_transition = false;
        ended.phase = "idle".into();
        ended.terminal_state = Some("session_ended".into());
        ended.terminal_reason = Some(ADOPTED_TERMINAL_REASON.into());
        ended.superseded_by_session_id = Some(adopted.session_id.clone());
        ended.updated_at = Utc::now().to_rfc3339();
        write_json_private(&dir.join(format!("{}.json", ended.session_id)), &ended)?;
        if let Err(error) = crate::managed_source_claim::release(&ended.session_id) {
            tracing::warn!(
                session_id = %ended.session_id,
                error = %format!("{error:#}"),
                "releasing the adopting launch's source claim failed"
            );
        }

        let Some(context) = self.adoption.lock().clone() else {
            return Ok(());
        };
        let runtime_key = format!("omp:{}", ended.session_id);
        let event = ManagedTerminalEvent {
            runtime_key: &runtime_key,
            session_id: &ended.session_id,
            run_id: &ended.run_id,
            provider: "omp",
            managed_transport: OMP_HELM_TRANSPORT,
            provider_session_id: (!ended.native_session_id.is_empty())
                .then_some(ended.native_session_id.as_str()),
            device_id: Some(&context.machine_name),
            source: "omp_helm_launcher",
            dedupe_prefix: "omp-helm-terminal",
            terminal_state: "session_ended",
            terminal_reason: ADOPTED_TERMINAL_REASON,
            exit_code: None,
        }
        .to_json();
        match crate::managed_terminal::enqueue(
            &home_state()?.join("agent/runtime-events-outbox"),
            &event,
        ) {
            Ok(()) => match self
                .status
                .remove_slot_if_run(&ended.session_id, &ended.run_id)
            {
                Ok(true) => {}
                Ok(false) => tracing::debug!(
                    session_id = %ended.session_id,
                    run_id = %ended.run_id,
                    "adopted OMP run no longer owns the status slot"
                ),
                Err(error) => tracing::warn!(
                    session_id = %ended.session_id,
                    run_id = %ended.run_id,
                    "status slot retirement failed for adopted-from run: {error}"
                ),
            },
            Err(error) => tracing::warn!(
                session_id = %ended.session_id,
                "terminal record enqueue failed for adopted-from session: {error}"
            ),
        }
        (context.register)(launch_registration(
            Path::new(&adopted.cwd),
            &context.machine_name,
            &adopted.session_id,
            &adopted.run_id,
            &adopted.connection_id,
            &adopted.lease_generation,
            &adopted.native_session_id,
            json!({"session_dir": adopted.session_dir, "session_file": adopted.session_file, "profile": adopted.profile, "model": adopted.model, "native_session_id": adopted.native_session_id}),
            Some(&adoption.resume_attempt_id),
        ));
        tracing::info!(
            session_id = %adopted.session_id,
            "OMP resumed managed session; this terminal is now its run"
        );
        Ok(())
    }

    fn mark_degraded(&self, error: &anyhow::Error) {
        let mut state = self.shared.lock();
        if state.state.status == "stopped" || state.state.terminal_state.is_some() {
            return;
        }
        state.state.ready = false;
        state.state.status = "degraded".into();
        state.state.terminal_reason = Some(error.to_string());
        state.state.updated_at = Utc::now().to_rfc3339();
        drop(state);
        let _ = self.persist_state();
    }

    fn handle_extension_frame(&self, connection_id: &str, frame: Value) {
        let kind = frame
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // `extension_identity_matches` reads an empty stored identity as a
        // match, which is right while a session is starting and wrong for the
        // rest of a session whose first bind failed: every later activity frame
        // is accepted against the identity the launcher never wrote, so nothing
        // retried, discovery could not bind the transcript, and the initial
        // prompt was never granted. Ask separately — throttled, and only for
        // frames that carry the base authority — while leaving the frames that
        // do not publish provider activity (`initial_prompt_request`,
        // `command_result`, `title_change`, transition frames) untouched.
        let identity_drift =
            is_activity_frame_kind(kind) && !self.extension_identity_matches(&frame);
        let base_authority = self.extension_base_authority_matches(connection_id, &frame);
        // Eligibility is decided before the window is armed: a frame that cannot
        // bind (pending transition, stopped, terminal-timeout reason, or no
        // identity to bind) must not postpone the retry a later valid frame
        // deserves.
        let binding_allowed =
            base_authority && self.identity_binding_allowed(connection_id, &frame);
        let uncommitted_identity = is_activity_frame_kind(kind)
            && binding_allowed
            && self.uncommitted_identity_needs_reconcile(&frame);
        if uncommitted_identity {
            if let Err(error) =
                self.update_identity(connection_id, &frame, false, BindingAttempt::Reconcile)
            {
                if self.identity_failure_is_current(connection_id, &frame, false) {
                    self.mark_degraded(&error);
                }
                tracing::warn!("OMP activity identity binding failed: {error:#}");
                return;
            }
        }
        if !self.extension_authority_matches(connection_id, &frame) {
            if !identity_drift || !self.identity_binding_allowed(connection_id, &frame) {
                return;
            }
            if let Err(error) =
                self.update_identity(connection_id, &frame, false, BindingAttempt::Reconcile)
            {
                tracing::warn!("OMP activity identity binding failed: {error:#}");
                return;
            }
            // The binding performs its own connection/lease checks. Recheck
            // the full frame authority before publishing activity in case the
            // extension was replaced while SQLite/header I/O was in flight.
            if !self.extension_authority_matches(connection_id, &frame) {
                return;
            }
        }
        // Nothing publishes provider activity for a session whose native
        // identity was never committed. `extension_identity_matches` reads an
        // empty stored identity as a match, so without this guard an unbound
        // session looks healthy while its transcript cannot be bound at all —
        // and an activity frame that was just refused a bind (pending
        // transition, stopped, terminal-timeout reason) would still publish.
        if is_activity_frame_kind(kind) && !self.has_committed_identity() {
            return;
        }
        if matches!(
            kind,
            "agent_start"
                | "agent_end"
                | "activity"
                | "tool_execution_start"
                | "tool_execution_update"
                | "tool_execution_end"
                | "message_end"
                | "extension_keepalive"
        ) {
            self.publish_background_snapshot(&frame);
        }
        if is_activity_frame_kind(kind) && kind != "agent_start" {
            self.reconcile_turn_generation(&frame);
        }
        if is_activity_frame_kind(kind)
            && !matches!(kind, "agent_start" | "extension_keepalive")
            && self.terminal_turn_is_latched()
        {
            return;
        }
        if matches!(kind, "session_before_switch" | "session_before_branch") {
            let mut state = self.shared.lock();
            fail_pending_locked(&mut state, "OMP native session replacement started");
            state.state.ready = false;
            state.state.pending_transition = true;
            state.state.lease_generation = Uuid::new_v4().to_string();
            state.state.status = "switching".into();
            state.state.updated_at = Utc::now().to_rfc3339();
            let generation = state.state.lease_generation.clone();
            let connection = state.state.connection_id.clone();
            drop(state);
            let _ = self.persist_state();
            self.send_extension_frame(
                connection_id,
                json!({"kind": "extension_generation", "connection_id": connection, "lease_generation": generation.clone()}),
            );
            self.schedule_transition_reconcile(connection_id.to_string(), generation);
            return;
        }
        match kind {
            "session_start" | "session_reconnect" => {
                if let Err(error) =
                    self.update_identity(connection_id, &frame, false, BindingAttempt::Launch)
                {
                    if self.identity_failure_is_current(connection_id, &frame, false) {
                        self.mark_degraded(&error);
                    }
                    tracing::warn!("OMP native identity binding failed: {error:#}");
                } else if kind == "session_reconnect" {
                    self.reconcile_turn_generation(&frame);
                    self.reconcile_terminal_snapshot(&frame);
                    if let Some(provider_idle) = frame
                        .get("event")
                        .and_then(|event| event.get("provider_idle"))
                        .and_then(Value::as_bool)
                    {
                        self.record_reconnect(provider_idle);
                    }
                }
            }
            "initial_prompt_request" => {
                let granted = {
                    let mut state = self.shared.lock();
                    if !state.state.ready
                        || state.state.native_session_id.is_empty()
                        || state.state.session_file.is_empty()
                        || state.state.initial_prompt_delivered
                    {
                        false
                    } else {
                        state.state.initial_prompt_delivered = true;
                        state.state.updated_at = Utc::now().to_rfc3339();
                        true
                    }
                };
                let _ = self.persist_state();
                self.send_extension_frame(
                    connection_id,
                    json!({"kind": "initial_prompt_grant", "granted": granted}),
                );
            }
            "session_switch" | "session_branch" => {
                let replacement = self.current_state().pending_transition;
                if let Err(error) =
                    self.update_identity(connection_id, &frame, replacement, BindingAttempt::Launch)
                {
                    if self.identity_failure_is_current(connection_id, &frame, replacement) {
                        self.mark_degraded(&error);
                    }
                    tracing::warn!("OMP native replacement binding failed: {error:#}");
                }
            }
            "session_transition_cancelled" => {
                let mut state = self.shared.lock();
                if state.extension_connection_id.as_deref() != Some(connection_id)
                    || frame.get("lease_generation").and_then(Value::as_str)
                        != Some(state.state.lease_generation.as_str())
                    || !state.state.pending_transition
                {
                    return;
                }
                if state.state.status == "stopped" || state.state.terminal_state.is_some() {
                    return;
                }
                fail_pending_locked(&mut state, "OMP native session transition cancelled");
                state.state.pending_transition = false;
                state.state.ready = true;
                state.state.status = "ready".into();
                state.state.terminal_reason = None;
                // A cancelled transition is a fresh authority moment: whatever
                // window an earlier frame armed must not outlive it.
                state.identity_retry_after = None;
                state.state.updated_at = Utc::now().to_rfc3339();
                let generation = state.state.lease_generation.clone();
                let connection = state.state.connection_id.clone();
                drop(state);
                let _ = self.persist_state();
                self.send_extension_frame(
                    connection_id,
                    json!({"kind": "extension_generation", "connection_id": connection, "lease_generation": generation}),
                );
            }
            "extension_keepalive" => {
                self.reconcile_terminal_snapshot(&frame);
                if let Some(provider_idle) = frame.get("provider_idle").and_then(Value::as_bool) {
                    self.record_keepalive(provider_idle);
                }
            }
            "command_result" => {
                if let Some(request_id) = frame.get("request_id").and_then(Value::as_str) {
                    if let Some(sender) = self.shared.lock().pending.remove(request_id) {
                        let _ = sender.send(frame);
                    }
                }
            }
            "title_change" => self.publish_title(
                frame
                    .get("event")
                    .and_then(|value| value.get("title"))
                    .and_then(Value::as_str),
            ),
            "activity"
            | "agent_start"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end"
            | "message_start"
            | "message_end"
            | "message_update" => self.record_activity(kind, &frame),
            "agent_end" => {
                // OMP's session event is the authoritative distinction between
                // an intermediate agent loop and a terminal settle. `session_stop`
                // can occur while the session is being torn down or replaced; it
                // must never manufacture an idle observation.
                if is_terminal_agent_end(frame.get("event")) {
                    self.maybe_report_provider_failure(frame.get("event"));
                }
                self.record_activity(kind, &frame)
            }
            // Not activity of its own: the next statement of the phase carries it.
            "auto_retry_start" => self.record_retry(&frame),
            "auto_retry_end" => {
                self.record_retry(&frame);
                if frame
                    .get("event")
                    .and_then(|e| e.get("success"))
                    .and_then(Value::as_bool)
                    == Some(false)
                {
                    self.maybe_report_provider_failure(frame.get("event"));
                }
            }
            "session_shutdown" => self.disconnect_extension(connection_id),
            "initial_prompt_failed" => {
                // The launcher path has no tracing subscriber, so this has to be
                // eprintln to reach the terminal running the session. A prompt
                // that never arrived used to look exactly like one that did.
                let message = frame
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                tracing::warn!("OMP initial prompt was not delivered: {message}");
            }
            _ => {}
        }
    }

    /// State a retry as soon as OMP schedules it, so the failed attempt reads as
    /// being retried while the session waits out the delay.
    fn record_retry(&self, frame: &Value) {
        let Some(event) = frame.get("event") else {
            return;
        };
        let (current, live_work) = {
            let mut shared = self.shared.lock();
            if shared.state.status == "stopped"
                || shared.state.terminal_state.is_some()
                || !shared.live.observe(event)
            {
                return;
            }
            shared.state.updated_at = Utc::now().to_rfc3339();
            (shared.state.clone(), shared.live.snapshot())
        };
        self.status.set_live_work(&current.run_id, live_work);
        self.publish_phase_snapshot(&current, &current.phase, current.tool_name.as_deref());
    }

    fn maybe_report_provider_failure(&self, event: Option<&Value>) {
        let Some(event) = event else {
            return;
        };
        let stop_reason = event
            .get("stopReason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let final_error = event
            .get("finalError")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let error_message = event
            .get("errorMessage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if stop_reason == Some("aborted") && final_error.is_none() {
            return;
        }
        let is_error = stop_reason == Some("error")
            || final_error.is_some()
            || (stop_reason != Some("aborted") && error_message.is_some());
        if !is_error {
            return;
        }
        let error_text = final_error
            .or(error_message)
            .unwrap_or("OMP request failed");
        let status_code = event.get("errorStatus").and_then(Value::as_u64);
        let error_id = event.get("errorId").and_then(Value::as_u64);
        let native_provider = event
            .get("native_provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut failure = json!({
            "error": crate::pipeline::parser::bounded_text(error_text, 500),
            "error_type": "provider_error",
            "provider": "omp",
            "terminal": true,
            "source": "hook",
        });
        if let Some(code) = status_code {
            failure["status_code"] = json!(code);
        }
        if let Some(id) = error_id {
            failure["error_id"] = json!(id);
            // OMP Cursor UsageLimit errorId = 659456
            if id == 659_456 {
                failure["failure_class"] = json!("quota");
            }
        }
        if let Some(native) = native_provider {
            failure["native_provider"] = json!(native);
        }

        let (session_id, run_id, native_session_id) = {
            let state = self.shared.lock();
            (
                state.state.session_id.clone(),
                state.state.run_id.clone(),
                state.state.native_session_id.clone(),
            )
        };
        let Ok(home) = crate::config::get_longhouse_home() else {
            return;
        };
        let mut presence = json!({
            "session_id": session_id,
            "run_id": run_id,
            "provider": "omp",
            "state": "idle",
            "occurred_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "control_path": "managed",
            "provider_failure": failure,
        });
        if !native_session_id.is_empty() {
            presence["provider_session_id"] = json!(native_session_id);
        }
        if let Err(err) = crate::hook_outbox::enqueue_presence(&home, &presence) {
            tracing::warn!(%err, "failed to enqueue OMP provider_failure presence");
        }
    }

    fn schedule_transition_reconcile(&self, connection_id: String, lease_generation: String) {
        let server = self.clone();
        thread::spawn(move || {
            thread::sleep(TRANSITION_RECONCILE_GRACE);
            server.reconcile_transition_timeout(&connection_id, &lease_generation);
        });
    }

    fn reconcile_transition_timeout(&self, connection_id: &str, lease_generation: &str) {
        let (connection, generation) = {
            let mut state = self.shared.lock();
            if state.extension_connection_id.as_deref() != Some(connection_id)
                || !state.state.pending_transition
                || state.state.lease_generation != lease_generation
            {
                return;
            }

            // An ambiguous transition must not restore control for either source.
            // Revoke the transition lease so a late native event cannot bind.
            fail_pending_locked(&mut state, "OMP native session transition timed out");
            state.state.pending_transition = false;
            state.state.ready = false;
            state.state.status = "degraded".into();
            state.state.terminal_reason = Some("native_session_transition_not_committed".into());
            state.state.lease_generation = Uuid::new_v4().to_string();
            state.state.updated_at = Utc::now().to_rfc3339();
            let connection = state.state.connection_id.clone();
            let generation = state.state.lease_generation.clone();
            drop(state);
            let _ = self.persist_state();
            (connection, generation)
        };
        self.send_extension_frame(
            connection_id,
            json!({"kind": "extension_generation", "connection_id": connection, "lease_generation": generation}),
        );
    }

    fn append_live_text(target: &mut String, delta: &str) {
        crate::status_slot::append_live_text(target, delta);
    }

    fn record_activity(&self, kind: &str, frame: &Value) {
        let event = frame.get("event");
        let phase = match kind {
            "agent_end" => {
                if is_terminal_agent_end(event) {
                    "idle"
                } else {
                    "running"
                }
            }
            "agent_start"
            | "activity"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end" => "running",
            "message_start" | "message_end" | "message_update" => "thinking",
            _ => return,
        };
        let tool = event
            .and_then(|value| value.get("toolName"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let turn_completed = kind == "agent_end" && is_terminal_agent_end(event);
        let live_delta = (kind == "message_update")
            .then(|| omp_live_text_delta(event).map(str::to_string))
            .flatten();
        let _persist_lock = self.persist_lock.lock();
        let mut state = self.shared.lock();
        if state.state.status == "stopped" || state.state.terminal_state.is_some() {
            return;
        }
        // A terminal agent_end is the settled boundary for this turn. OMP can
        // emit delayed activity/tool/message frames while the TUI is draining;
        // reject them before touching live-message state, persistence, or
        // publication. The next agent_start re-opens the latch below.
        if state.state.agent_end_is_terminal == Some(true) && kind != "agent_start" {
            return;
        }
        if kind == "agent_start" {
            if let Some(generation) = frame.get("turn_generation").and_then(Value::as_u64) {
                if generation <= state.observed_turn_generation {
                    return;
                }
                state.observed_turn_generation = generation;
            }
            Self::start_new_turn_locked(&mut state);
            self.status.clear_preview();
        } else if kind == "message_start" {
            state.live_message_seq = state.live_message_seq.saturating_add(1);
            state.state.live_message_seq = state.live_message_seq;
            state.live_assistant_text.clear();
            state.live_text_seq = 0;
        } else if kind == "agent_end" {
            let is_terminal = turn_completed;
            state.state.agent_end_observed = true;
            state.state.agent_end_is_terminal = Some(is_terminal);
            state.state.agent_end_is_terminal_present =
                event.and_then(|value| value.get("isTerminal")).is_some();
            state.state.agent_end_will_continue = event
                .and_then(|value| value.get("willContinue"))
                .and_then(Value::as_bool);
            state.state.agent_end_will_continue_present =
                event.and_then(|value| value.get("willContinue")).is_some();
        }
        if let Some(event) = event {
            state.live.observe(event);
        }
        let live_work = state.live.snapshot();
        if let Some(delta) = live_delta.as_deref() {
            Self::append_live_text(&mut state.live_assistant_text, delta);
            state.live_text_seq = state.live_text_seq.saturating_add(1);
        } else if turn_completed && !state.live_assistant_text.is_empty() {
            state.live_text_seq = state.live_text_seq.saturating_add(1);
        }
        state.state.phase = phase.into();
        state.state.tool_name = tool.clone();
        state.state.updated_at = Utc::now().to_rfc3339();
        let current = state.state.clone();
        let live_text = state.live_assistant_text.clone();
        let live_text_seq = state.live_text_seq;
        let live_turn_seq = state.live_turn_seq;
        let live_message_seq = state.live_message_seq;
        let turn_id = live_turn_id(&current.run_id, live_turn_seq, live_message_seq);
        let publish_live = live_delta.is_some() || (turn_completed && !live_text.is_empty());
        if let Err(error) = write_json_private(&self.state_path(), &current) {
            tracing::warn!(
                session_id = %current.session_id,
                "OMP Helm state persistence failed: {error}"
            );
        }
        drop(state);
        drop(_persist_lock);
        self.status.set_live_work(&current.run_id, live_work);
        // The local phase ledger is written by the daemon from this session's
        // status slot. A callback that wrote its own file per frame is exactly
        // the cost this lane exists to remove.
        self.publish_phase_snapshot(&current, phase, tool.as_deref());
        if publish_live {
            self.publish_live_text(
                &current,
                &turn_id,
                live_delta.as_deref().unwrap_or_default(),
                &live_text,
                live_text_seq,
                turn_completed,
            );
        }
        self.publish_discrete(kind, event, &current, &turn_id);
        if kind == "agent_start" {
            crate::warp_cli_agent::emit_tty_event(
                "omp",
                "prompt_submit",
                &current.session_id,
                Path::new(&current.cwd),
                None,
            );
        }
        if turn_completed {
            crate::warp_cli_agent::emit_tty_event(
                "omp",
                "stop",
                &current.session_id,
                Path::new(&current.cwd),
                None,
            );
        }
    }

    /// Refresh canonical activity evidence from the extension without
    /// manufacturing a lifecycle event. Keepalive observations are frequent:
    /// they preserve the current phase and refresh the provider's live
    /// observation. A terminal latch settles only on an idle sample.
    /// OMP samples `ctx.isIdle()` on each keepalive. That is new provider
    /// evidence, unlike the daemon's phase-less assertion of machine liveness.
    fn record_keepalive(&self, provider_idle: bool) {
        self.record_keepalive_with_policy(provider_idle);
    }

    /// A reconnect re-samples the provider after the extension may have
    /// crossed a turn boundary while disconnected. Turn-generation
    /// reconciliation happens before this snapshot is recorded.
    fn record_reconnect(&self, provider_idle: bool) {
        self.record_keepalive_with_policy(provider_idle);
    }

    fn record_keepalive_with_policy(&self, provider_idle: bool) {
        let (state, phase, tool) = {
            let _persist_lock = self.persist_lock.lock();
            let mut shared = self.shared.lock();
            if shared.state.status == "stopped" || shared.state.terminal_state.is_some() {
                return;
            }
            let terminal_turn = shared.state.agent_end_is_terminal == Some(true);
            let continuation_turn = shared.state.agent_end_is_terminal == Some(false);
            let settled = terminal_turn && provider_idle;
            shared.state.phase = if settled || (provider_idle && !continuation_turn) {
                "idle".into()
            } else if shared.state.phase == "thinking" {
                "thinking".into()
            } else {
                "running".into()
            };
            shared.state.tool_name = if settled || (provider_idle && !continuation_turn) {
                None
            } else {
                shared.state.tool_name.clone()
            };
            shared.state.updated_at = Utc::now().to_rfc3339();
            let snapshot = shared.state.clone();
            if let Err(error) = write_json_private(&self.state_path(), &snapshot) {
                tracing::warn!(
                    session_id = %snapshot.session_id,
                    "OMP Helm state persistence failed: {error}"
                );
            }
            (
                snapshot,
                shared.state.phase.clone(),
                shared.state.tool_name.clone(),
            )
        };
        let phase = phase.as_str();
        let tool = tool.as_deref();
        self.publish_phase_snapshot(&state, phase, tool);
    }

    fn publish_binding(&self, source: &Path, native_id: &str, replacement: bool) -> Result<()> {
        let state = self.current_state();
        let outbox = crate::config::get_agent_runtime_events_outbox_dir()?;
        crate::outbox::enqueue_runtime_event(
            &outbox,
            &json!({
                "runtime_key": format!("omp:{}", state.session_id), "session_id": state.session_id,
                "provider": "omp", "run_id": state.run_id, "source": OMP_HELM_TRANSPORT,
                "kind": "binding_signal", "occurred_at": Utc::now().to_rfc3339(),
                "dedupe_key": format!("omp-helm:{}:{}:{}", state.session_id, state.run_id, native_id),
                "payload": {"provider_session_id": native_id, "source_path": source, "managed_transport": OMP_HELM_TRANSPORT, "execution_lifetime": "interactive", "conversation_reset": replacement}
            }),
        )?;
        wake_transcript_shipper(&state, source, native_id, "binding");
        Ok(())
    }

    fn publish_title(&self, title: Option<&str>) {
        let Some(title) = title.map(str::trim).filter(|title| !title.is_empty()) else {
            return;
        };
        let state = self.current_state();
        if let Ok(outbox) = crate::config::get_agent_runtime_events_outbox_dir() {
            let _ = crate::outbox::enqueue_runtime_event(
                &outbox,
                &json!({
                    "runtime_key": format!("omp:{}", state.session_id), "session_id": state.session_id,
                    "provider": "omp", "run_id": state.run_id, "source": OMP_HELM_TRANSPORT,
                    "kind": "title_signal", "occurred_at": Utc::now().to_rfc3339(),
                    "dedupe_key": format!("omp-title:{}:{}:{}", state.session_id, state.run_id, title),
                    "payload": {"title": title, "provider_session_id": state.native_session_id}
                }),
            );
        }
        let mut guard = self.shared.lock();
        guard.state.title = Some(title.to_string());
        guard.state.updated_at = Utc::now().to_rfc3339();
        drop(guard);
        let _ = self.persist_state();
    }

    fn publish_background_snapshot(&self, frame: &Value) {
        let Some(event) = frame.get("event") else {
            return;
        };
        if event.get("async_running_complete").and_then(Value::as_bool) != Some(true) {
            return;
        }
        let Some(jobs) = event.get("async_jobs").and_then(Value::as_array) else {
            return;
        };
        let Some(observed_at) = event.get("async_observed_at").and_then(Value::as_str) else {
            return;
        };
        let state = self.current_state();
        if !state.ready || state.pending_transition || state.terminal_state.is_some() {
            return;
        }
        let mut items = Vec::with_capacity(jobs.len());
        let mut recent_items = Vec::new();
        for job in jobs {
            let status = job.get("status").and_then(Value::as_str);
            if job.get("source").and_then(Value::as_str) != Some("async_job_manager") {
                continue;
            }
            let agent_id = job.get("agent_id").and_then(Value::as_str);
            let Some(normalized) = normalize_async_job(
                job.get("type").and_then(Value::as_str),
                agent_id,
                status,
                job.get("queued").and_then(Value::as_bool) == Some(true),
            ) else {
                continue;
            };
            let running = normalized.running;
            let Some(id) = job.get("id").and_then(Value::as_str) else {
                return;
            };
            let kind = normalized.kind;
            let status = normalized.status;
            let registered_at_ms = job
                .get("start_time")
                .and_then(Value::as_i64)
                .filter(|timestamp| chrono::DateTime::from_timestamp_millis(*timestamp).is_some());
            let ended_at_ms = job
                .get("end_time")
                .and_then(Value::as_i64)
                .filter(|timestamp| chrono::DateTime::from_timestamp_millis(*timestamp).is_some());
            let mut native_child_id = None;
            let mut native_child_source_path = None;
            let native_progress = if let Some(agent_id) = agent_id {
                let component = Path::new(agent_id);
                if !agent_id.is_empty()
                    && component.components().count() == 1
                    && !matches!(agent_id, "." | "..")
                    && !agent_id.contains(['/', '\\'])
                {
                    let child_path = Path::new(&state.session_file)
                        .with_extension("")
                        .join(format!("{agent_id}.jsonl"));
                    if let Ok(child) = crate::omp_session::read_session_header(&child_path) {
                        if child.parent_session.as_deref() == Some(state.session_file.as_str()) {
                            native_child_id = Some(child.native_id);
                            native_child_source_path = Some(child_path);
                        }
                    }
                }
                event
                    .get("task_progress")
                    .and_then(Value::as_array)
                    .and_then(|rows| {
                        rows.iter().find(|row| {
                            row.get("agent_id").and_then(Value::as_str) == Some(agent_id)
                                && row
                                    .get("job_id")
                                    .and_then(Value::as_str)
                                    .is_none_or(|job_id| job_id == id)
                        })
                    })
                    .map(NativeProgressObservation::from_value)
            } else {
                None
            };
            let item = BackgroundSnapshotItemObservation {
                id,
                kind,
                status,
                description: job.get("label").and_then(Value::as_str),
                registered_at_ms,
                ended_at_ms,
                native_child_id,
                native_child_source_path,
                native_progress,
            };
            if running {
                items.push(item);
            } else {
                recent_items.push(item);
            }
        }
        if items.len() > 256 || recent_items.len() > 256 {
            return;
        }
        sort_background_snapshot_items(&mut items);
        sort_background_snapshot_items(&mut recent_items);

        let mut coalescer = self.background_snapshot_coalescer.lock();
        if !coalescer.should_publish(&state, &items, &recent_items, Instant::now()) {
            return;
        }

        let mut kinds = serde_json::Map::new();
        for item in &items {
            let count = kinds
                .get(item.kind)
                .and_then(Value::as_u64)
                .unwrap_or_default()
                + 1;
            kinds.insert(item.kind.into(), json!(count));
        }
        let item_values = items
            .iter()
            .map(|item| Self::background_snapshot_item_value(item, observed_at))
            .collect::<Vec<_>>();
        let recent_item_values = recent_items
            .iter()
            .map(|item| Self::background_snapshot_item_value(item, observed_at))
            .collect::<Vec<_>>();
        let snapshot = json!({
            "count": items.len(),
            "kinds": kinds,
            "items": item_values,
            "recent_items": recent_item_values,
            "observed_at": observed_at,
        });
        let event_value = json!({
            "runtime_key": format!("omp:{}", state.session_id),
            "session_id": state.session_id,
            "run_id": state.run_id,
            "provider": "omp",
            "source": "omp_background",
            "kind": "delegation_signal",
            "occurred_at": observed_at,
            "dedupe_key": format!("omp-background:{}:{}:{}", state.run_id, state.lease_generation, observed_at),
            "payload": {
                "delegation": snapshot,
                "provider_session_id": state.native_session_id,
                "connection_id": state.connection_id,
                "lease_generation": state.lease_generation,
            },
        });
        if let Ok(outbox) = crate::config::get_agent_runtime_events_outbox_dir() {
            match crate::outbox::enqueue_runtime_event(&outbox, &event_value) {
                Ok(()) => coalescer.record_success(&state, &items, &recent_items, Instant::now()),
                Err(error) => {
                    tracing::warn!("OMP background observation could not be retained: {error}");
                }
            }
        }
    }

    fn background_snapshot_item_value(
        item: &BackgroundSnapshotItemObservation<'_>,
        observed_at: &str,
    ) -> Value {
        let mut value = json!({
            "id": item.id,
            "kind": item.kind,
            "status": item.status,
            "description": item.description,
        });
        if let Some(timestamp) = item
            .registered_at_ms
            .and_then(chrono::DateTime::from_timestamp_millis)
        {
            value["registered_at"] = json!(timestamp.to_rfc3339());
        }
        if let Some(timestamp) = item
            .ended_at_ms
            .and_then(chrono::DateTime::from_timestamp_millis)
        {
            value["ended_at"] = json!(timestamp.to_rfc3339());
        }
        if let (Some(child_id), Some(child_path)) = (
            item.native_child_id.as_deref(),
            item.native_child_source_path.as_ref(),
        ) {
            value["native_child_id"] = json!(child_id);
            value["native_child_source_path"] = json!(child_path);
        }
        if let Some(progress) = item.native_progress {
            let mut native = serde_json::Map::new();
            native.insert("observed_at".into(), json!(observed_at));
            for (field, value) in NATIVE_PROGRESS_FIELDS.iter().zip(progress.output_fields()) {
                if let Some(value) = value {
                    native.insert((*field).into(), value.clone());
                }
            }
            value["native_progress"] = Value::Object(native);
        }
        value
    }
    fn publish_phase_snapshot(&self, state: &OmpHelmStateFile, phase: &str, tool: Option<&str>) {
        self.status.publish(
            crate::status_slot::StatusUpdate::phase(
                &state.session_id,
                &state.run_id,
                &state.updated_at,
                phase,
            )
            .with_tool(tool),
        );
        wake_transcript_shipper(
            state,
            Path::new(&state.session_file),
            &state.native_session_id,
            "phase",
        );
    }
    /// The thinking text and the tool calls the extension reports. Thinking is
    /// cumulative per message and rides the status slot (coalesced, so no more
    /// posts than reply text). A tool call is a discrete event, so each start,
    /// update and end is its own durable event.
    fn publish_discrete(
        &self,
        kind: &str,
        event: Option<&Value>,
        state: &OmpHelmStateFile,
        turn_id: &str,
    ) {
        let provider_session_id =
            (!state.native_session_id.is_empty()).then(|| state.native_session_id.clone());
        if kind == "agent_start" || kind == "message_start" {
            let mut discrete = self.discrete.lock();
            discrete.thinking.clear();
            discrete.thinking_seq = 0;
        }
        if let Some(delta) = omp_thinking_delta(event)
            .filter(|_| !crate::qa_fault::mutant("omp-helm-thinking-forward"))
        {
            let (text, seq) = {
                let mut discrete = self.discrete.lock();
                Self::append_live_text(&mut discrete.thinking, delta);
                discrete.thinking_seq = discrete.thinking_seq.saturating_add(1);
                (discrete.thinking.clone(), discrete.thinking_seq)
            };
            let preview = crate::status_slot::StatusPreview {
                turn_id: format!("{turn_id}:thinking"),
                seq,
                live_text: text,
                progress_kind: "omp_helm_stream".into(),
                provider_session_id,
                kind: if crate::qa_fault::mutant("omp-helm-thinking-as-reply") {
                    None
                } else {
                    Some("thinking".into())
                },
                ..Default::default()
            };
            let (phase, tool) = {
                let shared = self.shared.lock();
                (shared.state.phase.clone(), shared.state.tool_name.clone())
            };
            self.status.publish(
                crate::status_slot::StatusUpdate::phase(
                    &state.session_id,
                    &state.run_id,
                    &state.updated_at,
                    &phase,
                )
                .with_tool(tool.as_deref())
                .with_preview(Some(preview)),
            );
            return;
        }
        if !matches!(
            kind,
            "tool_execution_start" | "tool_execution_update" | "tool_execution_end"
        ) {
            return;
        }
        let Some(event) = event.filter(|_| !crate::qa_fault::mutant("omp-helm-tool-forward"))
        else {
            return;
        };
        let (Some(name), Some(call_id)) = (
            event.get("toolName").and_then(Value::as_str),
            event.get("toolCallId").and_then(Value::as_str),
        ) else {
            return;
        };
        let input = event.get("args").filter(|args| args.is_object()).cloned();
        let output = event
            .get("tool_output")
            .and_then(Value::as_str)
            .and_then(crate::status_slot::bounded_tool_tail);
        let summary = input
            .as_ref()
            .map(|args| crate::status_slot::tool_arguments_summary(name, args))
            .unwrap_or_default();
        let text = output
            .clone()
            .filter(|text| !text.trim().is_empty())
            .or_else(|| (!summary.is_empty()).then_some(summary))
            .unwrap_or_else(|| name.to_string());
        let tool_state = match kind {
            "tool_execution_end" if event.get("isError").and_then(Value::as_bool) == Some(true) => {
                "failed"
            }
            "tool_execution_end" => "completed",
            _ => "running",
        };
        let seq = {
            let mut discrete = self.discrete.lock();
            match discrete.next_tool_seq(kind == "tool_execution_update") {
                Some(seq) => seq,
                None => return,
            }
        };
        let preview = crate::status_slot::StatusPreview {
            turn_id: turn_id.to_string(),
            seq,
            live_text: text,
            turn_completed: tool_state != "running",
            progress_kind: "omp_helm_stream".into(),
            provider_session_id,
            kind: Some(crate::status_slot::tool_preview_kind(name).into()),
            tool_name: Some(name.to_string()),
            tool_call_id: Some(call_id.to_string()),
            tool_input: input,
            tool_output: output,
            tool_state: Some(tool_state.into()),
        };
        let outbox = match crate::config::get_agent_runtime_events_outbox_dir() {
            Ok(outbox) => outbox,
            Err(error) => {
                tracing::warn!("OMP Helm tool preview has no outbox: {error}");
                return;
            }
        };
        if let Err(error) = crate::status_slot::enqueue_preview_event(
            &outbox,
            "omp",
            &state.session_id,
            &state.run_id,
            OMP_HELM_TRANSPORT,
            preview,
        ) {
            tracing::warn!("OMP Helm tool preview not queued: {error}");
        }
    }

    fn publish_live_text(
        &self,
        state: &OmpHelmStateFile,
        turn_id: &str,
        _delta: &str,
        live_text: &str,
        seq: u64,
        turn_completed: bool,
    ) {
        // The preview rides the status slot. `live_text` is cumulative, so the
        // newest value says everything the deltas said, and the delta itself
        // has no reader on the Runtime Host.
        let preview = crate::status_slot::StatusPreview {
            turn_id: turn_id.to_string(),
            seq,
            live_text: live_text.to_string(),
            turn_completed,
            progress_kind: "omp_helm_stream".into(),
            provider_session_id: (!state.native_session_id.is_empty())
                .then(|| state.native_session_id.clone()),
            ..Default::default()
        };
        let (phase, tool) = {
            let shared = self.shared.lock();
            (shared.state.phase.clone(), shared.state.tool_name.clone())
        };
        self.status.publish(
            crate::status_slot::StatusUpdate::phase(
                &state.session_id,
                &state.run_id,
                &state.updated_at,
                &phase,
            )
            .with_tool(tool.as_deref())
            .with_preview(Some(preview)),
        );
        wake_transcript_shipper(
            state,
            Path::new(&state.session_file),
            &state.native_session_id,
            "progress",
        );
    }

    fn handle_remote_command(&self, frame: Value) -> Value {
        let kind = frame
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !matches!(kind.as_str(), "send" | "steer" | "abort" | "terminate") {
            return channel_error("bad_request", "unknown OMP Helm command");
        }
        // The control channel's command id is the durable operation identity.
        // Keep it on the local extension request too: minting a fresh id here
        // makes a retry indistinguishable from a second provider delivery.
        let request_id = frame
            .get("request_id")
            .or_else(|| frame.get("command_id"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let (sender, receiver) = mpsc::channel();
        {
            let mut state = self.shared.lock();
            if !remote_authority_matches_locked(&state, &frame) {
                return channel_error("stale_channel", "OMP Helm channel identity rejected");
            }
            let fault = crate::qa_fault::helm_extension_fault("omp");
            if kind == "abort" && fault == Some(crate::qa_fault::HelmExtensionFault::AbortNoop) {
                crate::qa_fault::record_fired_named(
                    "omp_abort_noop",
                    &state.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "active"});
            }
            if kind == "send" && fault == Some(crate::qa_fault::HelmExtensionFault::SendNoop) {
                crate::qa_fault::record_fired_named(
                    "omp_send_noop",
                    &state.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "active"});
            }
            if kind == "terminate"
                && fault == Some(crate::qa_fault::HelmExtensionFault::TerminateNoop)
            {
                crate::qa_fault::record_fired_named(
                    "omp_terminate_noop",
                    &state.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "ended"});
            }
            let Some(extension) = state.extension_sender.clone() else {
                return channel_error(
                    "session_not_attached",
                    "OMP extension channel is not connected",
                );
            };
            if state.pending.len() >= MAX_PENDING_COMMANDS {
                return channel_error("command_busy", "OMP Helm command queue is full");
            }
            state.pending.insert(request_id.clone(), sender);
            let mut command = frame;
            command["request_id"] = json!(request_id);
            if kind == "steer"
                && fault == Some(crate::qa_fault::HelmExtensionFault::SteerAsFollowUp)
            {
                crate::qa_fault::record_fired_named(
                    "omp_steer_as_follow_up",
                    &state.state.session_id,
                    json!({"forwarded_kind": "send"}),
                );
                command["kind"] = json!("send");
            }
            command["connection_id"] = json!(state.state.connection_id);
            command["lease_generation"] = json!(state.state.lease_generation);
            command["native_session_id"] = json!(state.state.native_session_id);
            command["session_file"] = json!(state.state.session_file);
            command["auth_token"] = json!(state.state.channel_token);
            command["session_id"] = json!(state.state.session_id);
            if kind == "terminate" {
                // The request already passed the authenticated ownership check.
                // Arm local group ownership before asking native OMP to drain so
                // a lost acknowledgement cannot leave the provider unowned.
                self.terminate_requested.store(true, Ordering::Release);
                state.pending_terminate = Some(request_id.clone());
            }
            if extension.send(command).is_err() {
                state.pending.remove(&request_id);
                return channel_error("session_not_attached", "OMP extension channel is closed");
            }
        }
        match receiver.recv_timeout(COMMAND_TIMEOUT) {
            Ok(response) => response,
            Err(_) => {
                self.shared.lock().pending.remove(&request_id);
                channel_error(
                    "command_indeterminate",
                    "OMP extension did not acknowledge the command; delivery outcome is unknown",
                )
            }
        }
    }

    fn mark_stopped(&self, exit_code: Option<i32>, reason: &str) -> Result<()> {
        let _persist_lock = self.persist_lock.lock();
        let mut state = self.shared.lock();
        state.state.status = "stopped".into();
        state.state.ready = false;
        state.state.phase = "idle".into();
        state.state.terminal_state = Some(
            exit_code
                .map(terminal_state_for_exit)
                .unwrap_or("process_gone")
                .into(),
        );
        state.state.terminal_reason = Some(reason.into());
        state.state.exit_code = exit_code;
        state.state.updated_at = Utc::now().to_rfc3339();
        let snapshot = state.state.clone();
        drop(state);
        // The claim is a lease over the transcript path. Releasing it on exit
        // lets the daemon retire the binding on its next pass instead of waiting
        // out the claim's expiry, and keeps a finished session from holding a
        // path that a later launch may want.
        if let Err(error) = crate::managed_source_claim::release(&snapshot.session_id) {
            tracing::warn!(
                session_id = %snapshot.session_id,
                error = %format!("{error:#}"),
                "releasing the OMP source claim failed"
            );
        }
        write_json_private(&self.state_path(), &snapshot)
    }
    /// Give up control of a provider whose Longhouse extension never checked
    /// in. OMP keeps running as the user's own process: the launch's claim on
    /// a transcript is released and the state file says the run is over, so
    /// the daemon stops holding OMP's sessions for this launch and records
    /// the transcript as an observed (Shadow) session instead. The control
    /// socket closes so an extension that loads later cannot bind a launch
    /// the Runtime Host already settled as aborted.
    fn abandon_control(&self) {
        {
            let _persist_lock = self.persist_lock.lock();
            let mut state = self.shared.lock();
            state.state.status = "stopped".into();
            state.state.ready = false;
            state.state.phase = "idle".into();
            state.state.terminal_state = Some("launch_aborted".into());
            state.state.terminal_reason = Some(EXTENSION_NOT_LOADED.into());
            state.state.updated_at = Utc::now().to_rfc3339();
            let snapshot = state.state.clone();
            drop(state);
            if let Err(error) = write_json_private(&self.state_path(), &snapshot) {
                tracing::warn!(error = %format!("{error:#}"), "recording the abandoned OMP launch failed");
            }
            if let Err(error) = crate::managed_source_claim::release(&snapshot.session_id) {
                tracing::warn!(error = %format!("{error:#}"), "releasing the OMP source claim failed");
            }
            self.status
                .retire_run(&snapshot.session_id, &snapshot.run_id);
        }
        self.shutdown();
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let socket = {
            let mut state = self.shared.lock();
            settle_pending_terminate_locked(&mut state);
            fail_pending_locked(&mut state, "OMP Helm server is shutting down");
            state.extension_sender = None;
            state.extension_connection_id = None;
            state.extension_socket.take()
        };
        if let Some(socket) = socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        let _ = std::os::unix::net::UnixStream::connect(&self.socket_path);
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_dir(&self.socket_dir);
    }

    fn current_state(&self) -> OmpHelmStateFile {
        self.shared.lock().state.clone()
    }
}

fn extension_base_authority_matches_locked(
    state: &SharedState,
    connection_id: &str,
    frame: &Value,
) -> bool {
    state.extension_connection_id.as_deref() == Some(connection_id)
        && frame.get("auth_token").and_then(Value::as_str)
            == Some(state.state.channel_token.as_str())
        && frame_names_this_launch_locked(state, frame)
        && frame.get("connection_id").and_then(Value::as_str)
            == Some(state.state.connection_id.as_str())
        && frame.get("lease_generation").and_then(Value::as_str)
            == Some(state.state.lease_generation.as_str())
}

/// The extension reads its session id from the environment once, so after this
/// launch adopts another session it keeps sending the launch's original id.
/// Either names this launch; the channel token, connection and lease generation
/// carry the authority.
fn frame_names_this_launch_locked(state: &SharedState, frame: &Value) -> bool {
    let Some(named) = frame.get("session_id").and_then(Value::as_str) else {
        return false;
    };
    named == state.state.session_id || state.state.adopted_from_session_id.as_deref() == Some(named)
}

fn extension_identity_matches_locked(state: &SharedState, frame: &Value) -> bool {
    state.state.native_session_id.is_empty()
        || (frame.get("native_session_id").and_then(Value::as_str)
            == Some(state.state.native_session_id.as_str())
            && frame.get("session_file").and_then(Value::as_str)
                == Some(state.state.session_file.as_str()))
}

fn is_activity_frame_kind(kind: &str) -> bool {
    matches!(
        kind,
        "activity"
            | "extension_keepalive"
            | "agent_start"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end"
            | "message_start"
            | "message_end"
            | "message_update"
            | "agent_end"
    )
}

/// How hard one native-identity binding attempt tries before it reports failure.
#[derive(Clone, Copy)]
enum BindingAttempt {
    /// A launch-critical bind: the session is unusable until it lands, so it
    /// gets the full retry budget even at the cost of a blocked reader.
    Launch,
    /// A repair on an otherwise working channel: one short attempt, repeated on
    /// the reconciliation cadence instead of held open.
    Reconcile,
}

/// Whether an activity frame must retry a native-identity binding that never
/// succeeded.
///
/// `extension_identity_matches_locked` answers "no drift" for an empty stored
/// identity, which is right while a session is starting and wrong for the rest
/// of a session whose first binding failed. This is the decision that makes
/// that failure recoverable; `retry_after` bounds how often the attempt may
/// hold the activity channel.
fn should_reconcile_uncommitted_identity(
    stored_identity: &str,
    frame: &Value,
    retry_after: Option<Instant>,
    now: Instant,
) -> bool {
    stored_identity.is_empty()
        && has_native_session_identity(frame)
        && retry_after.is_none_or(|deadline| deadline <= now)
}

fn has_native_session_identity(frame: &Value) -> bool {
    frame
        .get("native_session_id")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        && frame
            .get("session_file")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.trim().is_empty())
}

fn remote_authority_matches_locked(state: &SharedState, frame: &Value) -> bool {
    state.state.ready
        && state.extension_sender.is_some()
        && frame.get("auth_token").and_then(Value::as_str)
            == Some(state.state.channel_token.as_str())
        && frame.get("session_id").and_then(Value::as_str) == Some(state.state.session_id.as_str())
        && frame.get("native_session_id").and_then(Value::as_str)
            == Some(state.state.native_session_id.as_str())
        && frame.get("connection_id").and_then(Value::as_str)
            == Some(state.state.connection_id.as_str())
        && frame.get("lease_generation").and_then(Value::as_str)
            == Some(state.state.lease_generation.as_str())
}

fn identity_commit_authority_matches_locked(
    state: &SharedState,
    connection_id: &str,
    expected_generation: &str,
    expected_pending: bool,
) -> Result<()> {
    anyhow::ensure!(
        state.extension_connection_id.as_deref() == Some(connection_id),
        "OMP extension connection was replaced during identity binding"
    );
    anyhow::ensure!(
        state.state.lease_generation == expected_generation,
        "OMP extension lease generation was replaced during identity binding"
    );
    anyhow::ensure!(
        state.state.pending_transition == expected_pending,
        "OMP native session transition changed during identity binding"
    );
    anyhow::ensure!(
        state.state.status != "stopped" && state.state.terminal_state.is_none(),
        "OMP execution stopped during identity binding"
    );
    Ok(())
}

fn omp_live_text_delta(event: Option<&Value>) -> Option<&str> {
    let event = event?;
    if event.get("message_event_type").and_then(Value::as_str) != Some("text_delta") {
        return None;
    }
    event
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
}

fn omp_thinking_delta(event: Option<&Value>) -> Option<&str> {
    let event = event?;
    if event.get("message_event_type").and_then(Value::as_str) != Some("thinking_delta") {
        return None;
    }
    event
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
}

fn live_turn_id(run_id: &str, turn_seq: u64, message_seq: u64) -> String {
    format!("{run_id}:{turn_seq}:{message_seq}")
}

fn is_terminal_agent_end(event: Option<&Value>) -> bool {
    event.is_none_or(crate::omp_live::agent_end_is_terminal)
}

fn settle_pending_terminate_locked(state: &mut SharedState) {
    let Some(request_id) = state.pending_terminate.take() else {
        return;
    };
    if let Some(sender) = state.pending.remove(&request_id) {
        let _ = sender.send(json!({
            "kind": "command_result",
            "request_id": request_id,
            "ok": true,
            "status": "stopped",
            "native_session_id": state.state.native_session_id,
        }));
    }
}

fn fail_pending_locked(state: &mut SharedState, message: &str) {
    // Every pending request was already handed to the extension. A channel
    // replacement therefore cannot prove non-delivery; report an indeterminate
    // outcome so the durable receipt remains reconcilable instead of becoming
    // a false terminal failure (or being replayed as a duplicate).
    for (_, sender) in std::mem::take(&mut state.pending) {
        let _ = sender.send(channel_error("command_indeterminate", message));
    }
}

fn channel_error(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

fn read_frame(reader: &mut BufReader<std::os::unix::net::UnixStream>) -> Result<Option<Value>> {
    let mut bytes = Vec::new();
    let mut one = [0_u8; 1];
    loop {
        let count = reader.read(&mut one)?;
        if count == 0 {
            return Ok(if bytes.is_empty() {
                None
            } else {
                Some(serde_json::from_slice(&bytes)?)
            });
        }
        if one[0] == b'\n' {
            if bytes.is_empty() {
                continue;
            }
            return Ok(Some(serde_json::from_slice(&bytes)?));
        }
        bytes.push(one[0]);
        if bytes.len() > MAX_FRAME_BYTES {
            anyhow::bail!("OMP Helm frame exceeds limit");
        }
    }
}

fn write_extension_frames(
    mut writer: std::os::unix::net::UnixStream,
    receiver: mpsc::Receiver<Value>,
) {
    for frame in receiver {
        let result = writer
            .write_all(format!("{}\n", frame).as_bytes())
            .and_then(|_| writer.flush());
        if result.is_err() {
            // `writer` is a clone of the reader's socket. `break` alone only
            // drops this clone and leaves the reader blocked indefinitely.
            let _ = writer.shutdown(Shutdown::Both);
            break;
        }
    }
}

fn home_state() -> Result<PathBuf> {
    crate::config::get_longhouse_home()
}
fn state_dir() -> Result<PathBuf> {
    Ok(home_state()?.join(STATE_DIR_NAME))
}
fn socket_path(session_id: &str) -> Result<(PathBuf, PathBuf)> {
    let suffix = session_id.split('-').next().unwrap_or("session");
    #[cfg(unix)]
    let user_id = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let user_id = 0;
    #[cfg(unix)]
    let temp_root = PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let temp_root = std::env::temp_dir();
    let directory = temp_root.join(format!(
        "longhouse-omp-{}-{suffix}-{}",
        user_id,
        Uuid::new_v4().simple()
    ));
    Ok((directory.join("channel.sock"), directory))
}

fn launch_lock(session_id: &str) -> Result<File> {
    launch_lock_in(&state_dir()?, session_id)
}

fn launch_lock_in(state_root: &Path, session_id: &str) -> Result<File> {
    let path = state_root.join(format!("{session_id}.lock"));
    fs::create_dir_all(path.parent().context("OMP Helm lock has no parent")?)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("OMP Helm session {session_id} is already attached or resuming");
        }
    }
    Ok(file)
}

/// The most recent managed OMP session, other than `own_session`, whose launch
/// bound `native_id`. A launch that already handed its session on is skipped:
/// its native identity is its own abandoned file, never the one it adopted.
fn owner_of_native_session(
    state_root: &Path,
    own_session: &str,
    native_id: &str,
) -> Option<OmpHelmStateFile> {
    fs::read_dir(state_root)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|value| value.to_str()) == Some("json"))
        .filter_map(|entry| fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<OmpHelmStateFile>(&bytes).ok())
        .filter(|state| {
            state.provider == "omp"
                && state.session_id != own_session
                && state.native_session_id == native_id
                && state.superseded_by_session_id.is_none()
        })
        .max_by(|left, right| left.updated_at.cmp(&right.updated_at))
}

fn process_start_time(pid: Option<u32>) -> Option<String> {
    crate::turn_claims::process_start_time_for_pid(pid)
}

pub fn resolve_binary(explicit: Option<String>) -> Result<String> {
    let candidate = explicit
        .or_else(|| std::env::var("LONGHOUSE_OMP_BIN").ok())
        .unwrap_or_else(|| "omp".into());
    let path = PathBuf::from(&candidate);
    if path.components().count() > 1 {
        return path
            .is_file()
            .then(|| path.display().to_string())
            .context("--omp-bin is not a file");
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let found = directory.join(&candidate);
        if found.is_file() {
            return Ok(found.display().to_string());
        }
    }

    anyhow::bail!("OMP executable not found. Install stock `omp` or set --omp-bin.")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinaryFileStamp {
    len: u64,
    modified_secs: i64,
    modified_nanos: u32,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn binary_file_stamp(metadata: &fs::Metadata) -> Option<BinaryFileStamp> {
    let modified = metadata.modified().ok()?;
    let (modified_secs, modified_nanos) = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(dur) => (dur.as_secs() as i64, dur.subsec_nanos()),
        Err(err) => {
            let dur = err.duration();
            (-(dur.as_secs() as i64), dur.subsec_nanos())
        }
    };
    #[cfg(unix)]
    let (dev, ino, ctime, ctime_nsec) = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    Some(BinaryFileStamp {
        len: metadata.len(),
        modified_secs,
        modified_nanos,
        #[cfg(unix)]
        dev,
        #[cfg(unix)]
        ino,
        #[cfg(unix)]
        ctime,
        #[cfg(unix)]
        ctime_nsec,
    })
}

pub(crate) fn provider_binary_sha256(path: &Path) -> Result<String> {
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, (BinaryFileStamp, String)>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    let stamp = fs::metadata(path).ok().and_then(|m| binary_file_stamp(&m));
    if let Some(stamp) = stamp {
        if let Ok(cache) = CACHE.lock() {
            if let Some((cached_stamp, cached_hash)) = cache.get(path) {
                if *cached_stamp == stamp {
                    return Ok(cached_hash.clone());
                }
            }
        }
    }

    let mut file = File::open(path).with_context(|| {
        format!(
            "open OMP executable for integrity check: {}",
            path.display()
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let bytes_read = file.read(&mut buffer)?;
        if bytes_read == 0 {
            break;
        }
        hasher.update(&buffer[..bytes_read]);
    }
    let digest = format!("{:x}", hasher.finalize());

    if let Some(stamp) = stamp {
        if let Ok(mut cache) = CACHE.lock() {
            if cache.len() >= 64 {
                cache.clear();
            }
            cache.insert(path.to_path_buf(), (stamp, digest.clone()));
        }
    }
    Ok(digest)
}

pub(crate) fn verify_resume_binary_identity(
    retained_binary: &Path,
    current_binary: &Path,
    expected_sha256: &str,
) -> Result<()> {
    anyhow::ensure!(
        fs::canonicalize(retained_binary).ok() == fs::canonicalize(current_binary).ok(),
        "OMP Resume binary does not match the retained launch"
    );
    let current_sha256 = provider_binary_sha256(current_binary)?;
    anyhow::ensure!(
        current_sha256 == expected_sha256,
        "OMP Resume binary integrity does not match the retained launch"
    );
    Ok(())
}

fn write_extension_file(dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    set_private_dir(dir)?;
    let path = dir.join(EXTENSION_FILE_NAME);
    fs::write(
        &path,
        crate::conversation_lock::ConversationLock::extension_script(EXTENSION_ASSET)?,
    )?;
    set_private_file(&path)?;
    Ok(path)
}

fn registration_credentials(config: &LaunchConfig) -> Result<(String, String, String)> {
    let machine = home_state()?.join("machine");
    let state: Value = fs::read(machine.join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let url = config
        .url
        .clone()
        .or_else(|| std::env::var("LONGHOUSE_OMP_HELM_URL").ok())
        .or_else(|| {
            state
                .get("runtime_url")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|value| !value.trim().is_empty())
        .context("No Longhouse URL configured. Run `longhouse auth` first.")?;
    crate::plaintext_http::enforce_for_machine(&machine, &url)?;
    let token = config
        .token
        .clone()
        .or_else(|| std::env::var("LONGHOUSE_OMP_HELM_TOKEN").ok())
        .or_else(|| fs::read_to_string(machine.join("device-token")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("No device token found. Run `longhouse auth` first.")?;
    let machine_name = state
        .get("machine_name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("unknown")
        .to_string();
    Ok((url, token, machine_name))
}

fn read_resume_state(session_id: &str, cwd: &Path, binary: &str) -> Result<OmpHelmStateFile> {
    let path = state_dir()?.join(format!("{session_id}.json"));
    let state: OmpHelmStateFile = serde_json::from_slice(
        &fs::read(&path)
            .with_context(|| format!("OMP Resume contract is missing: {}", path.display()))?,
    )?;
    anyhow::ensure!(
        state.provider == "omp"
            && state.session_id == session_id
            && matches!(state.status.as_str(), "ready" | "degraded" | "stopped"),
        "OMP retained launch contract is not resumable"
    );
    anyhow::ensure!(
        fs::canonicalize(&state.cwd).ok() == fs::canonicalize(cwd).ok(),
        "OMP Resume must run from its retained workspace"
    );
    let expected_sha256 = state
        .provider_binary_sha256
        .as_deref()
        .context("OMP retained launch has no binary integrity identity")?;
    verify_resume_binary_identity(
        Path::new(&state.provider_binary),
        Path::new(binary),
        expected_sha256,
    )?;
    anyhow::ensure!(
        !state.native_session_id.is_empty(),
        "OMP retained launch contract has no native session identity"
    );
    crate::omp_session::verify_exact_session_file(
        Path::new(&state.session_file),
        &state.native_session_id,
        Some(&state.cwd),
    )?;
    let facts = crate::process_identity::try_collect_process_facts_by_pid()
        .context("OMP Resume cannot verify prior process identities")?;
    verify_resume_owner(
        &facts,
        "launcher",
        Some(state.launcher_pid),
        state.launcher_process_start_time.as_deref(),
        true,
    )?;
    verify_resume_owner(
        &facts,
        "provider",
        state.provider_pid,
        state.provider_process_start_time.as_deref(),
        false,
    )?;
    Ok(state)
}

fn verify_resume_owner(
    facts: &HashMap<u32, crate::process_identity::ProcessFact>,
    label: &str,
    pid: Option<u32>,
    birth: Option<&str>,
    required: bool,
) -> Result<()> {
    match (pid, birth.map(str::trim).filter(|value| !value.is_empty())) {
        (None, None) if !required => Ok(()),
        (Some(pid), Some(birth)) if pid > 0 => {
            if facts.get(&pid).is_some_and(|fact| fact.lstart == birth) {
                anyhow::bail!(
                    "OMP Resume refused while the previous {label} execution owner is still alive"
                );
            }
            Ok(())
        }
        _ => anyhow::bail!("OMP Resume cannot verify prior {label} process identity"),
    }
}

fn effective_profile(config: &LaunchConfig) -> Option<String> {
    let profile = config
        .profile
        .clone()
        .or_else(crate::omp_session::active_profile);
    profile
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn effective_resume_settings(
    config: &LaunchConfig,
    resume_state: Option<&OmpHelmStateFile>,
) -> (Option<String>, Option<String>) {
    match resume_state {
        Some(state) => (state.model.clone(), state.profile.clone()),
        None => (config.model.clone(), effective_profile(config)),
    }
}

fn initial_prompt_delivered(prompt: Option<&str>) -> bool {
    prompt.map(str::trim).is_none_or(str::is_empty)
}

struct SelectedSessionStorage {
    session_dir: PathBuf,
    session_file: Option<PathBuf>,
    explicit_session_dir: bool,
}

/// Choose the OMP archive root for this launch.
///
/// A Helm launch passes `--session-dir` only when Longhouse redirects that root
/// itself. OMP writes every transcript flat into an explicit session directory,
/// which hides Helm sessions from OMP's own session picker: the picker's
/// current-folder scope reads exactly that directory, and a per-launch directory
/// holds nothing but the live session. Without the flag OMP files each
/// transcript under its canonical-cwd bucket in the archive root, exactly as an
/// interactive session does, so the same folder shows the whole folder's
/// history. An operator redirection (`--session-dir`, `LONGHOUSE_OMP_SESSION_DIR`
/// or `LONGHOUSE_OMP_DATA_DIR`) keeps the explicit flag: isolation is the reason
/// it exists, and the picker never sees a redirected root as a project anyway.
fn select_session_storage(
    resume_state: Option<&OmpHelmStateFile>,
    configured_session_dir: Option<&Path>,
    profile: Option<&str>,
    cwd: &Path,
) -> Result<SelectedSessionStorage> {
    let session_root = match resume_state {
        Some(state) => PathBuf::from(&state.session_dir),
        None => match configured_session_dir {
            Some(path) => path.to_path_buf(),
            None => crate::omp_session::session_dir_for_launch(cwd, profile)?,
        },
    };
    crate::omp_session::ensure_session_dir_is_disjoint_from_pi(cwd, &session_root)?;
    // A fresh launch may need an operator-redirected root that does not exist
    // yet; OMP creates the canonical-cwd bucket inside it itself. A resume must
    // not create anything: its validated transcript already lives there.
    if resume_state.is_none() {
        fs::create_dir_all(&session_root).with_context(|| {
            format!("creating OMP session directory: {}", session_root.display())
        })?;
    }
    Ok(SelectedSessionStorage {
        session_dir: session_root,
        session_file: resume_state.map(|state| PathBuf::from(&state.session_file)),
        explicit_session_dir: crate::omp_session::session_dir_flag_required(configured_session_dir),
    })
}

fn build_omp_helm_args(
    session_dir: &Path,
    explicit_session_dir: bool,
    resume_file: Option<&Path>,
    config_overlay: &Path,
    extension: &Path,
    profile: Option<&str>,
    model: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if explicit_session_dir {
        args.push("--session-dir".into());
        args.push(session_dir.as_os_str().to_owned());
    }
    if let Some(resume_file) = resume_file {
        args.push("--resume".into());
        args.push(resume_file.as_os_str().to_owned());
    }
    args.push("--config".into());
    args.push(config_overlay.as_os_str().to_owned());
    args.push("-e".into());
    args.push(extension.as_os_str().to_owned());
    if let Some(profile) = profile {
        args.push("--profile".into());
        args.push(profile.into());
    }
    if let Some(model) = model {
        args.push("--model".into());
        args.push(model.into());
    }
    args
}

/// Environment every Helm OMP launch carries. OMP's TTY onboarding wizard skips
/// itself only when resuming, and a fresh launch passes no `--resume` (OMP 18.7
/// refuses an empty reservation), so each time OMP adds an onboarding scene a
/// fresh Helm session would open on that wizard and swallow the first steered
/// input (provider factory, 2026-10-08). `OMP_SKIP_SETUP` is OMP's own gate.
fn apply_omp_helm_env(command: &mut Command, profile: Option<&str>) {
    if let Some(profile) = profile {
        command.env("OMP_PROFILE", profile);
    }
    command.env("OMP_SKIP_SETUP", "1");
}

fn provisional_run_id(session_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("longhouse:managed-local-run:{session_id}").as_bytes(),
    )
    .to_string()
}

fn resume_run_id(session_id: &str, resume_attempt_id: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("longhouse:managed-local-resume:{session_id}:{resume_attempt_id}").as_bytes(),
    )
    .to_string()
}

/// What the user sees after a launch whose extension never loaded: that OMP
/// ran without Longhouse control, and OMP's own reason from its log when the
/// log names this extension. OMP writes `omp.<day>.<pid>.log` under its logs
/// directory (`~/.omp/logs`, or `$XDG_STATE_HOME/omp/logs`); a log Longhouse
/// cannot find or read leaves the pointer alone.
fn extension_not_loaded_notice(provider_pid: Option<u32>, cwd: &Path) -> String {
    let mut lines = vec![format!(
        "Longhouse: OMP did not load the Longhouse extension, so this session ran without Longhouse control. Its transcript is recorded as an observed session in {}.",
        cwd.display()
    )];
    match provider_pid.and_then(omp_extension_load_error) {
        Some((log, error)) => {
            lines.push(format!("OMP: {error}"));
            lines.push(format!("OMP log: {}", log.display()));
        }
        None => lines.push(
            "OMP's log (~/.omp/logs) says why. Check `omp --version` against the OMP version Longhouse supports."
                .to_string(),
        ),
    }
    lines.join("\n")
}

fn omp_log_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        dirs.push(PathBuf::from(state).join("omp").join("logs"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        dirs.push(PathBuf::from(home).join(".omp").join("logs"));
    }
    dirs
}

/// OMP's logged reason for refusing the Longhouse extension, from the log of
/// process `pid`.
fn omp_extension_load_error(pid: u32) -> Option<(PathBuf, String)> {
    let suffix = format!(".{pid}.log");
    omp_log_dirs().into_iter().find_map(|dir| {
        let log = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("omp.") && name.ends_with(&suffix))
            })?;
        let error = extension_load_error_in(&fs::read_to_string(&log).ok()?)?;
        Some((log, error))
    })
}

/// The first "Failed to load extension" record about a Longhouse extension in
/// an OMP log (one JSON object per line).
fn extension_load_error_in(log: &str) -> Option<String> {
    log.lines().find_map(|line| {
        let record: Value = serde_json::from_str(line).ok()?;
        let error = record.get("error").and_then(Value::as_str)?;
        (record.get("message").and_then(Value::as_str) == Some("Failed to load extension")
            && error.contains(EXTENSION_FILE_NAME))
        .then(|| error.chars().take(600).collect())
    })
}

fn run_provider(
    command: &mut Command,
    server: &OmpHelmServer,
    runtime: &tokio::runtime::Runtime,
    after_spawn: impl FnOnce(u32) -> Result<()>,
    mut on_tick: impl FnMut(),
) -> Result<i32> {
    let signal = Arc::new(AtomicUsize::new(0));
    for number in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
        signal_hook::flag::register_usize(number, signal.clone(), number as usize)?;
    }
    let terminal = ForegroundTerminal::capture()?;
    command.process_group(0);
    let mut child = command.spawn().context("spawn stock OMP Helm TUI")?;
    let pid = child.id();
    if let Err(error) = terminal.give_to(pid as libc::pid_t) {
        crate::managed_terminal::terminate_owned_group(&mut child, pid as libc::pid_t);
        let _ = runtime.block_on(crate::process_group::shutdown_group(
            pid as i32,
            crate::process_group::DEFAULT_GRACE,
        ));
        return Err(error).context("give terminal to stock OMP");
    }
    if let Err(error) = after_spawn(pid) {
        crate::managed_terminal::terminate_owned_group(&mut child, pid as libc::pid_t);
        let _ = runtime.block_on(crate::process_group::shutdown_group(
            pid as i32,
            crate::process_group::DEFAULT_GRACE,
        ));
        return Err(error);
    }
    let mut escalation_sent = false;
    let mut native_shutdown_deadline = None;
    let status = loop {
        on_tick();
        if server.terminate_requested.load(Ordering::Acquire) && native_shutdown_deadline.is_none()
        {
            native_shutdown_deadline = Some(Instant::now() + NATIVE_SHUTDOWN_GRACE);
        }
        let signal_requested = signal.load(Ordering::Acquire) != 0;
        let grace_expired =
            native_shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline);
        if (signal_requested || grace_expired) && !escalation_sent {
            crate::managed_terminal::terminate_owned_group(&mut child, pid as libc::pid_t);
            escalation_sent = true;
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                break Some(exit);
            }
            Ok(None) => {}
            Err(error) => {
                crate::managed_terminal::terminate_owned_group(&mut child, pid as libc::pid_t);
                return Err(error).context("waiting for stock OMP");
            }
        }
        thread::sleep(Duration::from_millis(25));
    };
    let outcome = runtime.block_on(crate::process_group::shutdown_group(
        pid as i32,
        crate::process_group::DEFAULT_GRACE,
    ));
    if !outcome.is_gone() {
        return Err(anyhow::anyhow!(
            "OMP process group {pid} survived owned cleanup"
        ));
    }
    // A signal death reads as 128 plus the signal, as a shell reports it, so
    // the host can tell a killed OMP from one asked to stop.
    let exit = status
        .map(|status| {
            status.code().unwrap_or_else(|| {
                128 + std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0)
            })
        })
        .unwrap_or(1);
    // A hangup (on this launcher or on OMP) means the terminal closed; the run
    // then ends as a closed terminal and nothing more is written to it.
    let hung_up = signal.load(Ordering::Acquire) == libc::SIGHUP as usize;
    crate::managed_terminal::observe_terminal_after_provider_exit(Some(if hung_up {
        129
    } else {
        exit
    }));
    Ok(exit)
}

/// The Runtime Host registration for one OMP Helm run, fresh or resumed. A
/// resumed run names its native thread so the host binds it to the session's
/// existing conversation.
#[allow(clippy::too_many_arguments)]
fn launch_registration(
    cwd: &Path,
    machine_name: &str,
    session_id: &str,
    run_id: &str,
    connection_id: &str,
    lease_generation: &str,
    native_id: &str,
    provider_config: Value,
    resume_attempt_id: Option<&str>,
) -> Value {
    let mut registration = ManagedLaunchRegistration {
        provider: "omp",
        cwd,
        project: None,
        display_name: None,
        machine_name,
        permission_mode: PermissionMode::ProviderLocal,
        provenance: ManagedLaunchProvenance::interactive_helm(),
        extra: vec![
            ("session_id", json!(session_id)),
            ("run_id", json!(run_id)),
            ("connection_id", json!(connection_id)),
            ("lease_generation", json!(lease_generation)),
            ("managed_transport", json!(OMP_HELM_TRANSPORT)),
            (
                "provider_session_id",
                json!(if native_id.is_empty() {
                    Value::Null
                } else {
                    json!(native_id)
                }),
            ),
            ("provider_config", provider_config),
        ],
    }
    .to_json();
    if let Some(resume_attempt_id) = resume_attempt_id {
        registration["resume_attempt_id"] = json!(resume_attempt_id);
        registration["provider_thread_id"] = json!(native_id);
    }
    registration
}

pub fn launch(config: LaunchConfig) -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "longhouse omp Helm needs an interactive terminal; use Console for headless turns"
        );
    }
    let cwd = fs::canonicalize(&config.cwd)
        .with_context(|| format!("resolve OMP workspace {}", config.cwd.display()))?;
    let binary = resolve_binary(config.omp_bin.clone())?;
    let binary_sha256 = provider_binary_sha256(Path::new(&binary))?;
    let state_root = state_dir()?;
    fs::create_dir_all(&state_root)?;
    let (resume_state, session_id) = if let Some(session_id) = config.resume_session.as_deref() {
        (
            Some(read_resume_state(session_id, &cwd, &binary)?),
            session_id.to_string(),
        )
    } else {
        (None, Uuid::new_v4().to_string())
    };
    let _owner_lock = launch_lock(&session_id)?;
    let mut conversation_lock = crate::conversation_lock::ConversationLock::acquire(
        &crate::config::get_longhouse_home()?,
        "omp",
        &session_id,
        resume_state
            .as_ref()
            .map(|state| state.native_session_id.as_str()),
    )?;
    let (model, profile) = effective_resume_settings(&config, resume_state.as_ref());
    let SelectedSessionStorage {
        session_dir,
        session_file,
        explicit_session_dir,
    } = select_session_storage(
        resume_state.as_ref(),
        config.session_dir.as_deref(),
        profile.as_deref(),
        &cwd,
    )?;
    let native_id = resume_state
        .as_ref()
        .map(|state| state.native_session_id.clone())
        .unwrap_or_default();

    let (url, token, machine_name) = registration_credentials(&config)?;
    let resume_attempt_id = resume_state.as_ref().map(|_| Uuid::new_v4().to_string());
    let run_id = resume_attempt_id
        .as_deref()
        .map(|attempt_id| resume_run_id(&session_id, attempt_id))
        .unwrap_or_else(|| provisional_run_id(&session_id));
    let connection_id = Uuid::new_v4().to_string();
    let lease_generation = Uuid::new_v4().to_string();
    let channel_token = Uuid::new_v4().to_string();
    let provider_config = json!({"session_dir": session_dir, "session_file": session_file.as_ref().map(|path| path.display().to_string()), "profile": profile, "model": model, "native_session_id": native_id});
    let registration = launch_registration(
        &cwd,
        &machine_name,
        &session_id,
        &run_id,
        &connection_id,
        &lease_generation,
        &native_id,
        provider_config,
        resume_attempt_id.as_deref(),
    );
    let runtime = tokio::runtime::Runtime::new()?;
    let response = match register_managed_launch_with_timeout(
        &runtime,
        &url,
        &token,
        "OMP",
        &registration,
        Some(&session_id),
        FOREGROUND_REGISTRATION_TIMEOUT,
    ) {
        Ok(response) => Some(response),
        Err(error) if resume_state.is_some() => return Err(error),
        Err(error) => {
            eprintln!(
                "Longhouse: OMP registration degraded; starting stock OMP and retrying: {error:#}"
            );
            None
        }
    };
    if let Some(response) = response.as_ref() {
        response.validate_transport("OMP", OMP_HELM_TRANSPORT)?;
    }
    let coordination_token = response
        .as_ref()
        .and_then(|value| value.coordination_token())
        .map(str::to_owned);
    if response.is_some() && coordination_token.is_none() {
        eprintln!(
            "Longhouse: OMP coordination authority unavailable; starting without coordination tools"
        );
    }
    let mut transaction = response.as_ref().map(|response| {
        ManagedLaunchTransaction::new(&runtime, &url, &token, &session_id, &response.run_id)
    });
    let deferred = DeferredNotices::default();
    let (socket, socket_dir) = socket_path(&session_id)?;
    let now = Utc::now().to_rfc3339();
    let state = OmpHelmStateFile {
        schema_version: 1,
        session_id: session_id.clone(),
        run_id: response
            .as_ref()
            .map(|value| value.run_id.clone())
            .unwrap_or(run_id),
        provider: "omp".into(),
        machine_name: Some(machine_name.clone()),
        model: model.clone(),
        profile: profile.clone(),
        native_session_id: native_id,
        session_file: session_file
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        cwd: cwd.display().to_string(),
        provider_binary: fs::canonicalize(&binary)
            .unwrap_or_else(|_| PathBuf::from(&binary))
            .display()
            .to_string(),
        provider_binary_sha256: Some(binary_sha256),
        session_dir: session_dir.display().to_string(),
        socket_path: socket.display().to_string(),
        channel_token,
        connection_id,
        lease_generation,
        launcher_pid: std::process::id(),
        launcher_process_start_time: process_start_time(Some(std::process::id())),
        provider_pid: None,
        provider_process_start_time: None,
        status: "starting".into(),
        phase: "unknown".into(),
        tool_name: None,
        title: None,
        ready: false,
        provider_session_started: false,
        pending_transition: false,
        // A resume prompt is delivered by the extension through Pi's native
        // sendUserMessage path after the resumed session is bound.
        initial_prompt_delivered: initial_prompt_delivered(config.prompt.as_deref()),
        agent_end_observed: false,
        agent_end_is_terminal: None,
        agent_end_will_continue: None,
        agent_end_is_terminal_present: false,
        agent_end_will_continue_present: false,
        live_turn_seq: 0,
        live_message_seq: 0,
        terminal_state: None,
        terminal_reason: None,
        exit_code: None,
        started_at: now.clone(),
        updated_at: now,
        superseded_by_session_id: None,
        adopted_from_session_id: None,
    };
    let server = OmpHelmServer::start(
        state,
        socket,
        socket_dir,
        state_root.join(format!("{session_id}.json")),
    )?;
    let degraded = response.is_none().then(|| {
        let recovered_server = server.clone();
        spawn_managed_registration_retry_with_hook(
            &url,
            &token,
            "OMP",
            registration.clone(),
            &session_id,
            deferred.clone(),
            crate::config::get_agent_dir().unwrap_or_else(|_| PathBuf::from(".")),
            Some(Arc::new(move |response: &ManagedLaunchResponse| {
                if let Some(token) = response.coordination_token() {
                    recovered_server.set_coordination_token(token);
                }
            })),
        )
    });
    *server.launch_registration_retry.lock() = degraded;
    // Adopting a session happens on the extension's reader thread, inside a
    // five-second transition window, so its registration runs on the same
    // background retry a degraded launch uses rather than blocking the bind.
    let adoption_retries = Arc::new(Mutex::new(Vec::new()));
    let register_adoption = {
        let (url, token, deferred) = (url.clone(), token.clone(), deferred.clone());
        let server = server.clone();
        let retries = Arc::clone(&adoption_retries);
        move |payload: Value| {
            let session_id = payload["session_id"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            let recovered_server = server.clone();
            let retry = spawn_managed_resume_registration_retry(
                &url,
                &token,
                "OMP",
                payload,
                &session_id,
                deferred.clone(),
                crate::config::get_agent_dir().unwrap_or_else(|_| PathBuf::from(".")),
                Some(Arc::new(move |response: &ManagedLaunchResponse| {
                    if let Some(token) = response.coordination_token() {
                        recovered_server.set_coordination_token(token);
                    }
                })),
            );
            retry.provider_alive.store(true, Ordering::Release);
            retries.lock().push(retry);
        }
    };
    server.enable_adoption(AdoptionContext {
        machine_name: machine_name.clone(),
        register: Arc::new(register_adoption),
    });
    let extension_root = state_root.join("extensions").join(&session_id);
    let extension = write_extension_file(&extension_root)?;
    let config_overlay = crate::omp_session::write_launch_config_overlay(
        &extension_root,
        crate::omp_session::LAUNCH_CONFIG_OVERLAY,
    )?;
    let mut command = crate::spawn_responsibility::provider_command(&binary);
    // A fresh launch lets OMP create its native session in this launch's
    // canonical-cwd bucket, with the overlay keeping a fresh launch fresh. A
    // cold resume passes only the validated retained exact file. In both cases,
    // the extension's session_start binds the provider-authored identity before
    // the launch becomes ready.
    command
        .args(build_omp_helm_args(
            &session_dir,
            explicit_session_dir,
            session_file.as_deref(),
            &config_overlay,
            &extension,
            profile.as_deref(),
            model.as_deref(),
        ))
        .current_dir(&cwd);
    apply_omp_helm_env(&mut command, profile.as_deref());
    let current_state = server.current_state();
    ManagedIdentity::new(ManagedProvider::Omp).apply(&mut command, &[]);
    let server_for_spawn = server.clone();
    let run_started = std::time::Instant::now();
    let agent_dir = crate::config::get_agent_dir().unwrap_or_else(|_| PathBuf::from("."));
    // The launch is settled once OMP's extension reports the native session
    // (confirmed) or misses its deadline (aborted, OMP keeps running). OMP is
    // the user's tool: Longhouse failing to attach never ends it.
    let mut control_deadline = None;
    let mut control_settled = false;
    let mut control_abandoned = false;
    let exit = match run_provider(
        &mut command,
        &server,
        &runtime,
        |pid| {
            conversation_lock.publish_channel(
                &current_state.run_id,
                pid,
                serde_json::json!({
                    "sessionId": session_id,
                    "socketPath": server.socket_path,
                    "authToken": current_state.channel_token,
                    "initialPrompt": config.prompt,
                    "runtimeUrl": url,
                    "coordinationToken": coordination_token,
                    "initialPromptDelivered": current_state.initial_prompt_delivered,
                }),
            )?;
            let mut state = server_for_spawn.shared.lock();
            state.state.provider_pid = Some(pid);
            state.state.provider_process_start_time = process_start_time(Some(pid));
            state.state.status = "running".into();
            state.state.updated_at = Utc::now().to_rfc3339();
            drop(state);
            server_for_spawn.persist_state()
        },
        || {
            if control_settled {
                return;
            }
            let deadline =
                *control_deadline.get_or_insert_with(|| Instant::now() + omp_ready_timeout());
            if server.current_state().provider_session_started {
                control_settled = true;
                if let Some(transaction) = transaction.as_mut() {
                    transaction.confirm_or_degrade("OMP", &agent_dir, &deferred, None);
                }
                if let Some(registration) = server.launch_registration_retry.lock().as_ref() {
                    registration.provider_alive.store(true, Ordering::Release);
                }
                let current = server.current_state();
                crate::warp_cli_agent::emit_session_event(
                    "omp",
                    "session_start",
                    &current.session_id,
                    Path::new(&current.cwd),
                    None,
                );
            } else if Instant::now() >= deadline {
                control_settled = true;
                control_abandoned = true;
                let reason = format!(
                    "OMP did not load the Longhouse extension within {} seconds; the session runs without Longhouse control and its transcript is recorded as an observed session",
                    omp_ready_timeout().as_secs()
                );
                tracing::warn!("{reason}");
                if let Some(transaction) = transaction.as_mut() {
                    transaction.abort(&reason, &deferred);
                }
                drop(server.take_launch_registration_retry());
                server.abandon_control();
            }
        },
    ) {
        Ok(exit) => exit,
        Err(error) => {
            let _ = server.mark_stopped(None, "launcher_error");
            server.shutdown();
            return Err(error);
        }
    };
    if control_abandoned {
        let provider_pid = server.current_state().provider_pid;
        for notice in deferred.drain() {
            eprintln!("{notice}");
        }
        eprintln!("{}", extension_not_loaded_notice(provider_pid, &cwd));
        return Ok(exit);
    }
    let run_elapsed = run_started.elapsed();
    let remote_terminated = server.terminate_requested.load(Ordering::Acquire);
    let (terminal_state, reason) =
        crate::managed_terminal::helm_terminal_classification(Some(exit), remote_terminated);
    let stop_result = server.mark_stopped(Some(exit), reason);
    let current = server.current_state();
    crate::warp_cli_agent::emit_session_event(
        "omp",
        "stop",
        &current.session_id,
        Path::new(&current.cwd),
        None,
    );
    let root = home_state()?;
    let runtime_key = format!("omp:{}", current.session_id);
    let event = ManagedTerminalEvent {
        runtime_key: &runtime_key,
        session_id: &current.session_id,
        run_id: &current.run_id,
        provider: "omp",
        managed_transport: OMP_HELM_TRANSPORT,
        provider_session_id: (!current.native_session_id.is_empty())
            .then_some(current.native_session_id.as_str()),
        device_id: Some(&machine_name),
        source: "omp_helm_launcher",
        dedupe_prefix: "omp-helm-terminal",
        terminal_state,
        terminal_reason: reason,
        exit_code: Some(exit),
    }
    .to_json();
    // Retire the slot only once the terminal record is durable. Retiring first
    // and failing here would leave neither a current status nor the evidence
    // that the run ended.
    match crate::managed_terminal::enqueue(&root.join("agent/runtime-events-outbox"), &event) {
        Ok(()) => server
            .status
            .retire_run(&current.session_id, &current.run_id),
        Err(error) => eprintln!(
            "[omp-helm] terminal record enqueue failed for {}: {error}; keeping the status slot",
            current.session_id
        ),
    }
    server.shutdown();
    stop_result?;
    let launch_retry = server.take_launch_registration_retry();
    if let Some(registration) = &launch_retry {
        registration.provider_alive.store(false, Ordering::Release);
    }
    let registration_summary = launch_retry
        .as_ref()
        .and_then(|registration| registration.provider_exit_summary());
    drop(launch_retry);
    for notice in deferred.drain() {
        eprintln!("{notice}");
    }
    if let Some(message) = registration_summary {
        eprintln!("{message}");
    }
    crate::managed_terminal::HelmExitReceipt {
        provider_label: "OMP",
        provider_cli: "omp",
        session_id: &current.session_id,
        url: Some(&url),
        cwd: Path::new(&current.cwd),
        elapsed: run_elapsed,
        terminal_reason: reason,
        exit_code: Some(exit),
        resumable: true,
    }
    .print();
    Ok(exit)
}

/// How long a keepalive-capable extension may be silent before the channel is
/// treated as dead.
///
/// The extension sends a keepalive on an interval far shorter than this, so
/// silence means the endpoint is gone rather than the provider being idle.
const EXTENSION_SILENCE_DEADLINE: Duration = Duration::from_secs(90);

/// The read deadline for an extension channel, from what the extension declared.
///
/// Only an extension that promises a keepalive may be held to one. Without that
/// declaration the launcher cannot tell an idle provider from a dead channel,
/// and guessing would disconnect healthy sessions.
fn extension_read_timeout(hello: &Value) -> Option<Duration> {
    if hello.get("keepalive").and_then(Value::as_bool) == Some(true) {
        Some(EXTENSION_SILENCE_DEADLINE)
    } else {
        None
    }
}

fn wake_transcript_shipper(state: &OmpHelmStateFile, source: &Path, native_id: &str, reason: &str) {
    let Ok(path) = crate::config::get_agent_transcript_wake_socket_path() else {
        return;
    };
    if !path.exists() || !source.is_absolute() {
        return;
    }
    if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(path) {
        let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
        let _ = stream.write_all(json!({"provider":"omp","path":source,"phase":state.phase,"session_id":state.session_id,"run_id":state.run_id,"provider_turn_id":native_id,"wake_reason":reason,"observed_at_ms":Utc::now().timestamp_millis(),"file_len_hint":fs::metadata(source).ok().map(|metadata| metadata.len())}).to_string().as_bytes());
    }
}

fn write_json_private<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("OMP state has no parent")?;
    fs::create_dir_all(parent)?;
    set_private_dir(parent)?;
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("state"),
        Uuid::new_v4()
    ));
    fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(value)?))?;
    set_private_file(&tmp)?;
    fs::rename(tmp, path)?;
    set_private_file(path)?;
    Ok(())
}
fn set_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn set_private_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}
fn ensure_private_owned_dir(path: &Path) -> Result<()> {
    fs::create_dir(path)?;
    set_private_dir(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn state() -> OmpHelmStateFile {
        OmpHelmStateFile {
            schema_version: 1,
            session_id: "session".into(),
            run_id: "run".into(),
            provider: "omp".into(),
            machine_name: Some("machine".into()),
            model: None,
            profile: None,
            native_session_id: "native".into(),
            session_file: "/tmp/session.jsonl".into(),
            cwd: "/tmp".into(),
            provider_binary: "/tmp/omp".into(),
            provider_binary_sha256: None,
            session_dir: "/tmp".into(),
            socket_path: "/tmp/socket".into(),
            channel_token: "token".into(),
            connection_id: "connection".into(),
            lease_generation: "generation".into(),
            launcher_pid: 1,
            launcher_process_start_time: None,
            provider_pid: None,
            provider_process_start_time: None,
            status: "ready".into(),
            phase: "idle".into(),
            tool_name: None,
            title: None,
            initial_prompt_delivered: false,
            agent_end_observed: false,
            agent_end_is_terminal: None,
            agent_end_will_continue: None,
            agent_end_is_terminal_present: false,
            agent_end_will_continue_present: false,
            live_turn_seq: 0,
            live_message_seq: 0,
            ready: true,
            provider_session_started: true,
            pending_transition: false,
            terminal_state: None,
            terminal_reason: None,
            exit_code: None,
            started_at: "now".into(),
            updated_at: "now".into(),
            superseded_by_session_id: None,
            adopted_from_session_id: None,
        }
    }

    #[test]
    fn background_snapshots_publish_empty_once_and_refresh_unchanged_leases_every_five_minutes() {
        let state = state();
        let empty = [];
        let now = Instant::now();
        let mut coalescer = BackgroundSnapshotCoalescer::default();

        assert!(coalescer.should_publish(&state, &empty, &empty, now));
        coalescer.record_success(&state, &empty, &empty, now);
        assert!(!coalescer.should_publish(
            &state,
            &empty,
            &empty,
            now + DELEGATION_SNAPSHOT_REFRESH_INTERVAL - Duration::from_nanos(1),
        ));
        assert!(coalescer.should_publish(
            &state,
            &empty,
            &empty,
            now + DELEGATION_SNAPSHOT_REFRESH_INTERVAL,
        ));

        let active = [BackgroundSnapshotItemObservation {
            id: "job",
            kind: "subagent",
            status: "running",
            description: Some("active task"),
            registered_at_ms: Some(10),
            ended_at_ms: None,
            native_child_id: None,
            native_child_source_path: None,
            native_progress: None,
        }];
        assert!(coalescer.should_publish(&state, &active, &[], now));
        coalescer.record_success(&state, &active, &[], now);
        assert!(!coalescer.should_publish(
            &state,
            &active,
            &[],
            now + DELEGATION_SNAPSHOT_REFRESH_INTERVAL - Duration::from_nanos(1),
        ));
        assert!(coalescer.should_publish(
            &state,
            &active,
            &[],
            now + DELEGATION_SNAPSHOT_REFRESH_INTERVAL,
        ));

        let restarted = BackgroundSnapshotCoalescer::default();
        assert!(restarted.should_publish(&state, &empty, &empty, now));
    }

    #[test]
    fn background_snapshot_gate_tracks_progress_terminal_details_and_authority() {
        let state = state();
        let now = Instant::now();
        let first_progress = json!({
            "observed_at": "first",
            "duration_ms": 1000,
            "status": "running",
            "current_tool": "search",
            "tokens": 12,
        });
        let second_progress = json!({
            "observed_at": "second",
            "duration_ms": 2000,
            "status": "running",
            "current_tool": "search",
            "tokens": 12,
        });
        let changed_progress = json!({
            "observed_at": "third",
            "duration_ms": 3000,
            "status": "running",
            "current_tool": "write",
            "tokens": 13,
        });
        fn active<'a>(
            progress: &'a Value,
            status: &'a str,
        ) -> BackgroundSnapshotItemObservation<'a> {
            BackgroundSnapshotItemObservation {
                id: "job",
                kind: "subagent",
                status,
                description: Some("background task"),
                registered_at_ms: Some(10),
                ended_at_ms: None,
                native_child_id: None,
                native_child_source_path: None,
                native_progress: Some(NativeProgressObservation::from_value(progress)),
            }
        }
        let active_items = [active(&first_progress, "running")];
        let mut coalescer = BackgroundSnapshotCoalescer::default();
        coalescer.record_success(&state, &active_items, &[], now);

        let clock_only_change = [active(&second_progress, "running")];
        assert!(!coalescer.should_publish(&state, &clock_only_change, &[], now));
        let substantive_change = [active(&changed_progress, "running")];
        assert!(coalescer.should_publish(&state, &substantive_change, &[], now));
        let status_change = [active(&second_progress, "queued")];
        assert!(coalescer.should_publish(&state, &status_change, &[], now));

        for transition in ["session", "run", "connection", "lease_generation"] {
            let mut changed_authority = state.clone();
            match transition {
                "session" => changed_authority.session_id.push_str("-next"),
                "run" => changed_authority.run_id.push_str("-next"),
                "connection" => changed_authority.connection_id.push_str("-next"),
                "lease_generation" => changed_authority.lease_generation.push_str("-next"),
                _ => unreachable!(),
            }
            assert!(coalescer.should_publish(&changed_authority, &active_items, &[], now));
        }
        let terminal_progress_a = json!({"status": "completed", "duration_ms": 1200});
        let terminal_progress_b = json!({"status": "completed", "duration_ms": 1300});
        let terminal_progress_a_items = [active(&terminal_progress_a, "completed")];
        let terminal_progress_b_items = [active(&terminal_progress_b, "completed")];
        coalescer.record_success(&state, &[], &terminal_progress_a_items, now);
        assert!(coalescer.should_publish(&state, &[], &terminal_progress_b_items, now));

        let empty = [];
        assert!(coalescer.should_publish(&state, &empty, &[], now));
        let terminal_a = BackgroundSnapshotItemObservation {
            id: "job",
            kind: "subagent",
            status: "completed",
            description: Some("finished task"),
            registered_at_ms: Some(10),
            ended_at_ms: Some(20),
            native_child_id: None,
            native_child_source_path: None,
            native_progress: None,
        };
        let terminal_b = BackgroundSnapshotItemObservation {
            id: "job",
            kind: "subagent",
            status: "completed",
            description: Some("updated terminal detail"),
            registered_at_ms: Some(10),
            ended_at_ms: Some(20),
            native_child_id: None,
            native_child_source_path: None,
            native_progress: None,
        };
        let terminal_a_items = [terminal_a];
        let terminal_b_items = [terminal_b];
        assert!(coalescer.should_publish(&state, &empty, &terminal_a_items, now));
        coalescer.record_success(&state, &empty, &terminal_a_items, now);
        assert!(coalescer.should_publish(&state, &empty, &terminal_b_items, now));

        fn membership_item(id: &'static str) -> BackgroundSnapshotItemObservation<'static> {
            BackgroundSnapshotItemObservation {
                id,
                kind: "shell",
                status: "running",
                description: None,
                registered_at_ms: None,
                ended_at_ms: None,
                native_child_id: None,
                native_child_source_path: None,
                native_progress: None,
            }
        }
        let mut reversed = [membership_item("b"), membership_item("a")];
        sort_background_snapshot_items(&mut reversed);
        let mut order_gate = BackgroundSnapshotCoalescer::default();
        order_gate.record_success(&state, &reversed, &[], now);
        let mut incidental_reorder = [membership_item("a"), membership_item("b")];
        sort_background_snapshot_items(&mut incidental_reorder);
        assert!(!order_gate.should_publish(&state, &incidental_reorder, &[], now));
    }

    #[test]
    fn background_snapshot_publisher_retries_and_preserves_native_progress_transitions() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path().as_os_str()), || {
            let socket_dir = temp.path().join("socket");
            let mut initial = state();
            initial.session_file = temp.path().join("session.jsonl").display().to_string();
            let server = OmpHelmServer::start(
                initial,
                socket_dir.join("channel.sock"),
                socket_dir,
                temp.path().join("state.json"),
            )
            .unwrap();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let outbox = temp.path().join("agent/runtime-events-outbox");
                fs::create_dir_all(outbox.parent().unwrap()).unwrap();
                fs::write(&outbox, b"blocked outbox").unwrap();
                let mut frame = json!({"event": {
                    "async_running_complete": true,
                    "async_observed_at": "2026-10-06T00:00:00Z",
                    "async_jobs": [{
                        "id": "job-1", "source": "async_job_manager", "type": "task",
                        "agent_id": "child-1", "status": "running"
                    }],
                    "task_progress": [{
                        "job_id": "job-1", "agent_id": "child-1", "status": "running",
                        "current_tool": "read", "tokens": 12, "duration_ms": 1000
                    }]
                }});
                server.publish_background_snapshot(&frame);
                fs::remove_file(&outbox).unwrap();
                server.publish_background_snapshot(&frame);
                let observations = || {
                    let mut events = fs::read_dir(&outbox)
                        .unwrap()
                        .map(|entry| {
                            serde_json::from_slice::<Value>(
                                &fs::read(entry.unwrap().path()).unwrap(),
                            )
                            .unwrap()
                        })
                        .collect::<Vec<_>>();
                    events.sort_by(|left, right| {
                        left["occurred_at"]
                            .as_str()
                            .cmp(&right["occurred_at"].as_str())
                    });
                    events
                };
                assert_eq!(observations().len(), 1);
                frame["event"]["async_observed_at"] = json!("2026-10-06T00:00:01Z");
                frame["event"]["task_progress"][0]["duration_ms"] = json!(2000);
                server.publish_background_snapshot(&frame);
                assert_eq!(observations().len(), 1);
                frame["event"]["async_observed_at"] = json!("2026-10-06T00:00:02Z");
                frame["event"]["task_progress"][0]["tokens"] = json!(13);
                server.publish_background_snapshot(&frame);
                frame["event"]["async_observed_at"] = json!("2026-10-06T00:00:03Z");
                frame["event"]["async_jobs"][0]["status"] = json!("cancelled");
                frame["event"]["task_progress"][0]["status"] = json!("cancelled");
                server.publish_background_snapshot(&frame);
                frame["event"]["async_observed_at"] = json!("2026-10-06T00:00:04Z");
                frame["event"]["task_progress"][0]["duration_ms"] = json!(2100);
                server.publish_background_snapshot(&frame);
                let events = observations();
                assert_eq!(
                    events
                        .iter()
                        .map(|event| event["payload"]["delegation"]["count"].as_u64().unwrap())
                        .collect::<Vec<_>>(),
                    vec![1, 1, 0, 0],
                );
                assert_eq!(
                    events.last().unwrap()["payload"]["delegation"]["recent_items"][0]
                        ["native_progress"]["duration_ms"],
                    2100,
                );
            }));
            server.shutdown();
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        });
    }

    #[test]
    fn replacing_extension_connection_closes_superseded_transport() {
        let temp = tempfile::tempdir().unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let server =
            OmpHelmServer::start(state(), socket_path.clone(), socket_dir, state_path).unwrap();
        let hello = serde_json::to_string(&json!({
            "kind": "extension_hello",
            "auth_token": "token",
            "session_id": "session"
        }))
        .unwrap()
            + "\n";

        let mut first = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
        first
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        first.write_all(hello.as_bytes()).unwrap();
        let mut first_reader = BufReader::new(first.try_clone().unwrap());
        let mut first_ready = String::new();
        first_reader.read_line(&mut first_ready).unwrap();
        assert!(first_ready.contains("\"extension_ready\""));

        let mut second = std::os::unix::net::UnixStream::connect(&socket_path).unwrap();
        second.write_all(hello.as_bytes()).unwrap();
        let mut second_reader = BufReader::new(second.try_clone().unwrap());
        let mut second_ready = String::new();
        second_reader.read_line(&mut second_ready).unwrap();
        assert!(second_ready.contains("\"extension_ready\""));

        let mut byte = [0_u8; 1];
        match first.read(&mut byte) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {}
            other => panic!("superseded transport remained readable: {other:?}"),
        }
        server.shutdown();
    }
    #[test]
    fn socket_path_uses_short_unix_temp_root() {
        let (socket, directory) = socket_path("12345678-1234-1234-1234-123456789012").unwrap();
        #[cfg(unix)]
        {
            assert_eq!(directory.parent(), Some(Path::new("/tmp")));
            assert!(socket.to_string_lossy().len() < 104);
        }
    }

    #[test]
    fn resume_run_matches_runtime_host_identity() {
        assert_eq!(
            resume_run_id(
                "00000000-0000-4000-8000-000000000001",
                "00000000-0000-4000-8000-000000000002",
            ),
            "9103238b-f01a-5c1d-aef5-08c9296d6642"
        );
    }

    #[test]
    fn channel_loss_settles_an_in_flight_terminate_as_success() {
        let (terminate_tx, terminate_rx) = mpsc::channel();
        let (send_tx, send_rx) = mpsc::channel();
        let mut shared = SharedState {
            state: state(),
            extension_sender: None,
            extension_socket: None,
            extension_connection_id: None,
            pending: HashMap::from([
                ("terminate-1".to_string(), terminate_tx),
                ("send-1".to_string(), send_tx),
            ]),
            pending_terminate: Some("terminate-1".into()),
            live_assistant_text: String::new(),
            live_text_seq: 0,
            observed_turn_generation: 0,
            live_turn_seq: 0,
            live_message_seq: 0,
            identity_retry_after: None,
            native_source_bound: false,
            live: Default::default(),
        };

        settle_pending_terminate_locked(&mut shared);
        fail_pending_locked(&mut shared, "OMP Helm server is shutting down");

        let terminate = terminate_rx.recv().unwrap();
        assert_eq!(terminate["ok"], json!(true));
        assert_eq!(terminate["status"], json!("stopped"));
        let send = send_rx.recv().unwrap();
        assert_eq!(send["ok"], json!(false));
        assert_eq!(send["error"]["code"], json!("command_indeterminate"));
        assert!(shared.pending.is_empty());
        assert!(shared.pending_terminate.is_none());
    }

    #[test]
    fn stale_generation_cannot_authorize_remote_control() {
        let shared = SharedState {
            state: state(),
            extension_sender: Some(mpsc::channel().0),
            extension_socket: None,
            extension_connection_id: Some("connection".into()),
            pending: HashMap::new(),
            pending_terminate: None,
            live_assistant_text: String::new(),
            live_text_seq: 0,
            observed_turn_generation: 0,
            live_turn_seq: 0,
            live_message_seq: 0,
            identity_retry_after: None,
            native_source_bound: false,
            live: Default::default(),
        };
        let frame = json!({
            "auth_token": "token",
            "session_id": "session",
            "native_session_id": "native",
            "connection_id": "connection",
            "lease_generation": "old-generation"
        });
        assert!(!remote_authority_matches_locked(&shared, &frame));
    }
    #[test]
    fn ordinary_activity_reconciles_native_drift_before_publishing_phase() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source_a = temp.path().join("session-a.jsonl");
        let source_b = temp.path().join("session-b.jsonl");
        fs::write(
            &source_b,
            b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = "native-a".into();
        initial.session_file = source_a.display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": source_b.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let current = server.current_state();
            assert_eq!(current.native_session_id, "native-b");
            assert_eq!(current.session_file, source_b.display().to_string());
            assert_eq!(current.phase, "running");
            assert!(current.ready);
            assert_eq!(current.status, "ready");
            server.shutdown();
        });
    }

    #[test]
    fn fresh_controls_are_ready_before_lazy_history_and_bind_when_it_appears() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let storage = temp.path().join("sessions");
        let bucket = storage.join("cwd-bucket");
        fs::create_dir_all(&bucket).unwrap();
        let source = bucket.join("2026-10-07T00-00-00-000Z_lazy-native.jsonl");
        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let mut initial = state();
            initial.session_id = Uuid::new_v4().to_string();
            initial.run_id = Uuid::new_v4().to_string();
            initial.native_session_id.clear();
            initial.session_file.clear();
            initial.session_dir = storage.display().to_string();
            initial.cwd = temp.path().display().to_string();
            initial.ready = false;
            initial.status = "starting".into();
            let session_id = initial.session_id.clone();
            let state_path = longhouse_home
                .join("managed-local/omp-helm")
                .join(format!("{session_id}.json"));
            let socket_dir = temp.path().join("socket");
            let server = OmpHelmServer::start(
                initial,
                socket_dir.join("channel.sock"),
                socket_dir,
                state_path,
            )
            .unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let mut frame = json!({
                "kind": "session_start",
                "auth_token": "token",
                "session_id": session_id,
                "native_session_id": "lazy-native",
                "session_file": source,
                "connection_id": "connection",
                "lease_generation": "generation",
            });
            server.handle_extension_frame("connection", frame.clone());
            assert!(server.current_state().ready);
            assert!(
                !source.exists(),
                "a fresh TUI must not need a first prompt to become ready"
            );
            let claim = crate::managed_source_claim::read_claim(&session_id)
                .unwrap()
                .unwrap();
            assert_eq!(
                claim.state,
                crate::managed_source_claim::ClaimState::Reserved
            );
            assert_eq!(
                crate::managed_omp_helm_scan::source_ownership(&source).unwrap(),
                crate::omp_session::SourceOwnership::Pending
            );
            fs::write(
                &source,
                format!(
                    "{}\n",
                    json!({
                        "type": "session", "id": "lazy-native", "cwd": temp.path(),
                    })
                ),
            )
            .unwrap();
            frame["kind"] = json!("agent_start");
            frame["event"] = json!({"type": "agent_start"});
            server.handle_extension_frame("connection", frame);
            assert_eq!(
                crate::managed_source_claim::read_claim(&session_id)
                    .unwrap()
                    .unwrap()
                    .state,
                crate::managed_source_claim::ClaimState::Bound
            );
            assert_eq!(
                crate::managed_omp_helm_scan::source_ownership(&source).unwrap(),
                crate::omp_session::SourceOwnership::Managed(session_id)
            );
            server.shutdown();
        });
    }

    #[test]
    fn lazy_home_launch_binds_omp_relocated_tmp_source_and_reaches_idle() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let fake_home = temp.path().join("home");
        let session_root = fake_home.join(".omp/agent/sessions");
        let bucket = session_root.join("--private-tmp--");
        fs::create_dir_all(&bucket).unwrap();
        let source = bucket.join("2026-11-11T15-31-02-275Z_home-native.jsonl");
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let session_id = Uuid::new_v4().to_string();
        let mut initial = state();
        initial.session_id = session_id.clone();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.cwd = fake_home.display().to_string();
        initial.session_dir = session_root.display().to_string();
        initial.ready = false;
        initial.status = "starting".into();

        temp_env::with_vars(
            [
                ("HOME", Some(fake_home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                let server =
                    OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
                let (sender, _receiver) = mpsc::channel();
                {
                    let mut shared = server.shared.lock();
                    shared.extension_sender = Some(sender);
                    shared.extension_connection_id = Some("connection".into());
                }
                let base_frame = |kind: &str, event: Value| {
                    json!({
                        "kind": kind,
                        "event": event,
                        "auth_token": "token",
                        "session_id": session_id,
                        "native_session_id": "home-native",
                        "session_file": source,
                        "connection_id": "connection",
                        "lease_generation": "generation",
                    })
                };
                server.handle_extension_frame("connection", base_frame("session_start", json!({})));
                assert!(server.current_state().ready);
                // First turn frame arrives before OMP flushes its JSONL header.
                server.handle_extension_frame(
                    "connection",
                    base_frame("message_start", json!({"type": "message_start"})),
                );
                assert_eq!(server.current_state().phase, "thinking");

                // OMP materializes the file under /tmp after relocating out of $HOME.
                fs::write(
                    &source,
                    "{\"type\":\"session\",\"version\":3,\"id\":\"home-native\",\"cwd\":\"/tmp\"}\n",
                )
                .unwrap();
                server.handle_extension_frame(
                    "connection",
                    base_frame("agent_end", json!({"type": "agent_end"})),
                );
                let final_state = server.current_state();
                assert_eq!(final_state.status, "ready");
                assert!(final_state.ready);
                assert_eq!(final_state.phase, "idle");
                assert_eq!(
                    crate::managed_source_claim::read_claim(&session_id)
                        .unwrap()
                        .unwrap()
                        .state,
                    crate::managed_source_claim::ClaimState::Bound
                );
                server.shutdown();
            },
        );
    }

    #[test]
    fn failed_lazy_source_materialization_degrades_fast_and_throttles_retries() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let elsewhere = temp.path().join("elsewhere");
        let session_root = temp.path().join("sessions");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(&session_root).unwrap();
        let source = session_root.join("2026-11-11T15-31-02-275Z_lazy-mismatch.jsonl");
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let session_id = Uuid::new_v4().to_string();
        let mut initial = state();
        initial.session_id = session_id.clone();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.cwd = workspace.display().to_string();
        initial.session_dir = session_root.display().to_string();
        initial.ready = false;
        initial.status = "starting".into();

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let make_frame = |kind: &str, event: Value| {
                json!({
                    "kind": kind,
                    "event": event,
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "lazy-mismatch",
                    "session_file": source,
                    "connection_id": "connection",
                    "lease_generation": "generation",
                })
            };
            server.handle_extension_frame("connection", make_frame("session_start", json!({})));
            assert!(server.current_state().ready);

            fs::write(
                &source,
                format!(
                    "{}\n",
                    json!({"type": "session", "id": "lazy-mismatch", "cwd": elsewhere})
                ),
            )
            .unwrap();

            let started = Instant::now();
            server.handle_extension_frame(
                "connection",
                make_frame("message_start", json!({"type": "message_start"})),
            );
            assert!(
                started.elapsed() < Duration::from_millis(250),
                "a deterministic header mismatch must fail fast instead of sleeping for RECONCILE_HEADER_TIMEOUT"
            );
            let degraded = server.current_state();
            assert_eq!(degraded.status, "degraded");
            assert!(!degraded.ready);
            assert_eq!(
                degraded.phase, "idle",
                "a failed lazy bind must not publish activity under an unverified source"
            );
            let retry_after = server.shared.lock().identity_retry_after;
            assert!(retry_after.is_some());

            // A follow-up frame inside the retry window must not re-run binding or advance retry_after.
            server.handle_extension_frame(
                "connection",
                make_frame("message_update", json!({"type": "message_update"})),
            );
            assert_eq!(server.shared.lock().identity_retry_after, retry_after);
            assert_eq!(server.current_state().phase, "idle");
            server.shutdown();
        });
    }

    #[test]
    fn uncommitted_identity_reconcile_respects_the_spacing_window() {
        let frame = json!({"native_session_id": "native", "session_file": "/tmp/s.jsonl"});
        let now = Instant::now();
        assert!(should_reconcile_uncommitted_identity("", &frame, None, now));
        assert!(!should_reconcile_uncommitted_identity(
            "",
            &frame,
            Some(now + Duration::from_secs(5)),
            now
        ));
        assert!(should_reconcile_uncommitted_identity(
            "",
            &frame,
            Some(now - Duration::from_secs(1)),
            now
        ));
        // A committed identity is never re-reconciled by this rule: ordinary
        // drift is `extension_identity_matches`'s job.
        assert!(!should_reconcile_uncommitted_identity(
            "native", &frame, None, now
        ));
        // A frame that carries no identity cannot bind one.
        assert!(!should_reconcile_uncommitted_identity(
            "",
            &json!({"kind": "activity"}),
            None,
            now
        ));
    }

    #[test]
    fn a_failed_binding_is_reconciled_by_ordinary_activity() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // Regression for the incident: a bind that failed at session start
        // (busy archive database) left `native_session_id` empty, and an empty
        // committed identity read as "no drift", so nothing ever retried. The
        // session stayed degraded with no native identity and never got its
        // initial prompt.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session-b.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.ready = false;
        initial.session_dir = temp.path().display().to_string();
        initial.status = "degraded".into();
        initial.terminal_reason = Some("database is locked".into());

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "activity",
                    "event": {"type": "activity"},
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let current = server.current_state();
            assert_eq!(current.native_session_id, "native-b");
            assert_eq!(current.session_file, source.display().to_string());
            assert!(
                current.ready,
                "a late bind must make the session ready again"
            );
            assert_eq!(current.status, "ready");
            assert_eq!(
                current.terminal_reason, None,
                "the repaired session must stop advertising the bind failure"
            );
            server.shutdown();
        });
    }

    #[test]
    fn a_locked_archive_database_cannot_make_the_bind_permanent() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // The 2026-09-17 incident, reproduced and then made unreachable: another
        // writer holds the archive database for the whole test while the session
        // is live and unbound. The identity is a local claim now, so the lock
        // cannot even delay the bind, let alone make it permanent.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session-b.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.ready = false;
        initial.session_dir = temp.path().display().to_string();
        initial.status = "degraded".into();
        initial.terminal_reason = Some("database is locked".into());

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let db_path = longhouse_home.join("agent/longhouse-shipper.db");
            let holder =
                crate::state::db::open_client_connection(&db_path, Duration::from_secs(1)).unwrap();
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let frame = |server: &OmpHelmServer| {
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };

            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            server.handle_extension_frame("connection", frame(&server));

            let bound = server.current_state();
            assert_eq!(
                bound.native_session_id, "native-b",
                "a locked archive must not delay the identity bind"
            );
            assert!(
                bound.ready,
                "the session must serve while the archive is locked"
            );
            assert_eq!(bound.status, "ready");
            assert_eq!(bound.terminal_reason, None);

            // The claim is what discovery reads, and it exists on disk.
            let claim = crate::managed_source_claim::read_claim(&bound.session_id)
                .expect("read claim")
                .expect("a launched session must own a claim");
            assert_eq!(claim.native_session_id.as_deref(), Some("native-b"));

            holder.execute_batch("ROLLBACK").unwrap();
            drop(holder);
            server.shutdown();
        });
    }

    #[test]
    fn an_unbound_session_does_not_publish_activity() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // The frame cannot bind (a pending transition refuses it) and the
        // launcher holds no identity, so there is nothing to attribute the
        // activity to: publishing it is how an unbound session looked healthy.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.pending_transition = true;
        initial.ready = false;
        initial.status = "switching".into();

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": "/tmp/session-b.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let current = server.current_state();
            assert_eq!(
                current.phase, "idle",
                "an unbound session must not publish a running phase"
            );
            assert_eq!(current.live_message_seq, 0);
            assert!(current.native_session_id.is_empty());
            server.shutdown();
        });
    }

    #[test]
    fn transition_cancellation_clears_a_pending_transition_without_a_committed_identity() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // A cancelled transition must not be left pending just because the first
        // bind never committed: the frame carries the provider's real identity
        // while the launcher's stored one is empty.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.pending_transition = true;
        initial.ready = false;
        initial.status = "switching".into();

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
                shared.identity_retry_after = Some(Instant::now() + Duration::from_secs(60));
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "session_transition_cancelled",
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": "/tmp/session-b.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let current = server.current_state();
            assert!(
                !current.pending_transition,
                "a cancellation carrying a real identity must clear the transition"
            );
            assert!(current.ready);
            assert!(
                server.shared.lock().identity_retry_after.is_none(),
                "a cancelled transition must not leave a window arming a later frame"
            );
            server.shutdown();
        });
    }

    #[test]
    fn initial_prompt_request_is_answered_while_identity_is_uncommitted() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // Regression guard for the fix itself: a repair must not be paid for by
        // dropping the frames that do not publish provider activity. The
        // provider retries `initial_prompt_request` for about a minute and then
        // stops, so an unanswered request is a lost prompt.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.ready = false;
        initial.status = "degraded".into();
        initial.terminal_reason = Some("database is locked".into());

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "initial_prompt_request",
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let sent = receiver
                .try_recv()
                .expect("an unbound session must still answer the prompt request");
            assert_eq!(sent["kind"], json!("initial_prompt_grant"));
            assert_eq!(
                sent["granted"],
                json!(false),
                "not ready yet is a refusal, not a dropped frame"
            );
            server.shutdown();
        });
    }

    #[test]
    fn a_late_bind_lets_the_initial_prompt_through() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // The end-to-end repair: bind late, then grant the prompt the provider
        // is still retrying.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session-b.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.ready = false;
        initial.session_dir = temp.path().display().to_string();
        initial.status = "degraded".into();
        initial.terminal_reason = Some("database is locked".into());

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let session_id = server.current_state().session_id;
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            assert!(server.current_state().ready);
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "initial_prompt_request",
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let sent = receiver
                .try_recv()
                .expect("a ready session must answer the prompt request");
            assert_eq!(sent["kind"], json!("initial_prompt_grant"));
            assert_eq!(sent["granted"], json!(true));
            assert!(server.current_state().initial_prompt_delivered);
            server.shutdown();
        });
    }

    #[test]
    fn a_stale_frame_cannot_arm_the_identity_retry_window() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        // The window must be armed only by a frame that carries the base
        // authority; otherwise a stale connection or lease generation could
        // postpone the retry a valid frame deserves.
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session-b.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.native_session_id = String::new();
        initial.session_file = String::new();
        initial.ready = false;
        initial.session_dir = temp.path().display().to_string();
        initial.status = "degraded".into();

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let session_id = server.current_state().session_id;
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "stale-generation"
                }),
            );
            assert!(
                server.shared.lock().identity_retry_after.is_none(),
                "a frame that fails the base authority must not arm the retry window"
            );

            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            assert_eq!(
                server.current_state().native_session_id,
                "native-b",
                "the valid frame must be free to retry immediately"
            );
            server.shutdown();
        });
    }

    #[test]
    fn extension_keepalive_refreshes_activity_without_losing_detail_or_reviving_stopped_state() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let persisted_state_path = state_path.clone();
        let mut initial = state();
        initial.phase = "thinking".into();
        initial.tool_name = Some("shell".into());

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let keepalive = |provider_idle| {
                json!({
                    "kind": "extension_keepalive",
                    "provider_idle": provider_idle,
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };
            let persisted = || {
                serde_json::from_slice::<serde_json::Value>(
                    &fs::read(&persisted_state_path).unwrap(),
                )
                .unwrap()
            };
            let status_dir = longhouse_home.join("agent/status");
            // Status lives in one slot per session now, so the assertions are
            // about what the slot says rather than how many files appeared.
            let slot = || {
                crate::status_slot::read_all(&status_dir)
                    .into_iter()
                    .find(|slot| slot.session_id == "session")
            };
            let slot_files = || {
                std::fs::read_dir(&status_dir)
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter(|entry| {
                                entry
                                    .file_name()
                                    .to_str()
                                    .is_some_and(|name| name.ends_with(".json"))
                            })
                            .count()
                    })
                    .unwrap_or(0)
            };
            server.handle_extension_frame("connection", keepalive(false));
            let active = server.current_state();
            assert_eq!(active.phase, "thinking");
            assert_eq!(active.tool_name.as_deref(), Some("shell"));
            let persisted_active = persisted();
            assert_eq!(persisted_active["phase"], "thinking");
            assert_eq!(persisted_active["tool_name"], "shell");
            assert_eq!(persisted_active["updated_at"], active.updated_at);
            let active_slot = slot().expect("a live session has a status slot");
            assert_eq!(active_slot.phase, "thinking");
            assert_eq!(active_slot.tool_name.as_deref(), Some("shell"));
            assert_eq!(slot_files(), 1);

            // A second keepalive restating the same phase within the coalesce
            // window writes nothing: the slot already says it.
            server.handle_extension_frame("connection", keepalive(false));
            assert_eq!(slot_files(), 1, "one slot per session, always");
            assert_eq!(slot().expect("slot").seq, active_slot.seq);

            server.handle_extension_frame("connection", keepalive(true));
            let idle = server.current_state();
            assert_eq!(idle.phase, "idle");
            assert_eq!(idle.tool_name, None);
            let persisted_idle = persisted();
            assert_eq!(persisted_idle["phase"], "idle");
            assert_eq!(persisted_idle["tool_name"], serde_json::Value::Null);
            assert_eq!(persisted_idle["updated_at"], idle.updated_at);
            // A transition publishes immediately, coalescing or not.
            let idle_slot = slot().expect("slot");
            assert_eq!(idle_slot.phase, "idle");
            assert_eq!(idle_slot.tool_name, None);
            assert!(idle_slot.seq > active_slot.seq);
            assert_eq!(slot_files(), 1);

            {
                let mut shared = server.shared.lock();
                shared.state.updated_at = "2000-01-01T00:00:00+00:00".into();
            }
            server.handle_extension_frame("connection", keepalive(true));
            let refreshed = server.current_state();
            assert_eq!(refreshed.phase, "idle");
            assert_ne!(refreshed.updated_at, "2000-01-01T00:00:00+00:00");
            assert_eq!(persisted()["updated_at"], refreshed.updated_at);

            {
                let mut shared = server.shared.lock();
                shared.state.phase = "unknown".into();
                shared.state.tool_name = Some("stale".into());
            }
            server.handle_extension_frame("connection", keepalive(true));
            let unknown = server.current_state();
            assert_eq!(unknown.phase, "idle");
            assert_eq!(unknown.tool_name, None);
            assert_eq!(persisted()["phase"], "idle");
            assert_eq!(persisted()["tool_name"], serde_json::Value::Null);

            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_end",
                    "event": {"type": "agent_end", "isTerminal": true},
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let terminal = server.current_state();
            assert_eq!(terminal.phase, "idle");
            assert_eq!(terminal.tool_name, None);
            assert_eq!(terminal.agent_end_is_terminal, Some(true));
            let before_terminal_keepalive = terminal.clone();
            server.handle_extension_frame("connection", keepalive(false));
            let terminal_keepalive_active = server.current_state();
            assert_eq!(terminal_keepalive_active.phase, "running");
            assert_eq!(terminal_keepalive_active.tool_name, None);
            assert_eq!(terminal_keepalive_active.agent_end_is_terminal, Some(true));
            assert_ne!(
                terminal_keepalive_active.updated_at,
                before_terminal_keepalive.updated_at
            );
            assert_eq!(slot_files(), 1);
            assert_eq!(slot().expect("slot").phase, "running");
            assert_eq!(persisted()["phase"], "running");
            assert_eq!(
                persisted()["agent_end_is_terminal"],
                serde_json::Value::Bool(true)
            );
            server.handle_extension_frame("connection", keepalive(true));
            let terminal_keepalive = server.current_state();
            assert_eq!(terminal_keepalive.phase, "idle");
            assert_eq!(terminal_keepalive.agent_end_is_terminal, Some(true));
            let delayed_frame = |kind: &str, event: Value| {
                json!({
                    "kind": kind,
                    "event": event,
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };
            let before_delayed = server.current_state();
            let before_delayed_live = {
                let shared = server.shared.lock();
                (
                    shared.live_message_seq,
                    shared.live_text_seq,
                    shared.live_assistant_text.clone(),
                )
            };
            let slot_before_delayed = slot().map(|slot| slot.seq);
            for (kind, event) in [
                (
                    "message_start",
                    json!({"type": "message_start", "message_id": "late"}),
                ),
                (
                    "message_update",
                    json!({
                        "type": "message_update",
                        "message_event_type": "text_delta",
                        "delta": "late text"
                    }),
                ),
                (
                    "message_end",
                    json!({"type": "message_end", "message_id": "late"}),
                ),
                (
                    "agent_end",
                    json!({"type": "agent_end", "isTerminal": false, "willContinue": true}),
                ),
                (
                    "tool_execution_start",
                    json!({"type": "tool_execution_start", "toolName": "late_tool"}),
                ),
                (
                    "tool_execution_update",
                    json!({"type": "tool_execution_update", "toolName": "late_tool"}),
                ),
                (
                    "tool_execution_end",
                    json!({"type": "tool_execution_end", "toolName": "late_tool"}),
                ),
            ] {
                server.handle_extension_frame("connection", delayed_frame(kind, event));
            }
            let delayed_frames = server.current_state();
            assert_eq!(delayed_frames.phase, before_delayed.phase);
            assert_eq!(delayed_frames.tool_name, before_delayed.tool_name);
            assert_eq!(delayed_frames.updated_at, before_delayed.updated_at);
            assert_eq!(
                delayed_frames.agent_end_is_terminal,
                before_delayed.agent_end_is_terminal
            );
            let delayed_live = {
                let shared = server.shared.lock();
                (
                    shared.live_message_seq,
                    shared.live_text_seq,
                    shared.live_assistant_text.clone(),
                )
            };
            assert_eq!(delayed_live, before_delayed_live);
            assert_eq!(
                slot().map(|slot| slot.seq),
                slot_before_delayed,
                "a delayed frame after a settled turn states nothing new"
            );
            assert_eq!(persisted()["phase"], "idle");
            assert_eq!(persisted()["updated_at"], before_delayed.updated_at);

            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "activity",
                    "event": {"type": "activity", "toolName": "late_tool"},
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let delayed = server.current_state();
            assert_eq!(delayed.phase, "idle");
            assert_eq!(delayed.tool_name, None);
            assert_eq!(delayed.agent_end_is_terminal, Some(true));
            assert_eq!(persisted()["phase"], "idle");
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let next_turn = server.current_state();
            assert_eq!(next_turn.phase, "running");
            assert_eq!(next_turn.agent_end_is_terminal, None);
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "activity",
                    "event": {"type": "activity", "toolName": "next_tool"},
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let next_activity = server.current_state();
            assert_eq!(next_activity.phase, "running");
            assert_eq!(next_activity.tool_name.as_deref(), Some("next_tool"));

            server.mark_stopped(None, "provider_exit").unwrap();
            // Retirement waits for the terminal record to be durable, so the
            // slot still holds the run's last status here. What a stopped run
            // must never do is state something new.
            let stopped_slot = slot().map(|slot| slot.seq);
            server.handle_extension_frame("connection", keepalive(false));
            let stopped = server.current_state();
            assert_eq!(stopped.status, "stopped");
            assert_eq!(stopped.phase, "idle");
            assert!(stopped.terminal_state.is_some());
            assert_eq!(slot().map(|slot| slot.seq), stopped_slot);

            // Once the terminal record is durable the slot goes, and nothing
            // that arrives afterwards recreates it.
            server.status.retire_run("session", "run");
            assert!(slot().is_none(), "a retired run has no current status");
            server.handle_extension_frame("connection", keepalive(false));
            assert_eq!(slot_files(), 0, "a retired slot is never recreated");
            server.shutdown();
        });
    }

    /// A turn's final preview is what a reader keeps until the next turn
    /// starts, and a new turn must not inherit the previous one's text.
    #[test]
    fn preview_completion_publishes_and_a_new_turn_clears_it() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("home");
        let socket_dir = temp.path().join("sock");
        let socket_path = socket_dir.join("omp.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(state(), socket_path, socket_dir, state_path).unwrap();
            let status_dir = longhouse_home.join("agent/status");
            let slot = || {
                crate::status_slot::read_all(&status_dir)
                    .into_iter()
                    .find(|slot| slot.session_id == "session")
            };
            let current = server.current_state();

            server.status.publish(
                crate::status_slot::StatusUpdate::phase(
                    &current.session_id,
                    &current.run_id,
                    &current.updated_at,
                    "thinking",
                )
                .with_preview(Some(crate::status_slot::StatusPreview {
                    turn_id: "turn-1".into(),
                    seq: 1,
                    live_text: "partial".into(),
                    turn_completed: false,
                    progress_kind: "omp_helm_stream".into(),
                    provider_session_id: None,
                    ..Default::default()
                })),
            );
            let opening = slot().expect("slot");
            assert_eq!(opening.preview.expect("preview").live_text, "partial");

            // Immediately after, inside the coalesce window: a completed turn
            // publishes anyway.
            server.status.publish(
                crate::status_slot::StatusUpdate::phase(
                    &current.session_id,
                    &current.run_id,
                    &current.updated_at,
                    "thinking",
                )
                .with_preview(Some(crate::status_slot::StatusPreview {
                    turn_id: "turn-1".into(),
                    seq: 2,
                    live_text: "the whole answer".into(),
                    turn_completed: true,
                    progress_kind: "omp_helm_stream".into(),
                    provider_session_id: None,
                    ..Default::default()
                })),
            );
            let completed = slot().expect("slot").preview.expect("preview");
            assert!(completed.turn_completed);
            assert_eq!(completed.live_text, "the whole answer");

            server.status.clear_preview();
            server
                .status
                .publish(crate::status_slot::StatusUpdate::phase(
                    &current.session_id,
                    &current.run_id,
                    &current.updated_at,
                    "running",
                ));
            assert!(
                slot().expect("slot").preview.is_none(),
                "a new turn does not inherit the last turn's text"
            );
            server.shutdown();
        });
    }

    /// The Runtime Host keys a preview by (run, turn, seq) and drops a second
    /// event at the same one, so a turn's completion only reaches it if it
    /// carries a sequence its partial previews did not.
    #[test]
    fn a_completed_turn_previews_under_a_sequence_its_partials_did_not_use() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(state(), socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let frame = |kind: &str, event: Value| {
                json!({
                    "kind": kind,
                    "event": event,
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "native",
                    "session_file": "/tmp/session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };
            for (kind, event) in [
                ("agent_start", json!({"type": "agent_start"})),
                (
                    "message_start",
                    json!({"type": "message_start", "message_id": "m"}),
                ),
                (
                    "message_update",
                    json!({"type": "message_update", "message_event_type": "text_delta", "delta": "the "}),
                ),
                (
                    "message_update",
                    json!({"type": "message_update", "message_event_type": "text_delta", "delta": "answer"}),
                ),
            ] {
                server.handle_extension_frame("connection", frame(kind, event));
            }
            let partial_seq = server.shared.lock().live_text_seq;
            assert!(partial_seq > 0, "the deltas were not taken as live text");

            server.handle_extension_frame(
                "connection",
                frame(
                    "agent_end",
                    json!({"type": "agent_end", "isTerminal": true}),
                ),
            );
            let completed = crate::status_slot::read_all(&longhouse_home.join("agent/status"))
                .into_iter()
                .find(|slot| slot.session_id == "session")
                .and_then(|slot| slot.preview)
                .expect("a completed turn keeps its final preview");
            assert!(completed.turn_completed);
            assert_eq!(completed.live_text, "the answer");
            assert!(
                completed.seq > partial_seq,
                "a completion at the sequence of its last partial is dropped by the host as a duplicate"
            );
            server.shutdown();
        });
    }

    #[test]
    fn reconnect_resamples_active_provider_after_terminal_turn() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let session_id = Uuid::new_v4().to_string();
        let mut initial = state();
        initial.session_id = session_id.clone();
        initial.session_file = source.display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let frame = |kind: &str, event: Value| {
                json!({
                    "kind": kind,
                    "event": event,
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native",
                    "session_file": source,
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };
            let keepalive = |provider_idle: bool| {
                json!({
                    "kind": "extension_keepalive",
                    "provider_idle": provider_idle,
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native",
                    "session_file": source,
                    "connection_id": "connection",
                    "lease_generation": "generation"
                })
            };
            let generation_frame =
                |kind: &str,
                 event: Value,
                 turn_generation: u64,
                 agent_end_terminal: Option<bool>| {
                    let mut frame = json!({
                        "kind": kind,
                        "event": event,
                        "auth_token": "token",
                        "session_id": session_id,
                        "native_session_id": "native",
                        "session_file": source,
                        "connection_id": "connection",
                        "lease_generation": "generation",
                        "turn_generation": turn_generation
                    });
                    if let Some(terminal) = agent_end_terminal {
                        frame["agent_end_terminal"] = json!(terminal);
                    }
                    frame
                };
            server.handle_extension_frame(
                "connection",
                frame(
                    "agent_end",
                    json!({"type": "agent_end", "isTerminal": true}),
                ),
            );
            assert_eq!(server.current_state().agent_end_is_terminal, Some(true));
            server.handle_extension_frame("connection", keepalive(false));
            let active_without_reconnect = server.current_state();
            assert_eq!(active_without_reconnect.phase, "running");
            assert_eq!(active_without_reconnect.agent_end_is_terminal, Some(true));
            server.handle_extension_frame("connection", keepalive(true));
            assert_eq!(server.current_state().phase, "idle");
            server.handle_extension_frame(
                "connection",
                frame(
                    "session_reconnect",
                    json!({"type": "session_reconnect", "provider_idle": true}),
                ),
            );
            let still_settled = server.current_state();
            assert_eq!(still_settled.phase, "idle");
            assert_eq!(still_settled.tool_name, None);
            assert_eq!(still_settled.agent_end_is_terminal, Some(true));
            server.handle_extension_frame(
                "connection",
                frame(
                    "activity",
                    json!({"type": "activity", "toolName": "late_tool"}),
                ),
            );
            let delayed_after_reconnect = server.current_state();
            assert_eq!(delayed_after_reconnect.phase, "idle");
            assert_eq!(delayed_after_reconnect.tool_name, None);
            assert_eq!(delayed_after_reconnect.agent_end_is_terminal, Some(true));

            server.handle_extension_frame(
                "connection",
                frame(
                    "session_reconnect",
                    json!({"type": "session_reconnect", "provider_idle": false}),
                ),
            );
            let reconnected = server.current_state();
            assert_eq!(reconnected.phase, "running");
            assert_eq!(reconnected.tool_name, None);
            assert_eq!(reconnected.agent_end_is_terminal, Some(true));
            assert!(reconnected.ready);
            assert_eq!(reconnected.status, "ready");
            assert_eq!(reconnected.live_turn_seq, still_settled.live_turn_seq);

            server.handle_extension_frame(
                "connection",
                frame(
                    "activity",
                    json!({"type": "activity", "toolName": "late_tool"}),
                ),
            );
            let delayed_during_provisional = server.current_state();
            assert_eq!(delayed_during_provisional.phase, "running");
            assert_eq!(delayed_during_provisional.tool_name, None);
            assert_eq!(delayed_during_provisional.agent_end_is_terminal, Some(true));

            {
                let mut shared = server.shared.lock();
                shared.state.updated_at = "2000-01-01T00:00:00+00:00".into();
            }
            let before_keepalive = server.current_state();
            server.handle_extension_frame("connection", keepalive(false));
            let active_keepalive = server.current_state();
            assert_eq!(active_keepalive.phase, "running");
            assert_eq!(active_keepalive.agent_end_is_terminal, Some(true));
            assert_ne!(active_keepalive.updated_at, before_keepalive.updated_at);

            server.handle_extension_frame("connection", keepalive(true));
            let settled_again = server.current_state();
            assert_eq!(settled_again.phase, "idle");
            assert_eq!(settled_again.tool_name, None);
            assert_eq!(settled_again.agent_end_is_terminal, Some(true));
            // The new OMP turn starts while the channel is down, so no
            // agent_start frame reaches the launcher. The generation in the
            // reconnect snapshot must open it without reviving the old latch.
            server.handle_extension_frame(
                "connection",
                generation_frame(
                    "session_reconnect",
                    json!({"type": "session_reconnect", "provider_idle": false}),
                    2,
                    None,
                ),
            );
            let missed_start = server.current_state();
            assert_eq!(missed_start.phase, "running");
            assert_eq!(missed_start.agent_end_is_terminal, None);
            assert_eq!(
                missed_start.live_turn_seq,
                settled_again.live_turn_seq.saturating_add(1)
            );
            server.handle_extension_frame(
                "connection",
                generation_frame(
                    "activity",
                    json!({"type": "activity", "toolName": "reconnected_tool"}),
                    2,
                    None,
                ),
            );
            assert_eq!(
                server.current_state().tool_name.as_deref(),
                Some("reconnected_tool")
            );

            server.handle_extension_frame(
                "connection",
                frame("agent_start", json!({"type": "agent_start"})),
            );
            let next_turn = server.current_state();
            assert_eq!(next_turn.phase, "running");
            assert_eq!(next_turn.agent_end_is_terminal, None);
            server.handle_extension_frame(
                "connection",
                frame(
                    "activity",
                    json!({"type": "activity", "toolName": "next_tool"}),
                ),
            );
            let active = server.current_state();
            assert_eq!(active.phase, "running");
            assert_eq!(active.tool_name.as_deref(), Some("next_tool"));
            assert_eq!(active.agent_end_is_terminal, None);

            server.handle_extension_frame(
                "connection",
                frame(
                    "agent_end",
                    json!({
                        "type": "agent_end",
                        "isTerminal": false,
                        "willContinue": true
                    }),
                ),
            );
            assert_eq!(server.current_state().agent_end_is_terminal, Some(false));
            server.handle_extension_frame(
                "connection",
                generation_frame(
                    "session_reconnect",
                    json!({"type": "session_reconnect", "provider_idle": true}),
                    2,
                    None,
                ),
            );
            let continuation = server.current_state();
            assert_eq!(continuation.phase, "running");
            assert_eq!(continuation.agent_end_is_terminal, Some(false));
            server.handle_extension_frame(
                "connection",
                frame(
                    "activity",
                    json!({"type": "activity", "toolName": "continuation_tool"}),
                ),
            );
            let continuation_activity = server.current_state();
            assert_eq!(continuation_activity.phase, "running");
            assert_eq!(
                continuation_activity.tool_name.as_deref(),
                Some("continuation_tool")
            );
            assert_eq!(continuation_activity.agent_end_is_terminal, Some(false));
            // A final terminal event can be observed by OMP while the channel
            // is down. Its explicit snapshot supersedes the old continuation
            // latch and settles the served phase.
            server.handle_extension_frame(
                "connection",
                generation_frame(
                    "session_reconnect",
                    json!({"type": "session_reconnect", "provider_idle": true}),
                    2,
                    Some(true),
                ),
            );
            let settled_continuation = server.current_state();
            assert_eq!(settled_continuation.phase, "idle");
            assert_eq!(settled_continuation.agent_end_is_terminal, Some(true));
            server.handle_extension_frame(
                "connection",
                generation_frame(
                    "activity",
                    json!({"type": "activity", "toolName": "late_continuation_tool"}),
                    2,
                    None,
                ),
            );
            let delayed_continuation = server.current_state();
            assert_eq!(delayed_continuation.phase, "idle");
            assert_eq!(delayed_continuation.tool_name, None);

            server.shutdown();
        });
    }

    #[test]
    fn activity_identity_drift_is_refused_during_pending_transition() {
        let temp = tempfile::tempdir().unwrap();
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.session_file = temp.path().join("session-a.jsonl").display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let server = OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
        let (sender, _receiver) = mpsc::channel();
        {
            let mut shared = server.shared.lock();
            shared.extension_sender = Some(sender);
            shared.extension_connection_id = Some("connection".into());
        }
        let before = server.current_state();
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "session_before_switch",
                "auth_token": "token",
                "session_id": before.session_id,
                "native_session_id": before.native_session_id,
                "session_file": before.session_file,
                "connection_id": "connection",
                "lease_generation": before.lease_generation
            }),
        );
        let switching = server.current_state();
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "agent_start",
                "event": {"type": "agent_start"},
                "auth_token": "token",
                "session_id": switching.session_id,
                "native_session_id": "late-native",
                "session_file": temp.path().join("late-session.jsonl"),
                "connection_id": "connection",
                "lease_generation": switching.lease_generation
            }),
        );
        let after = server.current_state();
        assert_eq!(after.native_session_id, before.native_session_id);
        assert_eq!(after.session_file, before.session_file);
        assert!(after.pending_transition);
        assert!(!after.ready);
        assert_eq!(after.phase, "idle");
        server.shutdown();
    }

    #[test]
    fn activity_snapshot_waits_for_persistence_lock_before_mutating() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(state(), socket_path, socket_dir, state_path.clone()).unwrap();
            let persist_guard = server.persist_lock.lock();
            let worker = {
                let server = server.clone();
                thread::spawn(move || {
                    server.record_activity("agent_start", &json!({"type": "agent_start"}));
                })
            };

            thread::sleep(Duration::from_millis(50));
            assert_eq!(server.current_state().phase, "idle");
            drop(persist_guard);
            worker.join().unwrap();

            server.mark_stopped(None, "provider_exit").unwrap();
            let persisted: OmpHelmStateFile =
                serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
            assert_eq!(persisted.status, "stopped");
            assert!(persisted.terminal_state.is_some());
            assert_eq!(persisted.phase, "idle");
            server.shutdown();
        });
    }
    #[test]
    fn ordinary_activity_rejects_native_drift_at_an_owned_source_path() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source = temp.path().join("session.jsonl");
        fs::write(
            &source,
            b"{\"type\":\"session\",\"id\":\"native-a\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let session_id = Uuid::new_v4().to_string();
        let mut initial = state();
        initial.session_id = session_id.clone();
        initial.native_session_id = "native-a".into();
        initial.session_file = source.display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            // The frame claims a different native identity than the session's own
            // source file carries, so the header check refuses it and the
            // session keeps the identity it committed.
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "agent_start",
                    "event": {"type": "agent_start"},
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": "native-b",
                    "session_file": source.display().to_string(),
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let current = server.current_state();
            assert_eq!(current.native_session_id, "native-a");
            assert_eq!(current.session_file, source.display().to_string());
            assert_eq!(current.phase, "idle");
            assert!(current.ready);
            assert_eq!(current.status, "ready");
            server.shutdown();
        });
    }

    #[test]
    fn stopped_identity_reconciliation_cannot_restore_readiness() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let source_a = temp.path().join("session-a.jsonl");
        let source_b = temp.path().join("session-b.jsonl");
        let session_id = Uuid::new_v4().to_string();
        let mut initial = state();
        initial.session_id = session_id.clone();
        initial.native_session_id = "native-a".into();
        initial.session_file = source_a.display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            let frame = json!({
                "kind": "agent_start",
                "event": {"type": "agent_start"},
                "auth_token": "token",
                "session_id": session_id,
                "native_session_id": "native-b",
                "session_file": source_b.display().to_string(),
                "connection_id": "connection",
                "lease_generation": "generation"
            });
            let worker = {
                let server = server.clone();
                thread::spawn(move || {
                    server.update_identity("connection", &frame, false, BindingAttempt::Launch)
                })
            };
            thread::sleep(Duration::from_millis(100));
            server.mark_stopped(None, "provider_exit").unwrap();
            fs::write(
                &source_b,
                b"{\"type\":\"session\",\"id\":\"native-b\",\"cwd\":\"/tmp\"}\n",
            )
            .unwrap();

            assert!(worker.join().unwrap().is_err());
            let after = server.current_state();
            assert_eq!(after.native_session_id, "native-a");
            assert_eq!(after.session_file, source_a.display().to_string());
            assert!(!after.ready);
            assert_eq!(after.status, "stopped");
            assert_eq!(after.phase, "idle");
            assert_eq!(after.terminal_reason.as_deref(), Some("provider_exit"));
            server.shutdown();
        });
    }

    #[test]
    fn replacement_fence_marks_in_flight_commands_indeterminate() {
        let (sender, receiver) = mpsc::channel();
        let mut shared = SharedState {
            state: state(),
            extension_sender: None,
            extension_connection_id: None,
            extension_socket: None,
            pending: HashMap::from([(String::from("request"), sender)]),
            pending_terminate: None,
            live_assistant_text: String::new(),
            live_text_seq: 0,
            observed_turn_generation: 0,
            live_turn_seq: 0,
            live_message_seq: 0,
            identity_retry_after: None,
            native_source_bound: false,
            live: Default::default(),
        };
        fail_pending_locked(&mut shared, "replacement");
        let response = receiver.recv().unwrap();
        assert_eq!(response["error"]["code"], "command_indeterminate");
        assert!(shared.pending.is_empty());
    }

    #[test]
    fn cancelled_transition_restores_authority_for_unchanged_source() {
        let temp = tempfile::tempdir().unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let server = OmpHelmServer::start(state(), socket_path, socket_dir, state_path).unwrap();
        let (sender, _receiver) = mpsc::channel();
        {
            let mut shared = server.shared.lock();
            shared.extension_sender = Some(sender);
            shared.extension_connection_id = Some("connection".into());
        }
        let before = json!({
            "kind": "session_before_switch",
            "auth_token": "token",
            "session_id": "session",
            "native_session_id": "native",
            "session_file": "/tmp/session.jsonl",
            "connection_id": "connection",
            "lease_generation": "generation"
        });
        server.handle_extension_frame("connection", before);
        let switching = server.current_state();
        assert!(switching.pending_transition);
        assert!(!switching.ready);
        let cancelled = json!({
            "kind": "session_transition_cancelled",
            "auth_token": "token",
            "session_id": "session",
            "native_session_id": "native",
            "session_file": "/tmp/session.jsonl",
            "connection_id": "connection",
            "lease_generation": switching.lease_generation
        });
        server.handle_extension_frame("connection", cancelled);
        let restored = server.current_state();
        assert!(restored.ready);
        assert!(!restored.pending_transition);
        assert_eq!(restored.status, "ready");
        server.shutdown();
    }

    #[test]
    fn timed_out_transition_rejects_late_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");
        let server = OmpHelmServer::start(state(), socket_path, socket_dir, state_path).unwrap();
        let (sender, _receiver) = mpsc::channel();
        {
            let mut shared = server.shared.lock();
            shared.extension_sender = Some(sender);
            shared.extension_connection_id = Some("connection".into());
        }
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "session_before_switch",
                "auth_token": "token",
                "session_id": "session",
                "native_session_id": "native",
                "session_file": "/tmp/session.jsonl",
                "connection_id": "connection",
                "lease_generation": "generation"
            }),
        );
        let switching = server.current_state();
        server.reconcile_transition_timeout("connection", &switching.lease_generation);
        let degraded = server.current_state();
        assert!(!degraded.ready);
        assert!(!degraded.pending_transition);
        assert_eq!(degraded.status, "degraded");

        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "session_transition_cancelled",
                "auth_token": "token",
                "session_id": "session",
                "native_session_id": "native",
                "session_file": "/tmp/session.jsonl",
                "connection_id": "connection",
                "lease_generation": switching.lease_generation
            }),
        );
        let after_stale_cancel = server.current_state();
        assert!(!after_stale_cancel.ready);
        assert_eq!(after_stale_cancel.status, "degraded");

        for kind in ["session_switch", "session_branch"] {
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": kind,
                    "auth_token": "token",
                    "session_id": "session",
                    "native_session_id": "late-native",
                    "session_file": "/tmp/late-session.jsonl",
                    "connection_id": "connection",
                    "lease_generation": degraded.lease_generation
                }),
            );
            let after = server.current_state();
            assert_eq!(after.native_session_id, "native");
            assert_eq!(after.session_file, "/tmp/session.jsonl");
            assert!(!after.ready);
            assert_eq!(after.status, "degraded");
        }
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "agent_start",
                "event": {"type": "agent_start"},
                "auth_token": "token",
                "session_id": "session",
                "native_session_id": "late-native",
                "session_file": "/tmp/late-session.jsonl",
                "connection_id": "connection",
                "lease_generation": degraded.lease_generation
            }),
        );
        let after_activity = server.current_state();
        assert_eq!(after_activity.native_session_id, "native");
        assert_eq!(after_activity.session_file, "/tmp/session.jsonl");
        assert!(!after_activity.ready);
        assert_eq!(after_activity.status, "degraded");
        assert_eq!(after_activity.phase, "idle");
        server.shutdown();
    }

    #[test]
    fn in_flight_replacement_cannot_commit_after_lease_timeout() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let replacement_source = temp.path().join("late-replacement.jsonl");
        let mut initial = state();
        initial.session_id = Uuid::new_v4().to_string();
        initial.session_file = temp.path().join("original.jsonl").display().to_string();
        let socket_dir = temp.path().join("socket");
        let socket_path = socket_dir.join("channel.sock");
        let state_path = temp.path().join("state.json");

        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let server =
                OmpHelmServer::start(initial, socket_path, socket_dir, state_path).unwrap();
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some("connection".into());
            }
            server.handle_extension_frame(
                "connection",
                json!({
                    "kind": "session_before_switch",
                    "auth_token": "token",
                    "session_id": server.current_state().session_id,
                    "native_session_id": "native",
                    "session_file": server.current_state().session_file,
                    "connection_id": "connection",
                    "lease_generation": "generation"
                }),
            );
            let switching = server.current_state();
            let frame = json!({
                "kind": "session_switch",
                "auth_token": "token",
                "session_id": switching.session_id,
                "native_session_id": "late-native",
                "session_file": replacement_source,
                "connection_id": "connection",
                "lease_generation": switching.lease_generation
            });
            let worker = {
                let server = server.clone();
                std::thread::spawn(move || {
                    server.update_identity("connection", &frame, true, BindingAttempt::Launch)
                })
            };
            std::thread::sleep(Duration::from_millis(100));
            server.reconcile_transition_timeout("connection", &switching.lease_generation);
            fs::write(
                &replacement_source,
                b"{\"type\":\"session\",\"id\":\"late-native\",\"cwd\":\"/tmp\"}\n",
            )
            .unwrap();

            assert!(worker.join().unwrap().is_err());
            let after = server.current_state();
            assert_eq!(after.native_session_id, "native");
            assert!(!after.ready);
            assert!(!after.pending_transition);
            assert_eq!(after.status, "degraded");
            server.shutdown();
        });
    }

    #[test]
    fn ordinary_agent_end_is_terminal_without_overriding_continuation() {
        assert!(is_terminal_agent_end(None));
        assert!(is_terminal_agent_end(Some(&json!({"type": "agent_end"}))));
        assert!(!is_terminal_agent_end(Some(
            &json!({"type": "agent_end", "willContinue": true})
        )));
        assert!(!is_terminal_agent_end(Some(
            &json!({"type": "agent_end", "isTerminal": false, "willContinue": false})
        )));
        assert!(is_terminal_agent_end(Some(
            &json!({"type": "agent_end", "isTerminal": true, "willContinue": true})
        )));
        assert!(!is_terminal_agent_end(Some(
            &json!({"type": "agent_end", "isTerminal": "true"})
        )));
        assert!(!is_terminal_agent_end(Some(
            &json!({"type": "agent_end", "willContinue": "false"})
        )));
    }
    #[test]
    fn live_preview_accepts_text_deltas_only() {
        let text_delta = json!({"message_event_type": "text_delta", "delta": "hello"});
        let thinking_delta =
            json!({"message_event_type": "thinking_delta", "delta": "secret reasoning"});
        let empty_delta = json!({"message_event_type": "text_delta", "delta": ""});

        assert_eq!(omp_live_text_delta(Some(&text_delta)), Some("hello"));
        assert_eq!(omp_live_text_delta(Some(&thinking_delta)), None);
        assert_eq!(omp_live_text_delta(Some(&empty_delta)), None);
    }

    #[test]
    fn thinking_deltas_are_read_only_as_thinking_never_as_reply_text() {
        let thinking = json!({"message_event_type": "thinking_delta", "delta": "weighing it"});
        let text = json!({"message_event_type": "text_delta", "delta": "hello"});
        assert_eq!(omp_thinking_delta(Some(&thinking)), Some("weighing it"));
        assert_eq!(omp_live_text_delta(Some(&thinking)), None);
        assert_eq!(omp_thinking_delta(Some(&text)), None);
    }

    #[test]
    fn live_preview_turn_id_changes_when_agent_starts_again() {
        assert_ne!(live_turn_id("run", 1, 1), live_turn_id("run", 2, 1));
        assert_ne!(live_turn_id("run", 2, 1), live_turn_id("run", 2, 2));
        assert_eq!(live_turn_id("run", 2, 2), "run:2:2");
    }

    #[test]
    fn helm_args_leave_the_session_dir_to_omp_and_pin_the_launch_overlay() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        let extension = temp.path().join("extension.ts");
        let overlay = crate::omp_session::write_launch_config_overlay(
            &temp.path().join("overlay"),
            crate::omp_session::LAUNCH_CONFIG_OVERLAY,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(&overlay).unwrap(),
            "autoResume: false\ntools:\n  intentTracing: true\n",
            "the overlay OMP parses must pin a fresh launch and keep tool intent on"
        );
        let has = |args: &[std::ffi::OsString], flag: &str, value: &Path| {
            args.windows(2)
                .any(|pair| pair[0].to_string_lossy() == flag && Path::new(&pair[1]) == value)
        };
        let exact = temp.path().join("sessions/exact.jsonl");

        let args = build_omp_helm_args(&root, false, None, &overlay, &extension, None, None);
        assert!(
            !args.iter().any(|arg| arg == "--session-dir"),
            "OMP files the transcript in its own canonical-cwd bucket: {args:?}"
        );
        assert!(has(&args, "--config", &overlay));
        assert!(has(&args, "-e", &extension));

        let redirected =
            build_omp_helm_args(&root, true, Some(&exact), &overlay, &extension, None, None);
        assert!(has(&redirected, "--session-dir", &root));
        assert!(has(&redirected, "--resume", &exact));
        assert!(has(&redirected, "--config", &overlay));
    }

    #[test]
    fn cold_resume_reuses_retained_storage_and_provider_settings() {
        let temp = tempfile::tempdir().unwrap();
        let mut retained = state();
        retained.session_dir = temp.path().join("original-sessions").display().to_string();
        retained.session_file = temp
            .path()
            .join("original-sessions/exact.jsonl")
            .display()
            .to_string();
        retained.profile = Some("original-profile".into());
        retained.model = Some("original-model".into());
        let config = LaunchConfig {
            cwd: temp.path().to_path_buf(),
            prompt: None,
            model: Some("new-model-must-not-win".into()),
            profile: Some("new-profile-must-not-win".into()),
            session_dir: Some(temp.path().join("new-sessions")),
            resume_session: None,
            omp_bin: None,
            url: None,
            token: None,
        };
        let (model, profile) = effective_resume_settings(&config, Some(&retained));

        let storage = select_session_storage(
            Some(&retained),
            config.session_dir.as_deref(),
            profile.as_deref(),
            temp.path(),
        )
        .unwrap();

        assert_eq!(model.as_deref(), Some("original-model"));
        assert_eq!(profile.as_deref(), Some("original-profile"));
        assert_eq!(storage.session_dir, PathBuf::from(&retained.session_dir));
        assert_eq!(
            storage.session_file.as_deref(),
            Some(Path::new(&retained.session_file))
        );
        assert!(storage.explicit_session_dir);
        assert!(!temp.path().join("original-sessions").exists());
        assert!(!temp.path().join("new-sessions").exists());
    }

    #[test]
    fn helm_launch_env_skips_omp_onboarding_and_keeps_profile() {
        let mut command = Command::new("omp");
        apply_omp_helm_env(&mut command, Some("work"));
        let envs: std::collections::HashMap<_, _> = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(|v| v.to_owned())))
            .collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("OMP_SKIP_SETUP")),
            Some(&Some("1".into()))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("OMP_PROFILE")),
            Some(&Some("work".into()))
        );

        let mut bare = Command::new("omp");
        apply_omp_helm_env(&mut bare, None);
        assert!(bare.get_envs().any(|(key, _)| key == "OMP_SKIP_SETUP"));
        assert!(!bare.get_envs().any(|(key, _)| key == "OMP_PROFILE"));
    }

    #[test]
    fn fresh_launch_leaves_the_archive_root_to_omp() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("sessions");
        temp_env::with_vars(
            [
                (crate::omp_session::OMP_SESSION_DIR_ENV, None::<&str>),
                (crate::omp_session::OMP_DATA_DIR_ENV, None::<&str>),
                (crate::omp_session::OMP_CONFIG_DIR_ENV, None::<&str>),
            ],
            || {
                let default = select_session_storage(None, None, None, temp.path()).unwrap();
                assert_eq!(
                    default.session_dir,
                    crate::omp_session::session_dir_for_launch(temp.path(), None).unwrap()
                );
                assert!(default.session_file.is_none());
                assert!(
                    !default.explicit_session_dir,
                    "OMP files the transcript in its own cwd bucket"
                );

                let redirected =
                    select_session_storage(None, Some(&root), None, temp.path()).unwrap();
                assert!(redirected.explicit_session_dir);
                assert_eq!(redirected.session_dir, root);
                assert!(redirected.session_file.is_none());
                assert_eq!(fs::read_dir(&redirected.session_dir).unwrap().count(), 0);
            },
        );
    }

    #[test]
    fn fresh_native_creation_binds_once_and_exact_cold_resume_keeps_history() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("workspace");
        let archive_root = temp.path().join("omp-sessions");
        fs::create_dir_all(&cwd).unwrap();
        let fake_omp = temp.path().join("omp");
        fs::write(
            &fake_omp,
            r##"#!/usr/bin/env python3
import json
import os
import pathlib
import sys

args = sys.argv[1:]
session_dir = pathlib.Path(args[args.index("--session-dir") + 1])
resume = args.index("--resume") + 1 if "--resume" in args else None
if resume is not None:
    source = pathlib.Path(args[resume])
    if not source.is_file() or source.stat().st_size == 0:
        print("strict resume requires an existing native source", file=sys.stderr)
        sys.exit(23)
    with source.open("r", encoding="utf-8") as stream:
        native_id = json.loads(stream.readline())["id"]
    with source.open("a", encoding="utf-8") as stream:
        stream.write(json.dumps({"type":"message","marker":"resume-history"}) + "\n")
else:
    native_id = os.environ["LONGHOUSE_TEST_NATIVE_ID"]
    source = session_dir / ("2026-10-06T10-00-00-000Z_" + native_id + ".jsonl")
    header = {
        "type": "session",
        "version": 3,
        "id": native_id,
        "timestamp": "2026-10-06T10:00:00.000Z",
        "cwd": os.getcwd(),
    }
    with source.open("x", encoding="utf-8") as stream:
        stream.write(json.dumps(header) + "\n")
        stream.write(json.dumps({"type":"message","marker":"fresh-history"}) + "\n")

print(json.dumps({
    "kind": "session_start",
    "event": {"type": "session_start"},
    "auth_token": os.environ["LONGHOUSE_TEST_TOKEN"],
    "session_id": os.environ["LONGHOUSE_TEST_SESSION_ID"],
    "native_session_id": native_id,
    "session_file": str(source),
    "connection_id": os.environ["LONGHOUSE_TEST_CONNECTION_ID"],
    "lease_generation": os.environ["LONGHOUSE_TEST_LEASE_GENERATION"],
}))
"##,
        )
        .unwrap();
        let mut permissions = fs::metadata(&fake_omp).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fake_omp, permissions).unwrap();

        let storage = select_session_storage(None, Some(&archive_root), None, &cwd).unwrap();
        assert!(storage.session_file.is_none());
        assert_eq!(fs::read_dir(&storage.session_dir).unwrap().count(), 0);

        let session_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let connection_id = "fresh-connection";
        let lease_generation = "fresh-generation";
        let native_id = "native-fresh";
        let extension = temp.path().join("extension.ts");
        let config_overlay = crate::omp_session::write_launch_config_overlay(
            &temp.path().join("overlay"),
            crate::omp_session::LAUNCH_CONFIG_OVERLAY,
        )
        .unwrap();
        let args = build_omp_helm_args(
            &storage.session_dir,
            storage.explicit_session_dir,
            None,
            &config_overlay,
            &extension,
            None,
            None,
        );
        let fresh = Command::new(&fake_omp)
            .args(args)
            .current_dir(&cwd)
            .env("LONGHOUSE_TEST_NATIVE_ID", native_id)
            .env("LONGHOUSE_TEST_SESSION_ID", &session_id)
            .env("LONGHOUSE_TEST_TOKEN", "token")
            .env("LONGHOUSE_TEST_CONNECTION_ID", connection_id)
            .env("LONGHOUSE_TEST_LEASE_GENERATION", lease_generation)
            .output()
            .unwrap();
        assert!(
            fresh.status.success(),
            "{}",
            String::from_utf8_lossy(&fresh.stderr)
        );
        let provider_frame: Value = serde_json::from_slice(&fresh.stdout).unwrap();
        assert_eq!(provider_frame["native_session_id"], native_id);
        let source = PathBuf::from(provider_frame["session_file"].as_str().unwrap());
        assert!(source.starts_with(&storage.session_dir));
        assert_eq!(
            crate::omp_session::read_session_header(&source)
                .unwrap()
                .native_id,
            native_id
        );

        let longhouse_home = temp.path().join("longhouse");
        temp_env::with_var("LONGHOUSE_HOME", Some(&longhouse_home), || {
            let mut initial = state();
            initial.session_id = session_id.clone();
            initial.run_id = run_id;
            initial.native_session_id.clear();
            initial.session_file.clear();
            initial.session_dir = storage.session_dir.display().to_string();
            initial.cwd = cwd.display().to_string();
            initial.connection_id = connection_id.into();
            initial.lease_generation = lease_generation.into();
            initial.status = "starting".into();
            initial.ready = false;
            let socket_dir = temp.path().join("socket");
            let state_path = longhouse_home
                .join("managed-local/omp-helm")
                .join(format!("{session_id}.json"));
            let server = OmpHelmServer::start(
                initial,
                socket_dir.join("channel.sock"),
                socket_dir,
                state_path,
            )
            .unwrap();
            assert_eq!(
                crate::managed_omp_helm_scan::source_ownership(&source).unwrap(),
                crate::omp_session::SourceOwnership::Pending
            );
            let (sender, _receiver) = mpsc::channel();
            {
                let mut shared = server.shared.lock();
                shared.extension_sender = Some(sender);
                shared.extension_connection_id = Some(connection_id.into());
            }
            server.handle_extension_frame(
                connection_id,
                json!({
                    "kind": "session_start",
                    "event": {"type": "session_start"},
                    "auth_token": "token",
                    "session_id": session_id,
                    "native_session_id": native_id,
                    "session_file": source,
                    "connection_id": connection_id,
                    "lease_generation": lease_generation
                }),
            );
            let bound = server.current_state();
            assert!(bound.ready);
            assert_eq!(bound.status, "ready");
            assert_eq!(bound.native_session_id, native_id);
            assert_eq!(bound.session_file, source.display().to_string());
            assert_eq!(
                crate::managed_omp_helm_scan::source_ownership(&source).unwrap(),
                crate::omp_session::SourceOwnership::Managed(session_id.clone())
            );
            let claim = crate::managed_source_claim::read_claim(&bound.session_id)
                .unwrap()
                .unwrap();
            assert_eq!(claim.native_session_id.as_deref(), Some(native_id));
            assert_eq!(claim.state, crate::managed_source_claim::ClaimState::Bound);
            server.shutdown();
        });

        crate::omp_session::verify_exact_session_file(
            &source,
            native_id,
            Some(cwd.to_str().unwrap()),
        )
        .unwrap();
        let resumed = Command::new(&fake_omp)
            .args(build_omp_helm_args(
                &storage.session_dir,
                storage.explicit_session_dir,
                Some(&source),
                &config_overlay,
                &extension,
                None,
                None,
            ))
            .current_dir(&cwd)
            .env("LONGHOUSE_TEST_SESSION_ID", &session_id)
            .env("LONGHOUSE_TEST_TOKEN", "token")
            .env("LONGHOUSE_TEST_CONNECTION_ID", connection_id)
            .env("LONGHOUSE_TEST_LEASE_GENERATION", lease_generation)
            .output()
            .unwrap();
        assert!(
            resumed.status.success(),
            "{}",
            String::from_utf8_lossy(&resumed.stderr)
        );
        let resumed_frame: Value = serde_json::from_slice(&resumed.stdout).unwrap();
        assert_eq!(resumed_frame["native_session_id"], native_id);
        assert_eq!(resumed_frame["session_file"], source.display().to_string());
        assert_eq!(
            fs::read_dir(&storage.session_dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(
                    |entry| entry.path().extension().and_then(|value| value.to_str())
                        == Some("jsonl")
                )
                .count(),
            1
        );
        let history = fs::read_to_string(&source).unwrap();
        assert!(history.contains("fresh-history"));
        assert!(history.contains("resume-history"));
    }
    #[test]
    fn fresh_launch_captures_ambient_omp_profile_for_resume() {
        // Mutates process-global environment: hold the shared agent-state
        // lock so a concurrent test does not spawn under this one's PATH.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let config = LaunchConfig {
            cwd: temp.path().to_path_buf(),
            prompt: None,
            model: None,
            profile: None,
            session_dir: None,
            resume_session: None,
            omp_bin: None,
            url: None,
            token: None,
        };

        temp_env::with_var("OMP_PROFILE", Some("work"), || {
            let (model, profile) = effective_resume_settings(&config, None);
            assert_eq!(model, None);
            assert_eq!(profile.as_deref(), Some("work"));
        });
    }

    #[test]
    fn supplied_resume_prompt_stays_pending_for_native_delivery() {
        assert!(!initial_prompt_delivered(Some(
            "continue from the retained session"
        )));
        assert!(initial_prompt_delivered(Some("  ")));
        assert!(initial_prompt_delivered(None));
    }

    #[test]
    fn resume_owner_birth_identity_is_required() {
        let facts = HashMap::new();
        assert!(verify_resume_owner(&facts, "launcher", Some(42), None, true).is_err());
        assert!(verify_resume_owner(&facts, "provider", Some(42), None, false).is_err());
        assert!(verify_resume_owner(&facts, "provider", None, None, false).is_ok());
    }

    #[test]
    fn only_a_keepalive_capable_extension_gets_a_read_deadline() {
        // An extension that does not promise a keepalive keeps the unbounded
        // read: a launcher upgrade must never disconnect a running old
        // extension, because silence is indistinguishable from an idle provider.
        assert_eq!(extension_read_timeout(&serde_json::json!({})), None);
        assert_eq!(
            extension_read_timeout(&serde_json::json!({ "keepalive": false })),
            None
        );
        assert_eq!(
            extension_read_timeout(&serde_json::json!({ "keepalive": true })),
            Some(EXTENSION_SILENCE_DEADLINE)
        );
        // The deadline must be comfortably longer than the extension's own
        // interval, or a healthy channel would be reconnected on a timer.
        assert!(EXTENSION_SILENCE_DEADLINE >= Duration::from_secs(60));
    }

    /// A launch whose OMP resumes the transcript of a crashed managed session,
    /// as a user does from OMP's own resume menu after relaunching.
    struct AdoptionFixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        state_root: PathBuf,
        old_source: PathBuf,
        registered: Arc<Mutex<Vec<Value>>>,
    }

    fn adoption_fixture(owner_pid: u32, owner_birth: &str) -> AdoptionFixture {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let state_root = temp.path().join("omp-helm");
        fs::create_dir_all(&state_root).unwrap();
        let old_source = temp.path().join("old.jsonl");
        fs::write(
            &old_source,
            b"{\"type\":\"session\",\"id\":\"old-native\",\"cwd\":\"/tmp\"}\n",
        )
        .unwrap();
        let mut owner = state();
        owner.session_id = "old-session".into();
        owner.run_id = "old-run".into();
        owner.native_session_id = "old-native".into();
        owner.session_file = old_source.display().to_string();
        owner.title = Some("the old conversation".into());
        owner.launcher_pid = owner_pid;
        owner.launcher_process_start_time = Some(owner_birth.into());
        write_json_private(&state_root.join("old-session.json"), &owner).unwrap();
        AdoptionFixture {
            _temp: temp,
            home,
            state_root,
            old_source,
            registered: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn start_adopting_launch(fixture: &AdoptionFixture) -> (OmpHelmServer, mpsc::Receiver<Value>) {
        let mut launch = state();
        launch.session_id = "launch-session".into();
        launch.native_session_id = "stub-native".into();
        let socket_dir = fixture.state_root.join("socket");
        let server = OmpHelmServer::start(
            launch,
            socket_dir.join("channel.sock"),
            socket_dir,
            fixture.state_root.join("launch-session.json"),
        )
        .unwrap();
        let registered = Arc::clone(&fixture.registered);
        server.enable_adoption(AdoptionContext {
            machine_name: "machine".into(),
            register: Arc::new(move |payload| registered.lock().push(payload)),
        });
        let (sender, receiver) = mpsc::channel();
        let mut shared = server.shared.lock();
        shared.extension_sender = Some(sender);
        shared.extension_connection_id = Some("connection".into());
        drop(shared);
        (server, receiver)
    }

    fn resume_old_conversation(server: &OmpHelmServer, fixture: &AdoptionFixture) {
        // OMP fences a switch with the identity it is leaving, then names the
        // one it switched to.
        let launch = server.current_state();
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "session_before_switch",
                "auth_token": "token",
                "session_id": "launch-session",
                "native_session_id": launch.native_session_id,
                "session_file": launch.session_file,
                "connection_id": "connection",
                "lease_generation": launch.lease_generation
            }),
        );
        let generation = server.current_state().lease_generation;
        server.handle_extension_frame(
            "connection",
            json!({
                "kind": "session_switch",
                "auth_token": "token",
                "session_id": "launch-session",
                "native_session_id": "old-native",
                "session_file": fixture.old_source,
                "connection_id": "connection",
                "lease_generation": generation
            }),
        );
    }

    #[test]
    fn resuming_a_dead_launchs_transcript_adopts_its_session() {
        let fixture = adoption_fixture(999_999, "Thu Jan  1 00:00:00 1970");
        temp_env::with_var("LONGHOUSE_HOME", Some(&fixture.home), || {
            // The crashed launcher never released its claim on the transcript.
            crate::managed_source_claim::reserve(
                "old-session",
                "omp",
                &fixture.old_source,
                Path::new("/tmp"),
                Some(999_999),
                Some("Thu Jan  1 00:00:00 1970".into()),
            )
            .unwrap();
            let (server, extension) = start_adopting_launch(&fixture);
            resume_old_conversation(&server, &fixture);

            let adopted = server.current_state();
            let told = extension
                .try_iter()
                .filter(|frame| frame["kind"] == "extension_generation")
                .last()
                .unwrap();
            assert_eq!(told["connection_id"], adopted.connection_id.as_str());
            assert_eq!(told["lease_generation"], adopted.lease_generation.as_str());
            assert_eq!(adopted.session_id, "old-session");
            assert_eq!(
                adopted.adopted_from_session_id.as_deref(),
                Some("launch-session")
            );
            assert_eq!(adopted.native_session_id, "old-native");
            assert_eq!(adopted.status, "ready");
            assert!(adopted.ready && !adopted.pending_transition);
            assert_ne!(adopted.run_id, "old-run");
            assert_ne!(adopted.connection_id, "connection");
            assert_eq!(adopted.title.as_deref(), Some("the old conversation"));

            let on_disk: OmpHelmStateFile = serde_json::from_slice(
                &fs::read(fixture.state_root.join("old-session.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(on_disk.run_id, adopted.run_id);

            let launch: OmpHelmStateFile = serde_json::from_slice(
                &fs::read(fixture.state_root.join("launch-session.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(launch.status, "stopped");
            assert_eq!(
                launch.superseded_by_session_id.as_deref(),
                Some("old-session")
            );
            assert_eq!(
                launch.terminal_reason.as_deref(),
                Some(ADOPTED_TERMINAL_REASON)
            );
            assert_eq!(launch.native_session_id, "stub-native");

            let claim = crate::managed_source_claim::read_claim("old-session")
                .unwrap()
                .unwrap();
            assert_eq!(claim.native_session_id.as_deref(), Some("old-native"));

            let registered = fixture.registered.lock();
            assert_eq!(registered.len(), 1);
            assert_eq!(registered[0]["session_id"], "old-session");
            assert_eq!(registered[0]["run_id"], adopted.run_id.as_str());
            assert_eq!(
                registered[0]["connection_id"],
                adopted.connection_id.as_str()
            );
            assert_eq!(registered[0]["provider_thread_id"], "old-native");
            assert!(registered[0]["resume_attempt_id"].is_string());

            // The extension keeps sending the launch's id from its environment.
            let shared = server.shared.lock();
            assert!(frame_names_this_launch_locked(
                &shared,
                &json!({"session_id": "launch-session"})
            ));
            assert!(frame_names_this_launch_locked(
                &shared,
                &json!({"session_id": "old-session"})
            ));
            assert!(!frame_names_this_launch_locked(
                &shared,
                &json!({"session_id": "other"})
            ));
            drop(shared);
            server.shutdown();
        });
    }

    #[test]
    fn a_live_owner_keeps_its_session() {
        let pid = std::process::id();
        let birth = crate::process_identity::try_collect_process_facts_by_pid().unwrap()[&pid]
            .lstart
            .clone();
        let fixture = adoption_fixture(pid, &birth);
        temp_env::with_var("LONGHOUSE_HOME", Some(&fixture.home), || {
            let (server, _extension) = start_adopting_launch(&fixture);
            resume_old_conversation(&server, &fixture);
            let current = server.current_state();
            assert_eq!(current.session_id, "launch-session");
            assert_eq!(current.status, "degraded");
            assert!(fixture.registered.lock().is_empty());
            let owner: OmpHelmStateFile = serde_json::from_slice(
                &fs::read(fixture.state_root.join("old-session.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(owner.run_id, "old-run");
            server.shutdown();
        });
    }

    #[test]
    fn native_owner_lookup_skips_this_launch_and_handed_on_launches() {
        let temp = tempfile::tempdir().unwrap();
        let mut handed_on = state();
        handed_on.session_id = "handed-on".into();
        handed_on.superseded_by_session_id = Some("elsewhere".into());
        write_json_private(&temp.path().join("handed-on.json"), &handed_on).unwrap();
        assert!(owner_of_native_session(temp.path(), "own", "native").is_none());

        let mut owner = state();
        owner.session_id = "owner".into();
        write_json_private(&temp.path().join("owner.json"), &owner).unwrap();
        assert!(owner_of_native_session(temp.path(), "owner", "native").is_none());
        assert_eq!(
            owner_of_native_session(temp.path(), "own", "native").map(|state| state.session_id),
            Some("owner".into())
        );
        assert!(owner_of_native_session(temp.path(), "own", "other-native").is_none());
    }
}
