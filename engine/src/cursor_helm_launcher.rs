//! Native terminal owner for Cursor Helm.
//!
//! This module deliberately owns only the PTY and its on-disk control contract.
//! Machine Agent control remains in `cursor_helm_control`.

use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
#[cfg(test)]
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::{collections::BTreeMap, process::Stdio, time::Duration};

use anyhow::Context;
use chrono::Utc;
use serde_json::{json, Value};
use sha2::Digest;
use uuid::Uuid;

use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;

use crate::managed_launch_lifecycle::ManagedLaunchResponse;
use crate::pty_relay::{self, PtyCommand, PtyWriter};

const STATE_DIR: &str = "managed-local/cursor-helm";

pub struct LaunchConfig {
    pub cwd: PathBuf,
    pub project: Option<String>,
    pub name: Option<String>,
    pub url: Option<String>,
    pub token: Option<String>,
    pub resume_session: Option<String>,
    pub cursor_bin: Option<String>,
    pub config_dir: Option<PathBuf>,
    pub permission_mode: Option<String>,
    pub verbose: bool,
    pub open: bool,
    pub cursor_args: Vec<String>,
}

fn home(config_dir: Option<&Path>) -> anyhow::Result<PathBuf> {
    Ok(config_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("LONGHOUSE_HOME").map(PathBuf::from))
        .unwrap_or(
            PathBuf::from(std::env::var("HOME").context("HOME not set")?).join(".longhouse"),
        ))
}
fn state_dir(config_dir: Option<&Path>) -> anyhow::Result<PathBuf> {
    Ok(home(config_dir)?.join(STATE_DIR))
}
fn socket_path(session_id: &str) -> anyhow::Result<PathBuf> {
    // macOS's per-user temporary directory and deeply nested HOME paths can
    // exceed sockaddr_un::sun_path. A private short directory keeps the wire
    // contract absolute while preserving same-user-only socket access. The
    // name is predictable, so an existing directory must be this user's own
    // and private (`ensure_private_dir`), never chmodded into shape.
    let dir =
        PathBuf::from("/tmp").join(format!("longhouse-cursor-{}", unsafe { libc::geteuid() }));
    crate::config::ensure_private_dir(&dir)?;
    Ok(dir.join(format!("{session_id}.sock")))
}
fn write_json(path: &Path, value: &Value) -> anyhow::Result<()> {
    fs::create_dir_all(path.parent().context("state path has no parent")?)?;
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)?;
    Ok(())
}
/// Real Cursor fires no hook until a prompt is submitted, so a fresh session had no phase and the launcher refused
/// every send from the app (`provider_not_idle`) until someone typed in the terminal. The launcher seeds the first
/// idle phase itself once Cursor has drawn its prompt: its banner redrawn after any workspace-trust dialog (keys
/// typed into that dialog would answer it), then this long without output.
const LAUNCH_PROMPT_QUIET: std::time::Duration = std::time::Duration::from_millis(500);
const LAUNCH_SCREEN_TAIL: usize = 64 * 1024;

#[derive(Default)]
struct LaunchScreen {
    tail: Vec<u8>,
    last_output: Option<std::time::Instant>,
}

impl LaunchScreen {
    fn observe(&mut self, bytes: &[u8], now: std::time::Instant) {
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > LAUNCH_SCREEN_TAIL {
            let excess = self.tail.len() - LAUNCH_SCREEN_TAIL;
            self.tail.drain(..excess);
        }
        self.last_output = Some(now);
    }

    fn prompt_drawn(&self, now: std::time::Instant) -> bool {
        let last = |needle: &[u8]| self.tail.windows(needle.len()).rposition(|w| w == needle);
        let banner = last(b"Cursor Agent");
        let trust = last(b"Trust this workspace");
        banner.is_some_and(|b| trust.is_none_or(|t| b > t))
            && self
                .last_output
                .is_some_and(|at| now.duration_since(at) >= LAUNCH_PROMPT_QUIET)
    }
}

/// Write the first idle phase unless a hook already wrote one (a hard link never replaces a file).
fn seed_launch_idle(
    dir: &Path,
    session_id: &str,
    conversation: &str,
    launch_id: &str,
) -> std::io::Result<bool> {
    let path = dir.join(format!("{session_id}.phase.json"));
    let tmp = path.with_extension(format!("json.seed.{}", std::process::id()));
    fs::write(
        &tmp,
        serde_json::to_vec(
            &json!({"session_id":session_id,"conversation_id":conversation,"launch_id":launch_id,"phase":"idle","generation_id":null,"observed_at":Utc::now().to_rfc3339(),"seeded":"launch_prompt"}),
        )?,
    )?;
    let linked = fs::hard_link(&tmp, &path);
    let _ = fs::remove_file(&tmp);
    match linked {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// Remove `{session}.phase.json` when an older launch wrote it. Call only with
/// the session lock held, before this launch's provider runs.
fn clear_stale_phase(dir: &Path, session_id: &str, launch_id: &str) {
    let path = dir.join(format!("{session_id}.phase.json"));
    let owner = fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|value| value.get("launch_id")?.as_str().map(str::to_owned));
    if path.exists() && owner.as_deref() != Some(launch_id) {
        let _ = fs::remove_file(&path);
    }
}

fn process_start_time(pid: libc::pid_t) -> Option<String> {
    match crate::process_identity::inspect_process_fact(pid as u32) {
        crate::process_identity::ProcessFactLookup::Present(fact)
            if !fact.lstart.trim().is_empty() =>
        {
            Some(fact.lstart)
        }
        crate::process_identity::ProcessFactLookup::Present(_)
        | crate::process_identity::ProcessFactLookup::Absent
        | crate::process_identity::ProcessFactLookup::Unavailable => None,
    }
}
fn phase(dir: &Path, session_id: &str, conversation: &str, launch_id: &str) -> Option<Value> {
    let value: Value =
        serde_json::from_slice(&fs::read(dir.join(format!("{session_id}.phase.json"))).ok()?)
            .ok()?;
    let active_conversation = fs::read(
        dir.join("binding-probes")
            .join(format!("{session_id}.json")),
    )
    .ok()
    .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    .and_then(|claim| {
        (claim.get("launch_id")?.as_str()? == launch_id)
            .then(|| claim.get("conversation_uuid")?.as_str().map(str::to_string))
            .flatten()
    })
    .unwrap_or_else(|| conversation.to_string());
    (value.get("session_id")?.as_str()? == session_id
        && value.get("conversation_id")?.as_str()? == active_conversation
        && value.get("launch_id")?.as_str()? == launch_id)
        .then_some(value)
}
struct ResumeClaim {
    conversation: String,
    permission_mode: String,
}

fn normalize_permission_mode(value: &str) -> anyhow::Result<String> {
    match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "auto_approve" | "bypass" => Ok("auto_approve".into()),
        "provider_local" => Ok("provider_local".into()),
        "remote_approve" | "remote_human" => Ok("remote_human".into()),
        _ => anyhow::bail!("invalid --permission-mode"),
    }
}

/// The Helm command line: the user's own arguments, plus the approval flags
/// only when the caller explicitly asked for `auto_approve`. Helm never adds a
/// permission flag on its own.
fn helm_argv(
    bin: &str,
    conversation: &str,
    permission_mode: &str,
    user_args: &[String],
) -> Vec<String> {
    let mut argv = vec![bin.to_string(), "--resume".into(), conversation.to_string()];
    if permission_mode == "auto_approve" {
        argv.extend(["--force".into(), "--approve-mcps".into()]);
    }
    argv.extend(user_args.iter().cloned());
    argv
}

fn permission_wire_mode(value: &str) -> &'static str {
    if value == "remote_human" {
        "remote_approve"
    } else if value == "provider_local" {
        "provider_local"
    } else {
        "bypass"
    }
}

fn read_claim(
    dir: &Path,
    session_id: &str,
    requested_permission_mode: Option<&str>,
    requested_cwd: Option<&Path>,
    cursor_bin: Option<&str>,
) -> anyhow::Result<ResumeClaim> {
    Uuid::parse_str(session_id).context("--resume-session must be a Longhouse session UUID")?;
    let value: Value = serde_json::from_slice(&fs::read(
        dir.join("binding-probes")
            .join(format!("{session_id}.json")),
    )?)?;
    if value.get("schema_version").and_then(Value::as_i64) != Some(2)
        || value.get("provider").and_then(Value::as_str) != Some("cursor")
        || value.get("session_id").and_then(Value::as_str) != Some(session_id)
        || value.get("status").and_then(Value::as_str) != Some("observed")
    {
        anyhow::bail!("no observed native Cursor identity claim exists for this Longhouse session");
    }
    let conversation = value
        .get("conversation_uuid")
        .and_then(Value::as_str)
        .filter(|s| Uuid::parse_str(s).is_ok())
        .map(str::to_owned)
        .context("no valid Cursor identity claim exists for this Longhouse session")?;
    let recorded = match value.get("permission_policy").and_then(Value::as_str) {
        Some(value) => normalize_permission_mode(value)?,
        None => "provider_local".into(),
    };
    if let Some(requested) = requested_permission_mode {
        let requested = normalize_permission_mode(requested)?;
        if requested != recorded {
            anyhow::bail!("resume policy conflict: session uses {recorded}, requested {requested}");
        }
    }
    if let Some(requested_cwd) = requested_cwd {
        let recorded_cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .context("Cursor Resume is unavailable because its retained workspace is missing")?;
        if fs::canonicalize(recorded_cwd).ok() != fs::canonicalize(requested_cwd).ok() {
            anyhow::bail!("Cursor Resume must run from its retained workspace");
        }
    }
    if let Some(cursor_bin) = cursor_bin {
        let recorded_binary = value
            .get("provider_binary")
            .and_then(Value::as_str)
            .context(
                "Cursor Resume is unavailable because its retained provider binary is missing",
            )?;
        if fs::canonicalize(recorded_binary).ok() != fs::canonicalize(cursor_bin).ok() {
            anyhow::bail!("Cursor provider binary changed since this session ended");
        }
    }
    Ok(ResumeClaim {
        conversation,
        permission_mode: recorded,
    })
}

fn claim_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join("binding-probes")
        .join(format!("{session_id}.json"))
}

fn claim_backup_path(dir: &Path, session_id: &str) -> PathBuf {
    dir.join("binding-probes")
        .join(format!("{session_id}.observed-backup.json"))
}

fn write_pending_claim(
    dir: &Path,
    session_id: &str,
    conversation: &str,
    launch_id: &str,
    permission_mode: &str,
    registration: Option<&ManagedLaunchResponse>,
    cwd: &Path,
    cursor_bin: &str,
) -> anyhow::Result<()> {
    let target = claim_path(dir, session_id);
    let backup = claim_backup_path(dir, session_id);
    if fs::read(&target)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|value| {
            value
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .as_deref()
        == Some("observed")
    {
        let current: Value = serde_json::from_slice(&fs::read(&target)?)?;
        write_json(&backup, &current)?;
    }
    write_json(
        &target,
        &json!({
            "schema_version": 2,
            "provider": "cursor",
            "status": "pending",
            "session_id": session_id,
            "conversation_uuid": conversation,
            "launch_id": launch_id,
            "permission_policy": permission_mode,
            "cwd": cwd,
            "provider_binary": cursor_bin,
            "run_id": registration.map(|value| value.run_id.as_str()),
            "expires_at": (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
        }),
    )
}

fn rollback_pending_claim(dir: &Path, session_id: &str, launch_id: &str) {
    let target = claim_path(dir, session_id);
    let backup = claim_backup_path(dir, session_id);
    let pending_matches = fs::read(&target)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .is_some_and(|claim| {
            claim.get("status").and_then(Value::as_str) == Some("pending")
                && claim.get("launch_id").and_then(Value::as_str) == Some(launch_id)
        });
    if !pending_matches {
        return;
    }
    let observed_backup = fs::read(&backup)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .is_some_and(|claim| claim.get("status").and_then(Value::as_str) == Some("observed"));
    if observed_backup {
        let _ = fs::rename(&backup, &target);
    } else {
        let _ = fs::remove_file(&target);
        let _ = fs::remove_file(&backup);
    }
}

struct LaunchArtifacts {
    dir: PathBuf,
    socket: PathBuf,
    session_id: String,
    launch_id: String,
    // Keep the prelaunch hold until the managed owner exits.  Cursor can
    // create and expose its durable store before the first lifecycle hook
    // promotes the pending binding claim; dropping this reservation as soon
    // as the claim is written leaves that exact race window unprotected.
    _reservation: Option<LaunchReservation>,
}

impl LaunchArtifacts {
    fn bind_provider_owner(&self, pid: libc::pid_t) {
        if let Some(reservation) = self._reservation.as_ref() {
            reservation.bind_provider_owner(pid);
        }
    }
}

struct LaunchReservation {
    path: PathBuf,
}

impl LaunchReservation {
    fn create(dir: &Path, session_id: &str, launch_id: &str) -> anyhow::Result<Self> {
        let reservations = dir.join("launch-reservations");
        fs::create_dir_all(&reservations)?;
        fs::set_permissions(
            &reservations,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )?;
        let path = reservations.join(format!("{session_id}.json"));
        write_json(
            &path,
            &json!({
                "schema_version": 1,
                "provider": "cursor",
                "status": "pending",
                "session_id": session_id,
                "launch_id": launch_id,
                "owner_pid": std::process::id(),
                "owner_start_time": process_start_time(std::process::id() as libc::pid_t),
                "expires_at": (Utc::now() + chrono::Duration::minutes(2)).to_rfc3339(),
            }),
        )?;
        Ok(Self { path })
    }

    fn bind_provider_owner(&self, pid: libc::pid_t) {
        let Some(start_time) = process_start_time(pid) else {
            return;
        };
        let Ok(raw) = fs::read(&self.path) else {
            return;
        };
        let Ok(mut value) = serde_json::from_slice::<Value>(&raw) else {
            return;
        };
        if value.get("status").and_then(Value::as_str) != Some("pending") {
            return;
        }
        value["owner_pid"] = json!(pid);
        value["owner_start_time"] = json!(start_time);
        let _ = write_json(&self.path, &value);
    }
}

impl Drop for LaunchReservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for LaunchArtifacts {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_file(self.dir.join(format!("{}.json", self.session_id)));
        let _ = fs::remove_file(self.dir.join(format!("{}.phase.json", self.session_id)));
        rollback_pending_claim(&self.dir, &self.session_id, &self.launch_id);
    }
}
fn resolve_bin(explicit: Option<String>) -> anyhow::Result<String> {
    let value = explicit
        .or_else(|| std::env::var("LONGHOUSE_CURSOR_BIN").ok())
        .unwrap_or_else(|| "cursor-agent".into());
    if value.contains('/') {
        let bin = Path::new(&value)
            .is_file()
            .then_some(value)
            .context("--cursor-bin is not an executable file")?;
        refuse_grok_build_as_cursor(&bin)?;
        return Ok(bin);
    }
    for path in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = path.join(&value);
        if candidate.is_file() {
            let bin = candidate.display().to_string();
            refuse_grok_build_as_cursor(&bin)?;
            return Ok(bin);
        }
    }
    anyhow::bail!("cursor-agent executable not found. Install Cursor's CLI or set --cursor-bin.")
}

/// The Grok Build program a Cursor binary name resolves to, if it is one.
///
/// Grok Build 2.x installs one program, `$GROK_HOME/downloads/agent-host-<version>-<platform>`,
/// and its installer links `grok`, `agent` and `cursor-agent` to it (measured on a fresh
/// Grok 2.0.25 install, 2026-12-20). That program accepts Cursor's flags but writes Grok's
/// store, so a Cursor launch through it would never see the conversation it started.
pub(crate) fn grok_build_behind_cursor_bin(bin: &str) -> Option<PathBuf> {
    let path = if bin.contains('/') {
        PathBuf::from(bin)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(bin))
            .find(|candidate| candidate.is_file())?
    };
    let target = path.canonicalize().ok()?;
    target
        .file_name()?
        .to_str()?
        .starts_with("agent-host")
        .then_some(target)
}

/// Refuse to launch a Cursor session through a binary that is really Grok Build.
pub(crate) fn refuse_grok_build_as_cursor(bin: &str) -> anyhow::Result<()> {
    if let Some(target) = grok_build_behind_cursor_bin(bin) {
        anyhow::bail!(
            "{bin} on this machine runs Grok Build ({}), not the Cursor CLI. Longhouse imports \
             Grok Build sessions but cannot launch them yet. To launch Cursor here, run \
             `cursor-agent update --channel cursor` or set LONGHOUSE_CURSOR_BIN to a Cursor CLI.",
            target.display()
        );
    }
    Ok(())
}

pub(crate) fn create_cursor_chat(bin: &str, cwd: &Path) -> anyhow::Result<String> {
    // Cursor 2026.07.23-e383d2b prints the conversation UUID but keeps the
    // create-chat process alive. Waiting for Command::output() therefore
    // blocks Helm before its managed state can be published. Treat the first
    // valid UUID line as the command's completion boundary and reap the
    // provider helper immediately.
    // no managed identity: this reserves a conversation id before the
    // session exists, so there is no id to claim yet. The Helm launch that
    // follows carries it, and this helper is reaped as soon as it prints.
    let mut command = std::process::Command::new(bin);
    command
        .arg("create-chat")
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The helper can leave a provider child behind after it prints the UUID.
    // Give it a private process group so the bounded reap does not orphan
    // provider work when the helper itself is terminated.
    command.process_group(0);
    let mut child = command.spawn().context("spawn cursor-agent create-chat")?;
    let stdout = child
        .stdout
        .take()
        .context("cursor-agent create-chat stdout was not captured")?;
    let stderr = child
        .stderr
        .take()
        .context("cursor-agent create-chat stderr was not captured")?;
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let stdout_reader = thread::spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
        let _ = stdout_tx.send(result);
    });
    let stderr_reader = thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });

    // One receive with one budget: every arm of the old `loop` broke out of it,
    // so the deadline arithmetic only ever computed the same 30s once.
    let received = match stdout_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(error)) => Err(error.into()),
        Err(RecvTimeoutError::Timeout) => {
            Err(anyhow::anyhow!("cursor-agent create-chat timed out"))
        }
        Err(RecvTimeoutError::Disconnected) => {
            Err(anyhow::anyhow!("cursor-agent create-chat returned no id"))
        }
    };

    let id_result = received.and_then(|line| {
        let id = line.trim().to_owned();
        Uuid::parse_str(&id)
            .map(|_| id)
            .context("cursor-agent create-chat returned invalid id")
    });
    if child.try_wait()?.is_none() {
        let process_group = child.id() as libc::pid_t;
        if unsafe { libc::killpg(process_group, libc::SIGKILL) } != 0 {
            let _ = child.kill();
        }
    }
    let status = child.wait()?;
    let _ = stdout_reader.join();
    let stderr = stderr_reader.join().unwrap_or_default();
    match id_result {
        Ok(id) => Ok(id),
        Err(error) if !status.success() && !stderr.trim().is_empty() => Err(error.context(
            format!("cursor-agent create-chat failed: {}", stderr.trim()),
        )),
        Err(error) => Err(error),
    }
}
struct CursorMcpConfig {
    path: PathBuf,
    state_path: PathBuf,
    session_id: String,
}

/// Cursor reads lifecycle hooks from the workspace's `.cursor/hooks.json`.
/// Keep the project hook mutation scoped to the lifetime of the managed Helm
/// owner, just like the coordination MCP config, and restore the user's file
/// after the last owner exits.
struct CursorProjectHooks {
    path: PathBuf,
    state_path: PathBuf,
    session_id: String,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CursorProjectHooksOwner {
    pid: libc::pid_t,
    process_start_time: String,
}

impl CursorProjectHooksOwner {
    fn is_live(&self) -> bool {
        process_start_time(self.pid).as_deref() == Some(&self.process_start_time)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CursorProjectHooksState {
    original: Option<String>,
    sessions: BTreeMap<String, CursorProjectHooksOwner>,
}

impl Drop for CursorProjectHooks {
    fn drop(&mut self) {
        let Ok(lock) = mcp_config_lock(&self.state_path) else {
            return;
        };
        let _lock = lock;
        let Ok(mut state) = read_cursor_project_hooks_state(&self.state_path) else {
            return;
        };
        state.sessions.remove(&self.session_id);
        state.sessions.retain(|_, owner| owner.is_live());
        if state.sessions.is_empty() {
            let _ = restore_cursor_project_hooks(&self.path, state.original.as_deref());
            let _ = fs::remove_file(&self.state_path);
        } else {
            let _ = write_json(
                &self.state_path,
                &serde_json::to_value(state).unwrap_or_default(),
            );
        }
    }
}

fn read_cursor_project_hooks_state(path: &Path) -> std::io::Result<CursorProjectHooksState> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn restore_cursor_project_hooks(path: &Path, original: Option<&str>) -> std::io::Result<()> {
    match original {
        Some(original) => crate::cursor_hooks::atomic_write(path, original.as_bytes()),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

fn capture_cursor_project_hooks_original(path: &Path) -> Option<String> {
    let original = fs::read_to_string(path).ok()?;
    let mut config = match serde_json::from_str::<Value>(&original) {
        Ok(config) => config,
        Err(_) => return Some(original),
    };
    let Some(hooks) = config.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Some(original);
    };
    let mut changed = false;
    for entries in hooks.values_mut() {
        let Some(entries) = entries.as_array_mut() else {
            continue;
        };
        let before = entries.len();
        entries.retain(|entry| {
            let command = entry.to_string();
            ![
                "longhouse-cursor-hook.py",
                "longhouse-cursor-permission-hook.py",
                "cursor-lifecycle-hook",
                "cursor-permission-hook",
            ]
            .iter()
            .any(|marker| command.contains(marker))
        });
        changed |= entries.len() != before;
    }
    if !changed {
        return Some(original);
    }
    let mut cleaned = serde_json::to_string_pretty(&config).ok()?;
    cleaned.push('\n');
    Some(cleaned)
}

fn new_cursor_project_hooks_state(path: &Path) -> CursorProjectHooksState {
    CursorProjectHooksState {
        original: capture_cursor_project_hooks_original(path),
        sessions: BTreeMap::new(),
    }
}

fn configure_cursor_project_hooks(
    state_root: &Path,
    cwd: &Path,
    session_id: &str,
) -> anyhow::Result<CursorProjectHooks> {
    let path = cwd.join(".cursor/hooks.json");
    let state_path = state_root.join("hook-configs").join(format!(
        "{:x}.json",
        sha2::Sha256::digest(cwd.as_os_str().as_bytes())
    ));
    let lock = mcp_config_lock(&state_path)?;
    let _lock = lock;
    let mut state = match read_cursor_project_hooks_state(&state_path) {
        Ok(mut state) => {
            state.sessions.retain(|_, owner| owner.is_live());
            if state.sessions.is_empty() {
                restore_cursor_project_hooks(&path, state.original.as_deref())?;
                let _ = fs::remove_file(&state_path);
                new_cursor_project_hooks_state(&path)
            } else {
                state
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            new_cursor_project_hooks_state(&path)
        }
        Err(_) => new_cursor_project_hooks_state(&path),
    };
    crate::cursor_hooks::configure(path.parent().map(Path::to_path_buf))?;
    state.sessions.insert(
        session_id.to_owned(),
        CursorProjectHooksOwner {
            pid: std::process::id() as libc::pid_t,
            process_start_time: process_start_time(std::process::id() as libc::pid_t)
                .context("could not capture Cursor project hook owner identity")?,
        },
    );
    write_json(&state_path, &serde_json::to_value(&state)?)?;
    Ok(CursorProjectHooks {
        path,
        state_path,
        session_id: session_id.to_owned(),
    })
}

impl Drop for CursorMcpConfig {
    fn drop(&mut self) {
        let Ok(lock) = mcp_config_lock(&self.state_path) else {
            return;
        };
        let _lock = lock;
        let Ok(mut state) = read_mcp_config_state(&self.state_path) else {
            return;
        };
        state.sessions.remove(&self.session_id);
        state.sessions.retain(|_, owner| owner.is_live());
        if state.sessions.is_empty() {
            let _ = restore_mcp_config(&self.path, state.original.as_deref());
            let _ = fs::remove_file(&self.state_path);
        } else {
            let _ = write_json(
                &self.state_path,
                &serde_json::to_value(state).unwrap_or_default(),
            );
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CursorMcpConfigOwner {
    pid: libc::pid_t,
    process_start_time: String,
}

impl CursorMcpConfigOwner {
    fn is_live(&self) -> bool {
        process_start_time(self.pid).as_deref() == Some(&self.process_start_time)
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
struct CursorMcpConfigState {
    original: Option<String>,
    sessions: BTreeMap<String, CursorMcpConfigOwner>,
}

fn coordination_token(
    config: &LaunchConfig,
    registration: Option<&ManagedLaunchResponse>,
    session_id: &str,
) -> anyhow::Result<Option<String>> {
    if let Some(token) = registration.and_then(ManagedLaunchResponse::coordination_token) {
        return Ok(Some(token.to_owned()));
    }
    if config.resume_session.is_none() {
        // A degraded new launch never received authority. Cursor's IPC already
        // rejects coordination-token requests when it holds none, so the
        // session stays usable while coordination fails closed.
        return Ok(None);
    }
    let machine = home(config.config_dir.as_deref())?.join("machine");
    // Stored state is a fallback for url/token, not a precondition. Reading it
    // with `?` failed the whole call with a bare "No such file or directory"
    // even when both were passed explicitly — so an explicitly configured
    // caller on a machine that had never run `longhouse auth` could not issue
    // coordination authority at all, and the error named none of that.
    let state: Value = fs::read(machine.join("state.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({}));
    let url = config
        .url
        .as_deref()
        .or_else(|| state.get("runtime_url").and_then(Value::as_str))
        .filter(|value| !value.trim().is_empty())
        .context("No Longhouse URL configured. Run `longhouse auth` first.")?;
    let device_token = config
        .token
        .as_deref()
        .map(str::to_owned)
        .or_else(|| {
            fs::read_to_string(machine.join("device-token"))
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .context("No device token found. Run `longhouse auth` first.")?;
    let endpoint = format!(
        "{}/api/agents/sessions/{session_id}/coordination-token",
        url.trim_end_matches('/')
    );
    tokio::runtime::Runtime::new()?.block_on(async {
        let response = crate::runtime_http::client()
            .post(endpoint)
            .header("X-Agents-Token", device_token)
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "Could not issue coordination authority for session {session_id}: HTTP {}",
                response.status()
            );
        }
        let payload: Value = response.json().await?;
        payload
            .get("coordination_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .context("Longhouse returned empty coordination authority")
            .map(Some)
    })
}

fn write_cursor_mcp_config(
    state_root: &Path,
    cwd: &Path,
    session_id: &str,
) -> anyhow::Result<CursorMcpConfig> {
    let path = cwd.join(".cursor/mcp.json");
    let state_path = state_root.join("mcp-configs").join(format!(
        "{:x}.json",
        sha2::Sha256::digest(cwd.as_os_str().as_bytes())
    ));
    let lock = mcp_config_lock(&state_path)?;
    let _lock = lock;
    let mut state = match read_mcp_config_state(&state_path) {
        Ok(mut state) => {
            state.sessions.retain(|_, owner| owner.is_live());
            if state.sessions.is_empty() {
                restore_mcp_config(&path, state.original.as_deref())?;
                fs::remove_file(&state_path)?;
                new_mcp_config_state(&path)?
            } else {
                state
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => new_mcp_config_state(&path)?,
        Err(error) => return Err(error.into()),
    };
    let mut config: Value = state
        .original
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .context("Cursor MCP config is not valid JSON")?
        .unwrap_or_else(|| json!({}));
    let servers = config
        .as_object_mut()
        .context("Cursor MCP config must be an object")?
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Cursor MCP servers must be an object")?;
    servers.insert(
        "longhouse-coordination".into(),
        json!({
            "command": std::env::current_exe()?,
            "args": ["cursor-helm", "coordination-mcp"],
        }),
    );
    let parent = path.parent().context("Cursor MCP config has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&temporary, serde_json::to_vec_pretty(&config)?)?;
    #[cfg(unix)]
    fs::set_permissions(
        &temporary,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )?;
    fs::rename(&temporary, &path)?;
    state.sessions.insert(
        session_id.into(),
        CursorMcpConfigOwner {
            pid: std::process::id() as libc::pid_t,
            process_start_time: process_start_time(std::process::id() as libc::pid_t)
                .context("could not capture Cursor Helm launcher process identity")?,
        },
    );
    write_json(&state_path, &serde_json::to_value(&state)?)?;
    Ok(CursorMcpConfig {
        path,
        state_path,
        session_id: session_id.into(),
    })
}

fn mcp_config_lock(state_path: &Path) -> anyhow::Result<fs::File> {
    let lock_path = state_path.with_extension("lock");
    fs::create_dir_all(
        lock_path
            .parent()
            .context("Cursor MCP state has no parent")?,
    )?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    fs2_lock(&lock)?;
    Ok(lock)
}

fn read_mcp_config_state(path: &Path) -> std::io::Result<CursorMcpConfigState> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn new_mcp_config_state(path: &Path) -> anyhow::Result<CursorMcpConfigState> {
    let original = match fs::read_to_string(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    Ok(CursorMcpConfigState {
        original,
        sessions: BTreeMap::new(),
    })
}

fn restore_mcp_config(path: &Path, original: Option<&str>) -> std::io::Result<()> {
    match original {
        Some(original) => fs::write(path, original),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

/// Longhouse identity handed to the Cursor child process.
///
/// Cursor Helm cannot spawn through `std::process::Command`: it `execve`s after
/// `forkpty`, and the child may only call async-signal-safe functions, so the
/// whole environment is built as raw pairs beforehand. The shared overlay
/// therefore applies to the pair list rather than to a `Command` -- same
/// contract, different applier.
fn managed_identity_env(
    inherited: impl Iterator<Item = (Vec<u8>, Vec<u8>)>,
    session_id: &str,
    launch_id: &str,
    permission_mode: &str,
) -> Vec<(Vec<u8>, Vec<u8>)> {
    // Cursor's own, handed to the overlay: it scrubs first, so an inherited
    // launch id cannot make this child answer for another launch.
    ManagedIdentity::new(ManagedProvider::Cursor, session_id).apply_to_pairs(
        inherited,
        &[
            ("LONGHOUSE_CURSOR_LAUNCH_ID", launch_id.as_bytes().to_vec()),
            (
                "LONGHOUSE_PERMISSION_HOOK_ENABLED",
                if permission_mode == "remote_human" {
                    b"1".to_vec()
                } else {
                    b"0".to_vec()
                },
            ),
            ("LONGHOUSE_CURSOR_REGISTRATION_READY", b"1".to_vec()),
        ],
    )
}

pub fn serve_coordination_mcp() -> anyhow::Result<()> {
    let session_id = std::env::var("LONGHOUSE_MANAGED_SESSION_ID")
        .context("Cursor MCP did not inherit a Longhouse session ID")?;
    Uuid::parse_str(&session_id).context("Cursor MCP inherited an invalid Longhouse session ID")?;
    let mut stream = UnixStream::connect(socket_path(&session_id)?)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(b"{\"kind\":\"coordination-token\"}\n")?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let payload = serde_json::from_str::<Value>(response.trim())?;
    let token = payload
        .get("coordination_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .context("Cursor Helm coordination authority is unavailable")?;
    std::env::set_var("LONGHOUSE_COORDINATION_TOKEN", token);
    std::env::set_var(
        crate::claude_channel_server::MCP_ROLE_ENV,
        crate::claude_channel_server::MCP_ROLE_COORDINATION,
    );
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(crate::claude_channel_server::run(
        crate::claude_channel_server::ClaudeChannelServeConfig {
            session_id: Some(session_id),
            run_id: None,
            provider_session_id: None,
            state_root: None,
            port: 0,
            auth_token: None,
            claude_pid: None,
            cwd: None,
        },
    ))
}

fn register(
    config: &LaunchConfig,
    cwd: &Path,
    session_id: &str,
    permission_mode: &str,
    resume_provider_thread_id: Option<&str>,
) -> anyhow::Result<(Option<ManagedLaunchResponse>, Value)> {
    let (url, token, machine_name) = registration_credentials(config)?;
    let payload = crate::managed_launch_payload::ManagedLaunchRegistration {
        provider: "cursor",
        cwd,
        project: config.project.as_deref(),
        display_name: config.name.as_deref(),
        machine_name: &machine_name,
        permission_mode: match permission_wire_mode(permission_mode) {
            "remote_approve" => crate::managed_launch_payload::PermissionMode::RemoteApprove,
            "provider_local" => crate::managed_launch_payload::PermissionMode::ProviderLocal,
            _ => crate::managed_launch_payload::PermissionMode::Bypass,
        },
        provenance: crate::managed_launch_payload::ManagedLaunchProvenance::interactive_helm(),
        // Cursor mints its own session id before registering, so the Runtime
        // Host must be told which one to bind rather than allocating its own.
        extra: match resume_provider_thread_id {
            Some(provider_thread_id) => vec![
                ("session_id", json!(session_id)),
                ("resume_attempt_id", json!(Uuid::new_v4().to_string())),
                ("provider_thread_id", json!(provider_thread_id)),
            ],
            None => vec![("session_id", json!(session_id))],
        },
    }
    .to_json();
    let runtime = tokio::runtime::Runtime::new()?;
    let registration = crate::managed_launch_lifecycle::register_managed_launch_with_timeout(
        &runtime,
        &url,
        &token,
        if resume_provider_thread_id.is_some() {
            "Cursor resume"
        } else {
            "Cursor"
        },
        &payload,
        Some(session_id),
        crate::managed_launch_lifecycle::FOREGROUND_REGISTRATION_TIMEOUT,
    );
    match registration {
        Ok(response) => {
            response
                .require_authority("Cursor", crate::cursor_helm_control::CURSOR_HELM_TRANSPORT)?;
            Ok((Some(response), payload))
        }
        // Resume keeps the Runtime Host's identity. Local state cannot prove
        // single-owner fencing for an existing session, so it stays fail closed.
        Err(error) if resume_provider_thread_id.is_some() => Err(error),
        Err(error) => {
            eprintln!(
                "Longhouse: {}; starting Cursor locally. Managed registration will retry while Cursor is running.",
                crate::managed_launch_lifecycle::registration_failure_summary(
                    &error,
                    crate::managed_launch_lifecycle::FOREGROUND_REGISTRATION_TIMEOUT,
                )
            );
            Ok((None, payload))
        }
    }
}

fn registration_credentials(config: &LaunchConfig) -> anyhow::Result<(String, String, String)> {
    let machine = home(config.config_dir.as_deref())?.join("machine");
    let state: Value = fs::read(machine.join("state.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({}));
    let url = config.url.clone().or_else(|| {
        state
            .get("runtime_url")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let token = config.token.clone().or_else(|| {
        fs::read_to_string(machine.join("device-token"))
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    });
    let url = url.context("No Longhouse URL configured. Run `longhouse auth` first.")?;
    crate::plaintext_http::enforce_for_machine(&machine, &url)?;
    let token = token.context("No device token found. Run `longhouse auth` first.")?;
    let machine_name = state
        .get("machine_name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".into()));
    Ok((url, token, machine_name))
}
fn enqueue_terminal_event(
    config: &LaunchConfig,
    session_id: &str,
    run_id: Option<&str>,
    exit_code: i32,
    requested_session_end: bool,
) {
    let Ok(root) = home(config.config_dir.as_deref()) else {
        return;
    };
    let Some(run_id) = run_id.filter(|value| !value.trim().is_empty()) else {
        eprintln!(
            "Longhouse warning: Cursor stopped without a run identity; terminal state was not queued"
        );
        return;
    };
    let runtime_key = format!("cursor:{session_id}");
    let device_id = std::env::var("HOSTNAME").ok();
    let (terminal_state, terminal_reason) = crate::managed_terminal::helm_terminal_classification(
        Some(exit_code),
        requested_session_end,
    );
    let event = crate::managed_terminal::ManagedTerminalEvent {
        runtime_key: &runtime_key,
        session_id,
        run_id,
        provider: "cursor",
        managed_transport: crate::cursor_helm_control::CURSOR_HELM_TRANSPORT,
        provider_session_id: None,
        device_id: device_id.as_deref(),
        source: "cursor_helm",
        dedupe_prefix: "cursor-helm-terminal",
        terminal_state,
        terminal_reason,
        exit_code: Some(exit_code),
    }
    .to_json();
    if let Err(error) =
        crate::managed_terminal::enqueue(&root.join("agent/runtime-events-outbox"), &event)
    {
        eprintln!("Longhouse warning: could not queue Cursor terminal event: {error:#}");
    }
}
fn response(stream: &mut UnixStream, value: Value) {
    let _ = stream.write_all(format!("{}\n", value).as_bytes());
}
fn serve(
    mut stream: UnixStream,
    writer: &PtyWriter,
    child: libc::pid_t,
    stop: &AtomicBool,
    requested_session_end: &AtomicBool,
    dir: &Path,
    session_id: &str,
    conversation: &str,
    launch_id: &str,
    coordination_token: Option<&str>,
) {
    // Accepted sockets inherit nonblocking mode on macOS. Read one bounded
    // newline-framed message with a deadline; partial reads are never commands.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(8)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(8)));
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                bytes.extend_from_slice(&chunk[..count]);
                // Aligned with Helm control MAX_FRAME_BYTES (512 KiB) so 200k-char user inputs fit.
                if bytes.len() > 512 * 1024 {
                    return response(
                        &mut stream,
                        json!({"ok":false,"error":{"code":"bad_request","message":"request too large"}}),
                    );
                }
                if bytes.contains(&b'\n') {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"bad_request","message":"incomplete request"}}),
                );
            }
        }
    }
    let line = bytes.split(|b| *b == b'\n').next().unwrap_or_default();
    let Ok(request) = serde_json::from_slice::<Value>(line) else {
        return response(
            &mut stream,
            json!({"ok":false,"error":{"code":"bad_request","message":"invalid JSON"}}),
        );
    };
    match request.get("kind").and_then(Value::as_str) {
        Some("coordination-token") => match coordination_token {
            Some(token) => response(&mut stream, json!({"ok":true,"coordination_token":token})),
            None => response(
                &mut stream,
                json!({"ok":false,"error":{"code":"session_not_attached","message":"coordination authority is unavailable"}}),
            ),
        },
        Some("send")
            if request
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
        {
            if phase(dir, session_id, conversation, launch_id)
                .and_then(|value| {
                    value
                        .get("phase")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .as_deref()
                != Some("idle")
            {
                // The server holds a `turn_active` send for the turn boundary;
                // any other refusal became a permanently failed message.
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"turn_active","message":"Cursor is working on a turn; the message waits for it to finish"}}),
                );
            }
            // Text typed now would join the user's unsent draft in the
            // terminal and go out as one prompt.
            // Checked under the terminal lock, which the user's own keystrokes
            // also take, so none can land between the check and the write.
            let terminal = writer.lock();
            if writer.local_draft_pending() {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"input_not_claimed","message":"Someone is typing in Cursor's terminal; the message waits"}}),
                );
            }
            let Some(text) = request
                .get("text")
                .and_then(Value::as_str)
                .map(str::as_bytes)
            else {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"invalid_request","message":"missing send text"}}),
                );
            };
            if let Err(error) = terminal.write(text) {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"command_indeterminate","message":error.to_string()}}),
                );
            }
            thread::sleep(std::time::Duration::from_millis(
                std::env::var("LH_CURSOR_HELM_TEXT_SETTLE_MS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(300),
            ));
            if let Err(error) = terminal.write(b"\x1b") {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"command_indeterminate","message":error.to_string()}}),
                );
            }
            thread::sleep(std::time::Duration::from_millis(
                std::env::var("LH_CURSOR_HELM_ESCAPE_SETTLE_MS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(100),
            ));
            if let Err(error) = terminal.write(b"\r") {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"command_indeterminate","message":error.to_string()}}),
                );
            }
            response(
                &mut stream,
                json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
            );
        }
        // Cursor's TUI steers natively: while a generation is active, text plus
        // Enter queues a follow-up, and Enter on the now-empty prompt injects
        // that queued message into the running generation at its next tool
        // boundary. ESC would clear the queue, so unlike the idle send this
        // never writes one. A third Enter would interrupt-and-send; this sends
        // exactly two.
        Some("steer")
            if request
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty()) =>
        {
            let expected = request.get("generation_id").and_then(Value::as_str);
            let generation = phase(dir, session_id, conversation, launch_id)
                .filter(|value| value.get("phase").and_then(Value::as_str) == Some("active"))
                .and_then(|value| {
                    value
                        .get("generation_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            if expected.is_none() || generation.as_deref() != expected {
                // The turn this steer was aimed at is over; the server sends
                // it on as the next message instead.
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"turn_ended","message":"Cursor active generation changed; steer was not injected"}}),
                );
            }
            let terminal = writer.lock();
            if writer.local_draft_pending() {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"input_not_claimed","message":"Someone is typing in Cursor's terminal"}}),
                );
            }
            let settle = |name: &str, default: u64| {
                thread::sleep(std::time::Duration::from_millis(
                    std::env::var(name)
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(default),
                ))
            };
            let Some(text) = request
                .get("text")
                .and_then(Value::as_str)
                .map(str::as_bytes)
            else {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"invalid_request","message":"missing send text"}}),
                );
            };
            #[cfg_attr(not(feature = "qa-fault-injection"), allow(unused_mut))]
            let mut writes = vec![
                (text, "LH_CURSOR_HELM_TEXT_SETTLE_MS", 300),
                (
                    b"\r".as_slice(),
                    "LH_CURSOR_HELM_STEER_QUEUE_SETTLE_MS",
                    500,
                ),
                (b"\r".as_slice(), "", 0),
            ];
            // Negative control: queue the text as a follow-up without steering.
            // The lifecycle producer must then fail its steer assertion.
            #[cfg(feature = "qa-fault-injection")]
            if std::env::var("LH_QA_FAULT").as_deref() == Ok("cursor_steer_queue_only") {
                writes.pop();
                let _ = write_json(
                    &dir.join(format!("{session_id}.qa-fault.json")),
                    &json!({"fault":"cursor_steer_queue_only","generation_id":expected}),
                );
                crate::qa_fault::record_fired_named(
                    "cursor_steer_queue_only",
                    session_id,
                    json!({"generation_id":expected}),
                );
            }
            for (bytes, settle_env, default_ms) in writes {
                if let Err(error) = terminal.write(bytes) {
                    return response(
                        &mut stream,
                        json!({"ok":false,"error":{"code":"command_indeterminate","message":error.to_string()}}),
                    );
                }
                if !settle_env.is_empty() {
                    settle(settle_env, default_ms);
                }
            }
            response(
                &mut stream,
                json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
            );
        }
        Some("interrupt") => {
            let expected = request.get("generation_id").and_then(Value::as_str);
            let generation = phase(dir, session_id, conversation, launch_id)
                .filter(|value| value.get("phase").and_then(Value::as_str) == Some("active"))
                .and_then(|value| {
                    value
                        .get("generation_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            if expected.is_none() || generation.as_deref() != expected {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"provider_generation_mismatch","message":"Cursor active generation changed; cancel was not injected"}}),
                );
            }
            let terminal = writer.lock();
            // Negative control: acknowledge the abort without sending ^C, so the
            // active generation runs to completion and answers. The lifecycle
            // producer must then fail its abort assertion.
            #[cfg(feature = "qa-fault-injection")]
            if std::env::var("LH_QA_FAULT").as_deref() == Ok("cursor_abort_noop") {
                let _ = write_json(
                    &dir.join(format!("{session_id}.qa-fault.json")),
                    &json!({"fault":"cursor_abort_noop","generation_id":expected}),
                );
                crate::qa_fault::record_fired_named(
                    "cursor_abort_noop",
                    session_id,
                    json!({"generation_id":expected}),
                );
                return response(
                    &mut stream,
                    json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
                );
            }
            if let Err(error) = terminal.write(b"\x03") {
                return response(
                    &mut stream,
                    json!({"ok":false,"error":{"code":"command_indeterminate","message":error.to_string()}}),
                );
            }
            response(
                &mut stream,
                json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
            );
        }
        Some("terminate") => {
            requested_session_end.store(true, Ordering::Relaxed);
            unsafe {
                libc::kill(child, libc::SIGKILL);
            }
            stop.store(true, Ordering::Relaxed);
            response(
                &mut stream,
                json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
            );
        }
        Some("ping") => response(
            &mut stream,
            json!({"ok":true,"exit_code":0,"stdout":"","stderr":""}),
        ),
        _ => response(
            &mut stream,
            json!({"ok":false,"error":{"code":"bad_request","message":"unknown or malformed command"}}),
        ),
    }
}

pub fn launch(config: LaunchConfig) -> anyhow::Result<i32> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("longhouse cursor Helm needs an interactive terminal");
    }
    let cwd = fs::canonicalize(&config.cwd)
        .with_context(|| format!("resolve {}", config.cwd.display()))?;
    let bin = resolve_bin(config.cursor_bin.clone())?;
    let dir = state_dir(config.config_dir.as_deref())?;
    let session_id = config
        .resume_session
        .clone()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let (resume_conversation, permission_mode) = if config.resume_session.is_some() {
        let claim = read_claim(
            &dir,
            &session_id,
            config.permission_mode.as_deref(),
            Some(&cwd),
            Some(&bin),
        )?;
        (Some(claim.conversation), claim.permission_mode)
    } else {
        (
            None,
            normalize_permission_mode(
                config
                    .permission_mode
                    .as_deref()
                    .unwrap_or("provider_local"),
            )?,
        )
    };
    fs::create_dir_all(&dir)?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{session_id}.lock")))?;
    if fs2_lock(&lock).is_err() {
        anyhow::bail!("Cursor Helm session {session_id} is already attached");
    }
    let _conversation_lock = crate::conversation_lock::ConversationLock::acquire(
        &crate::config::get_longhouse_home()?,
        "cursor",
        &session_id,
        resume_conversation.as_deref(),
    )?;
    let launch_id = Uuid::new_v4().to_string();
    // A resumed session keeps its id, and a launcher that crashed left its
    // phase behind: that file would stop the idle seed's hard link while the
    // send gate rejects its old launch id. Nothing of this launch has written
    // one yet, and the lock keeps any other launch out.
    clear_stale_phase(&dir, &session_id, &launch_id);
    // Creation and cold Resume use the same server transaction. A failed
    // registration must stop before cursor-agent owns the provider thread.
    let (registered, registration_payload) = register(
        &config,
        &cwd,
        &session_id,
        &permission_mode,
        resume_conversation.as_deref(),
    )
    .context("register Cursor Helm launch")?;
    let (lifecycle_url, lifecycle_token, _) = registration_credentials(&config)?;
    let lifecycle_runtime = tokio::runtime::Runtime::new()?;
    let run_id = registered
        .as_ref()
        .map(|response| response.run_id.clone())
        .unwrap_or_else(|| {
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("longhouse:managed-local-run:{session_id}").as_bytes(),
            )
            .to_string()
        });
    let deferred_notices = crate::managed_launch_lifecycle::DeferredNotices::default();
    let confirm_agent_dir = home(config.config_dir.as_deref())?.join("agent");
    let degraded_registration = match registered {
        Some(_) => None,
        None => Some(
            crate::managed_launch_lifecycle::spawn_managed_registration_retry(
                &lifecycle_url,
                &lifecycle_token,
                "Cursor",
                registration_payload,
                &session_id,
                deferred_notices.clone(),
                confirm_agent_dir.clone(),
            ),
        ),
    };
    let mut launch_transaction = registered.as_ref().map(|_| {
        crate::managed_launch_lifecycle::ManagedLaunchTransaction::new(
            &lifecycle_runtime,
            &lifecycle_url,
            &lifecycle_token,
            &session_id,
            &run_id,
        )
    });
    let hook_url = config.url.clone().or_else(|| {
        home(config.config_dir.as_deref()).ok().and_then(|root| {
            fs::read(root.join("machine/state.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
                .and_then(|state| {
                    state
                        .get("runtime_url")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
        })
    });
    if config.verbose {
        eprintln!("Longhouse Cursor session: {session_id}");
        if let Some(url) = hook_url.as_deref() {
            eprintln!(
                "Timeline: {}/sessions/{session_id}",
                url.trim_end_matches('/')
            );
        }
    }
    crate::warp_cli_agent::emit_session_event(
        "cursor",
        "session_start",
        &session_id,
        &cwd,
        config.project.as_deref(),
    );
    // Cursor creates the durable transcript during `create-chat`, before the
    // conversation-specific binding claim can be written. Reserve the launch
    // first so the engine holds that fresh source instead of publishing it as
    // an unmanaged provider conversation during this race window.
    // Both a new launch and native Resume can expose a Cursor store before
    // the first lifecycle hook promotes the pending binding claim.  Keep the
    // source held for the entire managed-owner lifetime in either case.
    let launch_reservation = Some(LaunchReservation::create(&dir, &session_id, &launch_id)?);
    let conversation = match resume_conversation.as_deref() {
        Some(value) => value.to_owned(),
        None => create_cursor_chat(&bin, &cwd)?,
    };
    if matches!(permission_mode.as_str(), "remote_human")
        && registered
            .as_ref()
            .and_then(|response| response.hook_token.as_deref())
            .filter(|value| !value.is_empty())
            .is_none()
    {
        anyhow::bail!("Cursor remote approval could not be enforced; Cursor was not launched");
    }
    let coordination_token = coordination_token(&config, registered.as_ref(), &session_id)?;
    // Cursor's native hook loader is workspace-scoped.  Install Longhouse's
    // lifecycle/permission hooks in this project for the managed lifetime and
    // restore the user's original configuration when the last Helm owner
    // exits.  Installing only in $HOME/.cursor is not observed by the stock
    // Cursor binary used by Helm.
    let _project_hooks = configure_cursor_project_hooks(&dir, &cwd, &session_id)?;
    let _mcp_config = write_cursor_mcp_config(&dir, &cwd, &session_id)?;
    write_pending_claim(
        &dir,
        &session_id,
        &conversation,
        &launch_id,
        &permission_mode,
        registered.as_ref(),
        &cwd,
        &bin,
    )?;
    let socket = match socket_path(&session_id) {
        Ok(socket) => socket,
        Err(error) => {
            rollback_pending_claim(&dir, &session_id, &launch_id);
            return Err(error);
        }
    };
    let artifacts = LaunchArtifacts {
        dir: dir.clone(),
        socket: socket.clone(),
        session_id: session_id.clone(),
        launch_id: launch_id.clone(),
        _reservation: launch_reservation,
    };
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    // Build all exec data before forkpty. The parent is multi-threaded by this
    // point, so the child may only call async-signal-safe libc functions.
    let argv = helm_argv(&bin, &conversation, &permission_mode, &config.cursor_args);
    let argv: Vec<CString> = argv
        .iter()
        .map(|value| CString::new(value.as_str()))
        .collect::<Result<_, _>>()
        .context("Cursor arguments cannot contain NUL")?;
    let mut env_pairs = managed_identity_env(
        std::env::vars_os().map(|(key, value)| {
            (
                key.as_os_str().as_bytes().to_vec(),
                value.as_os_str().as_bytes().to_vec(),
            )
        }),
        &session_id,
        &launch_id,
        permission_mode.as_str(),
    );
    for key in [
        b"CI".as_slice(),
        b"CONTINUOUS_INTEGRATION",
        b"GITHUB_ACTIONS",
        b"GITLAB_CI",
        b"CIRCLECI",
        b"TRAVIS",
        b"BUILDKITE",
        b"TEAMCITY_VERSION",
        b"BUILD_NUMBER",
        b"BUILD_ID",
        b"BITBUCKET_BUILD_NUMBER",
        b"JENKINS_URL",
    ] {
        env_pairs.retain(|(name, _)| name.as_slice() != key);
    }
    let mut size = pty_relay::terminal_winsize(1);
    env_pairs.retain(|(name, _)| !matches!(name.as_slice(), b"LINES" | b"COLUMNS"));
    env_pairs.push((b"LINES".to_vec(), size.ws_row.to_string().into_bytes()));
    env_pairs.push((b"COLUMNS".to_vec(), size.ws_col.to_string().into_bytes()));
    let term_is_usable = env_pairs.iter().any(|(name, value)| {
        name.as_slice() == b"TERM" && !value.is_empty() && value.as_slice() != b"dumb"
    });
    if !term_is_usable {
        env_pairs.retain(|(name, _)| name.as_slice() != b"TERM");
        env_pairs.push((b"TERM".to_vec(), b"xterm-256color".to_vec()));
    }
    if let Some(url) = hook_url.as_deref() {
        env_pairs.push((b"LONGHOUSE_HOOK_URL".to_vec(), url.as_bytes().to_vec()));
    }
    if let Some(token) = registered
        .as_ref()
        .and_then(|response| response.hook_token.as_deref())
    {
        env_pairs.push((b"LONGHOUSE_HOOK_TOKEN".to_vec(), token.as_bytes().to_vec()));
    }
    let env: Vec<CString> = env_pairs
        .into_iter()
        .map(|(key, value)| {
            let mut pair = key;
            pair.push(b'=');
            pair.extend(value);
            CString::new(pair)
        })
        .collect::<Result<_, _>>()
        .context("Cursor environment cannot contain NUL")?;
    let cwd_c = CString::new(cwd.as_os_str().as_bytes())
        .context("Cursor working directory cannot contain NUL")?;
    let child = pty_relay::spawn(
        &PtyCommand {
            argv,
            env,
            cwd: cwd_c,
        },
        &mut size,
    )
    .context("start cursor-agent under a PTY")?;
    let pid = child.pid;
    let master = child.master;
    // Once Cursor exists, liveness belongs to the provider child rather than
    // the relay process. A stuck relay must not keep a stale global
    // reservation alive after its provider has exited.
    artifacts.bind_provider_owner(pid);
    let stop = Arc::new(AtomicBool::new(false));
    let requested_session_end = Arc::new(AtomicBool::new(false));
    let resized = Arc::new(AtomicBool::new(true));
    // Recording the control state is bookkeeping about a provider that is
    // already exec'd, so it must not be able to take that provider away. A `ps`
    // that cannot fork under process-table pressure, or a full disk, used to
    // reach the SIGKILL below and kill a working cursor-agent that had already
    // painted its banner. Without this file the session runs with no control
    // path -- the same degradation a failed registration already produces --
    // which is the outcome the user can still work with.
    let control_state = (|| -> anyhow::Result<()> {
        let launcher_pid = std::process::id();
        let launcher_start = process_start_time(launcher_pid as libc::pid_t)
            .context("could not capture Cursor Helm launcher process identity")?;
        let cursor_start =
            process_start_time(pid).context("could not capture cursor-agent process identity")?;
        let now = Utc::now().to_rfc3339();
        write_json(
            &dir.join(format!("{session_id}.json")),
            &json!({"schema_version":1,"session_id":session_id,"provider_session_id":conversation,"run_id":run_id,"connection_id":Uuid::new_v4().to_string(),"lease_generation":Uuid::new_v4().to_string(),"provider":"cursor","control_plane":"cursor_helm","socket_path":socket,"launcher_pid":launcher_pid,"launcher_process_start_time":launcher_start,"cursor_pid":pid,"cursor_process_start_time":cursor_start,"cwd":cwd,"ready":true,"registration":if degraded_registration.is_some() { "degraded" } else { "registered" },"started_at":now,"updated_at":now}),
        )?;
        Ok(())
    })();
    if let Err(error) = control_state {
        deferred_notices.push(format!(
            "Longhouse warning: Cursor started without a control path because its control state could not be recorded: {error:#}"
        ));
    }
    // Terminal setup stays fatal. Without raw mode and signal handling there is
    // no relay to run, so the child could not be used even if it were spared.
    let setup = (|| -> anyhow::Result<pty_relay::RawTerminal> {
        let terminal = pty_relay::raw_mode(0)?;
        signal_hook::flag::register(libc::SIGWINCH, resized.clone())?;
        signal_hook::flag::register(libc::SIGTERM, stop.clone())?;
        signal_hook::flag::register(libc::SIGHUP, stop.clone())?;
        listener.set_nonblocking(true)?;
        Ok(terminal)
    })();
    let terminal = match setup {
        Ok(terminal) => terminal,
        Err(error) => {
            child.abort();
            return Err(error);
        }
    };
    if let Some(registration) = &degraded_registration {
        registration.provider_alive.store(true, Ordering::Release);
    }
    if let Some(transaction) = launch_transaction.as_mut() {
        // cursor-agent is already running and attached to this PTY. SIGKILLing
        // it because the Runtime Host could not record the launch outcome would
        // destroy a working session over bookkeeping, so degrade instead and
        // let the background retry converge.
        transaction.confirm_or_degrade(
            "Cursor",
            &confirm_agent_dir,
            &deferred_notices,
            Some(Arc::clone(&stop)),
        );
    }
    pty_relay::sync_winsize(master);
    let socket_stop = stop.clone();
    let socket_requested_session_end = requested_session_end.clone();
    let writer = PtyWriter::new(master);
    let socket_writer = writer.clone();
    let server_dir = dir.clone();
    let server_session = session_id.clone();
    let server_conversation = conversation.clone();
    let server_launch = launch_id.clone();
    let server_coordination_token = coordination_token.clone();
    let server = thread::spawn(move || {
        while !socket_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => serve(
                    stream,
                    &socket_writer,
                    pid,
                    &socket_stop,
                    &socket_requested_session_end,
                    &server_dir,
                    &server_session,
                    &server_conversation,
                    &server_launch,
                    server_coordination_token.as_deref(),
                ),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(std::time::Duration::from_millis(25))
                }
                Err(_) => break,
            }
        }
    });
    let launch_screen = Arc::new(parking_lot::Mutex::new(LaunchScreen::default()));
    let seeder = {
        let screen = Arc::clone(&launch_screen);
        let stop = stop.clone();
        let (dir, session_id, conversation, launch_id) = (
            dir.clone(),
            session_id.clone(),
            conversation.clone(),
            launch_id.clone(),
        );
        let longhouse_home = home(config.config_dir.as_deref()).ok();
        let cwd = cwd.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if screen.lock().prompt_drawn(std::time::Instant::now()) {
                    // The Runtime Host also holds queued input while it has no runtime phase for the session; a
                    // hook's presence is what tells it, so the seed sends the one sessionStart would have.
                    if seed_launch_idle(&dir, &session_id, &conversation, &launch_id)
                        .unwrap_or(false)
                    {
                        if let Some(longhouse_home) = longhouse_home.as_deref() {
                            let _ = crate::hook_outbox::enqueue_presence(
                                longhouse_home,
                                &json!({"session_id":session_id,"state":"idle","cwd":cwd,"provider":"cursor","control_path":"managed"}),
                            );
                        }
                    }
                    return;
                }
                thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    let run_started = std::time::Instant::now();
    let reaped_status =
        pty_relay::relay_observed(&child, &writer, 0, 1, &stop, &resized, &mut |bytes| {
            if !seeder.is_finished() {
                launch_screen
                    .lock()
                    .observe(bytes, std::time::Instant::now());
            }
        });
    let run_elapsed = run_started.elapsed();
    if crate::managed_terminal::observe_terminal_after_provider_exit(None) {
        // The user's terminal is gone. cursor-agent sits on its own PTY and
        // would never hear about it, so hang up on it the way a terminal
        // would; `reap` below kills it if it does not leave in time.
        unsafe {
            libc::kill(-child.pid, libc::SIGHUP);
        }
    }
    let launcher_requested_stop = stop.load(Ordering::Relaxed);
    if let Some(registration) = &degraded_registration {
        registration.provider_alive.store(false, Ordering::Release);
    }
    drop(terminal);
    let registration_summary = degraded_registration
        .as_ref()
        .and_then(|registration| registration.provider_exit_summary());
    drop(degraded_registration);
    // Only now that the terminal is restored: raw text would otherwise land
    // inside cursor-agent's alternate screen.
    for message in deferred_notices.drain() {
        eprintln!("{message}");
    }
    if let Some(message) = registration_summary {
        eprintln!("{message}");
    }
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    child.release_slave_hold();
    // Reap with a deadline whether or not the stop was requested; see
    // pty_relay::reap for why the relay can end with cursor-agent alive.
    let exit_code = pty_relay::reap(&child, reaped_status, launcher_requested_stop);
    let remote_terminated = requested_session_end.load(Ordering::Relaxed);
    enqueue_terminal_event(
        &config,
        &session_id,
        Some(&run_id),
        exit_code,
        remote_terminated,
    );
    unsafe {
        libc::close(master);
    }
    let (_, terminal_reason) =
        crate::managed_terminal::helm_terminal_classification(Some(exit_code), remote_terminated);
    crate::managed_terminal::HelmExitReceipt {
        provider_label: "Cursor",
        provider_cli: "cursor",
        session_id: &session_id,
        url: hook_url.as_deref(),
        cwd: &cwd,
        elapsed: run_elapsed,
        terminal_reason,
        exit_code: Some(exit_code),
        resumable: true,
    }
    .print();
    if config.open {
        if let Some(url) = hook_url.as_deref() {
            println!(
                "Timeline: {}/sessions/{session_id}",
                url.trim_end_matches('/')
            );
        }
    }
    crate::warp_cli_agent::emit_session_event(
        "cursor",
        "stop",
        &session_id,
        &cwd,
        config.project.as_deref(),
    );
    Ok(exit_code)
}

fn fs2_lock(file: &fs::File) -> std::io::Result<()> {
    unsafe {
        if libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(file),
            libc::LOCK_EX | libc::LOCK_NB,
        ) == 0
        {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn helm_adds_no_permission_flag_the_user_did_not_ask_for() {
        let default_mode = normalize_permission_mode("provider_local").unwrap();
        let user = vec!["--model".to_string(), "x".to_string()];
        assert_eq!(
            helm_argv("cursor-agent", "conv", &default_mode, &user),
            vec!["cursor-agent", "--resume", "conv", "--model", "x"]
        );
        let remote = normalize_permission_mode("remote_approve").unwrap();
        let argv = helm_argv("cursor-agent", "conv", &remote, &[]);
        assert!(!argv
            .iter()
            .any(|arg| arg == "--force" || arg == "--approve-mcps"));
    }

    fn identity_env(
        inherited: &[(&str, &str)],
        permission_mode: &str,
    ) -> std::collections::HashMap<String, String> {
        super::managed_identity_env(
            inherited
                .iter()
                .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec())),
            "session-123",
            "launch-456",
            permission_mode,
        )
        .into_iter()
        .map(|(key, value)| {
            (
                String::from_utf8(key).unwrap(),
                String::from_utf8(value).unwrap(),
            )
        })
        .collect()
    }

    #[test]
    fn cursor_child_carries_the_cross_provider_managed_session_contract() {
        // The skills, local health, and CLI that ask "which session am I in?"
        // read LONGHOUSE_MANAGED_SESSION_ID. Cursor Helm exported a private
        // name and answered nothing.
        let env = identity_env(&[("PATH", "/usr/bin")], "auto_approve");
        assert_eq!(
            env.get("LONGHOUSE_MANAGED_SESSION_ID").unwrap(),
            "session-123"
        );
        assert_eq!(env.get("LONGHOUSE_MANAGED_PROVIDER").unwrap(), "cursor");
        assert_eq!(env.get("LONGHOUSE_CURSOR_LAUNCH_ID").unwrap(), "launch-456");
        assert_eq!(env.get("LONGHOUSE_CURSOR_REGISTRATION_READY").unwrap(), "1");
        assert_eq!(env.get("LONGHOUSE_PERMISSION_HOOK_ENABLED").unwrap(), "0");
        assert_eq!(env.get("PATH").unwrap(), "/usr/bin");
        assert!(!env.contains_key("LONGHOUSE_SESSION_ID"));
    }

    #[test]
    fn cursor_child_never_inherits_another_session_identity() {
        // Launching Helm from inside another managed session must not leave a
        // second copy of any identity key in the exec environment.
        let inherited = [
            ("LONGHOUSE_SESSION_ID", "stale"),
            ("LONGHOUSE_MANAGED_SESSION_ID", "parent-session"),
            ("LONGHOUSE_MANAGED_PROVIDER", "claude"),
            ("LONGHOUSE_CURSOR_LAUNCH_ID", "parent-launch"),
            ("LONGHOUSE_CURSOR_REGISTRATION_READY", "1"),
            ("LONGHOUSE_PERMISSION_HOOK_ENABLED", "1"),
            ("LONGHOUSE_HOOK_TOKEN", "parent-token"),
            ("LONGHOUSE_COORDINATION_TOKEN", "parent-coordination"),
            ("LONGHOUSE_RUN_ID", "parent-run"),
            ("LONGHOUSE_CHANNEL_SESSION_ID", "parent-channel"),
            ("LONGHOUSE_PROVIDER_SESSION_ID", "parent-provider"),
            ("LONGHOUSE_CHANNEL_CWD", "/parent/cwd"),
        ];
        let pairs = super::managed_identity_env(
            inherited
                .iter()
                .map(|(key, value)| (key.as_bytes().to_vec(), value.as_bytes().to_vec())),
            "session-123",
            "launch-456",
            "remote_human",
        );
        for key in [
            "LONGHOUSE_MANAGED_SESSION_ID",
            "LONGHOUSE_MANAGED_PROVIDER",
            "LONGHOUSE_CURSOR_LAUNCH_ID",
            "LONGHOUSE_CURSOR_REGISTRATION_READY",
            "LONGHOUSE_PERMISSION_HOOK_ENABLED",
        ] {
            assert_eq!(
                pairs
                    .iter()
                    .filter(|(name, _)| name.as_slice() == key.as_bytes())
                    .count(),
                1,
                "{key} must appear exactly once"
            );
        }
        let env = identity_env(&inherited, "remote_human");
        assert_eq!(
            env.get("LONGHOUSE_MANAGED_SESSION_ID").unwrap(),
            "session-123"
        );
        assert_eq!(env.get("LONGHOUSE_MANAGED_PROVIDER").unwrap(), "cursor");
        assert_eq!(env.get("LONGHOUSE_PERMISSION_HOOK_ENABLED").unwrap(), "1");
        assert!(!env.contains_key("LONGHOUSE_HOOK_TOKEN"));
        assert!(!env.contains_key("LONGHOUSE_COORDINATION_TOKEN"));
        assert!(!env.contains_key("LONGHOUSE_SESSION_ID"));
        // `claude-channel serve` reads these when they are not passed
        // explicitly, so an inherited value speaks for another session.
        assert!(!env.contains_key("LONGHOUSE_RUN_ID"));
        assert!(!env.contains_key("LONGHOUSE_CHANNEL_SESSION_ID"));
        assert!(!env.contains_key("LONGHOUSE_PROVIDER_SESSION_ID"));
        assert!(!env.contains_key("LONGHOUSE_CHANNEL_CWD"));
    }

    use super::*;
    use std::os::fd::FromRawFd;

    #[test]
    fn a_cursor_agent_that_links_to_grok_build_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let grok = dir.path().join("agent-host-2.0.25-linux-x86_64");
        fs::write(&grok, "#!/bin/sh\n").unwrap();
        let linked = dir.path().join("cursor-agent");
        std::os::unix::fs::symlink(&grok, &linked).unwrap();
        let linked = linked.display().to_string();
        assert_eq!(
            grok_build_behind_cursor_bin(&linked),
            Some(grok.canonicalize().unwrap())
        );
        let refusal = refuse_grok_build_as_cursor(&linked)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("runs Grok Build"), "{refusal}");
        assert!(refusal.contains("--channel cursor"), "{refusal}");

        let cursor = dir.path().join("real").join("cursor-agent");
        fs::create_dir_all(cursor.parent().unwrap()).unwrap();
        fs::write(&cursor, "#!/bin/sh\n").unwrap();
        let cursor = cursor.display().to_string();
        assert_eq!(grok_build_behind_cursor_bin(&cursor), None);
        refuse_grok_build_as_cursor(&cursor).unwrap();
        assert_eq!(grok_build_behind_cursor_bin("/missing/cursor-agent"), None);
    }

    #[test]
    fn the_launch_prompt_counts_as_drawn_only_after_the_trust_dialog_and_a_quiet_moment() {
        let start = std::time::Instant::now();
        let quiet = start + LAUNCH_PROMPT_QUIET;
        let mut screen = LaunchScreen::default();
        assert!(!screen.prompt_drawn(quiet), "nothing drawn yet");
        screen.observe(
            b"\x1b[1m Cursor Agent \x1b[0m [a] Trust this workspace [q] Quit",
            start,
        );
        assert!(
            !screen.prompt_drawn(quiet),
            "keys typed now would answer the trust dialog"
        );
        screen.observe(
            b"\x1b[2J Cursor Agent v2026 \x1b[7mP\x1b[27mlan, search",
            start,
        );
        assert!(!screen.prompt_drawn(start), "still drawing");
        assert!(screen.prompt_drawn(quiet));

        let mut trusted = LaunchScreen::default();
        trusted.observe(b"Cursor Agent v2026", start);
        assert!(
            trusted.prompt_drawn(quiet),
            "an already trusted folder shows no dialog"
        );
    }

    #[test]
    fn a_phase_left_by_a_crashed_launch_does_not_block_the_next_launchs_idle_seed() {
        let temp = tempfile::tempdir().unwrap();
        write_json(
            &temp.path().join("sid.phase.json"),
            &json!({"session_id":"sid","conversation_id":"conv","launch_id":"crashed","phase":"active"}),
        )
        .unwrap();
        assert!(phase(temp.path(), "sid", "conv", "launch").is_none());
        clear_stale_phase(temp.path(), "sid", "launch");
        assert!(seed_launch_idle(temp.path(), "sid", "conv", "launch").unwrap());
        assert_eq!(
            phase(temp.path(), "sid", "conv", "launch").unwrap()["phase"],
            "idle"
        );
        // This launch's own phase stays.
        clear_stale_phase(temp.path(), "sid", "launch");
        assert!(phase(temp.path(), "sid", "conv", "launch").is_some());
        // Unreadable leftovers go too.
        fs::write(temp.path().join("sid.phase.json"), b"{torn").unwrap();
        clear_stale_phase(temp.path(), "sid", "launch");
        assert!(!temp.path().join("sid.phase.json").exists());
    }

    #[test]
    fn the_launch_seeds_an_idle_phase_the_send_gate_accepts_but_never_replaces_a_hooks_phase() {
        let temp = tempfile::tempdir().unwrap();
        assert!(seed_launch_idle(temp.path(), "sid", "conv", "launch").unwrap());
        let seeded =
            phase(temp.path(), "sid", "conv", "launch").expect("send gate reads the seeded phase");
        assert_eq!(seeded["phase"], "idle");
        assert!(!seed_launch_idle(temp.path(), "sid", "conv", "launch").unwrap());

        let hooked = tempfile::tempdir().unwrap();
        write_json(
            &hooked.path().join("sid.phase.json"),
            &json!({"session_id":"sid","conversation_id":"conv","launch_id":"launch","phase":"active"}),
        )
        .unwrap();
        assert!(!seed_launch_idle(hooked.path(), "sid", "conv", "launch").unwrap());
        assert_eq!(
            phase(hooked.path(), "sid", "conv", "launch").unwrap()["phase"],
            "active"
        );
        assert_eq!(
            fs::read_dir(hooked.path()).unwrap().count(),
            1,
            "no seed file left behind"
        );
    }
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[cfg(unix)]
    #[test]
    fn create_cursor_chat_reaps_helper_after_uuid_without_waiting_for_exit() {
        let root = tempfile::tempdir().unwrap();
        let script = root.path().join("cursor-agent");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '11111111-1111-4111-8111-111111111111'\nsleep 30\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();

        let started = std::time::Instant::now();
        let conversation = create_cursor_chat(script.to_str().unwrap(), root.path()).unwrap();

        assert_eq!(conversation, "11111111-1111-4111-8111-111111111111");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    fn serve_request(
        dir: &Path,
        master: RawFd,
        child: libc::pid_t,
        request: Value,
    ) -> (Value, Arc<AtomicBool>, Arc<AtomicBool>) {
        let (mut client, server) = UnixStream::pair().unwrap();
        // Write from another thread: a macOS socketpair buffers about 8 KiB, so
        // a larger request written before serve starts reading would block
        // this thread forever (Linux buffers more, which hid it in CI).
        let mut request_writer = client.try_clone().unwrap();
        let request_bytes = format!("{request}\n").into_bytes();
        let writer_thread = thread::spawn(move || request_writer.write_all(&request_bytes));
        let stop = Arc::new(AtomicBool::new(false));
        let requested_session_end = Arc::new(AtomicBool::new(false));
        serve(
            server,
            &PtyWriter::new(master),
            child,
            &stop,
            &requested_session_end,
            dir,
            "session-id",
            "conversation-id",
            "launch-id",
            None,
        );
        writer_thread.join().unwrap().unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        (
            serde_json::from_str(response.trim()).unwrap(),
            stop,
            requested_session_end,
        )
    }

    fn observed_claim(dir: &Path, policy: Option<&str>) -> String {
        let session_id = Uuid::new_v4().to_string();
        let mut claim = json!({
            "schema_version": 2,
            "provider": "cursor",
            "status": "observed",
            "session_id": session_id,
            "conversation_uuid": Uuid::new_v4().to_string(),
            "hook_observed_at": Utc::now().to_rfc3339(),
        });
        if let Some(policy) = policy {
            claim["permission_policy"] = json!(policy);
        }
        write_json(&claim_path(dir, &session_id), &claim).unwrap();
        session_id
    }

    #[test]
    fn launch_reservation_lives_until_owner_artifacts_drop() {
        let root = tempfile::tempdir().unwrap();
        let reservation =
            LaunchReservation::create(root.path(), "session-id", "launch-id").unwrap();
        let path = root.path().join("launch-reservations/session-id.json");
        assert!(path.is_file());
        drop(reservation);
        assert!(!path.exists());
    }

    #[test]
    fn terminal_event_carries_the_registered_run_identity() {
        let root = tempfile::tempdir().unwrap();
        let config = LaunchConfig {
            cwd: PathBuf::new(),
            project: None,
            name: None,
            url: None,
            token: None,
            resume_session: None,
            cursor_bin: None,
            config_dir: Some(root.path().to_path_buf()),
            permission_mode: None,
            verbose: false,
            open: false,
            cursor_args: vec![],
        };

        enqueue_terminal_event(&config, "session-1", Some("run-1"), 137, true);

        let event_path = fs::read_dir(root.path().join("agent/runtime-events-outbox"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let event: Value = serde_json::from_slice(&fs::read(event_path).unwrap()).unwrap();
        assert_eq!(event["run_id"], "run-1");
        assert_eq!(event["dedupe_key"], "cursor-helm-terminal:session-1:run-1");
        assert_eq!(event["payload"]["terminal_state"], "session_ended");
        assert_eq!(event["payload"]["terminal_reason"], "remote_terminate");
    }

    #[test]
    fn mcp_config_scopes_coordination_authority_to_the_server() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let cursor_dir = root.path().join(".cursor");
        fs::create_dir(&cursor_dir).unwrap();
        let path = cursor_dir.join("mcp.json");
        let original = br#"{"mcpServers":{"existing":{"command":"existing"}}}"#;
        fs::write(&path, original).unwrap();

        let config = write_cursor_mcp_config(
            &root.path().join("state"),
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let payload: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let server = &payload["mcpServers"]["longhouse-coordination"];
        assert_eq!(
            server["command"],
            std::env::current_exe().unwrap().display().to_string()
        );
        assert_eq!(server["args"], json!(["cursor-helm", "coordination-mcp"]));
        assert!(server.get("env").is_none());
        assert!(payload["mcpServers"]["existing"].is_object());

        drop(config);
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[test]
    fn concurrent_mcp_configs_do_not_remove_live_authority_or_leave_tokens() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let first = write_cursor_mcp_config(
            &root.path().join("state"),
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let second = write_cursor_mcp_config(
            &root.path().join("state"),
            root.path(),
            "22222222-2222-4222-8222-222222222222",
        )
        .unwrap();
        let path = root.path().join(".cursor/mcp.json");

        drop(first);
        let while_second_is_live = fs::read_to_string(&path)
            .expect("the second session must retain its MCP configuration");
        assert!(while_second_is_live.contains("coordination-mcp"));
        assert!(!while_second_is_live.contains("first-session-secret"));
        assert!(!while_second_is_live.contains("second-session-secret"));

        drop(second);
        assert!(
            !path.exists(),
            "the injected config must be removed after both sessions exit"
        );
    }

    #[test]
    fn project_hooks_restore_original_configuration_after_last_owner() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let state_root = root.path().join("state");
        let hooks = root.path().join(".cursor/hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let original = br#"{"version":1,"hooks":{"sessionStart":[{"command":"user-hook"}]}}"#;
        fs::write(&hooks, original).unwrap();

        let configured = configure_cursor_project_hooks(
            &state_root,
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let injected = fs::read_to_string(&hooks).unwrap();
        assert!(injected.contains("cursor-lifecycle-hook"));

        drop(configured);
        assert_eq!(fs::read(&hooks).unwrap(), original);
    }

    #[test]
    fn concurrent_project_hooks_keep_injection_until_last_owner() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let state_root = root.path().join("state");
        let hooks = root.path().join(".cursor/hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let original = br#"{"version":1,"hooks":{}}"#;
        fs::write(&hooks, original).unwrap();

        let first = configure_cursor_project_hooks(
            &state_root,
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let second = configure_cursor_project_hooks(
            &state_root,
            root.path(),
            "22222222-2222-4222-8222-222222222222",
        )
        .unwrap();

        drop(first);
        assert!(fs::read_to_string(&hooks)
            .unwrap()
            .contains("cursor-lifecycle-hook"));
        drop(second);
        assert_eq!(fs::read(&hooks).unwrap(), original);
    }

    #[test]
    fn project_hooks_do_not_retain_longhouse_entries_after_lost_state() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let root = tempfile::tempdir().unwrap();
        let state_root = root.path().join("state");
        let hooks = root.path().join(".cursor/hooks.json");
        fs::create_dir_all(hooks.parent().unwrap()).unwrap();
        let original = br#"{"version":1,"hooks":{"sessionStart":[{"command":"user-hook"}]}}"#;
        fs::write(&hooks, original).unwrap();

        let first = configure_cursor_project_hooks(
            &state_root,
            root.path(),
            "11111111-1111-4111-8111-111111111111",
        )
        .unwrap();
        let state_path = first.state_path.clone();
        std::mem::forget(first);
        fs::write(&state_path, b"{\n").unwrap();

        let second = configure_cursor_project_hooks(
            &state_root,
            root.path(),
            "22222222-2222-4222-8222-222222222222",
        )
        .unwrap();
        drop(second);

        let restored = fs::read_to_string(&hooks).unwrap();
        assert!(restored.contains("user-hook"));
        assert!(!restored.contains("cursor-lifecycle-hook"));
        assert!(!restored.contains("cursor-permission-hook"));
    }

    #[test]
    fn resumed_session_requests_fresh_coordination_authority() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 4096];
            let count = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..count]);
            assert!(request.starts_with(
                "POST /api/agents/sessions/11111111-1111-4111-8111-111111111111/coordination-token"
            ));
            assert!(request
                .to_ascii_lowercase()
                .contains("x-agents-token: device-token"));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 39\r\n\r\n{\"coordination_token\":\"resumed-secret\"}",
                )
                .unwrap();
        });
        let config = LaunchConfig {
            cwd: PathBuf::new(),
            project: None,
            name: None,
            url: Some(format!("http://{address}")),
            token: Some("device-token".into()),
            resume_session: Some("11111111-1111-4111-8111-111111111111".into()),
            cursor_bin: None,
            config_dir: None,
            permission_mode: None,
            verbose: false,
            open: false,
            cursor_args: vec![],
        };

        assert_eq!(
            coordination_token(&config, None, "11111111-1111-4111-8111-111111111111").unwrap(),
            Some("resumed-secret".to_string())
        );
        server.join().unwrap();
    }

    /// A new Cursor launch used to abort when the Runtime Host issued no
    /// authority. It must now report the absence instead, so the session can
    /// start while coordination fails closed.
    #[test]
    fn new_launch_without_registration_has_no_coordination_authority() {
        let config = LaunchConfig {
            cwd: PathBuf::new(),
            project: None,
            name: None,
            url: None,
            token: None,
            resume_session: None,
            cursor_bin: None,
            config_dir: None,
            permission_mode: None,
            verbose: false,
            open: false,
            cursor_args: vec![],
        };
        assert_eq!(
            coordination_token(&config, None, "11111111-1111-4111-8111-111111111111").unwrap(),
            None
        );
    }

    #[test]
    fn resume_retains_recorded_policy_and_rejects_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let session_id = observed_claim(root.path(), Some("remote_human"));
        let claim = read_claim(root.path(), &session_id, None, None, None).unwrap();
        assert_eq!(claim.permission_mode, "remote_human");
        assert!(read_claim(root.path(), &session_id, Some("auto_approve"), None, None).is_err());
        assert!(read_claim(root.path(), &session_id, Some("remote_approve"), None, None).is_ok());
    }

    #[test]
    fn explicit_bypass_matches_auto_approve_and_rejects_provider_local_resume() {
        let root = tempfile::tempdir().unwrap();
        let automatic = observed_claim(root.path(), Some("auto_approve"));
        assert!(read_claim(root.path(), &automatic, Some("bypass"), None, None).is_ok());
        let local = observed_claim(root.path(), Some("provider_local"));
        assert!(read_claim(root.path(), &local, Some("bypass"), None, None).is_err());
    }

    #[test]
    fn legacy_resume_defaults_to_provider_local() {
        let root = tempfile::tempdir().unwrap();
        let session_id = observed_claim(root.path(), None);
        assert_eq!(
            read_claim(root.path(), &session_id, None, None, None)
                .unwrap()
                .permission_mode,
            "provider_local"
        );
    }

    #[test]
    fn failed_resume_restores_observed_claim_and_new_launch_removes_pending() {
        let root = tempfile::tempdir().unwrap();
        let session_id = observed_claim(root.path(), Some("provider_local"));
        let original = fs::read(claim_path(root.path(), &session_id)).unwrap();
        write_pending_claim(
            root.path(),
            &session_id,
            &Uuid::new_v4().to_string(),
            "resume-launch",
            "provider_local",
            None,
            root.path(),
            "/bin/cursor-agent",
        )
        .unwrap();
        rollback_pending_claim(root.path(), &session_id, "resume-launch");
        assert_eq!(
            fs::read(claim_path(root.path(), &session_id)).unwrap(),
            original
        );

        let new_session = Uuid::new_v4().to_string();
        write_pending_claim(
            root.path(),
            &new_session,
            &Uuid::new_v4().to_string(),
            "new-launch",
            "auto_approve",
            None,
            root.path(),
            "/bin/cursor-agent",
        )
        .unwrap();
        rollback_pending_claim(root.path(), &new_session, "new-launch");
        assert!(!claim_path(root.path(), &new_session).exists());
    }

    #[test]
    fn socket_rejects_malformed_and_stale_send_then_relays_idle_send() {
        let root = tempfile::tempdir().unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let (mut client, server) = UnixStream::pair().unwrap();
        client.write_all(b"not-json\n").unwrap();
        let stop = AtomicBool::new(false);
        let requested_session_end = AtomicBool::new(false);
        serve(
            server,
            &PtyWriter::new(pipe[1]),
            -1,
            &stop,
            &requested_session_end,
            root.path(),
            "session-id",
            "conversation-id",
            "launch-id",
            None,
        );
        let mut malformed = String::new();
        client.read_to_string(&mut malformed).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(malformed.trim()).unwrap()["error"]["code"],
            "bad_request"
        );

        let (stale, _, _) = serve_request(
            root.path(),
            pipe[1],
            -1,
            json!({"kind":"send","text":"hello"}),
        );
        // A busy Cursor holds the send for the turn boundary, never fails it.
        assert_eq!(stale["error"]["code"], "turn_active");
        write_json(
            &root.path().join("session-id.phase.json"),
            &json!({"session_id":"session-id","conversation_id":"conversation-id","launch_id":"launch-id","phase":"idle"}),
        )
        .unwrap();
        let (sent, _, _) = serve_request(
            root.path(),
            pipe[1],
            -1,
            json!({"kind":"send","text":"hello"}),
        );
        assert_eq!(sent["ok"], true);
        unsafe { libc::close(pipe[1]) };
        let mut reader = unsafe { fs::File::from_raw_fd(pipe[0]) };
        let mut relayed = Vec::new();
        reader.read_to_end(&mut relayed).unwrap();
        assert_eq!(relayed, b"hello\x1b\r");
    }

    /// Text the app sends while someone is typing in Cursor's terminal would
    /// join their unsent draft and go out as one prompt; it waits instead.
    #[test]
    fn a_send_waits_while_someone_is_typing_in_the_terminal() {
        let root = tempfile::tempdir().unwrap();
        write_json(
            &root.path().join("session-id.phase.json"),
            &json!({"session_id":"session-id","conversation_id":"conversation-id","launch_id":"launch-id","phase":"idle"}),
        )
        .unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let writer = PtyWriter::new(pipe[1]);
        writer.note_local_input_at(b"half a thou", std::time::Instant::now());
        let (mut client, server) = UnixStream::pair().unwrap();
        client
            .write_all(format!("{}\n", json!({"kind":"send","text":"hello"})).as_bytes())
            .unwrap();
        serve(
            server,
            &writer,
            -1,
            &Arc::new(AtomicBool::new(false)),
            &Arc::new(AtomicBool::new(false)),
            root.path(),
            "session-id",
            "conversation-id",
            "launch-id",
            None,
        );
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        let reply: Value = serde_json::from_str(response.trim()).unwrap();
        assert_eq!(reply["error"]["code"], "input_not_claimed");
        unsafe { libc::close(pipe[1]) };
        let mut relayed = Vec::new();
        unsafe { fs::File::from_raw_fd(pipe[0]) }
            .read_to_end(&mut relayed)
            .unwrap();
        assert!(
            relayed.is_empty(),
            "nothing may reach the terminal: {relayed:?}"
        );
    }

    #[test]
    fn partial_prompt_write_is_indeterminate_not_retryable() {
        let root = tempfile::tempdir().unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        let mut reader = unsafe { fs::File::from_raw_fd(pipe[0]) };
        let writer = unsafe { fs::File::from_raw_fd(pipe[1]) };
        assert_eq!(
            unsafe { libc::fcntl(pipe[1], libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let filler = [b'a'; 1024];
        while unsafe { libc::write(pipe[1], filler.as_ptr().cast(), filler.len()) } > 0 {}
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let mut drain = [0; 4096];
        reader.read_exact(&mut drain).unwrap();
        write_json(
            &root.path().join("session-id.phase.json"),
            &json!({"session_id":"session-id","conversation_id":"conversation-id","launch_id":"launch-id","phase":"idle"}),
        ).unwrap();
        let text = "x".repeat(8192);
        let (reply, _, _) =
            serve_request(root.path(), pipe[1], -1, json!({"kind":"send","text":text}));
        drop(writer);
        let mut received = Vec::new();
        reader.read_to_end(&mut received).unwrap();
        let injected = received.iter().filter(|&&byte| byte == b'x').count();
        assert!(
            (1..text.len()).contains(&injected),
            "the pipe must contain a partial prompt"
        );
        assert_eq!(reply["error"]["code"], "command_indeterminate");
    }

    #[test]
    fn socket_interrupt_checks_generation_and_terminate_kills_child() {
        let root = tempfile::tempdir().unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        write_json(
            &root.path().join("session-id.phase.json"),
            &json!({"session_id":"session-id","conversation_id":"conversation-id","launch_id":"launch-id","phase":"active","generation_id":"turn-1"}),
        )
        .unwrap();
        let (mismatch, _, _) = serve_request(
            root.path(),
            pipe[1],
            -1,
            json!({"kind":"interrupt","generation_id":"other"}),
        );
        assert_eq!(mismatch["error"]["code"], "provider_generation_mismatch");
        let (interrupted, _, _) = serve_request(
            root.path(),
            pipe[1],
            -1,
            json!({"kind":"interrupt","generation_id":"turn-1"}),
        );
        assert_eq!(interrupted["ok"], true);
        unsafe { libc::close(pipe[1]) };
        let mut reader = unsafe { fs::File::from_raw_fd(pipe[0]) };
        let mut relayed = Vec::new();
        reader.read_to_end(&mut relayed).unwrap();
        assert_eq!(relayed, b"\x03");

        let mut steer_pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(steer_pipe.as_mut_ptr()) }, 0);
        let (steer_mismatch, _, _) = serve_request(
            root.path(),
            steer_pipe[1],
            -1,
            json!({"kind":"steer","text":"change course","generation_id":"other"}),
        );
        assert_eq!(steer_mismatch["error"]["code"], "turn_ended");
        let (steered, _, _) = serve_request(
            root.path(),
            steer_pipe[1],
            -1,
            json!({"kind":"steer","text":"change course","generation_id":"turn-1"}),
        );
        assert_eq!(steered["ok"], true);
        unsafe { libc::close(steer_pipe[1]) };
        let mut reader = unsafe { fs::File::from_raw_fd(steer_pipe[0]) };
        let mut relayed = Vec::new();
        reader.read_to_end(&mut relayed).unwrap();
        // Queue then steer: no ESC, which would clear Cursor's follow-up queue.
        assert_eq!(relayed, b"change course\r\r");

        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            unsafe { libc::pause() };
            unsafe { libc::_exit(0) };
        }
        let (terminated, stop, requested_session_end) =
            serve_request(root.path(), -1, child, json!({"kind":"terminate"}));
        assert_eq!(terminated["ok"], true);
        assert!(stop.load(Ordering::Relaxed));
        assert!(requested_session_end.load(Ordering::Relaxed));
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
    }

    #[test]
    fn launch_lock_resize_and_terminal_restoration_are_real_os_contracts() {
        let root = tempfile::tempdir().unwrap();
        let lock_path = root.path().join("launch.lock");
        let first = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let second = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        fs2_lock(&first).unwrap();
        assert!(fs2_lock(&second).is_err());

        let mut source_master = 0;
        let mut source_slave = 0;
        let mut target_master = 0;
        let mut target_slave = 0;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut source_master,
                    &mut source_slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut target_master,
                    &mut target_slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let expected = libc::winsize {
            ws_row: 41,
            ws_col: 133,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe { libc::ioctl(source_slave, libc::TIOCSWINSZ, &expected) },
            0
        );
        assert!(pty_relay::copy_winsize(source_slave, target_slave));
        let actual = pty_relay::terminal_winsize(target_slave);
        assert_eq!((actual.ws_row, actual.ws_col), (41, 133));

        let mut before: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(target_slave, &mut before) }, 0);
        let guard = pty_relay::raw_mode(target_slave).unwrap();
        drop(guard);
        let mut after: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(target_slave, &mut after) }, 0);
        assert_eq!(before.c_iflag, after.c_iflag);
        assert_eq!(before.c_oflag, after.c_oflag);
        assert_eq!(before.c_cflag, after.c_cflag);
        let user_mode_flags = libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG;
        assert_eq!(
            before.c_lflag & user_mode_flags,
            after.c_lflag & user_mode_flags
        );
        for fd in [source_master, source_slave, target_master, target_slave] {
            unsafe { libc::close(fd) };
        }
    }
}
