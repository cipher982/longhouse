//! Host-wide pooled subprocess runner for `longhouse-normalizer`.
//!
//! Architectural invariants:
//! - Host-wide infrastructure meant to live inside [`crate::context::HostContext`]
//!   and be shared safely across tenants in one process.
//! - **Lazy initialization:** [`NormalizerPool::new`] spawns zero child processes.
//!   Workers are spawned on demand on the first request, so dormant hosts and
//!   tenants pay zero child processes and zero memory.
//! - **Bounded concurrency:** in-flight requests are bounded by a
//!   [`tokio::sync::Semaphore`] (`max_workers`). Background rebuilds, which can
//!   hold a worker for minutes, never take the last one, so a live message does
//!   not wait behind them.
//! - **Exact wire protocol:** speaks the newline-delimited JSON protocol of
//!   `engine/src/normalize/rebuild.rs:serve_normalize_worker`:
//!   - Request: one compact JSON object per line on `stdin`.
//!   - Response:
//!     - For a parseable `EpochRequest`: an opening line (`"begin": true`,
//!       `"revision"`, optional `"generation"`), zero or more envelope lines
//!       (`{"envelope": ...}`), and a closing line (`"done": true`, `"revision"`,
//!       optional `"generation"`, `"envelope_count"` + `"elapsed_us"` or `"error"`).
//!     - For an unparseable request / `{}` revision probe: a single closing line
//!       with `"done": true`, `"revision"`, and `"error"`.
//!   - Assembled response matches `server/zerg/services/render_shadow.py:NormalizerWorker.rebuild`:
//!     closing trailer fields (with opening `"revision"` / `"generation"` fallback)
//!     plus `"envelopes": [...]`.
//! - **Crash/timeout/OOM isolation:** response reading is strictly bounded by
//!   `max_response_bytes`. On timeout, EOF, malformed output, oversized output,
//!   or future cancellation, the child process is killed (`SIGKILL`), reaped to
//!   prevent zombies, and discarded so the next request spawns a fresh worker.


use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Semaphore;

use crate::env_config::{env_nonempty, env_parse, env_parse_or};

pub const DEFAULT_NORMALIZER_BIN: &str = "/usr/local/bin/longhouse-normalizer";
pub const DEFAULT_MAX_WORKERS: usize = 2;
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct NormalizerPoolConfig {
    pub binary_path: Option<PathBuf>,
    pub max_workers: usize,
    pub request_timeout: Duration,
    pub max_response_bytes: usize,
}

impl Default for NormalizerPoolConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            max_workers: DEFAULT_MAX_WORKERS,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

impl NormalizerPoolConfig {
    /// Resolve normalizer pool configuration once at process startup.
    ///
    /// Binary resolution order:
    /// 1. `LONGHOUSE_NORMALIZER_BIN` (if set and non-empty; must be executable,
    ///    otherwise resolves to `None` rather than silently falling back).
    /// 2. Sibling `longhouse-normalizer` beside `std::env::current_exe()`.
    /// 3. `/usr/local/bin/longhouse-normalizer`.
    pub fn from_env() -> Self {
        let binary_path = resolve_binary_from_env();
        let max_workers =
            env_parse_or("LONGHOUSE_NORMALIZER_MAX_WORKERS", DEFAULT_MAX_WORKERS).max(1);
        let request_timeout = env_parse::<f64>("LONGHOUSE_NORMALIZER_TIMEOUT_SECS")
            .filter(|secs| secs.is_finite() && *secs > 0.0)
            .map(Duration::from_secs_f64)
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        let max_response_bytes = env_parse::<usize>("LONGHOUSE_NORMALIZER_MAX_RESPONSE_BYTES")
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_RESPONSE_BYTES);
        Self {
            binary_path,
            max_workers,
            request_timeout,
            max_response_bytes,
        }
    }
}

fn resolve_binary_from_env() -> Option<PathBuf> {
    if let Some(trimmed) = env_nonempty("LONGHOUSE_NORMALIZER_BIN") {
        let candidate = PathBuf::from(trimmed);
        return is_executable_file(&candidate).then_some(candidate);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(sibling) = exe.parent().map(|dir| dir.join("longhouse-normalizer")) {
            if is_executable_file(&sibling) {
                return Some(sibling);
            }
        }
    }
    let default_path = PathBuf::from(DEFAULT_NORMALIZER_BIN);
    is_executable_file(&default_path).then_some(default_path)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
            // SAFETY: `c_path` is a valid NUL-terminated path string.
            return unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 };
        }
        (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NormalizerError {
    Unavailable(String),
    Timeout,
    WorkerFailed(String),
    Protocol(String),
}

impl fmt::Display for NormalizerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(msg) => write!(f, "normalizer unavailable: {msg}"),
            Self::Timeout => write!(f, "normalizer request timed out"),
            Self::WorkerFailed(msg) => write!(f, "normalizer worker failed: {msg}"),
            Self::Protocol(msg) => write!(f, "normalizer protocol error: {msg}"),
        }
    }
}

impl std::error::Error for NormalizerError {}

struct WorkerProcess {
    child: Child,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    reaped: bool,
}

impl WorkerProcess {
    fn spawn(binary: &Path) -> Result<Self, NormalizerError> {
        let mut child = None;
        let mut last_err = None;
        for attempt in 0..5 {
            match Command::new(binary)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
            {
                Ok(c) => {
                    child = Some(c);
                    break;
                }
                Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 4 => {
                    std::thread::sleep(Duration::from_millis(5 * (attempt as u64 + 1)));
                    last_err = Some(err);
                }
                Err(err) => {
                    last_err = Some(err);
                    break;
                }
            }
        }
        let mut child = child.ok_or_else(|| {
            let err = last_err.expect("spawn failed without io::Error");
            match err.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                    NormalizerError::Unavailable(format!(
                        "cannot execute normalizer binary {}: {err}",
                        binary.display()
                    ))
                }
                _ => NormalizerError::WorkerFailed(format!(
                    "failed to spawn normalizer {}: {err}",
                    binary.display()
                )),
            }
        })?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| {
            NormalizerError::WorkerFailed("normalizer child stdin pipe unavailable".to_string())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            NormalizerError::WorkerFailed("normalizer child stdout pipe unavailable".to_string())
        })?;
        Ok(Self {
            child,
            pid,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            reaped: false,
        })
    }

    /// Check whether an idle worker is still alive. If it has already exited,
    /// `try_wait()` reaps it immediately and marks `self.reaped = true`.
    fn is_alive(&mut self) -> bool {
        if self.reaped {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.reaped = true;
                false
            }
        }
    }

    async fn execute(
        &mut self,
        request_line: &[u8],
        max_response_bytes: usize,
    ) -> Result<(Value, Option<String>), NormalizerError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| {
            NormalizerError::WorkerFailed("normalizer worker stdin is closed".to_string())
        })?;
        stdin.write_all(request_line).await.map_err(|err| {
            NormalizerError::WorkerFailed(format!("writing to normalizer stdin failed: {err}"))
        })?;
        stdin.flush().await.map_err(|err| {
            NormalizerError::WorkerFailed(format!("flushing normalizer stdin failed: {err}"))
        })?;

        let mut remaining_budget = max_response_bytes;
        let mut line_buf = Vec::new();

        let got_first =
            read_bounded_line(&mut self.stdout, &mut line_buf, &mut remaining_budget).await?;
        if !got_first {
            return Err(NormalizerError::WorkerFailed(
                "normalizer exited without answering".to_string(),
            ));
        }

        let first_obj = parse_json_object(&line_buf)?;
        let mut revision = first_obj
            .get("revision")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut generation = first_obj
            .get("generation")
            .filter(|v| !v.is_null())
            .cloned();

        let mut envelopes: Vec<Value> = Vec::new();
        let mut trailer: Map<String, Value>;

        if first_obj.get("done").and_then(Value::as_bool) == Some(true) {
            trailer = first_obj;
        } else if first_obj.get("begin").and_then(Value::as_bool) == Some(true) {
            loop {
                let got_next =
                    read_bounded_line(&mut self.stdout, &mut line_buf, &mut remaining_budget)
                        .await?;
                if !got_next {
                    return Err(NormalizerError::WorkerFailed(
                        "normalizer exited before sending closing done frame".to_string(),
                    ));
                }
                let mut obj = parse_json_object(&line_buf)?;
                if obj.get("done").and_then(Value::as_bool) == Some(true) {
                    if let Some(rev) = obj.get("revision").and_then(Value::as_str) {
                        revision = Some(rev.to_string());
                    }
                    if let Some(gen) = obj.get("generation").filter(|v| !v.is_null()) {
                        generation = Some(gen.clone());
                    }
                    trailer = obj;
                    break;
                }
                let Some(envelope) = obj.remove("envelope") else {
                    return Err(NormalizerError::Protocol(
                        "normalizer response frame missing both 'done: true' and 'envelope'"
                            .to_string(),
                    ));
                };
                envelopes.push(envelope);
            }
        } else {
            return Err(NormalizerError::Protocol(
                "normalizer opening frame missing 'begin: true' or 'done: true'".to_string(),
            ));
        }

        if let Some(rev) = revision.as_ref() {
            trailer
                .entry("revision".to_string())
                .or_insert_with(|| Value::String(rev.clone()));
        }
        if let Some(gen) = generation {
            trailer.entry("generation".to_string()).or_insert(gen);
        }
        trailer.insert("envelopes".to_string(), Value::Array(envelopes));

        Ok((Value::Object(trailer), revision))
    }

    async fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        self.stdin.take();
        let _ = self.child.start_kill();
        match tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await {
            Ok(_) => {
                self.reaped = true;
            }
            Err(_) => {
                if matches!(self.child.try_wait(), Ok(Some(_)) | Err(_)) {
                    self.reaped = true;
                }
            }
        }
    }

    fn kill_and_reap_sync(&mut self) {
        if self.reaped {
            return;
        }
        self.stdin.take();
        let _ = self.child.start_kill();
        // Poll briefly so SIGKILL'd children are reaped promptly even during
        // synchronous Drop or runtime shutdown, preventing zombie processes.
        for attempt in 0..50 {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.reaped = true;
                    return;
                }
                Ok(None) => {
                    if attempt < 5 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        self.kill_and_reap_sync();
    }
}

/// Read one `\n`-terminated line from `reader` without allowing total response
/// bytes to exceed `remaining_budget`.
///
/// Returns `Ok(true)` when a complete `\n`-terminated line was read into `buf`,
/// `Ok(false)` on clean EOF at a line boundary, `Err(WorkerFailed)` on mid-line
/// EOF or read error, and `Err(Protocol)` when `remaining_budget` is exceeded.
async fn read_bounded_line(
    reader: &mut BufReader<ChildStdout>,
    buf: &mut Vec<u8>,
    remaining_budget: &mut usize,
) -> Result<bool, NormalizerError> {
    buf.clear();
    loop {
        let chunk = reader.fill_buf().await.map_err(|err| {
            NormalizerError::WorkerFailed(format!("reading from normalizer stdout failed: {err}"))
        })?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(false);
            }
            return Err(NormalizerError::WorkerFailed(
                "normalizer exited mid-line before completing response".to_string(),
            ));
        }
        if let Some(newline_pos) = chunk.iter().position(|&b| b == b'\n') {
            let take = newline_pos + 1;
            if take > *remaining_budget {
                return Err(NormalizerError::Protocol(
                    "normalizer response exceeded max_response_bytes".to_string(),
                ));
            }
            *remaining_budget -= take;
            buf.extend_from_slice(&chunk[..take]);
            reader.consume(take);
            return Ok(true);
        }
        let take = chunk.len();
        if take > *remaining_budget {
            return Err(NormalizerError::Protocol(
                "normalizer response exceeded max_response_bytes".to_string(),
            ));
        }
        *remaining_budget -= take;
        buf.extend_from_slice(chunk);
        reader.consume(take);
    }
}

fn parse_json_object(line: &[u8]) -> Result<Map<String, Value>, NormalizerError> {
    let parsed: Value = serde_json::from_slice(line)
        .map_err(|err| NormalizerError::Protocol(format!("malformed normalizer JSON: {err}")))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err(NormalizerError::Protocol(
            "normalizer response line was not a JSON object".to_string(),
        )),
    }
}

fn validate_epoch_request(request: &Value) -> Result<(), NormalizerError> {
    let Some(obj) = request.as_object() else {
        return Err(NormalizerError::Protocol(
            "normalize request must be a JSON object".to_string(),
        ));
    };
    for field in [
        "provider",
        "session_id",
        "source_epoch",
        "epoch_opened_at",
        "range_kind",
    ] {
        if !obj.get(field).is_some_and(Value::is_string) {
            return Err(NormalizerError::Protocol(format!(
                "normalize request missing required string field '{field}'"
            )));
        }
    }
    if !obj.get("envelopes").is_some_and(Value::is_array) {
        return Err(NormalizerError::Protocol(
            "normalize request missing required array field 'envelopes'".to_string(),
        ));
    }
    if let Some(spool) = obj.get("spool") {
        if !spool.is_null() && !spool.is_string() {
            return Err(NormalizerError::Protocol(
                "normalize request field 'spool' must be a string or null".to_string(),
            ));
        }
    }
    if let Some(media) = obj.get("media") {
        if !media.is_null() && !media.is_object() {
            return Err(NormalizerError::Protocol(
                "normalize request field 'media' must be an object or null".to_string(),
            ));
        }
    }
    Ok(())
}

/// Ensures an active child PID is always removed from `active_pids` before its
/// [`WorkerProcess`] is reaped or returned to the idle pool, preventing any
/// possibility of PID-reuse signaling races during [`NormalizerPool::shutdown`].
struct ActivePidGuard {
    pid: Option<u32>,
    active_pids: Arc<Mutex<HashSet<u32>>>,
}

impl ActivePidGuard {
    fn unregister(&mut self) {
        if let Some(pid) = self.pid.take() {
            let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&pid);
        }
    }
}

impl Drop for ActivePidGuard {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// Host-wide bounded pool of lazy `longhouse-normalizer` child processes.
pub struct NormalizerPool {
    config: NormalizerPoolConfig,
    semaphore: Arc<Semaphore>,
    background: Semaphore,
    idle_workers: Mutex<Vec<WorkerProcess>>,
    active_pids: Arc<Mutex<HashSet<u32>>>,
    shutting_down: AtomicBool,
    spawn_count: AtomicU64,
    cached_revision: Mutex<Option<String>>,
}

impl fmt::Debug for NormalizerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let idle = self
            .idle_workers
            .lock()
            .map(|g| g.len())
            .unwrap_or_default();
        let active = self.active_pids.lock().map(|g| g.len()).unwrap_or_default();
        f.debug_struct("NormalizerPool")
            .field("config", &self.config)
            .field("available", &self.is_available())
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
            .field("spawn_count", &self.spawn_count.load(Ordering::Relaxed))
            .field("idle_workers", &idle)
            .field("active_workers", &active)
            .finish()
    }
}

impl NormalizerPool {
    /// Construct a new pool without spawning any child processes.
    pub fn new(mut config: NormalizerPoolConfig) -> Self {
        config.max_workers = config.max_workers.max(1);
        config.max_response_bytes = config.max_response_bytes.max(1);
        let permits = config.max_workers;
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            background: Semaphore::new(permits.saturating_sub(1).max(1)),
            idle_workers: Mutex::new(Vec::new()),
            active_pids: Arc::new(Mutex::new(HashSet::new())),
            shutting_down: AtomicBool::new(false),
            spawn_count: AtomicU64::new(0),
            cached_revision: Mutex::new(None),
        }
    }

    pub fn max_workers(&self) -> usize {
        self.config.max_workers
    }

    /// Returns `true` if the pool is not shut down and the configured
    /// `longhouse-normalizer` binary exists and is executable.
    pub fn is_available(&self) -> bool {
        !self.shutting_down.load(Ordering::Acquire)
            && self
                .config
                .binary_path
                .as_deref()
                .is_some_and(is_executable_file)
    }

    /// Total number of worker child processes spawned by this pool so far.
    #[cfg(test)]
    pub fn spawn_count(&self) -> u64 {
        self.spawn_count.load(Ordering::Relaxed)
    }

    /// Number of currently idle workers waiting in the pool.
    #[cfg(test)]
    pub fn idle_worker_count(&self) -> usize {
        self.idle_workers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Engine parser revision learned from the most recent normalizer response.
    pub fn cached_revision(&self) -> Option<String> {
        self.cached_revision
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Send one JSON request line to a pooled `longhouse-normalizer` worker and
    /// collect its complete streamed response (`begin` -> `envelope`* -> `done`).
    pub async fn request(&self, payload: &Value) -> Result<Value, NormalizerError> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(NormalizerError::Unavailable(
                "normalizer pool is shut down".to_string(),
            ));
        }
        let binary_path = self.config.binary_path.as_deref().ok_or_else(|| {
            NormalizerError::Unavailable(
                "longhouse-normalizer is not installed; set LONGHOUSE_NORMALIZER_BIN".to_string(),
            )
        })?;
        if !is_executable_file(binary_path) {
            return Err(NormalizerError::Unavailable(format!(
                "longhouse-normalizer binary is not executable: {}",
                binary_path.display()
            )));
        }

        let mut line_out = serde_json::to_vec(payload).map_err(|err| {
            NormalizerError::Protocol(format!("failed to serialize normalizer request: {err}"))
        })?;
        if line_out.contains(&b'\n') || line_out.contains(&b'\r') {
            return Err(NormalizerError::Protocol(
                "serialized normalizer request unexpectedly contained a newline".to_string(),
            ));
        }
        line_out.push(b'\n');

        let deadline = tokio::time::Instant::now() + self.config.request_timeout;
        let _permit =
            tokio::time::timeout_at(deadline, Arc::clone(&self.semaphore).acquire_owned())
                .await
                .map_err(|_| NormalizerError::Timeout)?
                .map_err(|_| {
                    NormalizerError::Unavailable("normalizer pool is shut down".to_string())
                })?;

        if self.shutting_down.load(Ordering::Acquire) {
            return Err(NormalizerError::Unavailable(
                "normalizer pool is shut down".to_string(),
            ));
        }

        // Declare `worker` BEFORE `pid_guard` so if this future is cancelled mid-await,
        // `pid_guard` drops first (removing PID from `active_pids`) and then `worker`
        // drops (killing and reaping the child without returning it to the idle pool).
        let mut worker = self.checkout_or_spawn_worker(binary_path)?;
        let mut pid_guard = {
            let mut active = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            if self.shutting_down.load(Ordering::Acquire) {
                drop(active);
                worker.kill_and_reap().await;
                return Err(NormalizerError::Unavailable(
                    "normalizer pool is shut down".to_string(),
                ));
            }
            if let Some(pid) = worker.pid {
                active.insert(pid);
            }
            ActivePidGuard {
                pid: worker.pid,
                active_pids: Arc::clone(&self.active_pids),
            }
        };

        let result = tokio::time::timeout_at(
            deadline,
            worker.execute(&line_out, self.config.max_response_bytes),
        )
        .await;

        // Always unregister before either reaping or returning to `idle_workers`.
        pid_guard.unregister();

        match result {
            Ok(Ok((response, maybe_rev))) => {
                if let Some(rev) = maybe_rev {
                    let mut cached = self
                        .cached_revision
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    *cached = Some(rev);
                }
                let mut idle = self.idle_workers.lock().unwrap_or_else(|e| e.into_inner());
                if self.shutting_down.load(Ordering::Acquire) {
                    drop(idle);
                    worker.kill_and_reap().await;
                } else {
                    idle.push(worker);
                }
                Ok(response)
            }
            Ok(Err(err)) => {
                worker.kill_and_reap().await;
                Err(err)
            }
            Err(_elapsed) => {
                worker.kill_and_reap().await;
                Err(NormalizerError::Timeout)
            }
        }
    }

    /// Validate an `EpochRequest`-shaped JSON payload and normalize it via the
    /// pooled `longhouse-normalizer` worker.
    pub async fn normalize_raw_envelope(&self, request: &Value) -> Result<Value, NormalizerError> {
        validate_epoch_request(request)?;
        self.request(request).await
    }

    /// [`Self::normalize_raw_envelope`] for work nobody is waiting on.
    pub async fn normalize_in_background(&self, request: &Value) -> Result<Value, NormalizerError> {
        let _background = self.background.acquire().await;
        self.normalize_raw_envelope(request).await
    }

    /// Terminate and reap all idle workers, close the pool semaphore so waiters
    /// fail immediately, and signal any in-flight workers to abort.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        self.semaphore.close();

        let idle: Vec<WorkerProcess> = {
            let mut guard = self.idle_workers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for mut worker in idle {
            worker.kill_and_reap_sync();
        }

        #[cfg(unix)]
        {
            // Hold `active_pids` while sending SIGKILL so a concurrent timeout/completion
            // cannot unregister and reap a PID (allowing OS PID reuse) before `kill` runs.
            let guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            for &pid in guard.iter() {
                if pid > 0 {
                    // SAFETY: While `active_pids` is held, no listed PID can be unregistered
                    // or reaped by this pool, so every PID belongs to a live child of ours.
                    unsafe {
                        let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
    }

    fn checkout_or_spawn_worker(&self, binary: &Path) -> Result<WorkerProcess, NormalizerError> {
        loop {
            let candidate = {
                let mut guard = self.idle_workers.lock().unwrap_or_else(|e| e.into_inner());
                guard.pop()
            };
            match candidate {
                Some(mut worker) => {
                    if worker.is_alive() {
                        return Ok(worker);
                    }
                    // Dead idle worker was already reaped by `is_alive()`; drop and continue.
                }
                None => {
                    let worker = WorkerProcess::spawn(binary)?;
                    self.spawn_count.fetch_add(1, Ordering::Relaxed);
                    return Ok(worker);
                }
            }
        }
    }
}

impl Drop for NormalizerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "longhouse-normalizer-pool-{prefix}-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    fn pid_exists(pid: u32) -> bool {
        // SAFETY: kill with signal 0 only checks process existence.
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    fn sample_epoch_request(id: &str, spool: &Path) -> Value {
        json!({
            "id": id,
            "provider": "claude",
            "session_id": "11111111-1111-4111-8111-111111111111",
            "source_epoch": "22222222-2222-4222-8222-222222222222",
            "epoch_opened_at": "2026-12-14T12:00:00Z",
            "range_kind": "byte_offset",
            "spool": spool.to_string_lossy(),
            "envelopes": [
                {
                    "range_start": 0,
                    "range_end": 42,
                    "records": [{"source_position": 0, "length": 42}],
                    "facts": [],
                    "media": []
                }
            ],
            "media": {}
        })
    }

    #[test]
    fn pool_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<NormalizerPool>();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lazy_init_spawns_zero_processes() {
        let tmp = TempDir::new("lazy");
        let spawn_log = tmp.path.join("spawns.log");
        let script = write_executable_script(
            &tmp.path,
            "mock-normalizer.sh",
            &format!(
                "#!/bin/sh\necho \"$$\" >> \"{}\"\nwhile IFS= read -r _line; do\n  printf '{{\"id\":null,\"done\":true,\"revision\":\"rev-lazy\"}}\\n'\ndone\n",
                spawn_log.display()
            ),
        );

        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 2,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 1024 * 1024,
        });

        assert!(pool.is_available());
        assert_eq!(pool.spawn_count(), 0);
        assert_eq!(pool.idle_worker_count(), 0);
        assert!(
            !spawn_log.exists(),
            "constructing NormalizerPool must not spawn any child process"
        );

        drop(pool);
        assert!(
            !spawn_log.exists(),
            "dropping an unused NormalizerPool must not spawn any child process"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_rebuilds_leave_a_worker_for_live_messages() {
        let tmp = TempDir::new("background");
        let spool = tmp.path.join("epoch-1.spool");
        fs::write(&spool, b"{}\n").unwrap();
        // Rebuilds never answer; a live request answers at once.
        let script = write_executable_script(
            &tmp.path,
            "mock-normalizer.sh",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *rebuild*) ;;
    *) printf '{"id":null,"done":true,"revision":"rev"}\n' ;;
  esac
done
"#,
        );
        let pool = Arc::new(NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 2,
            request_timeout: Duration::from_secs(30),
            max_response_bytes: 1024 * 1024,
        }));
        let rebuilds: Vec<_> = (0..2)
            .map(|n| {
                let pool = Arc::clone(&pool);
                let request = sample_epoch_request(&format!("rebuild-{n}"), &spool);
                tokio::spawn(async move { pool.normalize_in_background(&request).await })
            })
            .collect();
        while pool.spawn_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let live = sample_epoch_request("live", &spool);
        tokio::time::timeout(Duration::from_secs(10), pool.normalize_raw_envelope(&live))
            .await
            .expect("a live message waited behind background rebuilds")
            .expect("live request should succeed");
        for rebuild in rebuilds {
            rebuild.abort();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn protocol_roundtrip_and_worker_reuse() {
        let tmp = TempDir::new("roundtrip");
        let spawn_log = tmp.path.join("spawns.log");
        let spool = tmp.path.join("epoch-1.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-normalizer.sh",
            &format!(
                r#"#!/bin/sh
echo "$$" >> "{spawn_log}"
while IFS= read -r line; do
  case "$line" in
    *'"provider":'*)
      printf '{{"id":"ep","begin":true,"revision":"engine-parser-v9+cursor-v1","generation":{{"generation_id":"gen-1","parser_revision":"engine-parser-v9","ordering_revision":"v1"}}}}\n'
      printf '{{"envelope":{{"range_start":0,"range_end":42,"render":{{"records":[{{"event_id":"ev-1","worker_pid":%s}}],"session":{{"provider":"claude"}},"media":[],"facts":[]}}}}}}\n' "$$"
      printf '{{"id":"ep","envelope_count":1,"elapsed_us":77,"done":true,"revision":"engine-parser-v9+cursor-v1","generation":{{"generation_id":"gen-1","parser_revision":"engine-parser-v9","ordering_revision":"v1"}}}}\n'
      ;;
    *)
      printf '{{"id":null,"error":"bad request: missing field provider","done":true,"revision":"engine-parser-v9+cursor-v1"}}\n'
      ;;
  esac
done
"#,
                spawn_log = spawn_log.display()
            ),
        );

        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 2,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 1024 * 1024,
        });

        // 1. Revision probe (`{}`) returns single closing line with `done: true` + `revision`.
        let probe = pool
            .request(&json!({}))
            .await
            .expect("probe should succeed");
        assert_eq!(probe["done"], true);
        assert_eq!(probe["revision"], "engine-parser-v9+cursor-v1");
        assert!(probe["error"].as_str().unwrap().contains("bad request"));
        assert_eq!(probe["envelopes"], json!([]));
        assert_eq!(
            pool.cached_revision().as_deref(),
            Some("engine-parser-v9+cursor-v1")
        );
        assert_eq!(pool.spawn_count(), 1);
        assert_eq!(pool.idle_worker_count(), 1);

        // 2. Three sequential epoch requests reuse the exact same worker process.
        let mut observed_pids = Vec::new();
        for idx in 0..3 {
            let req = sample_epoch_request(&format!("req-{idx}"), &spool);
            let resp = pool
                .normalize_raw_envelope(&req)
                .await
                .expect("normalize roundtrip should succeed");
            assert_eq!(resp["done"], true);
            assert_eq!(resp["envelope_count"], 1);
            assert_eq!(resp["generation"]["generation_id"], "gen-1");
            assert_eq!(resp["envelopes"][0]["range_start"], 0);
            assert_eq!(resp["envelopes"][0]["range_end"], 42);
            let pid = resp["envelopes"][0]["render"]["records"][0]["worker_pid"]
                .as_u64()
                .expect("worker_pid should be present");
            observed_pids.push(pid);
        }

        assert_eq!(
            pool.spawn_count(),
            1,
            "sequential requests must reuse worker"
        );
        assert_eq!(observed_pids[0], observed_pids[1]);
        assert_eq!(observed_pids[1], observed_pids[2]);

        let spawned_lines: Vec<String> = fs::read_to_string(&spawn_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(spawned_lines.len(), 1);

        // 3. Shutdown kills and reaps the idle worker cleanly.
        let worker_pid = observed_pids[0] as u32;
        pool.shutdown();
        assert!(!pool.is_available());
        assert_eq!(pool.idle_worker_count(), 0);
        assert!(
            !pid_exists(worker_pid),
            "shutdown must terminate and reap idle worker pid {worker_pid}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_worker_and_next_request_recovers() {
        let tmp = TempDir::new("timeout");
        let hung_pid_file = tmp.path.join("hung.pid");
        let spool = tmp.path.join("epoch-timeout.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-timeout.sh",
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"id":"hang"'*)
      echo "$$" > "{hung_pid_file}"
      exec sleep 60
      ;;
    *)
      printf '{{"id":"ok","begin":true,"revision":"rev-timeout"}}\n'
      printf '{{"envelope":{{"range_start":0,"range_end":1,"worker_pid":%s}}}}\n' "$$"
      printf '{{"id":"ok","envelope_count":1,"elapsed_us":5,"done":true,"revision":"rev-timeout"}}\n'
      ;;
  esac
done
"#,
                hung_pid_file = hung_pid_file.display()
            ),
        );

        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 1,
            request_timeout: Duration::from_millis(200),
            max_response_bytes: 1024 * 1024,
        });

        let err = pool
            .normalize_raw_envelope(&sample_epoch_request("hang", &spool))
            .await
            .expect_err("hanging request must time out");
        assert_eq!(err, NormalizerError::Timeout);
        assert_eq!(pool.spawn_count(), 1);
        assert_eq!(pool.idle_worker_count(), 0);

        let hung_pid: u32 = fs::read_to_string(&hung_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !pid_exists(hung_pid),
            "timed-out worker pid {hung_pid} must be killed and reaped"
        );

        let recovered = pool
            .normalize_raw_envelope(&sample_epoch_request("fast", &spool))
            .await
            .expect("next request must succeed on freshly spawned worker");
        let fresh_pid = recovered["envelopes"][0]["worker_pid"].as_u64().unwrap() as u32;
        assert_ne!(fresh_pid, hung_pid);
        assert_eq!(pool.spawn_count(), 2);
        assert_eq!(pool.idle_worker_count(), 1);

        pool.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn crash_and_protocol_errors_discard_worker_and_respawn() {
        let tmp = TempDir::new("crash");
        let spool = tmp.path.join("epoch-crash.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-crash.sh",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"id":"crash-immediate"'*)
      exit 42
      ;;
    *'"id":"crash-mid-stream"'*)
      printf '{"id":"crash-mid-stream","begin":true,"revision":"rev-crash"}\n'
      exit 1
      ;;
    *'"id":"malformed"'*)
      printf 'definitely-not-json\n'
      ;;
    *'"id":"oversize"'*)
      printf '{"id":"oversize","begin":true,"revision":"rev-crash"}\n'
      printf '{"envelope":{"range_start":0,"range_end":1,"pad":"%01024d"}}\n' 0
      printf '{"id":"oversize","done":true,"revision":"rev-crash"}\n'
      ;;
    *)
      printf '{"id":"ok","begin":true,"revision":"rev-crash"}\n'
      printf '{"envelope":{"range_start":0,"range_end":1,"worker_pid":%s}}\n' "$$"
      printf '{"id":"ok","envelope_count":1,"elapsed_us":3,"done":true,"revision":"rev-crash"}\n'
      ;;
  esac
done
"#,
        );

        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 1,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 512,
        });

        // Baseline healthy call (worker 1).
        let r1 = pool
            .normalize_raw_envelope(&sample_epoch_request("ok-1", &spool))
            .await
            .unwrap();
        let pid1 = r1["envelopes"][0]["worker_pid"].as_u64().unwrap();

        // Immediate crash (reusing worker 1) -> WorkerFailed, worker discarded.
        let err = pool
            .normalize_raw_envelope(&sample_epoch_request("crash-immediate", &spool))
            .await
            .unwrap_err();
        assert!(
            matches!(err, NormalizerError::WorkerFailed(_)),
            "got {err:?}"
        );
        assert_eq!(pool.idle_worker_count(), 0);

        // Respawn worker 2 -> succeeds.
        let r2 = pool
            .normalize_raw_envelope(&sample_epoch_request("ok-2", &spool))
            .await
            .unwrap();
        let pid2 = r2["envelopes"][0]["worker_pid"].as_u64().unwrap();
        assert_ne!(pid1, pid2);

        // Crash after opening `begin: true` frame -> WorkerFailed, worker discarded.
        let err = pool
            .normalize_raw_envelope(&sample_epoch_request("crash-mid-stream", &spool))
            .await
            .unwrap_err();
        assert!(
            matches!(err, NormalizerError::WorkerFailed(_)),
            "got {err:?}"
        );
        assert_eq!(pool.idle_worker_count(), 0);

        // Respawn worker 3 -> malformed JSON -> Protocol error, worker discarded.
        let err = pool
            .normalize_raw_envelope(&sample_epoch_request("malformed", &spool))
            .await
            .unwrap_err();
        assert!(matches!(err, NormalizerError::Protocol(_)), "got {err:?}");
        assert_eq!(pool.idle_worker_count(), 0);

        // Respawn worker 4 -> response exceeding max_response_bytes -> Protocol error.
        let err = pool
            .normalize_raw_envelope(&sample_epoch_request("oversize", &spool))
            .await
            .unwrap_err();
        assert!(matches!(err, NormalizerError::Protocol(_)), "got {err:?}");
        assert_eq!(pool.idle_worker_count(), 0);

        // Respawn worker 5 -> recovers cleanly.
        let r3 = pool
            .normalize_raw_envelope(&sample_epoch_request("ok-3", &spool))
            .await
            .unwrap();
        let pid3 = r3["envelopes"][0]["worker_pid"].as_u64().unwrap();
        assert_ne!(pid2, pid3);
        assert_eq!(pool.spawn_count(), 5);

        pool.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_concurrency_caps_spawned_workers() {
        let tmp = TempDir::new("concurrency");
        let spool = tmp.path.join("epoch-conc.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-slow.sh",
            r#"#!/bin/sh
while IFS= read -r _line; do
  sleep 0.08
  printf '{"id":"c","begin":true,"revision":"rev-conc"}\n'
  printf '{"envelope":{"range_start":0,"range_end":1,"worker_pid":%s}}\n' "$$"
  printf '{"id":"c","envelope_count":1,"elapsed_us":80000,"done":true,"revision":"rev-conc"}\n'
done
"#,
        );

        let pool = Arc::new(NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 2,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 1024 * 1024,
        }));

        let req = sample_epoch_request("c", &spool);
        let (a, b, c, d) = tokio::join!(
            pool.normalize_raw_envelope(&req),
            pool.normalize_raw_envelope(&req),
            pool.normalize_raw_envelope(&req),
            pool.normalize_raw_envelope(&req),
        );
        for res in [a, b, c, d] {
            assert!(res.is_ok(), "concurrent request failed: {res:?}");
        }
        assert!(
            pool.spawn_count() <= 2,
            "spawn_count {} exceeded max_workers 2",
            pool.spawn_count()
        );
        assert!(pool.idle_worker_count() <= 2);

        pool.shutdown();
    }

    #[tokio::test]
    async fn unavailable_binary_returns_unavailable_without_panicking() {
        let tmp = TempDir::new("unavail");
        let non_exec = tmp.path.join("not-executable");
        fs::write(&non_exec, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&non_exec).unwrap().permissions();
            perms.set_mode(0o644);
            fs::set_permissions(&non_exec, perms).unwrap();
        }

        for candidate in [None, Some(tmp.path.join("missing-binary")), Some(non_exec)] {
            let pool = NormalizerPool::new(NormalizerPoolConfig {
                binary_path: candidate,
                max_workers: 2,
                request_timeout: Duration::from_secs(5),
                max_response_bytes: 1024 * 1024,
            });
            assert!(!pool.is_available());
            let err = pool.request(&json!({})).await.unwrap_err();
            assert!(
                matches!(err, NormalizerError::Unavailable(_)),
                "expected Unavailable, got {err:?}"
            );
            let env_err = pool
                .normalize_raw_envelope(&sample_epoch_request("x", &tmp.path))
                .await
                .unwrap_err();
            assert!(
                matches!(env_err, NormalizerError::Unavailable(_)),
                "expected Unavailable, got {env_err:?}"
            );
            assert_eq!(pool.spawn_count(), 0);
        }
    }

    #[tokio::test]
    async fn normalize_raw_envelope_validates_schema_before_spawning() {
        let tmp = TempDir::new("validate");
        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(tmp.path.join("unused-bin")),
            max_workers: 1,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 1024,
        });

        let err = pool
            .normalize_raw_envelope(&json!({"provider": "claude"}))
            .await
            .unwrap_err();
        assert!(matches!(err, NormalizerError::Protocol(_)), "got {err:?}");
        assert_eq!(pool.spawn_count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_cleans_up_idle_workers() {
        let tmp = TempDir::new("drop");
        let spool = tmp.path.join("epoch-drop.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-drop.sh",
            r#"#!/bin/sh
while IFS= read -r _line; do
  printf '{"id":"d","begin":true,"revision":"rev-drop"}\n'
  printf '{"envelope":{"range_start":0,"range_end":1,"worker_pid":%s}}\n' "$$"
  printf '{"id":"d","envelope_count":1,"elapsed_us":1,"done":true,"revision":"rev-drop"}\n'
done
"#,
        );

        let pool = NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 1,
            request_timeout: Duration::from_secs(5),
            max_response_bytes: 1024 * 1024,
        });
        let resp = pool
            .normalize_raw_envelope(&sample_epoch_request("d", &spool))
            .await
            .unwrap();
        let pid = resp["envelopes"][0]["worker_pid"].as_u64().unwrap() as u32;
        assert!(pid_exists(pid));

        drop(pool);
        assert!(
            !pid_exists(pid),
            "dropping NormalizerPool must terminate and reap idle worker pid {pid}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_inflight_future_kills_worker_and_preserves_pool_hygiene() {
        let tmp = TempDir::new("cancel");
        let hung_pid_file = tmp.path.join("cancel.pid");
        let spool = tmp.path.join("epoch-cancel.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-cancel.sh",
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"id":"block"'*)
      echo "$$" > "{hung_pid_file}"
      exec sleep 60
      ;;
    *)
      printf '{{"id":"ok","begin":true,"revision":"rev-cancel"}}\n'
      printf '{{"envelope":{{"range_start":0,"range_end":1,"worker_pid":%s}}}}\n' "$$"
      printf '{{"id":"ok","envelope_count":1,"elapsed_us":1,"done":true,"revision":"rev-cancel"}}\n'
      ;;
  esac
done
"#,
                hung_pid_file = hung_pid_file.display()
            ),
        );

        let pool = Arc::new(NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 1,
            request_timeout: Duration::from_secs(30),
            max_response_bytes: 1024 * 1024,
        }));

        // Drop the in-flight request future externally (simulating caller cancellation).
        let outer = tokio::time::timeout(
            Duration::from_millis(150),
            pool.normalize_raw_envelope(&sample_epoch_request("block", &spool)),
        )
        .await;
        assert!(
            outer.is_err(),
            "outer timeout should cancel the request future"
        );

        let blocked_pid: u32 = fs::read_to_string(&hung_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !pid_exists(blocked_pid),
            "cancelled worker pid {blocked_pid} must be killed and reaped on future drop"
        );
        assert_eq!(pool.idle_worker_count(), 0);

        // Next request must acquire the released semaphore permit and succeed on a fresh worker.
        let resp = pool
            .normalize_raw_envelope(&sample_epoch_request("after-cancel", &spool))
            .await
            .expect("next request after cancellation must succeed");
        let fresh_pid = resp["envelopes"][0]["worker_pid"].as_u64().unwrap() as u32;
        assert_ne!(fresh_pid, blocked_pid);
        assert_eq!(pool.spawn_count(), 2);

        pool.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_aborts_inflight_worker_promptly() {
        let tmp = TempDir::new("shutdown-inflight");
        let pid_file = tmp.path.join("inflight.pid");
        let spool = tmp.path.join("epoch-sd.spool");
        fs::write(&spool, b"{}\n").unwrap();

        let script = write_executable_script(
            &tmp.path,
            "mock-sd.sh",
            &format!(
                r#"#!/bin/sh
while IFS= read -r _line; do
  echo "$$" > "{pid_file}"
  exec sleep 60
done
"#,
                pid_file = pid_file.display()
            ),
        );

        let pool = Arc::new(NormalizerPool::new(NormalizerPoolConfig {
            binary_path: Some(script),
            max_workers: 1,
            request_timeout: Duration::from_secs(30),
            max_response_bytes: 1024 * 1024,
        }));

        let pool_bg = Arc::clone(&pool);
        let req = sample_epoch_request("inflight", &spool);
        let handle = tokio::spawn(async move { pool_bg.normalize_raw_envelope(&req).await });

        // Wait until the child has written its PID.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let child_pid: u32 = loop {
            if let Ok(raw) = fs::read_to_string(&pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for child worker to start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        pool.shutdown();

        let outcome = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("in-flight request should abort promptly on shutdown")
            .unwrap();
        assert!(outcome.is_err());
        assert!(
            !pid_exists(child_pid),
            "shutdown must kill and reap in-flight worker pid {child_pid}"
        );
    }
}
