//! Stock Pi TUI Helm launcher.
//!
//! Pi remains the terminal owner and the provider runtime. Longhouse owns only
//! the launch transaction, a private Unix channel, and the exact process group
//! it spawned. The extension is process-scoped and uses Pi's native
//! ExtensionAPI; no Pi settings or global extension directories are changed.
//!
//! Helm is the stock interactive TUI in the invoking terminal plus a
//! launch-scoped extension (`-e`). A headless RPC process behind a replacement
//! terminal was rejected; the August 2026 RPC/OpenRouter crash was an
//! HTTP-runtime problem, not a reason to exclude Helm. There is no provider
//! fork, global extension install, implicit Shadow takeover or live-TUI attach.
//! Remote-channel reconnection is not terminal reattachment: a cold resume opens
//! a new TUI only after the old execution owner has ended.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::os::unix::process::CommandExt;
use uuid::Uuid;

use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use crate::managed_launch_lifecycle::{
    register_managed_launch_with_timeout, spawn_managed_registration_retry_with_hook,
    DeferredNotices, ManagedLaunchResponse, ManagedLaunchTransaction,
    FOREGROUND_REGISTRATION_TIMEOUT,
};
use crate::managed_launch_payload::{
    ManagedLaunchProvenance, ManagedLaunchRegistration, PermissionMode,
};
use crate::managed_terminal::ManagedTerminalEvent;
use crate::pi_helm_control::PI_HELM_TRANSPORT;

const STATE_DIR_NAME: &str = "managed-local/pi-helm";
const EXTENSION_FILE_NAME: &str = "longhouse-pi-helm.ts";
const CONTROL_READY_NOTICE_DELAY: Duration = Duration::from_secs(10);
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(8);
const COMMAND_TIMEOUT: Duration = crate::helm_control::LAUNCHER_ACK_TIMEOUT;
const MAX_FRAME_BYTES: usize = 512 * 1024;
const MAX_PENDING_COMMANDS: usize = 64;

const EXTENSION_ASSET: &str = include_str!("../assets/longhouse-pi-helm.ts");

pub struct LaunchConfig {
    pub cwd: PathBuf,
    pub prompt: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub resume_session: Option<String>,
    pub pi_bin: Option<String>,
    pub url: Option<String>,
    pub token: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct PiHelmStateFile {
    schema_version: u64,
    session_id: String,
    run_id: String,
    provider: String,
    native_provider: Option<String>,
    model: Option<String>,
    provider_session_id: String,
    session_file: Option<String>,
    cwd: String,
    provider_binary: String,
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
    ready: bool,
    terminal_state: Option<String>,
    terminal_reason: Option<String>,
    exit_code: Option<i32>,
    started_at: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
struct SharedChannelState {
    state: PiHelmStateFile,
    extension_sender: Option<mpsc::Sender<Value>>,
    extension_connection_id: Option<String>,
    pending: HashMap<String, mpsc::Sender<Value>>,
    live: PiLiveText,
}

/// Cumulative reply text of the assistant message being streamed, and the
/// counters that give each preview a unique (turn, message, seq) identity.
#[derive(Debug, Clone, Default)]
struct PiLiveText {
    text: String,
    seq: u64,
    turn_seq: u64,
    message_seq: u64,
}

impl PiLiveText {
    /// An idle-to-active transition opens a new turn.
    fn start_turn(&mut self) {
        self.turn_seq = self.turn_seq.saturating_add(1);
        self.message_seq = 0;
        self.text.clear();
        self.seq = 0;
    }

    /// An assistant message begins; its text starts empty.
    fn start_message(&mut self) {
        self.message_seq = self.message_seq.saturating_add(1);
        self.text.clear();
        self.seq = 0;
    }

    fn append(&mut self, delta: &str) {
        crate::status_slot::append_live_text(&mut self.text, delta);
        self.seq = self.seq.saturating_add(1);
    }

    /// Bump the sequence for the closing publish so its dedupe key is new.
    /// Returns false when there is nothing to close.
    fn complete(&mut self) -> bool {
        if self.text.is_empty() {
            return false;
        }
        self.seq = self.seq.saturating_add(1);
        true
    }

    fn turn_id(&self, run_id: &str) -> String {
        format!("{run_id}:{}:{}", self.turn_seq, self.message_seq)
    }
}

/// The reply text of a forwarded `message_update` frame, if it carries any.
fn pi_thinking_delta(frame: &Value) -> Option<&str> {
    if frame.get("message_event_type").and_then(Value::as_str) != Some("thinking_delta") {
        return None;
    }
    frame
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
}

fn pi_live_text_delta(frame: &Value) -> Option<&str> {
    if frame.get("message_event_type").and_then(Value::as_str) != Some("text_delta") {
        return None;
    }
    frame
        .get("delta")
        .and_then(Value::as_str)
        .filter(|delta| !delta.is_empty())
}

#[derive(Clone)]
struct PiHelmServer {
    shared: Arc<Mutex<SharedChannelState>>,
    socket_path: PathBuf,
    state_path: PathBuf,
    persist_lock: Arc<Mutex<()>>,
    socket_dir: PathBuf,
    stop: Arc<AtomicBool>,
    terminate_requested: Arc<AtomicBool>,
    status: Arc<crate::status_slot::StatusPublisher>,
    /// The thinking text and tool-call order the extension's frames add up to.
    discrete: Arc<Mutex<crate::status_slot::DiscreteLive>>,
    /// Session-scoped coordination authority, handed to the extension on
    /// connect and again whenever a degraded launch's registration recovers.
    coordination_token: Arc<Mutex<Option<String>>>,
}

impl PiHelmServer {
    fn start(
        mut state: PiHelmStateFile,
        socket_path: PathBuf,
        socket_dir: PathBuf,
        state_path: PathBuf,
    ) -> Result<Self> {
        ensure_private_owned_dir(&socket_dir)?;
        let _ = fs::remove_file(&socket_path);
        let listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .with_context(|| format!("bind Pi Helm socket {}", socket_path.display()))?;
        set_private_file(&socket_path)?;
        state.socket_path = socket_path.display().to_string();
        let server = Self {
            shared: Arc::new(Mutex::new(SharedChannelState {
                state,
                extension_sender: None,
                extension_connection_id: None,
                pending: HashMap::new(),
                live: PiLiveText::default(),
            })),
            socket_path,
            state_path,
            persist_lock: Arc::new(Mutex::new(())),
            socket_dir,
            coordination_token: Arc::new(Mutex::new(None)),
            stop: Arc::new(AtomicBool::new(false)),
            terminate_requested: Arc::new(AtomicBool::new(false)),
            status: Arc::new(crate::status_slot::StatusPublisher::for_provider(
                "pi",
                PI_HELM_TRANSPORT,
            )),
            discrete: Arc::new(Mutex::new(crate::status_slot::DiscreteLive::default())),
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
        let _persist = self
            .persist_lock
            .lock()
            .expect("Pi Helm state persist mutex poisoned");
        let state = self
            .shared
            .lock()
            .expect("Pi Helm state mutex poisoned")
            .state
            .clone();
        write_json_private(&self.state_path, &state)
    }

    fn handle_connection(&self, stream: std::os::unix::net::UnixStream) {
        let _ = stream.set_read_timeout(Some(SOCKET_READ_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_READ_TIMEOUT));
        let Ok(clone) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(stream);
        let Ok(Some(frame)) = read_frame(&mut reader) else {
            return;
        };
        if frame.get("kind").and_then(Value::as_str) == Some("extension_hello") {
            let _ = reader.get_mut().set_read_timeout(None);
            self.handle_extension(clone, reader, frame);
        } else {
            let response = self.handle_remote_command(frame);
            let _ = reader
                .get_mut()
                .write_all(format!("{}\n", response).as_bytes());
        }
    }

    fn handle_extension(
        &self,
        mut writer_stream: std::os::unix::net::UnixStream,
        mut reader: BufReader<std::os::unix::net::UnixStream>,
        hello: Value,
    ) {
        let auth_ok = self.authority_matches(&hello)
            && hello
                .get("provider_session_id")
                .and_then(Value::as_str)
                .is_some();
        if !auth_ok {
            let _ = writer_stream.write_all(b"{\"ok\":false,\"error\":{\"code\":\"stale_channel\",\"message\":\"Pi Helm channel identity rejected\"}}\n");
            return;
        }
        let connection_id = Uuid::new_v4().to_string();
        let (command_tx, command_rx) = mpsc::channel::<Value>();
        {
            let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            fail_pending_locked(&mut guard, "Pi Helm extension connection replaced");
            guard.extension_sender = Some(command_tx);
            guard.extension_connection_id = Some(connection_id.clone());
            guard.state.connection_id = connection_id.clone();
            guard.state.lease_generation = Uuid::new_v4().to_string();
            guard.state.status = "starting".into();
            guard.state.ready = false;
            guard.state.updated_at = Utc::now().to_rfc3339();
        }
        let writer_connection = connection_id.clone();
        let writer = thread::spawn(move || {
            for command in command_rx {
                if writer_stream
                    .write_all(format!("{}\n", command).as_bytes())
                    .is_err()
                {
                    break;
                }
                let _ = writer_stream.flush();
            }
        });
        if let Err(error) = self.update_identity(&connection_id, &hello) {
            self.send_extension_frame(
                &connection_id,
                json!({
                    "kind": "extension_ready",
                    "ok": false,
                    "error": {"code": "source_binding_failed", "message": error.to_string()},
                }),
            );
            self.disconnect_extension(&connection_id);
            let _ = writer.join();
            return;
        }
        let state = self.current_state();
        self.send_extension_frame(
            &connection_id,
            json!({
                "kind": "extension_ready",
                "ok": true,
                "session_id": state.session_id,
                "provider_session_id": state.provider_session_id,
                "connection_id": state.connection_id,
                "lease_generation": state.lease_generation,
            }),
        );
        self.publish_coordination_token(&connection_id);
        loop {
            let Ok(Some(frame)) = read_frame(&mut reader) else {
                break;
            };
            self.handle_extension_frame(&connection_id, frame);
        }
        self.disconnect_extension(&writer_connection);
        let _ = writer.join();
        let _ = self.persist_state();
    }

    fn disconnect_extension(&self, connection_id: &str) {
        let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        if guard.extension_connection_id.as_deref() != Some(connection_id) {
            return;
        }
        fail_pending_locked(&mut guard, "Pi Helm extension channel disconnected");
        guard.extension_sender = None;
        guard.extension_connection_id = None;
        guard.state.ready = false;
        if guard.state.status != "stopped" {
            guard.state.status = "degraded".into();
        }
        guard.state.updated_at = Utc::now().to_rfc3339();
        drop(guard);
        let _ = self.persist_state();
    }

    fn authority_matches(&self, frame: &Value) -> bool {
        let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        frame.get("auth_token").and_then(Value::as_str) == Some(guard.state.channel_token.as_str())
            && frame.get("session_id").and_then(Value::as_str)
                == Some(guard.state.session_id.as_str())
    }

    fn extension_authority_matches(&self, connection_id: &str, frame: &Value) -> bool {
        let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        guard.extension_connection_id.as_deref() == Some(connection_id)
            && frame.get("auth_token").and_then(Value::as_str)
                == Some(guard.state.channel_token.as_str())
            && frame.get("session_id").and_then(Value::as_str)
                == Some(guard.state.session_id.as_str())
            && frame.get("connection_id").and_then(Value::as_str)
                == Some(guard.state.connection_id.as_str())
            && frame.get("lease_generation").and_then(Value::as_str)
                == Some(guard.state.lease_generation.as_str())
    }

    fn set_coordination_token(&self, token: &str) {
        let connection_id = {
            *self
                .coordination_token
                .lock()
                .expect("Pi coordination token mutex poisoned") = Some(token.to_owned());
            self.shared
                .lock()
                .expect("Pi Helm state mutex poisoned")
                .extension_connection_id
                .clone()
        };
        if let Some(connection_id) = connection_id {
            self.publish_coordination_token(&connection_id);
        }
    }

    fn publish_coordination_token(&self, connection_id: &str) {
        let token = self
            .coordination_token
            .lock()
            .expect("Pi coordination token mutex poisoned")
            .clone();
        if let Some(token) = token {
            self.send_extension_frame(
                connection_id,
                json!({"kind": "coordination_authority", "token": token}),
            );
        }
    }

    fn send_extension_frame(&self, connection_id: &str, frame: Value) {
        let sender = {
            let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            (guard.extension_connection_id.as_deref() == Some(connection_id))
                .then(|| guard.extension_sender.clone())
                .flatten()
        };
        if let Some(sender) = sender {
            let _ = sender.send(frame);
        }
    }

    fn current_authority_frame(&self) -> Value {
        let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        json!({
            "auth_token": guard.state.channel_token,
            "session_id": guard.state.session_id,
            "provider_session_id": guard.state.provider_session_id,
            "connection_id": guard.state.connection_id,
            "lease_generation": guard.state.lease_generation,
        })
    }

    fn update_identity(&self, connection_id: &str, frame: &Value) -> Result<()> {
        let provider_session_id = frame
            .get("provider_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.trim().is_empty())
            .context("Pi extension frame has no provider session id")?;
        let session_file = frame
            .get("session_file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .context("Pi extension frame has no native session file")?;
        let (session_id, previous_provider_session_id) = {
            let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            anyhow::ensure!(
                guard.extension_connection_id.as_deref() == Some(connection_id),
                "Pi Helm extension connection was replaced"
            );
            (
                guard.state.session_id.clone(),
                guard.state.provider_session_id.clone(),
            )
        };
        // A local claim, projected by the daemon before discovery runs: the
        // archive database is not on this path, so a busy archive cannot fail a
        // Pi Helm launch.
        crate::managed_source_claim::ensure_bindable(
            &session_id,
            Path::new(session_file),
            provider_session_id,
        )?;
        crate::managed_source_claim::confirm_identity(
            &session_id,
            "pi",
            Path::new(session_file),
            provider_session_id,
            None,
            None,
        )?;
        let source_path = PathBuf::from(session_file);
        let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        anyhow::ensure!(
            guard.extension_connection_id.as_deref() == Some(connection_id),
            "Pi Helm extension connection was replaced during source binding"
        );
        guard.state.provider_session_id = provider_session_id.to_string();
        guard.state.session_file = Some(source_path.display().to_string());
        guard.state.updated_at = Utc::now().to_rfc3339();
        drop(guard);
        self.persist_state()?;
        self.publish_binding(
            &source_path,
            provider_session_id,
            previous_provider_session_id != provider_session_id,
        )?;
        Ok(())
    }

    fn handle_extension_frame(&self, connection_id: &str, frame: Value) {
        let kind = frame
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !self.extension_authority_matches(connection_id, &frame) {
            return;
        }
        if kind != "session_start" {
            let provider_matches = {
                let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
                frame.get("provider_session_id").and_then(Value::as_str)
                    == Some(guard.state.provider_session_id.as_str())
            };
            if !provider_matches {
                return;
            }
        }
        match kind {
            "extension_hello" | "session_start" => {
                let session_matches = {
                    let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
                    frame.get("session_id").and_then(Value::as_str)
                        == Some(guard.state.session_id.as_str())
                };
                if session_matches && self.update_identity(connection_id, &frame).is_ok() {
                    let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
                    guard.state.status = "ready".into();
                    guard.state.ready = true;
                    guard.state.updated_at = Utc::now().to_rfc3339();
                    drop(guard);
                    let _ = self.persist_state();
                    if kind == "session_start" {
                        let mut ack = self.current_authority_frame();
                        ack["kind"] = json!("session_start_ack");
                        ack["ok"] = json!(true);
                        if let Some(request_id) = frame.get("request_id") {
                            ack["request_id"] = request_id.clone();
                        }
                        self.send_extension_frame(connection_id, ack);
                    }
                }
            }
            "command_result" => {
                let request_id = frame
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(sender) = self
                    .shared
                    .lock()
                    .expect("Pi Helm state mutex poisoned")
                    .pending
                    .remove(request_id)
                {
                    let _ = sender.send(frame);
                }
            }
            "activity" => {
                let phase = frame
                    .get("phase")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let tool_name = frame
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let (became_active, became_idle, became_authority) = {
                    let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
                    if guard.state.phase == phase
                        && guard.state.tool_name.as_deref() == tool_name.as_deref()
                    {
                        return;
                    }
                    let previous_phase = guard.state.phase.as_str();
                    let was_active = matches!(
                        previous_phase,
                        "running" | "thinking" | "compacting" | "authority"
                    );
                    let is_active =
                        matches!(phase, "running" | "thinking" | "compacting" | "authority");
                    let became_active = !was_active && is_active;
                    let became_idle = was_active && phase == "idle";
                    let became_authority = previous_phase != "authority" && phase == "authority";
                    guard.state.phase = phase.to_string();
                    guard.state.tool_name = tool_name.clone();
                    guard.state.updated_at = Utc::now().to_rfc3339();
                    if became_active {
                        guard.live.start_turn();
                    }
                    (became_active, became_idle, became_authority)
                };
                let _ = self.persist_state();
                self.publish_phase(phase, tool_name);
                if became_idle {
                    self.publish_live_text(true);
                }
                let state = self.current_state();
                if became_active {
                    crate::warp_cli_agent::emit_tty_event(
                        "pi",
                        "prompt_submit",
                        &state.session_id,
                        Path::new(&state.cwd),
                        None,
                    );
                }
                if became_authority {
                    crate::warp_cli_agent::emit_tty_event(
                        "pi",
                        "permission_request",
                        &state.session_id,
                        Path::new(&state.cwd),
                        None,
                    );
                }
                if became_idle {
                    crate::warp_cli_agent::emit_tty_event(
                        "pi",
                        "stop",
                        &state.session_id,
                        Path::new(&state.cwd),
                        None,
                    );
                }
            }
            "message_start" => {
                self.shared
                    .lock()
                    .expect("Pi Helm state mutex poisoned")
                    .live
                    .start_message();
                self.discrete
                    .lock()
                    .expect("Pi Helm discrete mutex poisoned")
                    .reset_thinking();
            }
            "tool_call" => {
                if !crate::qa_fault::mutant("pi-helm-tool-forward") {
                    self.publish_tool_call(&frame)
                }
            }
            "message_update" => {
                if let Some(delta) = pi_thinking_delta(&frame)
                    .filter(|_| !crate::qa_fault::mutant("pi-helm-thinking-forward"))
                {
                    self.publish_thinking(delta);
                } else if let Some(delta) = pi_live_text_delta(&frame) {
                    self.shared
                        .lock()
                        .expect("Pi Helm state mutex poisoned")
                        .live
                        .append(delta);
                    self.publish_live_text(false);
                }
            }
            "provider_failure" => {
                let error_text = frame
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Pi request failed");
                let state = self.current_state();
                if let Ok(home) = crate::config::get_longhouse_home() {
                    let mut presence = json!({
                        "session_id": state.session_id,
                        "run_id": state.run_id,
                        "provider": "pi",
                        "state": "idle",
                        "occurred_at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                        "control_path": "managed",
                        "provider_failure": {
                            "error": crate::pipeline::parser::bounded_text(error_text, 500),
                            "error_type": "provider_error",
                            "provider": "pi",
                            "terminal": true,
                            "source": "hook",
                        },
                    });
                    if !state.provider_session_id.is_empty() {
                        presence["provider_session_id"] = json!(state.provider_session_id);
                    }
                    if let Err(err) = crate::hook_outbox::enqueue_presence(&home, &presence) {
                        tracing::warn!(%err, "failed to enqueue Pi provider_failure presence");
                    }
                }
            }
            "session_shutdown" => self.disconnect_extension(connection_id),
            _ => {}
        }
    }

    /// Thinking text rides the status slot as cumulative text per message, so
    /// a burst of deltas costs one post, as reply text does.
    fn publish_thinking(&self, delta: &str) {
        let (state, turn_id, provider_session_id) = {
            let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            (
                guard.state.clone(),
                guard.live.turn_id(&guard.state.run_id),
                (!guard.state.provider_session_id.is_empty())
                    .then(|| guard.state.provider_session_id.clone()),
            )
        };
        let (text, seq) = {
            let mut discrete = self
                .discrete
                .lock()
                .expect("Pi Helm discrete mutex poisoned");
            crate::status_slot::append_live_text(&mut discrete.thinking, delta);
            discrete.thinking_seq = discrete.thinking_seq.saturating_add(1);
            (discrete.thinking.clone(), discrete.thinking_seq)
        };
        let preview = crate::status_slot::StatusPreview {
            turn_id: format!("{turn_id}:thinking"),
            seq,
            live_text: text,
            progress_kind: "pi_helm_stream".into(),
            provider_session_id,
            kind: if crate::qa_fault::mutant("pi-helm-thinking-as-reply") {
                None
            } else {
                Some("thinking".into())
            },
            ..Default::default()
        };
        self.status.publish(
            crate::status_slot::StatusUpdate::phase(
                &state.session_id,
                &state.run_id,
                &Utc::now().to_rfc3339(),
                &state.phase,
            )
            .with_tool(state.tool_name.as_deref())
            .with_preview(Some(preview)),
        );
    }

    /// One tool call frame (start, update or end) as its own durable event: the
    /// status slot keeps only the newest preview, so a call that moved on within
    /// one beat was never posted.
    fn publish_tool_call(&self, frame: &Value) {
        let (Some(name), Some(call_id), Some(phase)) = (
            frame.get("tool_name").and_then(Value::as_str),
            frame.get("tool_call_id").and_then(Value::as_str),
            frame.get("phase").and_then(Value::as_str),
        ) else {
            return;
        };
        let (state, turn_id) = {
            let guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            (guard.state.clone(), guard.live.turn_id(&guard.state.run_id))
        };
        let Some(seq) = self
            .discrete
            .lock()
            .expect("Pi Helm discrete mutex poisoned")
            .next_tool_seq(phase == "update")
        else {
            return;
        };
        let input = frame.get("args").filter(|args| args.is_object()).cloned();
        let output = frame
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
        let tool_state = match (phase, frame.get("is_error").and_then(Value::as_bool)) {
            ("end", Some(true)) => "failed",
            ("end", _) => "completed",
            _ => "running",
        };
        let preview = crate::status_slot::StatusPreview {
            turn_id,
            seq,
            live_text: text,
            turn_completed: tool_state != "running",
            progress_kind: "pi_helm_stream".into(),
            provider_session_id: (!state.provider_session_id.is_empty())
                .then(|| state.provider_session_id.clone()),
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
                tracing::warn!("Pi Helm tool preview has no outbox: {error}");
                return;
            }
        };
        if let Err(error) = crate::status_slot::enqueue_preview_event(
            &outbox,
            "pi",
            &state.session_id,
            &state.run_id,
            PI_HELM_TRANSPORT,
            preview,
        ) {
            tracing::warn!("Pi Helm tool preview not queued: {error}");
        }
    }

    /// Publish the cumulative reply text as a status preview. The slot keeps
    /// only the newest value, so a burst of deltas costs one post.
    fn publish_live_text(&self, turn_completed: bool) {
        let (state, preview) = {
            let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            if turn_completed && !guard.live.complete() {
                return;
            }
            let preview = crate::status_slot::StatusPreview {
                turn_id: guard.live.turn_id(&guard.state.run_id),
                seq: guard.live.seq,
                live_text: guard.live.text.clone(),
                turn_completed,
                progress_kind: "pi_helm_stream".into(),
                provider_session_id: (!guard.state.provider_session_id.is_empty())
                    .then(|| guard.state.provider_session_id.clone()),
                ..Default::default()
            };
            (guard.state.clone(), preview)
        };
        self.status.publish(
            crate::status_slot::StatusUpdate::phase(
                &state.session_id,
                &state.run_id,
                &Utc::now().to_rfc3339(),
                &state.phase,
            )
            .with_tool(state.tool_name.as_deref())
            .with_preview(Some(preview)),
        );
    }

    fn handle_remote_command(&self, frame: Value) -> Value {
        let kind = frame
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !matches!(kind.as_str(), "send" | "steer" | "abort" | "terminate") {
            return channel_error("bad_request", "unknown Pi Helm command");
        }
        let request_id = Uuid::new_v4().to_string();
        let (sender, receiver) = mpsc::channel();
        {
            let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
            if !remote_authority_matches_locked(&guard, &frame) {
                return channel_error("stale_channel", "Pi Helm channel identity rejected");
            }
            let fault = crate::qa_fault::helm_extension_fault("pi");
            if kind == "abort" && fault == Some(crate::qa_fault::HelmExtensionFault::AbortNoop) {
                crate::qa_fault::record_fired_named(
                    "pi_abort_noop",
                    &guard.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "active"});
            }
            if kind == "send" && fault == Some(crate::qa_fault::HelmExtensionFault::SendNoop) {
                crate::qa_fault::record_fired_named(
                    "pi_send_noop",
                    &guard.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "active"});
            }
            if kind == "terminate"
                && fault == Some(crate::qa_fault::HelmExtensionFault::TerminateNoop)
            {
                crate::qa_fault::record_fired_named(
                    "pi_terminate_noop",
                    &guard.state.session_id,
                    json!({"forwarded": false}),
                );
                return json!({"kind": "command_result", "ok": true, "status": "ended"});
            }
            let Some(extension) = guard.extension_sender.clone() else {
                return channel_error(
                    "session_not_attached",
                    "Pi extension channel is not connected",
                );
            };
            if guard.pending.len() >= MAX_PENDING_COMMANDS {
                return channel_error("command_busy", "Pi Helm command queue is full");
            }
            guard.pending.insert(request_id.clone(), sender);
            let mut command = frame;
            command["request_id"] = json!(request_id);
            if kind == "steer"
                && fault == Some(crate::qa_fault::HelmExtensionFault::SteerAsFollowUp)
            {
                crate::qa_fault::record_fired_named(
                    "pi_steer_as_follow_up",
                    &guard.state.session_id,
                    json!({"forwarded_kind": "send"}),
                );
                command["kind"] = json!("send");
            }
            if extension.send(command).is_err() {
                guard.pending.remove(&request_id);
                return channel_error("session_not_attached", "Pi extension channel is closed");
            }
        }
        match receiver.recv_timeout(COMMAND_TIMEOUT) {
            Ok(response) => {
                if kind == "terminate" && response.get("ok").and_then(Value::as_bool) == Some(true)
                {
                    self.terminate_requested.store(true, Ordering::Release);
                }
                response
            }
            Err(_) => {
                self.shared
                    .lock()
                    .expect("Pi Helm state mutex poisoned")
                    .pending
                    .remove(&request_id);
                // The extension has the command and may still run it (a
                // /compact did, as "failed", before the extension learned to
                // answer once Pi has a command). Saying failed invites a resend
                // that runs it twice; the outcome is unknown, as OMP's
                // launcher says.
                channel_error(
                    "command_indeterminate",
                    "Pi extension did not acknowledge the command; delivery outcome is unknown",
                )
            }
        }
    }

    fn publish_binding(
        &self,
        source_path: &Path,
        provider_session_id: &str,
        replacement: bool,
    ) -> Result<()> {
        let state = self.current_state();
        let outbox = crate::config::get_agent_runtime_events_outbox_dir()?;
        crate::outbox::enqueue_runtime_event(
            &outbox,
            &json!({
                "runtime_key": format!("pi:{}", state.session_id),
                "session_id": state.session_id,
                "provider": "pi",
                "run_id": state.run_id,
                "source": "pi_helm_channel",
                "kind": "binding_signal",
                "occurred_at": Utc::now().to_rfc3339(),
                "dedupe_key": format!("pi-helm:{}:{}:{}", state.session_id, state.run_id, provider_session_id),
                "payload": {
                    "provider_session_id": provider_session_id,
                    "source_path": source_path,
                    "managed_transport": PI_HELM_TRANSPORT,
                    "execution_lifetime": "interactive",
                    "conversation_reset": replacement,
                }
            }),
        )?;
        wake_transcript_shipper(&state, source_path, provider_session_id, "binding");
        Ok(())
    }

    fn publish_phase(&self, phase: &str, tool_name: Option<String>) {
        // One slot per session, overwritten in place. The local phase ledger is
        // written by the daemon from that slot: a callback that wrote its own
        // file per frame is the cost this lane exists to remove.
        let state = self.current_state();
        self.status.publish(
            crate::status_slot::StatusUpdate::phase(
                &state.session_id,
                &state.run_id,
                &Utc::now().to_rfc3339(),
                phase,
            )
            .with_tool(tool_name.as_deref()),
        );
        wake_transcript_shipper(
            &state,
            Path::new(&state.session_file.clone().unwrap_or_default()),
            &state.provider_session_id,
            "phase",
        );
    }

    fn is_ready(&self) -> bool {
        self.shared
            .lock()
            .expect("Pi Helm state mutex poisoned")
            .state
            .ready
    }

    fn mark_stopped(
        &self,
        exit_code: Option<i32>,
        terminal_state: &str,
        reason: &str,
    ) -> Result<()> {
        let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        guard.state.status = "stopped".into();
        guard.state.ready = false;
        guard.state.phase = "idle".into();
        guard.state.terminal_state = Some(terminal_state.into());
        guard.state.terminal_reason = Some(reason.into());
        guard.state.exit_code = exit_code;
        guard.state.updated_at = Utc::now().to_rfc3339();
        drop(guard);
        self.persist_state()
    }

    fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        let mut guard = self.shared.lock().expect("Pi Helm state mutex poisoned");
        fail_pending_locked(&mut guard, "Pi Helm server is shutting down");
        guard.extension_sender = None;
        guard.extension_connection_id = None;
        drop(guard);
        let _ = std::os::unix::net::UnixStream::connect(&self.socket_path);
        let _ = fs::remove_file(&self.socket_path);
        let _ = fs::remove_dir(&self.socket_dir);
    }

    fn current_state(&self) -> PiHelmStateFile {
        self.shared
            .lock()
            .expect("Pi Helm state mutex poisoned")
            .state
            .clone()
    }
}

fn channel_error(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

fn read_frame(reader: &mut BufReader<std::os::unix::net::UnixStream>) -> Result<Option<Value>> {
    let mut bytes = Vec::with_capacity(4096);
    let mut one = [0_u8; 1];
    loop {
        let count = reader.read(&mut one)?;
        if count == 0 {
            return Ok(if bytes.is_empty() {
                None
            } else {
                Some(
                    serde_json::from_slice(&bytes)
                        .context("Pi Helm frame ended without a newline")?,
                )
            });
        }
        if one[0] == b'\n' {
            if bytes.is_empty() {
                continue;
            }
            return Ok(Some(
                serde_json::from_slice(&bytes).context("invalid Pi Helm frame")?,
            ));
        }
        bytes.push(one[0]);
        if bytes.len() > MAX_FRAME_BYTES {
            anyhow::bail!("Pi Helm frame exceeds {} bytes", MAX_FRAME_BYTES);
        }
    }
}

fn remote_authority_matches_locked(state: &SharedChannelState, frame: &Value) -> bool {
    state.state.ready
        && state.extension_sender.is_some()
        && frame.get("auth_token").and_then(Value::as_str)
            == Some(state.state.channel_token.as_str())
        && frame.get("session_id").and_then(Value::as_str) == Some(state.state.session_id.as_str())
        && frame.get("provider_session_id").and_then(Value::as_str)
            == Some(state.state.provider_session_id.as_str())
        && frame.get("connection_id").and_then(Value::as_str)
            == Some(state.state.connection_id.as_str())
        && frame.get("lease_generation").and_then(Value::as_str)
            == Some(state.state.lease_generation.as_str())
}

fn fail_pending_locked(state: &mut SharedChannelState, message: &str) {
    let pending = std::mem::take(&mut state.pending);
    for (_, sender) in pending {
        let _ = sender.send(channel_error("stale_channel", message));
    }
}

fn wake_transcript_shipper(
    state: &PiHelmStateFile,
    source_path: &Path,
    provider_session_id: &str,
    wake_reason: &str,
) {
    #[cfg(unix)]
    {
        let Ok(socket_path) = crate::config::get_agent_transcript_wake_socket_path() else {
            return;
        };
        if !socket_path.exists() || !source_path.is_absolute() {
            return;
        }
        let payload = json!({
            "provider": "pi",
            "path": source_path,
            "phase": state.phase,
            "session_id": state.session_id,
            "run_id": state.run_id,
            "provider_turn_id": provider_session_id,
            "wake_reason": wake_reason,
            "observed_at_ms": Utc::now().timestamp_millis(),
            "file_len_hint": fs::metadata(source_path).ok().map(|metadata| metadata.len()),
        });
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket_path) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
            let _ = stream.write_all(payload.to_string().as_bytes());
        }
    }
}

fn set_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_private_owned_dir(path: &Path) -> Result<()> {
    fs::create_dir(path)
        .with_context(|| format!("create private Pi Helm socket directory {}", path.display()))?;
    set_private_dir(path)?;
    let metadata = fs::symlink_metadata(path)?;
    anyhow::ensure!(
        metadata.file_type().is_dir(),
        "Pi Helm socket directory is not a directory"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(
            metadata.uid() == unsafe { libc::geteuid() },
            "Pi Helm socket directory is not owned by the current user"
        );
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

fn write_json_private<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let parent = path.parent().context("Pi Helm state has no parent")?;
    fs::create_dir_all(parent)?;
    set_private_dir(parent)?;
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("state");
    let temporary = path.with_file_name(format!(".{name}.tmp.{}", Uuid::new_v4()));
    fs::write(
        &temporary,
        format!("{}\n", serde_json::to_string_pretty(value)?),
    )?;
    set_private_file(&temporary)?;
    fs::rename(temporary, path)?;
    set_private_file(path)?;
    Ok(())
}

fn process_start_time(pid: Option<u32>) -> Option<String> {
    crate::turn_claims::process_start_time_for_pid(pid)
}

fn state_dir() -> Result<PathBuf> {
    crate::config::get_longhouse_home().map(|home| home.join(STATE_DIR_NAME))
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
        "longhouse-pi-{}-{suffix}-{}",
        user_id,
        Uuid::new_v4().simple()
    ));
    Ok((directory.join("channel.sock"), directory))
}

pub(crate) fn resolve_binary(explicit: Option<String>) -> Result<String> {
    let candidate = explicit
        .or_else(|| std::env::var("LONGHOUSE_PI_BIN").ok())
        .unwrap_or_else(|| "pi".into());
    let path = PathBuf::from(&candidate);
    if path.components().count() > 1 {
        return path
            .is_file()
            .then(|| path.display().to_string())
            .context("--pi-bin is not a file");
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let found = directory.join(&candidate);
        if found.is_file() {
            return Ok(found.display().to_string());
        }
    }
    anyhow::bail!("Pi executable not found. Install stock `pi` or set --pi-bin.")
}

fn launch_lock(session_id: &str) -> Result<File> {
    let path = state_dir()?.join(format!("{session_id}.lock"));
    fs::create_dir_all(path.parent().context("Pi Helm lock has no parent")?)?;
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
            anyhow::bail!("Pi Helm session {session_id} is already attached or resuming");
        }
    }
    Ok(file)
}

fn read_resume_state(session_id: &str, cwd: &Path, _binary: &str) -> Result<PiHelmStateFile> {
    let path = state_dir()?.join(format!("{session_id}.json"));
    let state: PiHelmStateFile = serde_json::from_slice(&fs::read(&path).with_context(|| {
        format!(
            "Pi Resume is unavailable because its retained launch contract is missing: {}",
            path.display()
        )
    })?)?;
    if state.provider != "pi"
        || state.session_id != session_id
        || !matches!(
            state.status.as_str(),
            "running" | "ready" | "degraded" | "stopped"
        )
    {
        anyhow::bail!("Pi retained launch contract is not resumable");
    }
    let recorded_cwd = PathBuf::from(&state.cwd);
    if fs::canonicalize(recorded_cwd).ok() != fs::canonicalize(cwd).ok() {
        anyhow::bail!("Pi Resume must run from its retained workspace");
    }
    let inventory = crate::process_identity::try_collect_process_facts_by_pid()
        .context("Pi Resume cannot verify prior process identities")?;
    for (label, pid, recorded) in [
        (
            "launcher",
            Some(state.launcher_pid),
            state.launcher_process_start_time.as_deref(),
        ),
        (
            "provider",
            state.provider_pid,
            state.provider_process_start_time.as_deref(),
        ),
    ] {
        let pid = pid.context("Pi retained launch contract has no process identity")?;
        let recorded =
            recorded.context("Pi retained launch contract has no process birth identity")?;
        if let Some(fact) = inventory.get(&pid) {
            if fact.lstart == recorded {
                anyhow::bail!(
                    "Pi Resume refused while the previous {label} execution owner is still alive"
                );
            }
        }
    }
    Ok(state)
}

fn run_pi_provider(
    command: &mut Command,
    server: &PiHelmServer,
    after_spawn: impl FnOnce(u32) -> Result<()>,
) -> Result<i32> {
    let signal = Arc::new(AtomicUsize::new(0));
    for signal_number in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
        signal_hook::flag::register_usize(signal_number, signal.clone(), signal_number as usize)
            .context("install Pi Helm signal cleanup")?;
    }
    let terminal = crate::managed_terminal::ForegroundTerminal::capture()
        .context("read invoking terminal state")?;
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn().context("spawn stock Pi Helm TUI")?;
    let pid = child.id();
    let pgid = pid as libc::pid_t;
    // The child may already have stopped on its first background TTY read;
    // `give_to` also sends SIGCONT.
    if let Err(error) = terminal
        .give_to(pgid)
        .context("hand terminal to stock Pi")
        .and_then(|()| after_spawn(pid))
    {
        terminate_pi_group(pgid, &mut child);
        return Err(error);
    }

    let startup_started = Instant::now();
    let mut startup_observed = false;
    let mut terminate_sent_at = None;
    let mut raw_status = 0;
    loop {
        if !startup_observed {
            if server.is_ready() {
                startup_observed = true;
            } else if startup_started.elapsed() >= CONTROL_READY_NOTICE_DELAY {
                tracing::warn!("Pi control is not ready yet; native startup remains interactive");
                startup_observed = true;
            }
        }
        let externally_requested = server.terminate_requested.load(Ordering::Acquire);
        let signal_requested = signal.load(Ordering::Acquire) != 0;
        if (externally_requested || signal_requested) && terminate_sent_at.is_none() {
            terminate_pi_group_term(pgid);
            terminate_sent_at = Some(Instant::now());
        } else if terminate_sent_at.is_some_and(|sent| sent.elapsed() >= Duration::from_millis(500))
        {
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }

        let waited = unsafe {
            libc::waitpid(
                pid as libc::pid_t,
                &mut raw_status,
                libc::WNOHANG | libc::WUNTRACED,
            )
        };
        if waited == pid as libc::pid_t {
            if libc::WIFSTOPPED(raw_status) {
                unsafe { libc::kill(-pgid, libc::SIGCONT) };
            } else {
                break;
            }
        } else if waited < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                terminate_pi_group(pgid, &mut child);
                return Err(error).context("wait for stock Pi Helm TUI");
            }
        }
        thread::sleep(Duration::from_millis(25));
    }

    #[cfg(unix)]
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        terminate_pi_group(pgid, &mut child);
    }

    let _ = child.try_wait();
    let exit = if libc::WIFEXITED(raw_status) {
        libc::WEXITSTATUS(raw_status) as i32
    } else if libc::WIFSIGNALED(raw_status) {
        128 + libc::WTERMSIG(raw_status) as i32
    } else {
        1
    };
    // A hangup (on this launcher or on Pi) means the terminal closed; the run
    // then ends as a closed terminal and nothing more is written to it.
    let hung_up = signal.load(Ordering::Acquire) == libc::SIGHUP as usize;
    crate::managed_terminal::observe_terminal_after_provider_exit(Some(if hung_up {
        129
    } else {
        exit
    }));
    Ok(exit)
}

fn terminate_pi_group_term(pgid: libc::pid_t) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-pgid, libc::SIGCONT);
        libc::kill(-pgid, libc::SIGTERM);
    }
}

fn terminate_pi_group(pgid: libc::pid_t, child: &mut std::process::Child) {
    terminate_pi_group_term(pgid);
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let child_dead = child.try_wait().ok().flatten().is_some();
        if child_dead && unsafe { libc::kill(-pgid, 0) } != 0 {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    #[cfg(unix)]
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    let _ = child.try_wait();
}

fn write_extension_file(dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir)?;
    set_private_dir(dir)?;
    let path = dir.join(EXTENSION_FILE_NAME);
    fs::write(
        &path,
        crate::qa_fault::patch_asset(EXTENSION_FILE_NAME, EXTENSION_ASSET).as_ref(),
    )?;
    set_private_file(&path)?;
    Ok(path)
}

fn registration_credentials(config: &LaunchConfig) -> Result<(String, String, String)> {
    let home = crate::config::get_longhouse_home()?;
    let machine = home.join("machine");
    let state: Value = fs::read(machine.join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let url = config
        .url
        .clone()
        .or_else(|| std::env::var("LONGHOUSE_PI_HELM_URL").ok())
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
        .or_else(|| std::env::var("LONGHOUSE_PI_HELM_TOKEN").ok())
        .or_else(|| fs::read_to_string(machine.join("device-token")).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("No device token found. Run `longhouse auth` first.")?;
    let machine_name = state
        .get("machine_name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "unknown".into());
    Ok((url, token, machine_name))
}

fn enqueue_terminal_event(
    state: &PiHelmStateFile,
    machine_name: &str,
    exit_code: Option<i32>,
    terminal_state: &str,
    reason: &str,
) -> Result<()> {
    let root = crate::config::get_longhouse_home()?;
    let runtime_key = format!("pi:{}", state.provider_session_id);
    let event = ManagedTerminalEvent {
        runtime_key: &runtime_key,
        session_id: &state.session_id,
        run_id: &state.run_id,
        provider: "pi",
        managed_transport: PI_HELM_TRANSPORT,
        provider_session_id: Some(&state.provider_session_id),
        device_id: Some(machine_name),
        source: "pi_helm_launcher",
        dedupe_prefix: "pi-helm-terminal",
        terminal_state,
        terminal_reason: reason,
        exit_code,
    }
    .to_json();
    crate::managed_terminal::enqueue(&root.join("agent/runtime-events-outbox"), &event)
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

pub fn launch(config: LaunchConfig) -> Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!(
            "longhouse pi Helm needs an interactive terminal; use Console for headless turns"
        );
    }
    let requested_cwd = fs::canonicalize(&config.cwd)
        .with_context(|| format!("resolve Pi workspace {}", config.cwd.display()))?;
    let binary = resolve_binary(config.pi_bin.clone())?;
    let state_root = state_dir()?;
    fs::create_dir_all(&state_root)?;

    let (resume_state, session_id, cwd) = if let Some(session_id) = config.resume_session.as_deref()
    {
        let old = read_resume_state(session_id, &requested_cwd, &binary)?;
        (Some(old), session_id.to_string(), requested_cwd)
    } else {
        (None, Uuid::new_v4().to_string(), requested_cwd)
    };
    let effective_provider = config.provider.clone().or_else(|| {
        resume_state
            .as_ref()
            .and_then(|state| state.native_provider.clone())
    });
    let effective_model = config
        .model
        .clone()
        .or_else(|| resume_state.as_ref().and_then(|state| state.model.clone()));
    let _owner_lock = launch_lock(&session_id)?;
    let _conversation_lock = crate::conversation_lock::ConversationLock::acquire(
        &crate::config::get_longhouse_home()?,
        "pi",
        &session_id,
        resume_state
            .as_ref()
            .map(|state| state.provider_session_id.as_str()),
    )?;
    let target = if let Some(old) = &resume_state {
        let provider_id = old.provider_session_id.clone();
        let file = PathBuf::from(
            old.session_file
                .as_deref()
                .context("Pi retained launch contract has no exact session file")?,
        );
        crate::pi_session::prepare_session(
            &cwd,
            Some(Path::new(&old.session_dir)),
            Some(&provider_id),
            Some(&file),
        )?
    } else {
        crate::pi_session::prepare_session(&cwd, config.session_dir.as_deref(), None, None)?
    };
    let (url, token, machine_name) = registration_credentials(&config)?;
    // Degraded registration must publish the same run identity as the Runtime
    // Host; otherwise later control observations are rejected as another run.
    let resume_attempt_id = resume_state.as_ref().map(|_| Uuid::new_v4().to_string());
    let run_id = resume_attempt_id
        .as_deref()
        .map(|attempt_id| resume_run_id(&session_id, attempt_id))
        .unwrap_or_else(|| provisional_run_id(&session_id));
    let connection_id = Uuid::new_v4().to_string();
    let lease_generation = Uuid::new_v4().to_string();
    let channel_token = Uuid::new_v4().to_string();
    let (socket, socket_dir) = socket_path(&session_id)?;
    let extension_dir = state_root.join("extensions").join(&session_id);
    let extension = write_extension_file(&extension_dir)?;
    let provider_config = json!({
        "pi_provider": effective_provider.clone(),
        "model": effective_model.clone(),
        "session_dir": target.session_dir.clone(),
        "provider_session_id": target.provider_thread_id.clone(),
        "session_file": target.session_file.clone(),
    });
    let mut payload = ManagedLaunchRegistration {
        provider: "pi",
        cwd: &cwd,
        project: None,
        display_name: None,
        machine_name: &machine_name,
        permission_mode: PermissionMode::ProviderLocal,
        provenance: ManagedLaunchProvenance::interactive_helm(),
        extra: vec![
            (
                "provider_session_id",
                json!(target.provider_thread_id.clone()),
            ),
            ("session_id", json!(session_id)),
            ("run_id", json!(run_id)),
            ("connection_id", json!(connection_id)),
            ("lease_generation", json!(lease_generation)),
            ("managed_transport", json!(PI_HELM_TRANSPORT)),
            ("provider_config", provider_config),
        ],
    }
    .to_json();
    payload["session_id"] = json!(session_id);
    if let Some(resume_attempt_id) = resume_attempt_id.as_deref() {
        payload["resume_attempt_id"] = json!(resume_attempt_id);
        payload["provider_thread_id"] = json!(target.provider_thread_id);
    }
    let runtime = tokio::runtime::Runtime::new()?;
    let response = match register_managed_launch_with_timeout(
        &runtime,
        &url,
        &token,
        if resume_state.is_some() {
            "Pi resume"
        } else {
            "Pi"
        },
        &payload,
        Some(&session_id),
        FOREGROUND_REGISTRATION_TIMEOUT,
    ) {
        Ok(response) => Some(response),
        Err(error) if resume_state.is_some() => return Err(error),
        Err(error) => {
            eprintln!("Longhouse: Pi registration degraded; starting stock Pi and retrying registration: {error:#}");
            None
        }
    };
    if let Some(response) = response.as_ref() {
        response.validate_transport("Pi", PI_HELM_TRANSPORT)?;
        if response
            .provider_session_id
            .as_deref()
            .is_some_and(|id| id != target.provider_thread_id.as_str())
        {
            anyhow::bail!("Runtime Host returned a different Pi provider session");
        }
    }
    let mut transaction = response.as_ref().map(|response| {
        ManagedLaunchTransaction::new(&runtime, &url, &token, &session_id, &response.run_id)
    });
    let coordination_token = response
        .as_ref()
        .and_then(|value| value.coordination_token())
        .map(str::to_owned);

    let state = PiHelmStateFile {
        schema_version: 1,
        session_id: session_id.clone(),
        run_id: response
            .as_ref()
            .map(|value| value.run_id.clone())
            .unwrap_or(run_id),
        provider: "pi".into(),
        native_provider: effective_provider.clone(),
        model: effective_model.clone(),
        provider_session_id: target.provider_thread_id.clone(),
        session_file: target
            .session_file
            .as_ref()
            .map(|path| path.display().to_string()),
        cwd: cwd.display().to_string(),
        provider_binary: fs::canonicalize(&binary)
            .unwrap_or_else(|_| PathBuf::from(&binary))
            .display()
            .to_string(),
        session_dir: target.session_dir.display().to_string(),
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
        ready: false,
        terminal_state: None,
        terminal_reason: None,
        exit_code: None,
        started_at: Utc::now().to_rfc3339(),
        updated_at: Utc::now().to_rfc3339(),
    };
    let state_path = state_root.join(format!("{session_id}.json"));
    let server = PiHelmServer::start(state, socket, socket_dir, state_path)?;
    if let Some(value) = coordination_token.as_deref() {
        server.set_coordination_token(value);
    }
    // A launch that missed the registration budget still lists the
    // coordination tools; authority reaches the extension as a frame when the
    // retry recovers, so the tool list never changes after launch.
    let deferred = DeferredNotices::default();
    let degraded = response.is_none().then(|| {
        let recovered_server = server.clone();
        spawn_managed_registration_retry_with_hook(
            &url,
            &token,
            "Pi",
            payload.clone(),
            &session_id,
            deferred.clone(),
            crate::config::get_agent_dir().unwrap_or_else(|_| PathBuf::from(".")),
            Some(Arc::new(move |response: &ManagedLaunchResponse| {
                if let Some(value) = response.coordination_token() {
                    recovered_server.set_coordination_token(value);
                }
            })),
        )
    });
    let socket = &server.socket_path;
    let mut command = crate::spawn_responsibility::provider_command(&binary);
    command
        .arg("--session-dir")
        .arg(&target.session_dir)
        .arg("-e")
        .arg(&extension)
        .current_dir(&cwd)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env("LONGHOUSE_PI_HELM_CHANNEL_PATH", socket)
        .env(
            "LONGHOUSE_PI_HELM_CHANNEL_TOKEN",
            &server.current_state().channel_token,
        )
        .env(
            "LONGHOUSE_PI_HELM_INITIAL_PROMPT",
            config.prompt.as_deref().unwrap_or(""),
        );
    if let Some(model) = &effective_model {
        command.arg("--model").arg(model);
    }
    if let Some(provider) = &effective_provider {
        command.arg("--provider").arg(provider);
    }
    if let Some(file) = &target.session_file {
        command.arg("--session").arg(file);
    } else {
        command.arg("--session-id").arg(&target.provider_thread_id);
    }
    let socket_text = socket.to_string_lossy().into_owned();
    let channel_token = server.current_state().channel_token;
    let mut owned_env: Vec<(&str, &str)> = vec![
        ("LONGHOUSE_PI_HELM_CHANNEL_PATH", socket_text.as_str()),
        ("LONGHOUSE_PI_HELM_CHANNEL_TOKEN", channel_token.as_str()),
        (
            "LONGHOUSE_PI_HELM_INITIAL_PROMPT",
            config.prompt.as_deref().unwrap_or(""),
        ),
        ("LONGHOUSE_PI_HELM_URL", url.as_str()),
    ];
    // Only a session-scoped token reaches the provider. A degraded launch has
    // none yet; the extension then receives it over the channel on recovery.
    if let Some(value) = coordination_token.as_deref() {
        owned_env.push(("LONGHOUSE_COORDINATION_TOKEN", value));
    }
    ManagedIdentity::new(ManagedProvider::Pi, &session_id)
        .with_run_id(&server.current_state().run_id)
        .apply(&mut command, &owned_env);
    let server_for_spawn = server.clone();
    let run_started = std::time::Instant::now();
    let exit_code = match run_pi_provider(&mut command, &server, |pid| {
        let mut guard = server_for_spawn
            .shared
            .lock()
            .expect("Pi Helm state mutex poisoned");
        guard.state.provider_pid = Some(pid);
        guard.state.provider_process_start_time = process_start_time(Some(pid));
        guard.state.status = "running".into();
        guard.state.updated_at = Utc::now().to_rfc3339();
        drop(guard);
        server_for_spawn.persist_state()?;
        if let Some(transaction) = transaction.as_mut() {
            transaction.confirm_or_degrade("Pi", &crate::config::get_agent_dir()?, &deferred, None);
        }
        if let Some(registration) = degraded.as_ref() {
            registration.provider_alive.store(true, Ordering::Release);
        }
        let state = server_for_spawn.current_state();
        crate::warp_cli_agent::emit_session_event(
            "pi",
            "session_start",
            &state.session_id,
            Path::new(&state.cwd),
            None,
        );
        Ok(())
    }) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            let _ = server.mark_stopped(None, "process_gone", "launch_failed");
            server.shutdown();
            return Err(error);
        }
    };
    let run_elapsed = run_started.elapsed();
    let exit_code_opt = Some(exit_code);
    let remote_terminated = server.terminate_requested.load(Ordering::Acquire);
    let (terminal_state, reason) =
        crate::managed_terminal::helm_terminal_classification(exit_code_opt, remote_terminated);
    server.mark_stopped(exit_code_opt, terminal_state, reason)?;
    let final_state = server.current_state();
    crate::warp_cli_agent::emit_session_event(
        "pi",
        "stop",
        &final_state.session_id,
        Path::new(&final_state.cwd),
        None,
    );
    // Retire the slot only once the terminal record is durable: retiring first
    // and failing here would leave neither a current status nor the evidence
    // that the run ended.
    match enqueue_terminal_event(
        &final_state,
        &machine_name,
        exit_code_opt,
        terminal_state,
        reason,
    ) {
        Ok(()) => server
            .status
            .retire_run(&final_state.session_id, &final_state.run_id),
        Err(error) => eprintln!(
            "[pi-helm] terminal record enqueue failed for {}: {error}; keeping the status slot",
            final_state.session_id
        ),
    }
    server.shutdown();
    if let Some(registration) = &degraded {
        registration.provider_alive.store(false, Ordering::Release);
    }
    let registration_summary = degraded
        .as_ref()
        .and_then(|registration| registration.provider_exit_summary());
    drop(degraded);
    for notice in deferred.drain() {
        eprintln!("{notice}");
    }
    if let Some(message) = registration_summary {
        eprintln!("{message}");
    }
    crate::managed_terminal::HelmExitReceipt {
        provider_label: "Pi",
        provider_cli: "pi",
        session_id: &final_state.session_id,
        url: Some(&url),
        cwd: Path::new(&final_state.cwd),
        elapsed: run_elapsed,
        terminal_reason: reason,
        exit_code: exit_code_opt,
        resumable: true,
    }
    .print();
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::{
        pi_live_text_delta, pi_thinking_delta, provisional_run_id, resume_run_id, PiLiveText,
    };
    use serde_json::json;

    #[test]
    fn live_text_accumulates_and_identifies_each_message() {
        let mut live = PiLiveText::default();
        live.start_turn();
        live.start_message();
        live.append("Hel");
        live.append("lo");
        assert_eq!(live.text, "Hello");
        assert_eq!(live.seq, 2);
        assert_eq!(live.turn_id("run"), "run:1:1");
        // Closing publishes the same text under a new sequence.
        assert!(live.complete());
        assert_eq!(live.text, "Hello");
        assert_eq!(live.seq, 3);
        // A second assistant message starts empty under a new id.
        live.start_message();
        assert_eq!(live.text, "");
        assert_eq!(live.turn_id("run"), "run:1:2");
        assert!(!live.complete(), "nothing to close for an empty message");
        // A new turn resets everything.
        live.append("x");
        live.start_turn();
        assert_eq!(live.text, "");
        assert_eq!(live.turn_id("run"), "run:2:0");
    }

    #[test]
    fn live_text_is_capped_at_the_shared_limit() {
        let mut live = PiLiveText::default();
        let chunk = "é".repeat(1000);
        for _ in 0..20 {
            live.append(&chunk);
        }
        assert!(live.text.len() <= crate::status_slot::MAX_LIVE_TEXT_BYTES);
        assert!(live.text.len() >= crate::status_slot::MAX_LIVE_TEXT_BYTES - 1);
    }

    #[test]
    fn only_text_deltas_become_reply_text() {
        let text =
            json!({"kind": "message_update", "message_event_type": "text_delta", "delta": "hi"});
        let thinking = json!({"kind": "message_update", "message_event_type": "thinking_delta", "delta": "hmm"});
        let empty =
            json!({"kind": "message_update", "message_event_type": "text_delta", "delta": ""});
        let tool =
            json!({"kind": "message_update", "message_event_type": "toolcall_delta", "delta": "{"});
        assert_eq!(pi_live_text_delta(&text), Some("hi"));
        assert_eq!(pi_live_text_delta(&thinking), None);
        assert_eq!(pi_live_text_delta(&empty), None);
        assert_eq!(pi_live_text_delta(&tool), None);
        // The same frame is read as thinking, and only as thinking.
        assert_eq!(pi_thinking_delta(&thinking), Some("hmm"));
        assert_eq!(pi_thinking_delta(&text), None);
    }

    #[test]
    fn provisional_run_matches_runtime_host_identity() {
        // UUIDv5 wire identity also used by managed_local_run_id_for_session.
        assert_eq!(
            provisional_run_id("00000000-0000-4000-8000-000000000001"),
            "b376f5d6-ced2-55c0-aa01-af65366a9984"
        );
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
}
