//! Native owner for a managed OpenCode localhost server bridge.
//!
//! This intentionally owns only the stock `opencode serve` lifecycle and its
//! private state. Runtime plugins and answerable permission pauses stay out of
//! this first native slice until their reply path is native too.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use reqwest::Url;
use serde::Serialize;
use serde_json::{json, Value};
#[cfg(unix)]
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

const USERNAME: &str = "opencode";
const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the event stream may take to produce response headers. The stream
/// itself is unbounded by design; only this opening handshake is not.
const OPENCODE_EVENT_HEADER_TIMEOUT: Duration = Duration::from_secs(15);

pub struct StartConfig {
    pub session_id: String,
    pub run_id: String,
    pub cwd: PathBuf,
    pub display_name: Option<String>,
    pub opencode_bin: Option<String>,
    pub claude_dir: Option<PathBuf>,
    pub launch_mode: String,
    pub resume_provider_session_id: Option<String>,
    pub coordination_token: String,
    pub model: Option<String>,
}

#[derive(Serialize)]
pub struct StartResult {
    pub session_id: String,
    pub provider_session_id: String,
    pub server_url: String,
}

#[derive(serde::Deserialize)]
struct ExistingState {
    run_id: String,
    pid: u32,
    provider_session_id: String,
    server_url: String,
}

pub fn start(config: StartConfig) -> Result<StartResult> {
    let session_id = normalize_uuid(&config.session_id, "session_id")?;
    let run_id = normalize_uuid(&config.run_id, "run_id")?;
    let cwd = fs::canonicalize(&config.cwd).with_context(|| {
        format!(
            "OpenCode workspace is unavailable: {}",
            config.cwd.display()
        )
    })?;
    if !cwd.is_dir() {
        bail!("OpenCode workspace is not a directory: {}", cwd.display());
    }
    if !matches!(
        config.launch_mode.as_str(),
        "attached_tui" | "detached" | "keep_server"
    ) {
        bail!("unsupported OpenCode launch mode");
    }
    // A degraded launch starts without Runtime Host authority. Carry the
    // absence explicitly rather than refusing: the MCP server already fails
    // closed on coordination calls when the variable is missing, so the
    // provider stays usable while coordination does not silently appear to work.
    let coordination_token = config.coordination_token.trim();
    let coordination_token = (!coordination_token.is_empty()).then_some(coordination_token);
    let state_dir = state_dir(config.claude_dir.as_deref())?;
    let _start_lock = acquire_start_lock(&state_dir.join(format!("{session_id}.start.lock")))?;
    let state_path = state_dir.join(format!("{session_id}.json"));
    if state_path.exists() {
        let existing = fs::read(&state_path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<ExistingState>(&raw).ok());
        if existing.as_ref().is_none_or(|state| !pid_alive(state.pid)) {
            fs::remove_file(&state_path)?;
        } else if let Some(existing) = existing {
            if existing.run_id == run_id {
                return Ok(StartResult {
                    session_id,
                    provider_session_id: existing.provider_session_id,
                    server_url: existing.server_url,
                });
            }
            bail!(
                "managed OpenCode bridge already has a live state for {session_id}; stop it before starting again"
            );
        } else {
            unreachable!("live OpenCode state was handled above");
        }
    }
    fs::create_dir_all(state_dir.join("logs"))?;
    let binary = resolve_binary(config.opencode_bin)?;
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let log_path = state_dir.join("logs").join(format!("{session_id}.log"));
    // A Resume starts a fresh `opencode serve` process but reuses the
    // Longhouse session's state/log filename. Truncating the log makes the
    // readiness URL belong to this server generation; appending would let
    // `read_listen_url` observe a dead URL from the previous owner before the
    // new process has emitted its own listener line.
    let log = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    let mut command = crate::spawn_responsibility::provider_command(&binary);
    let engine = std::env::current_exe().context("resolve native engine for OpenCode MCP")?;
    // This process is the paired engine binary, so the registered command is
    // absolute and remains valid even when the facade is not on PATH.
    let model = configured_model(config.model.as_deref());
    let mcp_config =
        opencode_mcp_config(&engine, &session_id, coordination_token, model.as_deref());
    // OpenCode 1.18.x treats `--port 0` as the default server port (4096)
    // instead of asking the OS for an ephemeral port. A Resume can therefore
    // reconnect to a dead/stale server or collide with another factory case.
    // Reserve a localhost port ourselves and make this server generation's
    // URL unambiguous.
    let port = free_local_port()?;
    command
        .args(["serve", "--hostname", "127.0.0.1", "--port"])
        .arg(port.to_string())
        .args(["--print-logs"])
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    configure_opencode_environment(&mut command, &session_id, &password, &mcp_config)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().context("start stock OpenCode server")?;
    let pid = child.id();
    let started = Instant::now();
    let server_url = loop {
        if let Some(url) = read_listen_url(&log_path)? {
            break url;
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "OpenCode server exited before readiness ({status}): {}",
                tail(&log_path)?
            );
        }
        if started.elapsed() > READY_TIMEOUT {
            let _ = stop_pid(pid);
            bail!(
                "timed out waiting for OpenCode server readiness: {}",
                tail(&log_path)?
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let result = (|| -> Result<StartResult> {
        let runtime = tokio::runtime::Runtime::new()?;
        let provider_session_id = match config.resume_provider_session_id.as_deref() {
            Some(provider_session_id) => {
                runtime.block_on(assert_session_exists(
                    &server_url,
                    &password,
                    &cwd,
                    provider_session_id,
                ))?;
                provider_session_id.to_owned()
            }
            None => runtime.block_on(create_session(
                &server_url,
                &password,
                &cwd,
                config.display_name.as_deref(),
            ))?,
        };
        let (process_start_time, process_command) = process_identity(pid).unwrap_or_default();
        let now = chrono::Utc::now().to_rfc3339();
        let payload = json!({
            "schema_version": 1, "session_id": session_id, "run_id": run_id,
            "connection_id": Uuid::new_v4().to_string(), "lease_generation": Uuid::new_v4().to_string(),
            "provider_session_id": provider_session_id, "server_url": server_url,
            "pid": pid, "cwd": cwd, "username": USERNAME, "password": password,
            "log_path": log_path, "started_at": now, "updated_at": now,
            "process_start_time": process_start_time, "process_command": process_command,
            "launch_mode": config.launch_mode, "provider_binary": binary,
            "owner_wrapper_pid": 0, "owner_wrapper_start_time": ""
        });
        write_private_json(&state_path, &payload)?;
        write_provider_binding(&provider_binding_path(&session_id)?, &payload)?;
        Ok(StartResult {
            session_id,
            provider_session_id,
            server_url,
        })
    })();
    if result.is_err() {
        let _ = stop_pid(pid);
    }
    result
}

fn opencode_mcp_config(
    engine: &Path,
    session_id: &str,
    coordination_token: Option<&str>,
    model: Option<&str>,
) -> serde_json::Value {
    // A launch without authority gets no token variable (an empty string would
    // look like a credential); the coordination server mints authority on
    // demand once registration recovers.
    let mut environment = json!({
        crate::claude_channel_server::MCP_ROLE_ENV: crate::claude_channel_server::MCP_ROLE_COORDINATION,
        "LONGHOUSE_MANAGED_SESSION_ID": session_id,
    });
    if let Some(token) = coordination_token {
        environment["LONGHOUSE_COORDINATION_TOKEN"] = json!(token);
    }
    let mut config = json!({
        "mcp": {
            "longhouse": {
                "type": "local",
                "command": [engine, "claude-channel", "serve"],
                "environment": environment,
                "enabled": true,
            }
        }
    });
    if let Some(model) = model {
        config["model"] = Value::String(model.to_owned());
    }
    config
}

fn configure_opencode_environment(
    command: &mut Command,
    session_id: &str,
    password: &str,
    mcp_config: &serde_json::Value,
) -> Result<()> {
    ManagedIdentity::new(ManagedProvider::Opencode, session_id).apply(command, &[]);
    command
        .env("OPENCODE_SERVER_USERNAME", USERNAME)
        .env("OPENCODE_SERVER_PASSWORD", password)
        .env(
            "OPENCODE_CONFIG_CONTENT",
            serde_json::to_string(mcp_config)?,
        );
    Ok(())
}

/// Hold an exclusive flock on `lock_path` until the returned file is dropped.
fn acquire_start_lock(lock_path: &Path) -> Result<fs::File> {
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .with_context(|| format!("open OpenCode start lock {}", lock_path.display()))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(file);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        anyhow::bail!(
            "another OpenCode start is in progress for {}",
            lock_path.display()
        );
    }
    Err(anyhow::Error::from(err).context(format!("lock OpenCode start {}", lock_path.display())))
}

pub async fn stop(
    session_id: &str,
    claude_dir: Option<PathBuf>,
    terminal_reason: Option<&str>,
) -> Result<crate::opencode_control::OpenCodeStopResult> {
    let state_dir = claude_dir.map(|path| path.join("managed-local/opencode-server"));
    let reason = terminal_reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("bridge_stop");
    crate::opencode_control::stop_server_bridge_with_reason(
        session_id,
        state_dir.as_deref(),
        reason,
    )
    .await
}

pub fn attach(
    session_id: &str,
    opencode_bin: Option<String>,
    claude_dir: Option<PathBuf>,
    model: Option<String>,
) -> Result<i32> {
    let state_dir = state_dir(claude_dir.as_deref())?;
    let state_path = state_dir.join(format!(
        "{}.json",
        normalize_uuid(session_id, "session_id")?
    ));
    let state = crate::opencode_control::read_for_bridge(session_id, Some(&state_dir))?;
    let binary = resolve_binary(opencode_bin)?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(assert_health(&state.server_url, &state.password))?;
    let mut command = crate::spawn_responsibility::provider_command(binary);
    command
        .args([
            "attach",
            &state.server_url,
            "--session",
            &state.provider_session_id,
        ])
        .current_dir(&state.cwd);
    // An attached TUI is a real interactive provider process on a managed
    // session, so it carries the same identity as the launch. Codex's attach
    // always did; this one did not.
    ManagedIdentity::new(
        ManagedProvider::Opencode,
        normalize_uuid(session_id, "session_id")?,
    )
    .apply(&mut command, &[]);
    command
        .env("OPENCODE_SERVER_USERNAME", &state.username)
        .env("OPENCODE_SERVER_PASSWORD", &state.password);
    if let Some(model) = configured_model(model.as_deref()) {
        command.env(
            "OPENCODE_CONFIG_CONTENT",
            serde_json::to_string(&json!({"model": model}))?,
        );
    }
    let mut child = command.spawn().context("attach stock OpenCode TUI")?;
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let monitor_server_url = state.server_url.clone();
    let monitor_username = state.username.clone();
    let monitor_password = state.password.clone();
    let monitor_cwd = state.cwd.clone();
    let monitor_session_id = normalize_uuid(session_id, "session_id")?;
    let monitor_state_path = state_path.clone();
    let monitor = thread::spawn(move || {
        monitor_opencode_session_rollovers(
            &monitor_server_url,
            &monitor_username,
            &monitor_password,
            &monitor_cwd,
            &monitor_state_path,
            &monitor_session_id,
            stop_rx,
        )
    });
    let status = wait_for_tui_or_bridge_stop(&mut child, &state_path)?;
    let _ = stop_tx.send(true);
    match monitor.join() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "OpenCode session rollover monitor stopped with an error")
        }
        Err(_) => tracing::warn!("OpenCode session rollover monitor panicked"),
    }
    Ok(status.code().unwrap_or(1))
}

/// Wait for the attached TUI, ending it when the bridge it attaches to is gone.
///
/// A managed terminate stops the server and removes the bridge state. The stock
/// TUI does not exit when its server disappears: it kept the user's terminal
/// and this wrapper alive, retrying a dead event stream, so a terminated
/// session left a live-looking owner behind.
fn wait_for_tui_or_bridge_stop(
    child: &mut std::process::Child,
    state_path: &Path,
) -> Result<std::process::ExitStatus> {
    let mut missing_polls = 0;
    loop {
        if let Some(status) = child.try_wait().context("wait for stock OpenCode TUI")? {
            return Ok(status);
        }
        missing_polls = if state_path.exists() {
            0
        } else {
            missing_polls + 1
        };
        if missing_polls >= 2 {
            #[cfg(unix)]
            // SAFETY: signals only the TUI child this wrapper spawned and still owns.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            return child
                .wait()
                .context("wait for stock OpenCode TUI after bridge stop");
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn configured_model(explicit: Option<&str>) -> Option<String> {
    let fallback = std::env::var("LONGHOUSE_OPENCODE_MODEL").ok();
    configured_model_with_fallback(explicit, fallback.as_deref())
}

fn configured_model_with_fallback(
    explicit: Option<&str>,
    fallback: Option<&str>,
) -> Option<String> {
    explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            fallback
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
}

fn monitor_opencode_session_rollovers(
    server_url: &str,
    username: &str,
    password: &str,
    expected_directory: &str,
    state_path: &Path,
    longhouse_session_id: &str,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        while !*stop.borrow() {
            if let Err(error) = monitor_opencode_events_once(
                server_url,
                username,
                password,
                expected_directory,
                state_path,
                longhouse_session_id,
                &mut stop,
            )
            .await
            {
                if *stop.borrow() {
                    break;
                }
                tracing::warn!(error = %error, "OpenCode event monitor disconnected; retrying")
            }
            if !*stop.borrow() {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    changed = stop.changed() => {
                        if changed.is_err() || *stop.borrow() {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    })
}

async fn monitor_opencode_events_once(
    server_url: &str,
    username: &str,
    password: &str,
    expected_directory: &str,
    state_path: &Path,
    longhouse_session_id: &str,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let request = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        // OpenCode's long-lived SSE endpoint can close a compressed response
        // without a complete compression trailer. Ask for identity bytes so
        // the monitor can consume the event stream as the provider emits it.
        .no_gzip()
        .build()?
        .get(format!("{server_url}/global/event"))
        .header("Accept-Encoding", "identity")
        .basic_auth(username, Some(password))
        .send();
    // `connect_timeout` bounds only the handshake, and this stream is
    // long-lived so it cannot carry a total request timeout. A server that
    // accepts and then never answers -- wedged, half-open after a sleep, or a
    // recycled port owned by something else -- parked this future forever.
    // Nothing else polled the stop watch while it did, so on TUI exit the
    // attach wrapper's monitor.join() never returned and the user's terminal
    // was held until the process was killed. Bound the wait for headers and
    // let a requested stop win it.
    let mut response = tokio::select! {
        result = request => result?,
        changed = stop.changed() => {
            if changed.is_err() || *stop.borrow() {
                return Ok(());
            }
            bail!("OpenCode event stream stop signal changed before response headers");
        }
        _ = tokio::time::sleep(OPENCODE_EVENT_HEADER_TIMEOUT) => {
            bail!(
                "OpenCode event stream sent no response headers within {:?}",
                OPENCODE_EVENT_HEADER_TIMEOUT
            );
        }
    };
    if !response.status().is_success() {
        bail!("OpenCode event stream failed ({})", response.status());
    }
    // Subscribe first, then read the current state: a transition between the two
    // is replayed by the stream, so the snapshot can only be older than it.
    if let Err(error) = publish_status_snapshot(
        server_url,
        username,
        password,
        expected_directory,
        state_path,
        longhouse_session_id,
    )
    .await
    {
        tracing::warn!(error = %error, "OpenCode status snapshot was not published");
    }
    let mut pending = String::new();
    let mut live_text = LiveTextTracker::default();
    let mut compaction = CompactionTracker::default();
    while !*stop.borrow() {
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk?,
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    return Ok(());
                }
                continue;
            },
        };
        let Some(chunk) = chunk else {
            break;
        };
        pending.push_str(&String::from_utf8_lossy(&chunk));
        while let Some((boundary, delimiter_len)) = sse_frame_boundary(&pending) {
            let frame = pending[..boundary].to_string();
            pending.drain(..boundary + delimiter_len);
            for line in frame.lines() {
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                if !event_matches_directory(&event, expected_directory) {
                    continue;
                }
                if let Some(provider_session_id) = top_level_created_session_id(&event) {
                    update_provider_session_id(
                        state_path,
                        longhouse_session_id,
                        provider_session_id,
                        Some(&provider_binding_path(longhouse_session_id)?),
                    )?;
                    // A session that was just created has run nothing, and OpenCode
                    // announces no `idle` for it. Without this the Runtime Host
                    // never observes a turn boundary before the first prompt.
                    if let Err(error) = publish_phase_signal(
                        state_path,
                        longhouse_session_id,
                        provider_session_id,
                        crate::managed_phase_contract::PHASE_IDLE,
                    ) {
                        tracing::warn!(error = %error, "OpenCode initial idle signal was not enqueued");
                    }
                }
                let now = std::time::Instant::now();
                if let Some(preview) = live_text.observe(&event, now) {
                    if let Err(error) =
                        publish_live_text(state_path, longhouse_session_id, &preview)
                    {
                        tracing::warn!(error = %error, "OpenCode live text was not published");
                    }
                }
                match live_text.observe_kinds(&event, now) {
                    Some(LiveKind::Thinking(preview)) => {
                        if let Err(error) =
                            publish_live_text(state_path, longhouse_session_id, &preview)
                        {
                            tracing::warn!(error = %error, "OpenCode thinking was not published");
                        }
                    }
                    Some(LiveKind::Tool(tool)) => {
                        let seq = live_text.next_seq();
                        if let Err(error) =
                            publish_live_tool(state_path, longhouse_session_id, &tool, seq)
                        {
                            tracing::warn!(error = %error, "OpenCode tool was not published");
                        }
                    }
                    None => {}
                }
                if let Some((provider_session_id, phase)) = compaction.phase(&event) {
                    if let Err(error) = publish_phase_signal(
                        state_path,
                        longhouse_session_id,
                        provider_session_id,
                        phase,
                    ) {
                        tracing::warn!(error = %error, phase, "OpenCode phase signal was not enqueued");
                    }
                }
                if let Some((provider_session_id, failure)) = extract_provider_failure(&event) {
                    if let Err(error) = publish_provider_failure(
                        state_path,
                        longhouse_session_id,
                        provider_session_id,
                        &failure,
                    ) {
                        tracing::warn!(error = %error, "OpenCode provider_failure presence was not enqueued");
                    }
                }
                if let Some(provider_session_id) = idle_session_id(&event) {
                    let longhouse_session_id = longhouse_session_id.to_string();
                    let provider_session_id = provider_session_id.to_string();
                    tokio::spawn(async move {
                        wake_transcript_shipper(&longhouse_session_id, &provider_session_id).await;
                    });
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn sse_frame_boundary(pending: &str) -> Option<(usize, usize)> {
    let lf = pending.find("\n\n").map(|offset| (offset, 2));
    let crlf = pending.find("\r\n\r\n").map(|offset| (offset, 4));
    match (lf, crlf) {
        (Some(left), Some(right)) => Some(if left.0 <= right.0 { left } else { right }),
        (Some(boundary), None) | (None, Some(boundary)) => Some(boundary),
        (None, None) => None,
    }
}

fn top_level_created_session_id(event: &Value) -> Option<&str> {
    let payload = event.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("session.created") {
        return None;
    }
    let properties = payload.get("properties")?;
    let info = properties.get("info")?;
    if info
        .get("parentID")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return None;
    }
    properties
        .get("sessionID")
        .and_then(Value::as_str)
        .or_else(|| info.get("id").and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
}

/// Map OpenCode's session status stream onto the managed phase contract.
///
/// Without these signals the Runtime Host never sees an OpenCode Helm turn end:
/// the send lock waited out its full timeout, so a second message within five
/// minutes sat queued, and the composer never offered steer because the served
/// session never read as executing.
fn status_phase(event: &Value) -> Option<(&str, &'static str)> {
    let payload = event.get("payload")?;
    let properties = payload.get("properties")?;
    let session_id = properties
        .get("sessionID")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())?;
    let phase = match payload.get("type").and_then(Value::as_str)? {
        "session.idle" => crate::managed_phase_contract::PHASE_IDLE,
        "session.status" => match properties
            .get("status")
            .and_then(|status| status.get("type"))
            .and_then(Value::as_str)?
        {
            "idle" => crate::managed_phase_contract::PHASE_IDLE,
            "busy" | "retry" => crate::managed_phase_contract::PHASE_RUNNING,
            _ => return None,
        },
        _ => return None,
    };
    Some((session_id, phase))
}

/// OpenCode compacts inside its own `busy` status, so the status stream alone
/// reads a compaction as ordinary work.
///
/// What OpenCode 1.19.6 sends on `/global/event` for both a `/compact` and an
/// automatic compaction (captured by `make prove opencode/helm:compaction`,
/// 2026-12-10): a user message holding a `compaction` part, `session.status`
/// busy, then the summary itself as an assistant message with `summary: true`
/// (announced unfinished, busy again, its text, then finished), then
/// `session.compacted`, busy, and either `session.status` idle (`/compact`) or
/// the turn carrying on (automatic). The `session.compaction.*` names in the
/// binary never reach this stream. So a session is compacting from its
/// unfinished summary message until that message finishes (an error finishes
/// it too), `session.compacted`, idle or `session.error`, and a `busy` in
/// between keeps it compacting.
#[derive(Default)]
struct CompactionTracker {
    compacting: HashSet<String>,
}

impl CompactionTracker {
    fn phase<'a>(&mut self, event: &'a Value) -> Option<(&'a str, &'static str)> {
        let payload = event.get("payload")?;
        let properties = payload.get("properties")?;
        let kind = payload.get("type").and_then(Value::as_str)?;
        if kind == "message.updated" {
            let info = properties.get("info")?;
            if info.get("role").and_then(Value::as_str) != Some("assistant")
                || info.get("summary").and_then(Value::as_bool) != Some(true)
            {
                return None;
            }
            let session_id = info
                .get("sessionID")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())?;
            let finished = info
                .get("time")
                .and_then(|time| time.get("completed"))
                .is_some_and(|completed| !completed.is_null());
            if !finished {
                self.compacting.insert(session_id.to_string());
                return Some((session_id, crate::managed_phase_contract::PHASE_COMPACTING));
            }
            // OpenCode is still busy after the summary: a `/compact` reports idle
            // next, an automatic compaction carries on with the turn.
            return self
                .compacting
                .remove(session_id)
                .then_some((session_id, crate::managed_phase_contract::PHASE_RUNNING));
        }
        if kind == "session.compacted" {
            let session_id = properties.get("sessionID").and_then(Value::as_str)?;
            return self
                .compacting
                .remove(session_id)
                .then_some((session_id, crate::managed_phase_contract::PHASE_RUNNING));
        }
        if kind == "session.error" {
            let session_id = properties.get("sessionID").and_then(Value::as_str)?;
            self.compacting.remove(session_id);
            return Some((session_id, crate::managed_phase_contract::PHASE_IDLE));
        }
        let (session_id, phase) = status_phase(event)?;
        if phase == crate::managed_phase_contract::PHASE_IDLE {
            self.compacting.remove(session_id);
        } else if self.compacting.contains(session_id) {
            return Some((session_id, crate::managed_phase_contract::PHASE_COMPACTING));
        }
        Some((session_id, phase))
    }
}

/// Publish the bound session's current phase from OpenCode's own status map.
///
/// The event stream reports transitions only, so a session that is already idle
/// when the bridge attaches (every fresh Helm launch) emits nothing, and the
/// Runtime Host reads its activity as unknown. A SEND is dispatched only at an
/// observed turn boundary and parks otherwise, so the first message sent to an
/// OpenCode Helm session was held until a turn it could never start had ended.
/// Reading the map once per connection also repairs a transition missed while
/// the stream was down.
async fn publish_status_snapshot(
    server_url: &str,
    username: &str,
    password: &str,
    expected_directory: &str,
    state_path: &Path,
    longhouse_session_id: &str,
) -> Result<()> {
    let state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    let Some(provider_session_id) = state
        .get("provider_session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    let statuses: Value = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?
        .get(status_snapshot_url(server_url, expected_directory)?)
        .basic_auth(username, Some(password))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    match snapshot_phase(&statuses, provider_session_id) {
        Some(phase) => {
            publish_phase_signal(state_path, longhouse_session_id, provider_session_id, phase)
        }
        None => Ok(()),
    }
}

fn status_snapshot_url(server_url: &str, directory: &str) -> Result<Url> {
    let mut url = Url::parse(server_url.trim())?;
    url.set_path("/session/status");
    if !directory.trim().is_empty() {
        url.query_pairs_mut().append_pair("directory", directory);
    }
    Ok(url)
}

/// `GET /session/status` lists only sessions that are doing something; a session
/// that is absent from the map is idle. An unrecognised status is not evidence
/// of either phase, so it publishes nothing.
fn snapshot_phase(statuses: &Value, provider_session_id: &str) -> Option<&'static str> {
    match statuses
        .get(provider_session_id)
        .and_then(|status| status.get("type"))
        .and_then(Value::as_str)
    {
        None | Some("idle") => Some(crate::managed_phase_contract::PHASE_IDLE),
        Some("busy" | "retry") => Some(crate::managed_phase_contract::PHASE_RUNNING),
        Some(_) => None,
    }
}

const OPENCODE_BRIDGE_TRANSPORT: &str = "opencode_server_bridge";

/// Enqueue one phase signal for the bound provider session only; child
/// sessions (subagents) share the event stream but not the Longhouse turn.
fn publish_phase_signal(
    state_path: &Path,
    longhouse_session_id: &str,
    provider_session_id: &str,
    phase: &str,
) -> Result<()> {
    let state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    if state.get("provider_session_id").and_then(Value::as_str) != Some(provider_session_id) {
        return Ok(());
    }
    let Some(run_id) = state
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    let occurred_at = chrono::Utc::now();
    // One slot per session, overwritten in place. The bridge publishes from a
    // free function, so it shares this session's publisher rather than minting
    // a new epoch on every event.
    crate::status_slot::publisher_for("opencode", OPENCODE_BRIDGE_TRANSPORT, longhouse_session_id)
        .publish(
            crate::status_slot::StatusUpdate::phase(
                longhouse_session_id,
                run_id,
                &occurred_at.to_rfc3339(),
                phase,
            )
            .with_payload(json!({"provider_session_id": provider_session_id})),
        );
    Ok(())
}

fn extract_provider_failure(event: &Value) -> Option<(&str, Value)> {
    let payload = event.get("payload")?;
    let kind = payload.get("type").and_then(Value::as_str)?;
    let properties = payload.get("properties")?;
    let (session_id, error) = match kind {
        "session.error" => (
            properties
                .get("sessionID")
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())?,
            properties.get("error").filter(|v| !v.is_null())?,
        ),
        "message.updated" => {
            let info = properties.get("info")?;
            if info.get("role").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            (
                info.get("sessionID")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())?,
                info.get("error").filter(|v| !v.is_null())?,
            )
        }
        _ => return None,
    };
    let name = error.get("name").and_then(Value::as_str);
    if name == Some("MessageAbortedError") {
        return None;
    }
    let detail = error.get("data");
    let text = detail
        .and_then(|d| d.get("message"))
        .and_then(Value::as_str)
        .or_else(|| error.get("message").and_then(Value::as_str))
        .or(name)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let mut failure = json!({
        "error": crate::pipeline::parser::bounded_text(text, 500),
        "provider": "opencode",
        "terminal": true,
        "source": "hook",
    });
    if let Some(name) = name {
        failure["error_type"] = json!(name);
    }
    if let Some(status) = detail
        .and_then(|d| d.get("statusCode"))
        .and_then(Value::as_u64)
    {
        failure["status_code"] = json!(status);
    }
    Some((session_id, failure))
}

fn publish_provider_failure(
    state_path: &Path,
    longhouse_session_id: &str,
    provider_session_id: &str,
    failure: &Value,
) -> Result<()> {
    let state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    if state.get("provider_session_id").and_then(Value::as_str) != Some(provider_session_id) {
        return Ok(());
    }
    let Some(run_id) = state
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    let home = crate::config::get_longhouse_home()?;
    let presence = json!({
        "session_id": longhouse_session_id,
        "run_id": run_id,
        "provider": "opencode",
        "provider_session_id": provider_session_id,
        "state": "idle",
        "occurred_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "control_path": "managed",
        "provider_failure": failure,
    });
    crate::hook_outbox::enqueue_presence(&home, &presence)?;
    Ok(())
}
#[derive(Debug, PartialEq)]
struct LivePreview {
    provider_session_id: String,
    message_id: String,
    seq: u64,
    /// Everything the message has said so far.
    text: String,
    /// `None` for reply text; `thinking` for a reasoning part.
    kind: Option<&'static str>,
}

/// One tool call (or subagent task) part, as the event stream last stated it.
#[derive(Debug, PartialEq)]
struct LiveTool {
    provider_session_id: String,
    message_id: String,
    call_id: String,
    name: String,
    /// `running`, `completed` or `failed`.
    state: &'static str,
    input: Option<Value>,
    /// The output so far while running, the whole output when it ends.
    output: Option<String>,
}

/// What `LiveTextTracker::observe_kinds` reads besides reply text.
#[derive(Debug, PartialEq)]
enum LiveKind {
    Thinking(LivePreview),
    Tool(LiveTool),
}

/// A tool's running output is restated at most this often, the rate reply text is.
const LIVE_TOOL_OUTPUT_EVERY: Duration = Duration::from_millis(100);

/// How often the newest text of one part is restated.
const LIVE_TEXT_EVERY: Duration = Duration::from_millis(200);

/// Accumulates `message.part.delta` text from `/global/event` into the cumulative
/// reply text of each message.
///
/// A delta names only its part, and a reasoning part's deltas are `field: "text"`
/// too, so text is shown only for a part `message.part.updated` has declared to
/// be `text`. A delta that arrives first is kept until then.
#[derive(Default)]
struct LiveTextTracker {
    part_types: HashMap<String, String>,
    text: HashMap<String, String>,
    last_emit: HashMap<String, std::time::Instant>,
    seq: u64,
    /// Cumulative reasoning text per reasoning part.
    thinking: HashMap<String, String>,
    /// What was last stated for each tool part: its status and the output length.
    tools: HashMap<String, (String, usize)>,
}

impl LiveTextTracker {
    fn observe(&mut self, event: &Value, now: std::time::Instant) -> Option<LivePreview> {
        let payload = event.get("payload")?;
        let properties = payload.get("properties")?;
        match payload.get("type").and_then(Value::as_str)? {
            "message.part.updated" => {
                let part = properties.get("part")?;
                let part_id = part.get("id").and_then(Value::as_str)?;
                let kind = part.get("type").and_then(Value::as_str)?;
                self.part_types
                    .insert(part_id.to_string(), kind.to_string());
                if kind != "text" {
                    return None;
                }
                // The authoritative snapshot replaces what the deltas built. Only
                // a part that has had deltas is an assistant's streamed text; a
                // user's text part arrives as an update alone.
                let text = part.get("text").and_then(Value::as_str)?;
                let known = self.text.contains_key(part_id);
                if !known || text.is_empty() {
                    return None;
                }
                self.text.insert(part_id.to_string(), text.to_string());
                self.preview(
                    part_id,
                    part.get("messageID")?.as_str()?,
                    part.get("sessionID")?.as_str()?,
                    now,
                    true,
                )
            }
            "message.part.delta" => {
                if properties.get("field").and_then(Value::as_str) != Some("text") {
                    return None;
                }
                let part_id = properties.get("partID").and_then(Value::as_str)?;
                let delta = properties.get("delta").and_then(Value::as_str)?;
                let message_id = properties.get("messageID").and_then(Value::as_str)?;
                let session_id = properties.get("sessionID").and_then(Value::as_str)?;
                match self.part_types.get(part_id).map(String::as_str) {
                    Some("text") | None => {}
                    Some(_) => return None,
                }
                self.text
                    .entry(part_id.to_string())
                    .or_default()
                    .push_str(delta);
                if self.part_types.get(part_id).map(String::as_str) != Some("text") {
                    return None;
                }
                self.preview(part_id, message_id, session_id, now, false)
            }
            _ => None,
        }
    }

    fn preview(
        &mut self,
        part_id: &str,
        message_id: &str,
        session_id: &str,
        now: std::time::Instant,
        force: bool,
    ) -> Option<LivePreview> {
        let due = self
            .last_emit
            .get(part_id)
            .is_none_or(|last| now.duration_since(*last) >= LIVE_TEXT_EVERY);
        if !due && !force {
            return None;
        }
        self.last_emit.insert(part_id.to_string(), now);
        self.seq += 1;
        Some(LivePreview {
            provider_session_id: session_id.to_string(),
            message_id: message_id.to_string(),
            seq: self.seq,
            text: self.text.get(part_id)?.clone(),
            kind: None,
        })
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Reasoning and tool parts, which `observe` leaves alone. Call it after `observe` for the same event: `observe`
    /// is what records each part's type.
    fn observe_kinds(&mut self, event: &Value, now: std::time::Instant) -> Option<LiveKind> {
        let payload = event.get("payload")?;
        let properties = payload.get("properties")?;
        match payload.get("type").and_then(Value::as_str)? {
            "message.part.updated" => {
                let part = properties.get("part")?;
                let part_id = part.get("id").and_then(Value::as_str)?;
                let message_id = part.get("messageID").and_then(Value::as_str)?;
                let session_id = part.get("sessionID").and_then(Value::as_str)?;
                match part.get("type").and_then(Value::as_str)? {
                    "reasoning" => {
                        // The snapshot is authoritative; a part announced empty keeps what its deltas built,
                        // including deltas that arrived before the part was known to be reasoning.
                        let carried = self.text.remove(part_id);
                        match part.get("text").and_then(Value::as_str) {
                            Some(text) if !text.is_empty() => {
                                self.thinking.insert(part_id.to_string(), text.to_string());
                            }
                            _ => {
                                if let Some(carried) = carried {
                                    self.thinking.entry(part_id.to_string()).or_insert(carried);
                                }
                            }
                        }
                        if self.thinking.get(part_id).is_none_or(String::is_empty) {
                            return None;
                        }
                        self.thinking_preview(part_id, message_id, session_id, now, true)
                    }
                    "tool" => {
                        let state = part.get("state")?;
                        let status = state.get("status").and_then(Value::as_str)?;
                        let output = state
                            .get("output")
                            .or_else(|| state.get("metadata").and_then(|meta| meta.get("output")))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let (label, finished) = match status {
                            "completed" => ("completed", true),
                            "error" => ("failed", true),
                            _ => ("running", false),
                        };
                        let key = status.to_string();
                        let length = output.as_ref().map_or(0, String::len);
                        let previous = self.tools.get(part_id);
                        let status_changed = previous.is_none_or(|(seen, _)| *seen != key);
                        let output_grew = !status_changed
                            && !finished
                            && previous.is_some_and(|(_, seen)| *seen != length);
                        if !status_changed && !output_grew {
                            return None;
                        }
                        if output_grew
                            && self.last_emit.get(part_id).is_some_and(|last| {
                                now.duration_since(*last) < LIVE_TOOL_OUTPUT_EVERY
                            })
                        {
                            return None;
                        }
                        self.tools.insert(part_id.to_string(), (key, length));
                        self.last_emit.insert(part_id.to_string(), now);
                        Some(LiveKind::Tool(LiveTool {
                            provider_session_id: session_id.to_string(),
                            message_id: message_id.to_string(),
                            call_id: part
                                .get("callID")
                                .and_then(Value::as_str)
                                .unwrap_or(part_id)
                                .to_string(),
                            name: part.get("tool").and_then(Value::as_str)?.to_string(),
                            state: label,
                            input: state
                                .get("input")
                                .filter(|input| input.is_object())
                                .cloned(),
                            output,
                        }))
                    }
                    _ => None,
                }
            }
            "message.part.delta" => {
                if properties.get("field").and_then(Value::as_str) != Some("text") {
                    return None;
                }
                let part_id = properties.get("partID").and_then(Value::as_str)?;
                if self.part_types.get(part_id).map(String::as_str) != Some("reasoning") {
                    return None;
                }
                let delta = properties.get("delta").and_then(Value::as_str)?;
                let message_id = properties.get("messageID").and_then(Value::as_str)?;
                let session_id = properties.get("sessionID").and_then(Value::as_str)?;
                let text = self.thinking.entry(part_id.to_string()).or_default();
                crate::status_slot::append_live_text(text, delta);
                self.thinking_preview(part_id, message_id, session_id, now, false)
            }
            _ => None,
        }
    }

    fn thinking_preview(
        &mut self,
        part_id: &str,
        message_id: &str,
        session_id: &str,
        now: std::time::Instant,
        force: bool,
    ) -> Option<LiveKind> {
        if crate::qa_fault::mutant("opencode-helm-thinking-forward") {
            return None;
        }
        let key = format!("{part_id}:thinking");
        let due = self
            .last_emit
            .get(&key)
            .is_none_or(|last| now.duration_since(*last) >= LIVE_TEXT_EVERY);
        if !due && !force {
            return None;
        }
        self.last_emit.insert(key, now);
        self.seq += 1;
        Some(LiveKind::Thinking(LivePreview {
            provider_session_id: session_id.to_string(),
            message_id: message_id.to_string(),
            seq: self.seq,
            text: self.thinking.get(part_id)?.clone(),
            kind: if crate::qa_fault::mutant("opencode-helm-thinking-as-reply") {
                None
            } else {
                Some("thinking")
            },
        }))
    }
}

/// State the live reply text, or the live reasoning text, in the session's status slot: the newest text is
/// the whole statement, so a burst of deltas costs one slot write.
fn publish_live_text(
    state_path: &Path,
    longhouse_session_id: &str,
    preview: &LivePreview,
) -> Result<()> {
    let state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    // A subagent's session has its own id; only the bound session's text is
    // this session's reply.
    if state.get("provider_session_id").and_then(Value::as_str)
        != Some(preview.provider_session_id.as_str())
    {
        return Ok(());
    }
    let Some(run_id) = state
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    let occurred_at = chrono::Utc::now();
    // Reasoning is shown as its own kind and states the thinking phase; reply text states running.
    let thinking = preview.kind == Some("thinking");
    let phase = if thinking {
        crate::managed_phase_contract::PHASE_THINKING
    } else {
        crate::managed_phase_contract::PHASE_RUNNING
    };
    crate::status_slot::publisher_for("opencode", OPENCODE_BRIDGE_TRANSPORT, longhouse_session_id)
        .publish(
            crate::status_slot::StatusUpdate::phase(
                longhouse_session_id,
                run_id,
                &occurred_at.to_rfc3339(),
                phase,
            )
            .with_payload(json!({"provider_session_id": preview.provider_session_id}))
            .with_preview(Some(crate::status_slot::StatusPreview {
                turn_id: preview.message_id.clone(),
                seq: preview.seq,
                live_text: preview.text.clone(),
                turn_completed: false,
                progress_kind: "opencode_helm_stream".into(),
                provider_session_id: Some(preview.provider_session_id.clone()),
                kind: preview.kind.map(str::to_string),
                ..Default::default()
            })),
        );
    Ok(())
}

/// Post one tool or subagent call as its own durable event, and state its name as the session's phase.
///
/// The status slot keeps only the newest preview and a call can start and end inside one beat, so the preview
/// goes through the outbox. The slot still carries the phase: "Using bash" on the facts lane.
fn publish_live_tool(
    state_path: &Path,
    longhouse_session_id: &str,
    tool: &LiveTool,
    seq: u64,
) -> Result<()> {
    let state: Value = serde_json::from_slice(&fs::read(state_path)?)?;
    if state.get("provider_session_id").and_then(Value::as_str)
        != Some(tool.provider_session_id.as_str())
    {
        return Ok(());
    }
    let Some(run_id) = state
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(());
    };
    let summary = tool
        .input
        .as_ref()
        .map(|input| crate::status_slot::tool_arguments_summary(&tool.name, input))
        .unwrap_or_default();
    let output = tool
        .output
        .as_deref()
        .and_then(crate::status_slot::bounded_tool_tail);
    let text = output
        .clone()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| (!summary.is_empty()).then_some(summary))
        .unwrap_or_else(|| tool.name.clone());
    let preview = crate::status_slot::StatusPreview {
        turn_id: tool.message_id.clone(),
        seq,
        live_text: text,
        turn_completed: tool.state != "running",
        progress_kind: "opencode_helm_stream".into(),
        provider_session_id: Some(tool.provider_session_id.clone()),
        kind: Some(
            if crate::qa_fault::mutant("opencode-helm-subagent-as-tool") {
                "tool"
            } else {
                crate::status_slot::tool_preview_kind(&tool.name)
            }
            .into(),
        ),
        tool_name: Some(tool.name.clone()),
        tool_call_id: Some(tool.call_id.clone()),
        tool_input: tool.input.clone(),
        tool_output: output,
        tool_state: Some(tool.state.into()),
    };
    if crate::qa_fault::mutant("opencode-helm-tool-forward") {
        return Ok(());
    }
    let outbox = crate::config::get_agent_runtime_events_outbox_dir()?;
    crate::status_slot::enqueue_preview_event(
        &outbox,
        "opencode",
        longhouse_session_id,
        run_id,
        OPENCODE_BRIDGE_TRANSPORT,
        preview,
    )?;
    let occurred_at = chrono::Utc::now();
    let (phase, name) = if tool.state == "running" {
        (
            crate::managed_phase_contract::PHASE_RUNNING,
            Some(tool.name.as_str()),
        )
    } else {
        (crate::managed_phase_contract::PHASE_THINKING, None)
    };
    crate::status_slot::publisher_for("opencode", OPENCODE_BRIDGE_TRANSPORT, longhouse_session_id)
        .publish(
            crate::status_slot::StatusUpdate::phase(
                longhouse_session_id,
                run_id,
                &occurred_at.to_rfc3339(),
                phase,
            )
            .with_tool(name)
            .with_payload(json!({"provider_session_id": tool.provider_session_id})),
        );
    Ok(())
}

fn idle_session_id(event: &Value) -> Option<&str> {
    let payload = event.get("payload")?;
    let event_type = payload.get("type").and_then(Value::as_str)?;
    let properties = payload.get("properties")?;
    let idle = event_type == "session.idle"
        || (event_type == "session.status"
            && properties
                .get("status")
                .and_then(|status| status.get("type"))
                .and_then(Value::as_str)
                == Some("idle"));
    idle.then(|| properties.get("sessionID").and_then(Value::as_str))
        .flatten()
        .filter(|value| !value.trim().is_empty())
}

#[cfg(unix)]
pub(crate) async fn wake_transcript_shipper(longhouse_session_id: &str, provider_session_id: &str) {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let database_path = opencode_database_path(&home);
    if !database_path.is_file() {
        return;
    }
    let Ok(socket_path) = crate::config::get_agent_transcript_wake_socket_path() else {
        return;
    };
    if !socket_path.exists() {
        return;
    }
    let _ = send_transcript_wake(
        &socket_path,
        &database_path,
        longhouse_session_id,
        provider_session_id,
    )
    .await;
}

fn opencode_database_path(home: &Path) -> PathBuf {
    crate::opencode_db::opencode_db_override(home)
        .unwrap_or_else(|| crate::opencode_db::opencode_data_dir(home).join("opencode.db"))
}

#[cfg(unix)]
async fn send_transcript_wake(
    socket_path: &Path,
    database_path: &Path,
    longhouse_session_id: &str,
    provider_session_id: &str,
) -> std::io::Result<()> {
    let file_len_hint = database_path.metadata().ok().map(|value| value.len());
    let payload = json!({
        "provider": "opencode",
        "path": database_path,
        "phase": "idle",
        "session_id": longhouse_session_id,
        "turn_id": provider_session_id,
        "wake_reason": "turn_completed",
        "observed_at_ms": chrono::Utc::now().timestamp_millis(),
        "file_len_hint": file_len_hint,
    })
    .to_string()
    .into_bytes();
    let mut stream = tokio::time::timeout(
        Duration::from_millis(75),
        tokio::net::UnixStream::connect(socket_path),
    )
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "transcript wake connect timed out",
        )
    })??;
    tokio::time::timeout(Duration::from_millis(75), stream.write_all(&payload))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "transcript wake write timed out",
            )
        })??;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) async fn wake_transcript_shipper(
    _longhouse_session_id: &str,
    _provider_session_id: &str,
) {
}

fn update_provider_session_id(
    state_path: &Path,
    longhouse_session_id: &str,
    provider_session_id: &str,
    binding_path: Option<&Path>,
) -> Result<()> {
    let raw = fs::read(state_path)
        .with_context(|| format!("read OpenCode bridge state {}", state_path.display()))?;
    let mut state: Value = serde_json::from_slice(&raw)?;
    if state.get("session_id").and_then(Value::as_str) != Some(longhouse_session_id) {
        bail!("OpenCode bridge state changed ownership while attached");
    }
    if state.get("provider_session_id").and_then(Value::as_str) == Some(provider_session_id) {
        return Ok(());
    }
    if let Some(previous) = state
        .get("provider_session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
    {
        let history = state
            .as_object_mut()
            .and_then(|object| {
                object
                    .entry("previous_provider_session_ids")
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
            })
            .context("OpenCode bridge provider identity history is invalid")?;
        if !history
            .iter()
            .any(|value| value.as_str() == Some(&previous))
        {
            history.push(Value::String(previous));
        }
    }
    state["provider_session_id"] = Value::String(provider_session_id.to_string());
    state["updated_at"] = Value::String(chrono::Utc::now().to_rfc3339());
    write_private_json(state_path, &state)?;
    if let Some(path) = binding_path {
        write_provider_binding(path, &state)?;
    }
    Ok(())
}

fn provider_binding_path(longhouse_session_id: &str) -> Result<PathBuf> {
    Ok(crate::config::get_longhouse_home()?
        .join("managed-local/opencode/bridge/sessions")
        .join(format!("{longhouse_session_id}.json")))
}

fn write_provider_binding(path: &Path, state: &Value) -> Result<()> {
    let longhouse_session_id = state
        .get("session_id")
        .and_then(Value::as_str)
        .context("OpenCode bridge state has no Longhouse session id")?;
    let provider_session_id = state
        .get("provider_session_id")
        .and_then(Value::as_str)
        .context("OpenCode bridge state has no provider session id")?;
    write_private_json(
        path,
        &json!({
            "schema_version": 1,
            "provider": "opencode",
            "adapter": "opencode_server_bridge",
            "longhouse_session_id": longhouse_session_id,
            "provider_session_id": provider_session_id,
            "previous_provider_session_ids": state
                .get("previous_provider_session_ids")
                .cloned()
                .unwrap_or_else(|| json!([])),
            "cwd": state.get("cwd").cloned().unwrap_or(Value::Null),
            "provider_binary": state.get("provider_binary").cloned().unwrap_or(Value::Null),
            "launch_mode": state.get("launch_mode").cloned().unwrap_or(Value::Null),
            "updated_at": state.get("updated_at").cloned().unwrap_or(Value::Null),
        }),
    )
}

fn paths_resolve_equal(left: &str, right: &str) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => Path::new(left) == Path::new(right),
    }
}

fn event_matches_directory(event: &Value, expected_directory: &str) -> bool {
    event
        .get("directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some_and(|value| paths_resolve_equal(value, expected_directory))
}

fn state_dir(claude_dir: Option<&Path>) -> Result<PathBuf> {
    match claude_dir {
        Some(path) => Ok(path.join("managed-local/opencode-server")),
        None => crate::managed_opencode_scan::default_opencode_server_state_dir()
            .context("could not resolve OpenCode provider state directory"),
    }
}

fn normalize_uuid(value: &str, name: &str) -> Result<String> {
    Uuid::parse_str(value.trim())
        .with_context(|| format!("{name} must be a UUID"))
        .map(|id| id.to_string())
}

fn resolve_binary(explicit: Option<String>) -> Result<String> {
    let candidate = explicit
        .or_else(|| std::env::var("LONGHOUSE_OPENCODE_BIN").ok())
        .unwrap_or_else(|| "opencode".into());
    if candidate.contains('/') {
        let path = PathBuf::from(&candidate);
        if path.is_file() {
            return Ok(path.to_string_lossy().into_owned());
        }
        bail!("OpenCode executable is not a file: {candidate}");
    }
    let path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .map(|dir| dir.join(&candidate))
        .find(|path| path.is_file())
        .context("OpenCode executable not found; install `opencode` or pass --opencode-bin")?;
    Ok(path.to_string_lossy().into_owned())
}

fn read_listen_url(path: &Path) -> Result<Option<String>> {
    let text = fs::read_to_string(path).unwrap_or_default();
    Ok(text
        .lines()
        .rev()
        .find_map(|line| line.split("opencode server listening on ").nth(1))
        .map(str::trim)
        .filter(|url| url.starts_with("http://127.0.0.1:"))
        .map(str::to_owned))
}

fn free_local_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .context("reserve a localhost port for the OpenCode server")?;
    Ok(listener
        .local_addr()
        .context("read the reserved OpenCode localhost port")?
        .port())
}

fn tail(path: &Path) -> Result<String> {
    let mut text = String::new();
    OpenOptions::new()
        .read(true)
        .open(path)?
        .read_to_string(&mut text)?;
    Ok(text
        .chars()
        .rev()
        .take(2000)
        .collect::<String>()
        .chars()
        .rev()
        .collect())
}

async fn create_session(
    server_url: &str,
    password: &str,
    cwd: &Path,
    title: Option<&str>,
) -> Result<String> {
    let base = Url::parse(server_url)?;
    if base.host_str() != Some("127.0.0.1") {
        bail!("OpenCode server must listen on localhost");
    }
    assert_health(server_url, password).await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let mut session_url = Url::parse(&format!("{server_url}/session"))?;
    session_url
        .query_pairs_mut()
        .append_pair("directory", &cwd.to_string_lossy());
    let response = client.post(session_url)
        .basic_auth(USERNAME, Some(password)).json(&json!({"title": title.unwrap_or_else(|| cwd.file_name().and_then(|v| v.to_str()).unwrap_or("Longhouse"))})).send().await?;
    if !response.status().is_success() {
        bail!("OpenCode session creation failed ({})", response.status());
    }
    response
        .json::<serde_json::Value>()
        .await?
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.trim().is_empty())
        .map(str::to_owned)
        .context("OpenCode session creation returned no id")
}

async fn assert_session_exists(
    server_url: &str,
    password: &str,
    cwd: &Path,
    provider_session_id: &str,
) -> Result<()> {
    if provider_session_id.trim().is_empty() {
        bail!("OpenCode retained provider session is empty");
    }
    let base = Url::parse(server_url)?;
    if base.host_str() != Some("127.0.0.1") {
        bail!("OpenCode server must listen on localhost");
    }
    assert_health(server_url, password).await?;
    let mut session_url = Url::parse(&format!("{server_url}/session"))?;
    session_url
        .query_pairs_mut()
        .append_pair("directory", &cwd.to_string_lossy());
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?
        .get(session_url)
        .basic_auth(USERNAME, Some(password))
        .send()
        .await?;
    if !response.status().is_success() {
        bail!("OpenCode session lookup failed ({})", response.status());
    }
    let sessions: Value = response.json().await?;
    let found = sessions.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item.get("id").and_then(Value::as_str) == Some(provider_session_id))
    });
    if !found {
        bail!("OpenCode retained provider session is unavailable in its native store");
    }
    Ok(())
}

async fn assert_health(server_url: &str, password: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_error = anyhow::anyhow!("OpenCode server health check timed out");
    loop {
        match assert_health_once(server_url, password).await {
            Ok(()) => return Ok(()),
            Err(error) => last_error = error,
        }
        if Instant::now() >= deadline {
            return Err(last_error);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn assert_health_once(server_url: &str, password: &str) -> Result<()> {
    let health = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?
        .get(format!("{server_url}/global/health"))
        .basic_auth(USERNAME, Some(password))
        .send()
        .await?;
    if !health.status().is_success() {
        bail!("OpenCode server health check failed ({})", health.status());
    }
    if health
        .json::<serde_json::Value>()
        .await?
        .get("healthy")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        bail!("OpenCode server health check did not report healthy");
    }
    Ok(())
}

fn write_private_json(path: &Path, payload: &serde_json::Value) -> Result<()> {
    let parent = path.parent().context("OpenCode state has no parent")?;
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let temporary = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    file.write_all(format!("{}\n", serde_json::to_string_pretty(payload)?).as_bytes())?;
    file.sync_all()?;
    drop(file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(temporary, path)?;
    Ok(())
}

fn process_identity(pid: u32) -> Option<(String, String)> {
    match crate::process_identity::inspect_process_fact(pid) {
        crate::process_identity::ProcessFactLookup::Present(fact) => {
            Some((fact.lstart, fact.command))
        }
        crate::process_identity::ProcessFactLookup::Absent
        | crate::process_identity::ProcessFactLookup::Unavailable => None,
    }
}
fn stop_pid(pid: u32) -> Result<()> {
    #[cfg(unix)]
    {
        if unsafe { libc::killpg(pid as i32, libc::SIGTERM) } == 0 {
            return Ok(());
        }
    }
    let _ = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
    Ok(())
}

fn pid_alive(pid: u32) -> bool {
    pid > 0 && unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global(kind: &str, properties: Value) -> Value {
        json!({"directory": "/work", "payload": {"type": kind, "properties": properties}})
    }

    fn part_updated(part_id: &str, kind: &str, text: &str) -> Value {
        global(
            "message.part.updated",
            json!({"sessionID": "ses_1", "part": {"id": part_id, "messageID": "msg_a",
                   "sessionID": "ses_1", "type": kind, "text": text}}),
        )
    }

    fn delta(part_id: &str, text: &str) -> Value {
        global(
            "message.part.delta",
            json!({"sessionID": "ses_1", "messageID": "msg_a", "partID": part_id,
                   "field": "text", "delta": text}),
        )
    }

    #[test]
    fn live_text_accumulates_in_order_and_reasoning_is_never_reply_text() {
        let mut tracker = LiveTextTracker::default();
        let t0 = std::time::Instant::now();
        assert!(tracker
            .observe(&part_updated("prt_r", "reasoning", ""), t0)
            .is_none());
        assert!(tracker
            .observe(&part_updated("prt_t", "text", ""), t0)
            .is_none());
        // Reasoning deltas are field "text" too and produce nothing.
        assert!(tracker
            .observe(&delta("prt_r", "thinking hard"), t0)
            .is_none());
        let first = tracker
            .observe(&delta("prt_t", "Hel"), t0)
            .expect("first delta");
        assert_eq!(first.text, "Hel");
        assert_eq!(first.message_id, "msg_a");
        // Inside the interval nothing is restated, and nothing is lost.
        assert!(tracker.observe(&delta("prt_t", "lo "), t0).is_none());
        assert!(tracker
            .observe(&delta("prt_r", "more thinking"), t0)
            .is_none());
        let later = tracker
            .observe(&delta("prt_t", "world"), t0 + LIVE_TEXT_EVERY)
            .expect("due");
        assert_eq!(later.text, "Hello world");
        assert!(later.seq > first.seq);
        // The final snapshot is restated at once and equals the message.
        let end = tracker
            .observe(
                &part_updated("prt_t", "text", "Hello world"),
                t0 + LIVE_TEXT_EVERY,
            )
            .expect("final");
        assert_eq!(end.text, "Hello world");
    }

    #[test]
    fn a_delta_ahead_of_its_part_is_kept_until_the_part_is_text() {
        let mut tracker = LiveTextTracker::default();
        let t0 = std::time::Instant::now();
        assert!(tracker.observe(&delta("prt_t", "Hi "), t0).is_none());
        assert!(tracker
            .observe(&part_updated("prt_t", "text", ""), t0)
            .is_none());
        let next = tracker
            .observe(&delta("prt_t", "there"), t0)
            .expect("text part");
        assert_eq!(next.text, "Hi there");
        // A part later declared reasoning stays silent.
        assert!(tracker.observe(&delta("prt_x", "secret"), t0).is_none());
        assert!(tracker
            .observe(&part_updated("prt_x", "reasoning", ""), t0)
            .is_none());
        assert!(tracker
            .observe(&delta("prt_x", "more"), t0 + LIVE_TEXT_EVERY)
            .is_none());
    }

    fn tool_updated(status: &str, output: &str) -> Value {
        global(
            "message.part.updated",
            json!({"sessionID": "ses_1", "part": {"id": "prt_tool", "messageID": "msg_a",
                   "sessionID": "ses_1", "type": "tool", "callID": "call_1", "tool": "task",
                   "state": {"status": status, "input": {"description": "count files"},
                             "metadata": {"output": output}}}}),
        )
    }

    #[test]
    fn reasoning_is_a_thinking_preview_and_never_reply_text() {
        let mut tracker = LiveTextTracker::default();
        let t0 = std::time::Instant::now();
        let announce = part_updated("prt_r", "reasoning", "");
        assert!(tracker.observe(&announce, t0).is_none());
        assert!(tracker.observe_kinds(&announce, t0).is_none());
        let event = delta("prt_r", "weigh options");
        assert!(tracker.observe(&event, t0).is_none());
        let Some(LiveKind::Thinking(preview)) = tracker.observe_kinds(&event, t0) else {
            panic!("a reasoning delta is a thinking preview");
        };
        assert_eq!(
            (preview.text.as_str(), preview.kind),
            ("weigh options", Some("thinking"))
        );
        // Restated no faster than reply text is, and never lost.
        let event = delta("prt_r", " and pick one");
        assert!(tracker.observe_kinds(&event, t0).is_none());
        let event = delta("prt_r", "!");
        let Some(LiveKind::Thinking(later)) = tracker.observe_kinds(&event, t0 + LIVE_TEXT_EVERY)
        else {
            panic!("due");
        };
        assert_eq!(later.text, "weigh options and pick one!");
    }

    #[test]
    fn a_tool_part_is_stated_at_each_status_and_while_its_output_grows() {
        let mut tracker = LiveTextTracker::default();
        let t0 = std::time::Instant::now();
        let states = |tracker: &mut LiveTextTracker, event: Value, at| match tracker
            .observe_kinds(&event, at)
        {
            Some(LiveKind::Tool(tool)) => Some((tool.state, tool.output, tool.name)),
            _ => None,
        };
        let pending = states(&mut tracker, tool_updated("pending", ""), t0).unwrap();
        assert_eq!((pending.0, pending.2.as_str()), ("running", "task"));
        // The same status again is nothing; new output inside the interval waits.
        assert!(states(&mut tracker, tool_updated("pending", ""), t0).is_none());
        let running = states(&mut tracker, tool_updated("running", ""), t0).unwrap();
        assert_eq!(running.0, "running");
        assert!(states(&mut tracker, tool_updated("running", "one\n"), t0).is_none());
        let grown = states(
            &mut tracker,
            tool_updated("running", "one\ntwo\n"),
            t0 + LIVE_TOOL_OUTPUT_EVERY,
        )
        .unwrap();
        assert_eq!(grown.1.as_deref(), Some("one\ntwo\n"));
        let done = states(&mut tracker, tool_updated("completed", "one\ntwo\n"), t0).unwrap();
        assert_eq!(done.0, "completed");
        let failed = states(
            &mut LiveTextTracker::default(),
            tool_updated("error", ""),
            t0,
        )
        .unwrap();
        assert_eq!(failed.0, "failed");
    }

    #[cfg(unix)]
    #[test]
    fn bridge_state_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private/state.json");
        write_private_json(&path, &json!({"password":"secret"})).unwrap();
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn rejects_non_local_listen_urls() {
        assert!(read_listen_url(Path::new("/definitely/not/there"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn mcp_config_without_authority_omits_token() {
        let config = opencode_mcp_config(
            Path::new("/opt/longhouse-engine"),
            "11111111-1111-4111-8111-111111111111",
            None,
            None,
        );
        let environment = &config["mcp"]["longhouse"]["environment"];
        assert_eq!(environment["LONGHOUSE_MCP_ROLE"], "coordination");
        assert!(environment["LONGHOUSE_COORDINATION_TOKEN"].is_null());
    }

    #[test]
    fn mcp_config_scopes_coordination_authority_to_the_server() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let config = opencode_mcp_config(
            Path::new("/opt/longhouse-engine"),
            "11111111-1111-4111-8111-111111111111",
            Some("session-secret"),
            None,
        );
        let server = &config["mcp"]["longhouse"];
        assert_eq!(server["command"][0], "/opt/longhouse-engine");
        assert_eq!(server["command"][1], "claude-channel");
        assert_eq!(server["command"][2], "serve");
        assert_eq!(
            server["environment"]["LONGHOUSE_COORDINATION_TOKEN"],
            "session-secret"
        );
        assert_eq!(server["environment"]["LONGHOUSE_MCP_ROLE"], "coordination");
        assert_eq!(
            server["environment"]["LONGHOUSE_MANAGED_SESSION_ID"],
            "11111111-1111-4111-8111-111111111111"
        );

        let configured = opencode_mcp_config(
            Path::new("/opt/longhouse-engine"),
            "11111111-1111-4111-8111-111111111111",
            Some("session-secret"),
            Some("openrouter/deepseek/deepseek-v4-flash"),
        );
        assert_eq!(configured["model"], "openrouter/deepseek/deepseek-v4-flash");

        let mut command = Command::new("opencode");
        command.env("LONGHOUSE_COORDINATION_TOKEN", "ambient-parent-secret");
        configure_opencode_environment(
            &mut command,
            "11111111-1111-4111-8111-111111111111",
            "server-password",
            &config,
        )
        .unwrap();
        let envs = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|item| item.to_string_lossy().into_owned()),
                )
            })
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(envs["LONGHOUSE_COORDINATION_TOKEN"], None);
        let embedded: serde_json::Value =
            serde_json::from_str(envs["OPENCODE_CONFIG_CONTENT"].as_deref().unwrap()).unwrap();
        assert_eq!(
            embedded["mcp"]["longhouse"]["environment"]["LONGHOUSE_COORDINATION_TOKEN"],
            "session-secret"
        );
    }

    #[test]
    fn explicit_model_wins_over_the_compatibility_environment() {
        assert_eq!(
            configured_model_with_fallback(
                Some(" openrouter/selected "),
                Some("openrouter/fallback")
            ),
            Some("openrouter/selected".to_string())
        );
    }

    #[test]
    fn extracts_only_top_level_created_sessions() {
        let top_level = json!({
            "payload": {
                "type": "session.created",
                "properties": {
                    "sessionID": "ses_new",
                    "info": {"id": "ses_new"}
                }
            }
        });
        let child = json!({
            "payload": {
                "type": "session.created",
                "properties": {
                    "sessionID": "ses_child",
                    "info": {"id": "ses_child", "parentID": "ses_parent"}
                }
            }
        });
        assert_eq!(top_level_created_session_id(&top_level), Some("ses_new"));
        assert_eq!(top_level_created_session_id(&child), None);
        assert_eq!(
            top_level_created_session_id(&json!({"payload": {"type": "session.updated"}})),
            None
        );
    }

    #[test]
    fn extracts_idle_sessions_from_current_and_legacy_events() {
        let legacy = json!({
            "payload": {
                "type": "session.idle",
                "properties": {"sessionID": "ses_legacy"}
            }
        });
        let current = json!({
            "payload": {
                "type": "session.status",
                "properties": {
                    "sessionID": "ses_current",
                    "status": {"type": "idle"}
                }
            }
        });
        let busy = json!({
            "payload": {
                "type": "session.status",
                "properties": {
                    "sessionID": "ses_busy",
                    "status": {"type": "busy"}
                }
            }
        });
        assert_eq!(idle_session_id(&legacy), Some("ses_legacy"));
        assert_eq!(idle_session_id(&current), Some("ses_current"));
        assert_eq!(idle_session_id(&busy), None);
    }

    #[test]
    fn a_compaction_reads_as_compacting_through_opencodes_busy_status() {
        let status = |kind: &str| {
            global(
                "session.status",
                json!({"sessionID": "ses_1", "status": {"type": kind}}),
            )
        };
        let summary = |completed: Value| {
            global(
                "message.updated",
                json!({"sessionID": "ses_1", "info": {"id": "msg_sum", "sessionID": "ses_1", "role": "assistant",
                       "summary": true, "time": {"created": 1, "completed": completed}}}),
            )
        };
        let compaction_part = global(
            "message.part.updated",
            json!({"part": {"id": "prt_c", "messageID": "msg_u", "sessionID": "ses_1", "type": "compaction", "auto": false}}),
        );
        let compacted = global("session.compacted", json!({"sessionID": "ses_1"}));
        // The sequence OpenCode 1.19.6 sends for /compact (prove opencode/helm:compaction).
        let mut tracker = CompactionTracker::default();
        let phases: Vec<_> = [
            compaction_part.clone(),
            status("busy"),
            summary(Value::Null),
            status("busy"),
            summary(json!(2)),
            summary(json!(2)),
            compacted.clone(),
            status("busy"),
            status("idle"),
        ]
        .iter()
        .map(|event| tracker.phase(event).map(|(_, phase)| phase))
        .collect();
        assert_eq!(
            phases,
            [
                None,
                Some("running"),
                Some("compacting"),
                Some("compacting"),
                Some("running"),
                None,
                None,
                Some("running"),
                Some("idle")
            ]
        );
        // A summary that never finishes still ends at session.compacted, an error or idle.
        for end in [
            compacted,
            global("session.error", json!({"sessionID": "ses_1"})),
            status("idle"),
        ] {
            let mut tracker = CompactionTracker::default();
            tracker.phase(&summary(Value::Null));
            assert_ne!(
                tracker.phase(&end).map(|(_, phase)| phase),
                Some("compacting")
            );
            assert_eq!(tracker.phase(&status("busy")), Some(("ses_1", "running")));
        }
        // A user message's `summary` is a diff object, not a compaction.
        let user = global(
            "message.updated",
            json!({"info": {"id": "msg_u", "sessionID": "ses_1", "role": "user", "summary": {"diffs": []}}}),
        );
        assert_eq!(CompactionTracker::default().phase(&user), None);
        // Another session's compaction leaves this one's busy alone.
        let mut tracker = CompactionTracker::default();
        let mut other = summary(Value::Null);
        other["payload"]["properties"]["info"]["sessionID"] = json!("ses_child");
        assert_eq!(tracker.phase(&other), Some(("ses_child", "compacting")));
        assert_eq!(tracker.phase(&status("busy")), Some(("ses_1", "running")));
    }

    #[test]
    fn status_events_map_onto_wire_phases() {
        let status = |kind: &str| json!({"payload": {"type": "session.status", "properties": {"sessionID": "ses_1", "status": {"type": kind}}}});
        assert_eq!(status_phase(&status("busy")), Some(("ses_1", "running")));
        assert_eq!(status_phase(&status("retry")), Some(("ses_1", "running")));
        assert_eq!(status_phase(&status("idle")), Some(("ses_1", "idle")));
        assert_eq!(status_phase(&status("mystery")), None);
        let legacy =
            json!({"payload": {"type": "session.idle", "properties": {"sessionID": "ses_1"}}});
        assert_eq!(status_phase(&legacy), Some(("ses_1", "idle")));
        // The bridge states its phase in the session's status slot now, and
        // the slot projects the same wire event the server already accepts.
        let temp = tempfile::tempdir().unwrap();
        let publisher = crate::status_slot::StatusPublisher::new(
            crate::status_slot::status_slot_dir(temp.path()),
            "opencode",
            OPENCODE_BRIDGE_TRANSPORT,
        );
        publisher.publish(
            crate::status_slot::StatusUpdate::phase(
                "lh-1",
                "run-1",
                &chrono::Utc::now().to_rfc3339(),
                "running",
            )
            .with_payload(json!({"provider_session_id": "ses_1"})),
        );
        let slot = crate::status_slot::read_all(&crate::status_slot::status_slot_dir(temp.path()))
            .pop()
            .expect("slot");
        assert_eq!(slot.payload["provider_session_id"], "ses_1");
        let event = crate::status_slot::runtime_events(&slot).remove(0);
        assert_eq!(event["kind"], "phase_signal");
        assert_eq!(event["provider"], "opencode");
        assert!(crate::managed_phase_contract::is_wire_phase(
            event["phase"].as_str().unwrap()
        ));
    }

    #[cfg(unix)]
    #[test]
    fn attached_tui_ends_when_bridge_state_is_removed() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state.json");
        std::fs::write(&state_path, "{}").unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let remover_path = state_path.clone();
        let remover = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            std::fs::remove_file(remover_path).unwrap();
        });
        let started = Instant::now();
        let status = wait_for_tui_or_bridge_stop(&mut child, &state_path).unwrap();
        remover.join().unwrap();
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn snapshot_reads_an_absent_session_as_idle_and_a_working_one_as_running() {
        let statuses = json!({"ses_busy": {"type": "busy"}, "ses_retry": {"type": "retry"}});
        assert_eq!(snapshot_phase(&statuses, "ses_absent"), Some("idle"));
        assert_eq!(snapshot_phase(&statuses, "ses_busy"), Some("running"));
        assert_eq!(snapshot_phase(&statuses, "ses_retry"), Some("running"));
        assert_eq!(
            snapshot_phase(&json!({"ses_1": {"type": "idle"}}), "ses_1"),
            Some("idle")
        );
        // A status this build does not know is not evidence of either phase.
        assert_eq!(
            snapshot_phase(&json!({"ses_1": {"type": "paused"}}), "ses_1"),
            None
        );
    }

    #[test]
    fn snapshot_url_targets_the_status_map_for_the_workspace() {
        let url = status_snapshot_url("http://127.0.0.1:4096", "/tmp/work space").unwrap();
        assert_eq!(url.path(), "/session/status");
        assert_eq!(url.query(), Some("directory=%2Ftmp%2Fwork+space"));
        let bare = status_snapshot_url("http://127.0.0.1:4096", "").unwrap();
        assert_eq!(bare.query(), None);
    }

    #[test]
    fn phase_signals_ignore_unbound_provider_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let state_path = temp.path().join("state.json");
        std::fs::write(
            &state_path,
            r#"{"provider_session_id":"ses_bound","run_id":"run-1"}"#,
        )
        .unwrap();
        // A child session shares the stream; it must not enqueue anything, so no
        // outbox directory is resolved or created for it.
        publish_phase_signal(&state_path, "lh-1", "ses_child", "running").unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn emits_turn_completed_wake_for_shared_opencode_database() {
        use tokio::io::AsyncReadExt;

        let temp = tempfile::tempdir().unwrap();
        let database_path = opencode_database_path(temp.path());
        fs::create_dir_all(database_path.parent().unwrap()).unwrap();
        fs::write(&database_path, b"opencode-db").unwrap();
        let socket_path = temp.path().join("wake.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();

        let send = tokio::spawn({
            let socket_path = socket_path.clone();
            let database_path = database_path.clone();
            async move {
                send_transcript_wake(
                    &socket_path,
                    &database_path,
                    "longhouse-session",
                    "ses_after_reset",
                )
                .await
            }
        });
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        send.await.unwrap().unwrap();

        let payload: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(payload["provider"], "opencode");
        assert_eq!(payload["path"], database_path.to_string_lossy().as_ref());
        assert_eq!(payload["phase"], "idle");
        assert_eq!(payload["session_id"], "longhouse-session");
        assert_eq!(payload["turn_id"], "ses_after_reset");
        assert_eq!(payload["wake_reason"], "turn_completed");
        assert_eq!(payload["file_len_hint"], 11);
    }

    #[test]
    fn updates_active_provider_session_without_replacing_bridge_identity() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.json");
        write_private_json(
            &path,
            &json!({
                "session_id": "11111111-1111-4111-8111-111111111111",
                "provider_session_id": "ses_old",
                "password": "secret",
                "updated_at": "before"
            }),
        )
        .unwrap();

        let binding = temp.path().join("binding.json");
        update_provider_session_id(
            &path,
            "11111111-1111-4111-8111-111111111111",
            "ses_new",
            Some(&binding),
        )
        .unwrap();

        let state: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(state["provider_session_id"], "ses_new");
        assert_eq!(state["previous_provider_session_ids"], json!(["ses_old"]));
        assert_eq!(state["password"], "secret");
        assert_ne!(state["updated_at"], "before");
        let binding: Value = serde_json::from_slice(&fs::read(binding).unwrap()).unwrap();
        assert_eq!(binding["provider_session_id"], "ses_new");
        assert_eq!(binding["previous_provider_session_ids"], json!(["ses_old"]));
        assert!(binding.get("password").is_none());
    }

    #[test]
    fn accepts_lf_and_crlf_sse_boundaries() {
        assert_eq!(sse_frame_boundary("data: one\n\nnext"), Some((9, 2)));
        assert_eq!(sse_frame_boundary("data: one\r\n\r\nnext"), Some((9, 4)));
    }

    #[test]
    fn reserves_an_available_localhost_port() {
        let port = free_local_port().unwrap();
        let _listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    }

    #[test]
    fn global_events_require_the_managed_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let expected = temp.path().to_string_lossy();

        assert!(event_matches_directory(
            &json!({"directory": expected.as_ref()}),
            expected.as_ref()
        ));
        assert!(!event_matches_directory(
            &json!({"directory": "/different"}),
            expected.as_ref()
        ));
        assert!(!event_matches_directory(&json!({}), expected.as_ref()));
    }
}
