//! Console turns driven over a provider's RPC stdin (Pi and OMP `--mode rpc`).
//!
//! The provider opens a FIFO in the run directory read-write as its stdin, so it
//! never sees EOF: the turn survives a Machine Agent restart, and Longhouse can
//! write a command (prompt, steer) at any time by opening the FIFO for writing.
//! stdout still goes to the run's file, which the live and recovered monitors
//! tail, so a command's `response` frame is read back from there.

use crate::console_lifecycle::{ConsoleInput, ConsoleInvocation, InputFuture};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub const RPC_STDIN: &str = "stdin.fifo";
pub const APPLIED_SETTINGS_FILE: &str = "applied-settings.json";
/// `get_state`'s request id: its `sessionId` confirms the native session,
/// because RPC mode prints no session header.
pub const RPC_IDENTITY_ID: &str = "longhouse-identity";
pub const RPC_PROMPT_ID: &str = "longhouse-prompt";
pub const RPC_PROTOCOL_ID: &str = "longhouse-protocol";
pub const RPC_EVENT_FILTER_ID: &str = "longhouse-event-filter";
/// The chunked RPC framing OMP advertises in its `ready` frame.
pub const OMP_RPC_PROTOCOL_V2: u64 = 2;
const RPC_FRAME_LIMIT_BYTES: usize = 1024 * 1024;
const RPC_CHUNK_PAYLOAD_BYTES: usize = 256 * 1024;
const RPC_MAX_REASSEMBLED_FRAME_BYTES: usize = 64 * 1024 * 1024;
const RPC_MAX_CHUNKS: usize = RPC_MAX_REASSEMBLED_FRAME_BYTES / RPC_CHUNK_PAYLOAD_BYTES;
const RPC_MAX_CHUNK_ID_BYTES: usize = 128;
const RPC_READY_SCAN_BYTES: u64 = 1024 * 1024;

/// Evidence common to the live and recovered Pi and OMP monitors. Only
/// after these checks can their different native settlement signals count.
pub struct RpcTurnEvidence<'a> {
    pub cancelled: bool,
    pub error: Option<&'a str>,
    pub exit_failed: bool,
    pub output_drained: bool,
    pub source_bound: bool,
    pub source_drain_error: Option<&'a str>,
    pub identity_confirmed: bool,
}

impl RpcTurnEvidence<'_> {
    pub fn terminal_override(&self, provider: &str) -> Option<(&'static str, Option<String>)> {
        // A signal we sent can cause both an error frame and a nonzero exit.
        if self.cancelled {
            return Some(("run_cancelled", None));
        }
        let reason = if let Some(error) = self.error {
            error.to_owned()
        } else if self.exit_failed {
            format!("{provider} process exited unsuccessfully")
        } else if !self.output_drained {
            format!("{provider} JSON stream ended with an incomplete event")
        } else if !self.source_bound {
            format!("{provider} completed without an exact native session file")
        } else if let Some(error) = self.source_drain_error {
            error.to_owned()
        } else if !self.identity_confirmed {
            format!("{provider} JSON stream never confirmed its native session identity")
        } else {
            return None;
        };
        Some(("run_failed", Some(reason)))
    }
}

#[derive(Clone)]
pub struct ConsoleRpcInput {
    fifo: PathBuf,
}

impl ConsoleRpcInput {
    pub fn new(fifo: PathBuf) -> Self {
        Self { fifo }
    }
}

impl ConsoleInput for ConsoleRpcInput {
    fn send_input<'a>(&'a self, text: &'a str, images: &'a [PathBuf]) -> InputFuture<'a> {
        Box::pin(async move {
            let command = prompt_command(text, images)?;
            write_command(&self.fifo, &command).await
        })
    }

    fn close_input(&self) -> InputFuture<'_> {
        Box::pin(async move {
            match std::fs::remove_file(&self.fifo) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context("closing the Console RPC stdin FIFO"),
            }
        })
    }
}

/// Abort the provider's active response. Closing the FIFO is deliberately
/// separate: it prevents future prompts but must not cancel a running turn.
pub async fn abort(fifo: &Path) -> Result<()> {
    match write_command(fifo, &json!({"type": "abort"})).await {
        Ok(()) => Ok(()),
        Err(error) if fifo_provider_is_gone(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

/// `abort`, then wait until the provider answers it, at most `ABORT_ANSWER_WAIT`.
/// It answers once it has recorded the stopped reply; a signal sent before that
/// ends the process with nothing in the transcript to say who stopped the turn
/// (`omp/console:stop` lost this race about every other run, 2026-12-28).
pub async fn abort_and_wait(fifo: &Path, stdout_path: &Path) -> Result<()> {
    const ABORT_ANSWER_WAIT: Duration = Duration::from_secs(1);
    let mut offset = std::fs::metadata(stdout_path).map_or(0, |meta| meta.len());
    abort(fifo).await?;
    let mut pending = Vec::new();
    let deadline = tokio::time::Instant::now() + ABORT_ANSWER_WAIT;
    while tokio::time::Instant::now() < deadline {
        // A log that cannot be read holds no answer, and Stop goes on.
        let Ok(lines) = crate::console_adapter::read_growth(stdout_path, &mut offset, &mut pending)
        else {
            break;
        };
        let answered = lines
            .iter()
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .any(|frame| frame["type"] == "response" && frame["command"] == "abort");
        if answered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

fn fifo_provider_is_gone(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.raw_os_error(),
                Some(libc::ENOENT) | Some(libc::ENXIO) | Some(libc::EPIPE)
            )
        })
    })
}

pub fn create_fifo(path: &Path) -> Result<()> {
    let _ = std::fs::remove_file(path);
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error()).context("creating the Console RPC stdin FIFO");
    }
    Ok(())
}

/// The child side: open the FIFO read-write as fd 0. Call from `pre_exec`.
///
/// # Safety
/// Async-signal-safe calls only (`open`, `dup2`, `close`).
pub unsafe fn adopt_fifo_as_stdin(path: &std::ffi::CStr) -> std::io::Result<()> {
    let fd = libc::open(path.as_ptr(), libc::O_RDWR);
    if fd < 0 || libc::dup2(fd, 0) < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if fd != 0 {
        libc::close(fd);
    }
    Ok(())
}

/// How long the provider may go without taking a single byte of a command
/// before the write is abandoned.
///
/// A healthy provider drains a command at memory speed (a 617 KB image prompt
/// is accepted in milliseconds), so this is a stall detector, not a transfer
/// budget: any accepted byte restarts it. 10 s is two orders of magnitude over
/// the healthy case, and matches the 10 s `steer` already waits for its
/// response. It exists because a write with no bound is how a provider that
/// stopped reading its stdin held a Console launch for 28 minutes (2026-10-01).
pub const COMMAND_WRITE_STALL: Duration = Duration::from_secs(10);

/// Write one RPC command. The open fails at once when no provider process
/// holds the FIFO (it has exited); the write then waits for the provider to
/// drain a large prompt, off the async runtime, and fails when the provider
/// stops taking bytes for [`COMMAND_WRITE_STALL`].
pub async fn write_command(fifo: &Path, command: &Value) -> Result<()> {
    write_command_within(fifo, command, COMMAND_WRITE_STALL).await
}

pub async fn write_command_within(fifo: &Path, command: &Value, stall: Duration) -> Result<()> {
    write_command_line(fifo, command, Some(stall)).await
}

/// Write one RPC command and wait, with no clock, until the provider has
/// taken every byte or is gone. For a write that holds nobody's reply (a
/// prompt delivered after its turn was acknowledged): a provider that exits,
/// or that Stop ends, closes the FIFO's last reader and fails the write, and
/// those are the only ways it ends.
pub async fn write_command_until_taken(fifo: &Path, command: &Value) -> Result<()> {
    write_command_line(fifo, command, None).await
}

async fn write_command_line(fifo: &Path, command: &Value, stall: Option<Duration>) -> Result<()> {
    let fifo = fifo.to_path_buf();
    let mut line = serde_json::to_vec(command)?;
    line.push(b'\n');
    tokio::task::spawn_blocking(move || write_line_within(&fifo, &line, stall)).await?
}

fn write_line_within(fifo: &Path, line: &[u8], stall: Option<Duration>) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo)
        .context("no provider process is reading its RPC stdin")?;
    let fd = file.as_raw_fd();
    let mut written = 0_usize;
    let mut last_progress = Instant::now();
    while written < line.len() {
        match file.write(&line[written..]) {
            Ok(0) => anyhow::bail!("the provider's RPC stdin accepted no bytes"),
            Ok(accepted) => {
                written += accepted;
                last_progress = Instant::now();
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                let idle = last_progress.elapsed();
                if let Some(stall) = stall.filter(|stall| idle >= *stall) {
                    anyhow::bail!(
                        "the provider stopped reading its RPC stdin: {written} of {} bytes written, none accepted for {}s",
                        line.len(),
                        stall.as_secs()
                    );
                }
                let mut pollfd = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let wait = stall
                    .map_or(Duration::MAX, |stall| stall - idle)
                    .min(Duration::from_millis(250));
                unsafe {
                    libc::poll(&mut pollfd, 1, wait.as_millis() as libc::c_int);
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("writing the RPC command"),
        }
    }
    Ok(())
}

/// What the provider advertised in its `ready` frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RpcReadyFrame {
    pub protocol_version: Option<u64>,
    pub supported_protocol_versions: Vec<u64>,
    pub max_frame_bytes: Option<u64>,
    pub max_reassembled_frame_bytes: Option<u64>,
}

impl RpcReadyFrame {
    fn from_frame(frame: &Value) -> Option<Self> {
        if frame.get("type").and_then(Value::as_str) != Some("ready") {
            return None;
        }
        Some(Self {
            protocol_version: frame.get("protocolVersion").and_then(Value::as_u64),
            supported_protocol_versions: frame
                .get("supportedProtocolVersions")
                .and_then(Value::as_array)
                .map(|versions| versions.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default(),
            max_frame_bytes: frame.get("maxFrameBytes").and_then(Value::as_u64),
            max_reassembled_frame_bytes: frame
                .get("maxReassembledFrameBytes")
                .and_then(Value::as_u64),
        })
    }

    pub fn supports_protocol(&self, version: u64) -> bool {
        self.supported_protocol_versions.contains(&version)
    }
}

/// The provider's first `ready` frame, when it has printed one.
///
/// RPC mode writes `ready` "before processing commands", and that is the only
/// moment commands may be written. OMP's stdin reader wedges for good when any
/// byte is already pending in the FIFO while the process is still starting:
/// reproduced on macOS with stock OMP 18.4.5, where a `get_state` written at
/// spawn followed by a 450 KB `prompt` blocks the writer forever with the
/// provider alive and idle (the 2026-10-01 incident), while the identical
/// commands written after `ready` were acknowledged 8 times out of 8.
pub fn ready_frame(stdout_path: &Path) -> Option<RpcReadyFrame> {
    let file = File::open(stdout_path).ok()?;
    let mut head = Vec::new();
    // `ready` is the first frame a provider prints; a megabyte is far past any
    // startup burst measured (advisor and command-list frames total ~35 KB).
    if file
        .take(RPC_READY_SCAN_BYTES)
        .read_to_end(&mut head)
        .is_err()
    {
        return None;
    }
    head.split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .find_map(|line| {
            serde_json::from_slice::<Value>(line)
                .ok()
                .and_then(|frame| RpcReadyFrame::from_frame(&frame))
        })
}

/// One line of a provider's RPC stdout, after decoding any OMP protocol v2
/// `rpc_chunk` frame sequence.
#[derive(Debug, PartialEq)]
pub enum DecodedRpcLine {
    Frame { value: Value, raw_bytes: u64 },
    Incomplete,
    Malformed(String),
}

/// Reassembles OMP protocol v2 frames that arrive as contiguous `rpc_chunk`
/// lines. Protocol v1 frames pass through unchanged; a v2 frame at or below
/// OMP's 1 MiB transport limit is never chunked.
#[derive(Default)]
pub struct RpcFrameDecoder {
    chunks: Option<ChunkSequence>,
}

struct ChunkSequence {
    chunk_id: String,
    count: usize,
    byte_length: usize,
    next_index: usize,
    received_bytes: usize,
    chunks: Vec<Vec<u8>>,
    raw_bytes: u64,
}

impl RpcFrameDecoder {
    /// Raw bytes held for an incomplete chunked frame. A projection checkpoint
    /// must stay before these bytes so recovery starts the sequence at index 0.
    pub fn buffered_bytes(&self) -> u64 {
        self.chunks.as_ref().map_or(0, |chunks| chunks.raw_bytes)
    }

    pub fn decode_line(&mut self, line: &[u8]) -> DecodedRpcLine {
        let raw_bytes = line.len() as u64 + 1;
        let value: Value = match serde_json::from_slice(line) {
            Ok(value) => value,
            Err(error) => {
                self.chunks = None;
                return DecodedRpcLine::Malformed(error.to_string());
            }
        };
        if value.get("type").and_then(Value::as_str) == Some("rpc_chunk") {
            return self.decode_chunk(&value, raw_bytes);
        }
        if self.chunks.is_some() {
            self.chunks = None;
            return DecodedRpcLine::Malformed(
                "RPC chunk sequence interrupted before its final chunk".to_string(),
            );
        }
        DecodedRpcLine::Frame { value, raw_bytes }
    }

    fn decode_chunk(&mut self, frame: &Value, raw_bytes: u64) -> DecodedRpcLine {
        use base64::Engine as _;
        let Some(object) = frame.as_object() else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame is not an object");
        };
        let Some(chunk_id) = object
            .get("chunkId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.len() <= RPC_MAX_CHUNK_ID_BYTES)
        else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame has an invalid chunkId");
        };
        let Some(index) = object
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame has an invalid index");
        };
        let Some(count) = object
            .get("count")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame has an invalid count");
        };
        let Some(byte_length) = object
            .get("byteLength")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            return malformed_chunk(
                &mut self.chunks,
                "RPC chunk frame has an invalid byteLength",
            );
        };
        if index >= count
            || !(2..=RPC_MAX_CHUNKS).contains(&count)
            || !(RPC_FRAME_LIMIT_BYTES..=RPC_MAX_REASSEMBLED_FRAME_BYTES).contains(&byte_length)
        {
            return malformed_chunk(
                &mut self.chunks,
                "RPC chunk frame has metadata outside the protocol limits",
            );
        }
        let Some(data) = object.get("data").and_then(Value::as_str) else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame has no data");
        };
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return malformed_chunk(&mut self.chunks, "RPC chunk frame data is not base64");
        };
        if base64::engine::general_purpose::STANDARD.encode(&decoded) != data {
            return malformed_chunk(
                &mut self.chunks,
                "RPC chunk frame data is not canonical base64",
            );
        }
        if decoded.len() > RPC_CHUNK_PAYLOAD_BYTES {
            return malformed_chunk(
                &mut self.chunks,
                "RPC chunk frame payload exceeds the transport limit",
            );
        }
        let mismatch = self.chunks.as_ref().is_some_and(|chunks| {
            chunks.chunk_id != chunk_id
                || chunks.count != count
                || chunks.byte_length != byte_length
                || chunks.next_index != index
        });
        if mismatch {
            return malformed_chunk(&mut self.chunks, "RPC chunk sequence mismatch");
        }
        if self.chunks.is_none() {
            if index != 0 {
                return malformed_chunk(
                    &mut self.chunks,
                    "RPC chunk sequence must start at index 0",
                );
            }
            self.chunks = Some(ChunkSequence {
                chunk_id: chunk_id.to_string(),
                count,
                byte_length,
                next_index: 0,
                received_bytes: 0,
                chunks: Vec::with_capacity(count),
                raw_bytes: 0,
            });
        }
        let chunk_bytes = decoded.len();
        let exceeds = self.chunks.as_ref().is_some_and(|chunks| {
            chunks.received_bytes.saturating_add(chunk_bytes) > chunks.byte_length
        });
        if exceeds {
            return malformed_chunk(
                &mut self.chunks,
                "RPC chunk sequence exceeds its declared length",
            );
        }
        if let Some(chunks) = self.chunks.as_mut() {
            chunks.chunks.push(decoded);
            chunks.received_bytes += chunk_bytes;
            chunks.next_index += 1;
            chunks.raw_bytes += raw_bytes;
        }
        let complete = self
            .chunks
            .as_ref()
            .is_some_and(|chunks| chunks.next_index == chunks.count);
        if !complete {
            return DecodedRpcLine::Incomplete;
        }
        let Some(chunks) = self.chunks.take() else {
            return DecodedRpcLine::Malformed("RPC chunk sequence disappeared".to_string());
        };
        if chunks.received_bytes != chunks.byte_length {
            return DecodedRpcLine::Malformed(
                "RPC chunk sequence length does not match its declared byteLength".to_string(),
            );
        }
        let bytes = chunks.chunks.concat();
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error) => {
                return DecodedRpcLine::Malformed(format!(
                    "RPC chunk sequence is not UTF-8: {error}"
                ));
            }
        };
        let value: Value = match serde_json::from_str(text) {
            Ok(value) => value,
            Err(error) => {
                return DecodedRpcLine::Malformed(format!(
                    "RPC chunk sequence is not JSON: {error}"
                ));
            }
        };
        if !value.is_object() {
            return DecodedRpcLine::Malformed(
                "RPC chunk sequence frame is not an object".to_string(),
            );
        }
        DecodedRpcLine::Frame {
            value,
            raw_bytes: chunks.raw_bytes,
        }
    }
}

fn malformed_chunk(chunks: &mut Option<ChunkSequence>, message: &str) -> DecodedRpcLine {
    *chunks = None;
    DecodedRpcLine::Malformed(message.to_string())
}

/// How long ago an RFC 3339 instant was, or `None` when it cannot be read.
pub fn age_since_rfc3339(instant: &str) -> Option<Duration> {
    let then = chrono::DateTime::parse_from_rfc3339(instant).ok()?;
    (chrono::Utc::now() - then.with_timezone(&chrono::Utc))
        .to_std()
        .ok()
        .or(Some(Duration::ZERO))
}

/// Inline `image` entries for an RPC `prompt` or `steer` command.
pub(crate) fn image_entries(image_paths: &[PathBuf]) -> Result<Vec<Value>> {
    use base64::Engine as _;
    let mut images = Vec::new();
    for path in image_paths {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let mime = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            _ => "application/octet-stream",
        };
        images.push(json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            "mimeType": mime,
        }));
    }
    Ok(images)
}

pub fn prompt_command(prompt: &str, image_paths: &[PathBuf]) -> Result<Value> {
    let images = image_entries(image_paths)?;
    let mut command = json!({"id": RPC_PROMPT_ID, "type": "prompt", "message": prompt});
    if !images.is_empty() {
        command["images"] = Value::Array(images);
    }
    Ok(command)
}

/// Send an RPC `steer` to the provider holding `fifo` and wait for its own
/// `response` in `stdout_path`. `Err("turn_not_steerable")` when the provider
/// is gone or refuses; `Err("steer_outcome_unknown")` when no response came.
pub async fn steer(
    fifo: &Path,
    stdout_path: &Path,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<(), String> {
    let not_steerable = || "turn_not_steerable".to_string();
    if !fifo.exists() {
        return Err(not_steerable());
    }
    let id = format!("longhouse-steer-{}", Uuid::new_v4());
    let start = std::fs::metadata(stdout_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let mut command = json!({"id": id, "type": "steer", "message": text});
    let images = image_entries(image_paths).map_err(|error| {
        eprintln!("[console-rpc] steer not sent, an image could not be read: {error:#}");
        "steer_failed".to_string()
    })?;
    if !images.is_empty() {
        command["images"] = Value::Array(images);
    }
    write_command(fifo, &command)
        .await
        .map_err(|_| not_steerable())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        if let Some(response) = find_response(stdout_path, start, &id) {
            return if response.get("success").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err(not_steerable())
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err("steer_outcome_unknown".to_string())
}

pub fn find_response(stdout_path: &Path, start: u64, id: &str) -> Option<Value> {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(stdout_path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let mut decoder = RpcFrameDecoder::default();
    for line in tail
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let DecodedRpcLine::Frame { value, .. } = decoder.decode_line(line) {
            if value.get("type").and_then(Value::as_str) == Some("response")
                && value.get("id").and_then(Value::as_str) == Some(id)
            {
                return Some(value);
            }
        }
    }
    None
}

/// Find a Claude `control_response` matching `request_id` written to
/// `stdout_path` at or after `start`.
pub fn find_claude_control_response(
    stdout_path: &Path,
    start: u64,
    request_id: &str,
) -> Option<Value> {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(stdout_path).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    for line in tail
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("control_response")
            && value
                .get("response")
                .and_then(|resp| resp.get("request_id"))
                .and_then(Value::as_str)
                == Some(request_id)
        {
            return Some(value);
        }
    }
    None
}

/// Outcome of an in-process provider control/RPC request (such as `set_model`,
/// `set_thinking_level`, or `apply_flag_settings`).
#[derive(Debug, Clone)]
pub enum RpcControlError {
    /// The provider explicitly answered with an error: its previous setting
    /// was NOT changed.
    Rejected(String),
    /// The request failed to write, timed out, or the process exited before
    /// answering: the live provider setting is now uncertain.
    Uncertain(String),
}

impl std::fmt::Display for RpcControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(msg) | Self::Uncertain(msg) => f.write_str(msg),
        }
    }
}

async fn wait_for_stdout_control_reply(
    fifo: &Path,
    stdout_path: &Path,
    invocation: &ConsoleInvocation,
    label: &str,
    envelope: &Value,
    timeout: Duration,
    find_and_parse: impl Fn(&Path, u64) -> Option<std::result::Result<Value, RpcControlError>>,
) -> std::result::Result<Value, RpcControlError> {
    let start = std::fs::metadata(stdout_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    if let Err(error) = write_command(fifo, envelope).await {
        return Err(RpcControlError::Uncertain(format!(
            "writing {label}: {error}"
        )));
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(reply) = find_and_parse(stdout_path, start) {
            return reply;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(RpcControlError::Uncertain(format!(
                "timed out waiting for {label} confirmation"
            )));
        }
        tokio::select! {
            _ = invocation.wait_stopped() => {
                // One final check in case the response landed right before exit.
                if let Some(reply) = find_and_parse(stdout_path, start) {
                    return reply;
                }
                return Err(RpcControlError::Uncertain(format!(
                    "provider process exited before {label} settled"
                )));
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

fn parse_rpc_command_response(
    response: &Value,
    command_type: &str,
) -> std::result::Result<Value, RpcControlError> {
    if response.get("success").and_then(Value::as_bool) == Some(true) {
        Ok(response.get("data").cloned().unwrap_or(Value::Null))
    } else {
        let message = response
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("provider rejected RPC command")
            .to_string();
        Err(RpcControlError::Rejected(format!(
            "provider rejected {command_type}: {message}"
        )))
    }
}

/// Write a Pi/OMP RPC command with a fresh `id` to `fifo` and wait for its
/// matching `type == "response"` frame in `stdout_path`.
pub async fn send_rpc_command(
    fifo: &Path,
    stdout_path: &Path,
    invocation: &ConsoleInvocation,
    command_type: &str,
    mut command: Value,
    timeout: Duration,
) -> std::result::Result<Value, RpcControlError> {
    let request_id = format!("longhouse-{command_type}-{}", Uuid::new_v4());
    if let Some(obj) = command.as_object_mut() {
        obj.insert("id".to_string(), Value::String(request_id.clone()));
        obj.insert("type".to_string(), Value::String(command_type.to_string()));
    }
    wait_for_stdout_control_reply(
        fifo,
        stdout_path,
        invocation,
        &format!("{command_type} RPC command"),
        &command,
        timeout,
        |path, start| {
            find_response(path, start, &request_id)
                .map(|response| parse_rpc_command_response(&response, command_type))
        },
    )
    .await
}

/// Write a Claude `control_request` to `fifo` and wait for its matching
/// `control_response` frame in `stdout_path`.
pub async fn send_claude_control_request(
    fifo: &Path,
    stdout_path: &Path,
    invocation: &ConsoleInvocation,
    subtype: &str,
    request: Value,
    timeout: Duration,
) -> std::result::Result<Value, RpcControlError> {
    let request_id = Uuid::new_v4().to_string();
    let envelope = json!({
        "type": "control_request",
        "request_id": request_id,
        "request": request,
    });
    wait_for_stdout_control_reply(
        fifo,
        stdout_path,
        invocation,
        &format!("Claude {subtype} control_request"),
        &envelope,
        timeout,
        |path, start| {
            find_claude_control_response(path, start, &request_id)
                .map(|frame| parse_claude_control_response(&frame, subtype))
        },
    )
    .await
}

fn parse_claude_control_response(
    frame: &Value,
    subtype: &str,
) -> std::result::Result<Value, RpcControlError> {
    let Some(response) = frame.get("response").and_then(Value::as_object) else {
        return Err(RpcControlError::Uncertain(format!(
            "Claude {subtype} control_response was malformed"
        )));
    };
    if response.get("subtype").and_then(Value::as_str) == Some("success") {
        Ok(response.get("response").cloned().unwrap_or(Value::Null))
    } else {
        let message = response
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Claude rejected control_request")
            .to_string();
        Err(RpcControlError::Rejected(format!(
            "Claude rejected {subtype}: {message}"
        )))
    }
}

/// What Longhouse currently knows to be applied on a long-lived Console
/// provider process (Claude, OMP, Codex).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "snake_case")]
pub enum AppliedSetting {
    Known(Option<String>),
    #[default]
    Unknown,
}

/// Durable, launch-scoped record (`<run_dir>/applied-settings.json`) of the
/// live provider process's active model and reasoning effort.
///
/// Write protocol:
/// 1. At spawn, write `Known(initial_model)` and `Known(initial_effort)`.
/// 2. Before sending any live switch RPC, write `Unknown` for the field being
///    changed so a crash or daemon restart mid-switch never assumes the old
///    value is still active.
/// 3. On explicit confirmation, write `Known(new_value)`.
/// 4. On explicit provider rejection (proving the switch did not happen),
///    restore the previous `Known(prev_value)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedSettings {
    #[serde(default)]
    pub model: AppliedSetting,
    #[serde(default)]
    pub effort: AppliedSetting,
    /// Optional concrete default `(model, effort)` reported by the provider at
    /// launch (for example OMP `get_state` or Codex `thread/start`), used when
    /// a later turn resets from an explicit override back to Default (`None`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_default_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_default_effort: Option<String>,
    /// Concrete `(model, effort)` currently active on the live thread (set at
    /// thread open and updated whenever a turn sends an explicit wire model or
    /// effort), persisted so parked slash-command checks agree before and
    /// after recovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_effort: Option<String>,
}

impl AppliedSettings {
    pub fn initial(model: Option<String>, effort: Option<String>) -> Self {
        Self {
            model: AppliedSetting::Known(model),
            effort: AppliedSetting::Known(effort),
            initial_default_model: None,
            initial_default_effort: None,
            active_model: None,
            active_effort: None,
        }
    }

    pub fn path_in(run_dir: &Path) -> PathBuf {
        run_dir.join(APPLIED_SETTINGS_FILE)
    }

    /// Load the durable settings file from `run_dir`.
    ///
    /// Calls `fallback_if_missing` when the file does not exist yet (e.g. a
    /// process started before this file existed), and returns
    /// `AppliedSettings::default()` (both `Unknown`) if the file exists but
    /// cannot be read or parsed.
    pub fn load_or_fallback(
        run_dir: &Path,
        fallback_if_missing: impl FnOnce() -> AppliedSettings,
    ) -> Self {
        let path = Self::path_in(run_dir);
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == ErrorKind::NotFound => fallback_if_missing(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self, run_dir: &Path) -> Result<()> {
        let path = Self::path_in(run_dir);
        let tmp = run_dir.join(format!(".{APPLIED_SETTINGS_FILE}.{}.tmp", Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
        Ok(())
    }
}

/// A Pi-family stream event, reduced to what the Runtime Host reads.
///
/// Pi and OMP restate the whole assistant message on every streamed token:
/// `message_update` carries it twice (`message` and
/// `assistantMessageEvent.partial`, encrypted reasoning included), and
/// `agent_end` repeats every message of the turn. Forwarded verbatim that is
/// quadratic in the length of the message: on 2026-10-05 one OMP turn queued
/// 916 MB of runtime events for a 6.6 MB transcript.
///
/// The Runtime Host takes an assistant message's text from the payload's
/// `live_text`, falling back to the message's text blocks when a stream was
/// joined mid-message; from `message` it otherwise reads only identity and
/// stop reason (server/zerg/services/session_live_previews.py). So an
/// assistant message keeps those and its text blocks, and loses the thinking
/// blocks and signatures that were 99.9% of its bytes (0.23 MB of text in
/// 394 MB of messages that day). The host never reads `assistantMessageEvent`,
/// `agent_end`'s `messages`, or `turn_end`'s `toolResults`.
///
/// Tool previews read a call's arguments and the text of its result, of which
/// the host keeps the last `MAX_TOOL_TAIL_LINES` lines. OMP sends the whole
/// output so far with every update (1,127 updates, 18 MB in one turn on
/// 2026-12-28), so a result is cut here to the tail the host would keep, and a
/// long argument string to its head. The transcript has both in full.
pub fn runtime_stream_event(event: &Value) -> Value {
    let Some(object) = event.as_object() else {
        return event.clone();
    };
    let event_type = object.get("type").and_then(Value::as_str);
    let mut reduced = serde_json::Map::with_capacity(object.len());
    for (key, value) in object {
        match key.as_str() {
            "assistantMessageEvent" => {}
            "messages" if event_type == Some("agent_end") => {}
            "toolResults" if event_type == Some("turn_end") => {}
            "message" if value.get("role").and_then(Value::as_str) == Some("assistant") => {
                let mut kept: serde_json::Map<String, Value> =
                    ["id", "role", "stopReason", "errorMessage"]
                        .into_iter()
                        .filter_map(|field| Some((field.to_owned(), value.get(field)?.clone())))
                        .collect();
                match value.get("content") {
                    Some(Value::Array(blocks)) => {
                        let text = blocks
                            .iter()
                            .filter(|block| {
                                block.get("type").and_then(Value::as_str) == Some("text")
                            })
                            .cloned()
                            .collect();
                        kept.insert("content".to_owned(), Value::Array(text));
                    }
                    Some(content @ Value::String(_)) => {
                        kept.insert("content".to_owned(), content.clone());
                    }
                    _ => {}
                }
                reduced.insert(key.clone(), Value::Object(kept));
            }
            "result" | "partialResult" if is_tool_event(event_type) => {
                reduced.insert(key.clone(), tool_result_tail(value));
            }
            "args" if is_tool_event(event_type) => {
                reduced.insert(key.clone(), with_short_strings(value));
            }
            _ => {
                reduced.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(reduced)
}

/// A live row shows the start of a long argument; an edit's whole file does not
/// need to travel for it.
const MAX_LIVE_ARG_CHARS: usize = 2_000;

fn is_tool_event(event_type: Option<&str>) -> bool {
    matches!(
        event_type,
        Some("tool_execution_start" | "tool_execution_update" | "tool_execution_end")
    )
}

/// A tool result as the host's previews read it: its text, cut to the tail, as a
/// plain string. The host prints any other shape as JSON, so every live OMP and
/// Pi tool row showed `{"content":[{"text":...` instead of the output.
fn tool_result_tail(result: &Value) -> Value {
    let text = match result {
        Value::String(text) => text.clone(),
        _ => match result.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect(),
            // No text to show, and no shape to guess at.
            _ => return Value::Null,
        },
    };
    let tail = crate::status_slot::bounded_tool_tail(&text).unwrap_or_default();
    Value::String(tail)
}

fn with_short_strings(value: &Value) -> Value {
    match value {
        Value::String(text) => match text.char_indices().nth(MAX_LIVE_ARG_CHARS) {
            Some((end, _)) => Value::String(format!("{}…", &text[..end])),
            None => value.clone(),
        },
        Value::Array(items) => items.iter().map(with_short_strings).collect(),
        Value::Object(fields) => fields
            .iter()
            .map(|(key, field)| (key.clone(), with_short_strings(field)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        _ => value.clone(),
    }
}

/// Whether a Pi/OMP RPC `message_update` frame only carries non-text deltas
/// (`thinking_*` or `toolcall_*`) that `runtime_stream_event` strips to `[]`.
pub fn is_non_text_rpc_message_update(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("message_update")
        && matches!(
            event
                .pointer("/assistantMessageEvent/type")
                .and_then(Value::as_str),
            Some(
                "thinking_start"
                    | "thinking_delta"
                    | "thinking_end"
                    | "toolcall_start"
                    | "toolcall_delta"
                    | "toolcall_end"
            )
        )
}

/// The reply text of a Pi-family assistant message in flight, kept per text
/// block (the `contentIndex` its updates name).
///
/// OMP and Pi build each stream event from a partial message the provider
/// keeps writing to while the event waits in the agent loop's queue. On
/// 2026-12-09 a real OMP turn's `message_start` already held the first chunk
/// ("PROOFSTART") that the following `text_delta` then delivered again, and
/// web and iOS streamed "PROOFSTARTPROOFSTART" while the saved transcript had
/// it once. So text never comes from a snapshot plus deltas: an update that
/// restates the message (RPC `message_update` does) replaces the text, and
/// a delta-only stream restarts a block at its `text_start`, dropping what an
/// earlier snapshot said that block held.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplyText {
    blocks: std::collections::BTreeMap<u64, String>,
    text: String,
}

impl ReplyText {
    /// The text a whole message states (`message_start`, `message_end`).
    pub fn from_message(message: &Value) -> Self {
        let mut reply = Self::default();
        match message.get("content") {
            Some(Value::String(text)) => {
                reply.blocks.insert(0, text.clone());
            }
            Some(Value::Array(content)) => {
                for (index, block) in content.iter().enumerate() {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        reply.blocks.insert(index as u64, text.to_string());
                    }
                }
            }
            _ => {}
        }
        reply.join();
        reply
    }

    /// Take one `message_update`.
    pub fn observe_update(&mut self, event: &Value) {
        if let Some(message) = event
            .get("message")
            .filter(|message| message.get("content").is_some())
        {
            *self = Self::from_message(message);
            return;
        }
        let Some(update) = event.get("assistantMessageEvent") else {
            return;
        };
        let named = update.get("contentIndex").and_then(Value::as_u64);
        let newest = self.blocks.keys().next_back().copied();
        match update.get("type").and_then(Value::as_str) {
            Some("text_start") => {
                let index = named.unwrap_or_else(|| newest.map_or(0, |last| last + 1));
                self.blocks.insert(index, String::new());
            }
            Some("text_delta") => {
                let Some(delta) = update.get("delta").and_then(Value::as_str) else {
                    return;
                };
                let index = named.or(newest).unwrap_or(0);
                self.blocks.entry(index).or_default().push_str(delta);
            }
            Some("text_end") => {
                let (Some(index), Some(content)) = (
                    named.or(newest),
                    update.get("content").and_then(Value::as_str),
                ) else {
                    return;
                };
                self.blocks.insert(index, content.to_string());
            }
            _ => return,
        }
        self.join();
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    fn join(&mut self) {
        self.text = self.blocks.values().map(String::as_str).collect();
    }
}

impl From<&str> for ReplyText {
    fn from(text: &str) -> Self {
        Self::from_message(&json!({ "content": text }))
    }
}

/// The model's thinking for the assistant message in flight, accumulated from
/// the `thinking_delta` updates that `runtime_stream_event` strips out of the
/// posted stream event. It is posted on its own, labelled `thinking`, so the
/// host never takes it for reply text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThinkingTracker {
    text: String,
    seq: u64,
    unposted: bool,
}

impl ThinkingTracker {
    /// Take one stdout event (`seq` is its line number). A new assistant
    /// message, run or thinking block starts a new thinking text; a
    /// `thinking_delta` extends it, up to the shared live-text cap.
    ///
    /// A block is its own thought: OMP over a Cursor model streams the whole
    /// turn as one assistant message, so a text kept for the message would
    /// run every thought of the turn together.
    pub fn observe(&mut self, seq: u64, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("agent_start") => self.text.clear(),
            Some("message_start")
                if event.pointer("/message/role").and_then(Value::as_str) == Some("assistant") =>
            {
                self.text.clear();
            }
            Some("message_update") => {
                let update = event.get("assistantMessageEvent");
                match update
                    .and_then(|update| update.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("thinking_delta") => {}
                    Some("thinking_start") => {
                        self.text.clear();
                        return;
                    }
                    _ => return,
                }
                let Some(delta) = update
                    .and_then(|update| update.get("delta"))
                    .and_then(Value::as_str)
                    .filter(|delta| !delta.is_empty())
                else {
                    return;
                };
                crate::status_slot::append_live_text(&mut self.text, delta);
                self.seq = seq;
                self.unposted = true;
            }
            _ => {}
        }
    }

    /// The text to post now (its sequence number and the cumulative text), once
    /// per batch of events and only if a delta arrived since the last post.
    pub fn take_unposted(&mut self) -> Option<(u64, &str)> {
        if !std::mem::take(&mut self.unposted) || self.text.is_empty() {
            return None;
        }
        Some((self.seq, &self.text))
    }
}

pub const MAX_RETAINED_RPC_STDOUT_BYTES: u64 = 4 * 1024 * 1024;
const RETAINED_RPC_STDOUT_TAIL_BYTES: u64 = 1024 * 1024;

/// Bound a finished RPC run's `stdout.log` to its trailing complete lines once
/// the turn has closed so multi-hundred-MB token-delta logs do not accumulate.
pub fn compact_retained_stdout_log(path: &Path) {
    use std::io::{Seek, SeekFrom};
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_RETAINED_RPC_STDOUT_BYTES {
        return;
    }
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let start = meta.len().saturating_sub(RETAINED_RPC_STDOUT_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    let mut tail = Vec::new();
    if file.read_to_end(&mut tail).is_err() {
        return;
    }
    let slice = match tail.iter().position(|&b| b == b'\n') {
        Some(pos) if pos + 1 < tail.len() => &tail[pos + 1..],
        _ => &tail[..],
    };
    let temp = path.with_extension("log.compact.tmp");
    if std::fs::write(&temp, slice).is_ok() {
        let _ = std::fs::rename(&temp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_stop_wins_over_native_error_then_exit_status() {
        let mut evidence = RpcTurnEvidence {
            cancelled: true,
            error: Some("request rejected"),
            exit_failed: true,
            output_drained: true,
            source_bound: true,
            source_drain_error: None,
            identity_confirmed: true,
        };
        assert_eq!(
            evidence.terminal_override("Pi"),
            Some(("run_cancelled", None))
        );
        evidence.cancelled = false;
        assert_eq!(
            evidence.terminal_override("Pi"),
            Some(("run_failed", Some("request rejected".into())))
        );
    }

    use std::os::unix::fs::OpenOptionsExt;

    #[test]
    fn reply_text_keeps_each_block_and_restarts_one_at_its_text_start() {
        let mut reply = ReplyText::from_message(&json!({"content": [
            {"type": "thinking", "thinking": "hm"},
            {"type": "text", "text": "Hel"}
        ]}));
        assert_eq!(reply.as_str(), "Hel");
        let update = |kind: &str, index: u64, delta: &str| json!({"type": "message_update", "assistantMessageEvent": {"type": kind, "contentIndex": index, "delta": delta}});
        reply.observe_update(&update("text_start", 1, ""));
        reply.observe_update(&update("text_delta", 1, "Hello"));
        reply.observe_update(&update("thinking_delta", 0, "ignored"));
        reply.observe_update(&update("text_start", 3, ""));
        reply.observe_update(&update("text_delta", 3, " again"));
        assert_eq!(reply.as_str(), "Hello again");
        reply.observe_update(&json!({"type": "message_update", "assistantMessageEvent":
            {"type": "text_end", "contentIndex": 3, "content": " again."}}));
        assert_eq!(reply.as_str(), "Hello again.");
        // An update that restates the message is the text.
        reply.observe_update(&json!({"type": "message_update", "message": {"content": [{"type": "text", "text": "Hi"}]}}));
        assert_eq!(reply.as_str(), "Hi");
        // Deltas without a block index extend the newest block.
        let mut bare = ReplyText::default();
        bare.observe_update(&json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "a"}}));
        bare.observe_update(&json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "b"}}));
        assert_eq!(bare.as_str(), "ab");
    }

    fn fifo_with_reader(dir: &Path) -> (PathBuf, File) {
        let fifo = dir.join(RPC_STDIN);
        create_fifo(&fifo).unwrap();
        // The provider's side: opened read-write, so the pipe never sees EOF.
        let reader = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        (fifo, reader)
    }

    #[tokio::test]
    async fn a_steer_carries_inline_images_and_waits_for_the_response() {
        let temp = tempfile::tempdir().unwrap();
        let (fifo, mut reader) = fifo_with_reader(temp.path());
        let stdout = temp.path().join("stdout.log");
        std::fs::write(&stdout, "").unwrap();
        let image = temp.path().join("shot.png");
        std::fs::write(&image, [1u8, 2, 3]).unwrap();
        let provider = {
            let stdout = stdout.clone();
            std::thread::spawn(move || {
                let mut seen = Vec::new();
                let mut chunk = [0u8; 4096];
                for _ in 0..200 {
                    if let Ok(read) = reader.read(&mut chunk) {
                        seen.extend_from_slice(&chunk[..read]);
                    }
                    if seen.ends_with(b"\n") {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                let command: Value = serde_json::from_slice(&seen).unwrap();
                let response = json!({
                    "id": command["id"], "type": "response", "command": "steer", "success": true
                });
                std::fs::write(&stdout, format!("{response}\n")).unwrap();
                command
            })
        };

        steer(&fifo, &stdout, "look", &[image]).await.unwrap();

        let command = provider.join().unwrap();
        assert_eq!(command["type"], "steer");
        assert_eq!(command["message"], "look");
        assert_eq!(command["images"][0]["mimeType"], "image/png");
        assert_eq!(command["images"][0]["data"], "AQID");
    }

    #[tokio::test]
    async fn a_provider_that_stops_reading_fails_the_write_instead_of_holding_it_forever() {
        // 2026-10-01: stock OMP stopped reading its stdin mid-prompt and the engine's
        // blocking write held the launch for 28 minutes, until the engine restarted.
        let temp = tempfile::tempdir().unwrap();
        let (fifo, _reader_that_never_reads) = fifo_with_reader(temp.path());
        let command = json!({"type": "prompt", "message": "x".repeat(2 * 1024 * 1024)});

        let started = Instant::now();
        let error = write_command_within(&fifo, &command, Duration::from_millis(300))
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("stopped reading its RPC stdin"),
            "{error:#}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_write_with_no_clock_outlasts_a_stall_and_ends_when_the_provider_is_gone() {
        // A prompt delivered after its turn was acknowledged holds no reply,
        // so a provider slowed by its host is waited for, and its exit (or
        // Stop, which ends it) is what fails the write.
        let temp = tempfile::tempdir().unwrap();
        let (fifo, reader_that_never_reads) = fifo_with_reader(temp.path());
        let command = json!({"type": "prompt", "message": "x".repeat(2 * 1024 * 1024)});
        let write = tokio::spawn({
            let fifo = fifo.clone();
            async move { write_command_until_taken(&fifo, &command).await }
        });

        // Past the stall clock the other writes keep: none applies here.
        tokio::time::sleep(COMMAND_WRITE_STALL + Duration::from_millis(500)).await;
        assert!(
            !write.is_finished(),
            "no clock gave up on a living provider"
        );

        drop(reader_that_never_reads);
        let error = tokio::time::timeout(Duration::from_secs(5), write)
            .await
            .expect("the provider's exit ends the write")
            .unwrap()
            .unwrap_err();
        assert!(fifo_provider_is_gone(&error), "{error:#}");
    }

    #[tokio::test]
    async fn a_provider_that_drains_slowly_is_not_a_stall() {
        // The bound is on progress, not on the transfer: a frame bigger than the
        // pipe buffer is accepted so long as bytes keep being taken.
        let temp = tempfile::tempdir().unwrap();
        let (fifo, mut reader) = fifo_with_reader(temp.path());
        let command = json!({"type": "prompt", "message": "y".repeat(600 * 1024)});
        let expected = serde_json::to_vec(&command).unwrap().len() + 1;
        let drain = std::thread::spawn(move || {
            let mut seen = 0_usize;
            let mut chunk = vec![0_u8; 16 * 1024];
            let mut idle_polls = 0;
            while seen < expected && idle_polls < 400 {
                match reader.read(&mut chunk) {
                    Ok(read) if read > 0 => {
                        seen += read;
                        idle_polls = 0;
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    _ => {
                        idle_polls += 1;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            seen
        });

        write_command_within(&fifo, &command, Duration::from_millis(500))
            .await
            .unwrap();

        assert_eq!(drain.join().unwrap(), expected);
    }

    #[tokio::test]
    async fn writing_to_a_fifo_nobody_holds_open_fails_at_once() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join(RPC_STDIN);
        create_fifo(&fifo).unwrap();

        let error = write_command(&fifo, &json!({"type": "get_state"}))
            .await
            .unwrap_err();

        assert!(
            error.to_string().contains("no provider process"),
            "{error:#}"
        );
    }
    #[tokio::test]
    async fn close_input_unlinks_fifo_without_sending_abort() {
        let temp = tempfile::tempdir().unwrap();
        let (fifo, mut reader) = fifo_with_reader(temp.path());
        let input = ConsoleRpcInput::new(fifo.clone());

        input.close_input().await.unwrap();

        assert!(!fifo.exists());
        let mut bytes = [0_u8; 128];
        let error = reader.read(&mut bytes).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WouldBlock);
    }

    #[tokio::test]
    async fn abort_sends_an_explicit_abort_command() {
        let temp = tempfile::tempdir().unwrap();
        let (fifo, mut reader) = fifo_with_reader(temp.path());

        abort(&fifo).await.unwrap();

        let mut bytes = [0_u8; 128];
        let count = reader.read(&mut bytes).unwrap();
        let command: Value = serde_json::from_slice(&bytes[..count - 1]).unwrap();
        assert_eq!(command, json!({"type": "abort"}));
    }
    #[tokio::test]
    async fn abort_tolerates_missing_or_readerless_fifo() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing.fifo");
        abort(&missing).await.unwrap();

        let readerless = temp.path().join("readerless.fifo");
        create_fifo(&readerless).unwrap();
        abort(&readerless).await.unwrap();
    }

    #[test]
    fn ready_is_the_providers_own_frame_not_anything_on_stdout() {
        let temp = tempfile::tempdir().unwrap();
        let stdout = temp.path().join("stdout.log");
        assert!(ready_frame(&stdout).is_none(), "no file yet");
        std::fs::write(
            &stdout,
            "{\"type\":\"advisor_cost_changed\"}\n{\"type\":\"rea",
        )
        .unwrap();
        assert!(
            ready_frame(&stdout).is_none(),
            "a partial frame is not ready"
        );
        std::fs::write(&stdout, "{\"type\":\"ready\",\"protocolVersion\":\"1\"}\n").unwrap();
        assert!(ready_frame(&stdout).is_some());
    }

    #[test]
    fn age_since_reads_an_rfc3339_instant() {
        let an_hour_ago = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        let age = age_since_rfc3339(&an_hour_ago).unwrap();
        assert!(age >= Duration::from_secs(3590) && age <= Duration::from_secs(3700));
        assert!(age_since_rfc3339("yesterday").is_none());
    }

    /// A streamed token must not restate the message's reasoning, which was
    /// nearly all of its bytes, while every field the Runtime Host reads
    /// survives. The visible text is still restated, as `live_text` already is.
    #[test]
    fn runtime_stream_event_keeps_what_the_runtime_host_reads_and_no_repeated_message() {
        let reasoning = "r".repeat(50_000);
        let message = json!({
            "id": "msg-1",
            "role": "assistant",
            "stopReason": null,
            "content": [
                {"type": "thinking", "thinking": "", "thinkingSignature": reasoning},
                {"type": "text", "text": "Hello"}
            ],
            "usage": {"input": 1, "output": 2}
        });
        let update = json!({
            "type": "message_update",
            "message": message,
            "assistantMessageEvent": {"type": "text_delta", "contentIndex": 1, "delta": "o", "partial": message}
        });

        let reduced = runtime_stream_event(&update);

        // Identity, stop reason and the text blocks the host falls back to
        // when it has no live_text; never the reasoning.
        assert_eq!(
            reduced,
            json!({
                "type": "message_update",
                "message": {
                    "id": "msg-1",
                    "role": "assistant",
                    "stopReason": null,
                    "content": [{"type": "text", "text": "Hello"}]
                }
            })
        );
        assert!(serde_json::to_vec(&reduced).unwrap().len() < 200);

        let agent_end = json!({"type": "agent_end", "willContinue": false, "messages": [message]});
        assert_eq!(
            runtime_stream_event(&agent_end),
            json!({"type": "agent_end", "willContinue": false})
        );

        // Not the streamed assistant message: kept whole.
        let user = json!({"type": "message_end", "message": {"role": "user", "content": "do it"}});
        assert_eq!(runtime_stream_event(&user), user);
        let tool = json!({
            "type": "tool_execution_end",
            "toolCallId": "call-1",
            "toolName": "bash",
            "result": {"content": [{"type": "text", "text": "ok"}]},
            "isError": false
        });
        assert_eq!(
            runtime_stream_event(&tool)["result"],
            json!("ok"),
            "a preview prints any other shape as JSON"
        );
    }

    #[test]
    fn a_live_tool_event_carries_the_tail_of_its_output_and_the_head_of_its_arguments() {
        let output = (0..5_000)
            .map(|n| format!("line {n}\n"))
            .collect::<String>();
        let event = json!({
            "type": "tool_execution_update",
            "toolCallId": "call-1",
            "toolName": "write",
            "args": {"path": "a.txt", "content": "é".repeat(50_000), "nested": [{"n": 1}]},
            "partialResult": {"content": [{"type": "text", "text": output}], "details": {"async": {}}}
        });
        let sent = runtime_stream_event(&event);
        let tail = sent["partialResult"].as_str().unwrap();
        assert!(tail.ends_with("line 4999"), "{tail}");
        assert!(!tail.contains("line 1\n"));
        assert_eq!(sent["args"]["path"], "a.txt");
        assert_eq!(sent["args"]["nested"], json!([{"n": 1}]));
        assert_eq!(
            sent["args"]["content"].as_str().unwrap().chars().count(),
            MAX_LIVE_ARG_CHARS + 1
        );
        let (before, after) = (event.to_string().len(), sent.to_string().len());
        assert!(after < 10_000 && before > 100_000, "{before} -> {after}");
    }

    #[test]
    fn non_text_rpc_message_updates_are_identified_for_outbox_elision() {
        for kind in [
            "thinking_start",
            "thinking_delta",
            "thinking_end",
            "toolcall_start",
            "toolcall_delta",
            "toolcall_end",
        ] {
            let ev = json!({
                "type": "message_update",
                "assistantMessageEvent": {"type": kind, "delta": "x"}
            });
            assert!(is_non_text_rpc_message_update(&ev), "{kind}");
        }
        let text_delta = json!({
            "type": "message_update",
            "assistantMessageEvent": {"type": "text_delta", "delta": "hello"}
        });
        assert!(!is_non_text_rpc_message_update(&text_delta));
        let bare_update = json!({"type": "message_update", "delta": "hello"});
        assert!(!is_non_text_rpc_message_update(&bare_update));
    }

    #[test]
    fn thinking_tracker_accumulates_deltas_and_posts_once_per_batch() {
        let delta = |text: &str| json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": text}});
        let mut tracker = ThinkingTracker::default();
        tracker.observe(1, &delta("weigh "));
        tracker.observe(2, &delta("it"));
        assert_eq!(tracker.take_unposted(), Some((2, "weigh it")));
        assert_eq!(tracker.take_unposted(), None, "already posted");
        tracker.observe(3, &json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "reply"}}));
        assert_eq!(
            tracker.take_unposted(),
            None,
            "reply text is never thinking"
        );
        tracker.observe(
            4,
            &json!({"type": "message_start", "message": {"role": "assistant"}}),
        );
        tracker.observe(5, &delta("next"));
        assert_eq!(
            tracker.take_unposted(),
            Some((5, "next")),
            "a new message starts a new text"
        );
    }

    #[test]
    fn thinking_tracker_starts_a_new_text_for_each_thinking_block() {
        let update = |kind: &str, delta: &str| json!({"type": "message_update", "assistantMessageEvent": {"type": kind, "delta": delta}});
        let mut tracker = ThinkingTracker::default();
        tracker.observe(1, &update("thinking_start", ""));
        tracker.observe(2, &update("thinking_delta", "Reading the config."));
        assert_eq!(tracker.take_unposted(), Some((2, "Reading the config.")));
        // One assistant message, a tool round inside it, then the next thought (OMP over Cursor).
        tracker.observe(3, &update("thinking_end", ""));
        tracker.observe(4, &update("thinking_start", ""));
        assert_eq!(
            tracker.take_unposted(),
            None,
            "an empty block posts nothing"
        );
        tracker.observe(5, &update("thinking_delta", "Checking the tests."));
        assert_eq!(
            tracker.take_unposted(),
            Some((5, "Checking the tests.")),
            "the next block is its own thought"
        );
    }

    #[test]
    fn thinking_tracker_stays_within_the_live_text_cap() {
        let mut tracker = ThinkingTracker::default();
        let big = "x".repeat(crate::status_slot::MAX_LIVE_TEXT_BYTES);
        let delta = |text: &str| json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": text}});
        tracker.observe(1, &delta(&big));
        tracker.observe(2, &delta("more"));
        let (_, text) = tracker.take_unposted().unwrap();
        assert_eq!(text.len(), crate::status_slot::MAX_LIVE_TEXT_BYTES);
    }

    #[test]
    fn ready_frame_reports_omp_rpc_protocol_versions() {
        let temp = tempfile::tempdir().unwrap();
        let stdout = temp.path().join("stdout.log");
        std::fs::write(&stdout, "{\"type\":\"ready\",\"protocolVersion\":\"1\"}\n").unwrap();
        let legacy = ready_frame(&stdout).unwrap();
        assert_eq!(legacy.protocol_version, None);
        assert!(!legacy.supports_protocol(OMP_RPC_PROTOCOL_V2));

        std::fs::write(
            &stdout,
            format!(
                "{}\n",
                json!({
                    "type": "ready",
                    "protocolVersion": 1,
                    "supportedProtocolVersions": [1, 2],
                    "maxFrameBytes": RPC_FRAME_LIMIT_BYTES,
                    "maxReassembledFrameBytes": RPC_MAX_REASSEMBLED_FRAME_BYTES,
                })
            ),
        )
        .unwrap();
        let ready = ready_frame(&stdout).unwrap();
        assert_eq!(ready.protocol_version, Some(1));
        assert_eq!(ready.supported_protocol_versions, vec![1, 2]);
        assert_eq!(ready.max_frame_bytes, Some(RPC_FRAME_LIMIT_BYTES as u64));
        assert_eq!(
            ready.max_reassembled_frame_bytes,
            Some(RPC_MAX_REASSEMBLED_FRAME_BYTES as u64)
        );
        assert!(ready.supports_protocol(OMP_RPC_PROTOCOL_V2));
    }

    fn chunked_rpc_lines(event: &Value) -> Vec<Vec<u8>> {
        use base64::Engine as _;
        let payload = serde_json::to_vec(event).unwrap();
        assert!(payload.len() > RPC_FRAME_LIMIT_BYTES);
        let pieces = payload.chunks(RPC_CHUNK_PAYLOAD_BYTES).collect::<Vec<_>>();
        let count = pieces.len();
        let byte_length = payload.len();
        assert!(count >= 2);
        pieces
            .into_iter()
            .enumerate()
            .map(|(index, piece)| {
                serde_json::to_vec(&json!({
                    "type": "rpc_chunk",
                    "chunkId": "rpc-1",
                    "index": index,
                    "count": count,
                    "byteLength": byte_length,
                    "data": base64::engine::general_purpose::STANDARD.encode(piece),
                }))
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn rpc_chunk_decoder_reassembles_a_large_omp_v2_frame() {
        let event = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "done"}],
                "padding": "x".repeat(RPC_FRAME_LIMIT_BYTES),
            },
        });
        let lines = chunked_rpc_lines(&event);
        let expected_raw: u64 = lines.iter().map(|line| line.len() as u64 + 1).sum();
        let mut decoder = RpcFrameDecoder::default();
        for (index, line) in lines.iter().enumerate() {
            let decoded = decoder.decode_line(line);
            if index + 1 < lines.len() {
                assert_eq!(decoded, DecodedRpcLine::Incomplete);
                assert!(decoder.buffered_bytes() > 0);
            } else {
                match decoded {
                    DecodedRpcLine::Frame { value, raw_bytes } => {
                        assert_eq!(value, event);
                        assert_eq!(raw_bytes, expected_raw);
                    }
                    other => panic!("expected the reassembled frame, got {other:?}"),
                }
                assert_eq!(decoder.buffered_bytes(), 0);
            }
        }
    }

    #[test]
    fn rpc_chunk_decoder_rejects_interrupted_and_mismatched_sequences() {
        let event = json!({
            "type": "message_end",
            "padding": "x".repeat(RPC_FRAME_LIMIT_BYTES),
        });
        let lines = chunked_rpc_lines(&event);

        let mut decoder = RpcFrameDecoder::default();
        assert!(matches!(
            decoder.decode_line(&lines[0]),
            DecodedRpcLine::Incomplete
        ));
        assert!(matches!(
            decoder.decode_line(br#"{"type":"turn_end"}"#),
            DecodedRpcLine::Malformed(_)
        ));
        assert_eq!(decoder.buffered_bytes(), 0);

        let mut decoder = RpcFrameDecoder::default();
        assert!(matches!(
            decoder.decode_line(&lines[1]),
            DecodedRpcLine::Malformed(_)
        ));

        let mut decoder = RpcFrameDecoder::default();
        assert!(matches!(
            decoder.decode_line(&lines[0]),
            DecodedRpcLine::Incomplete
        ));
        let mut wrong: Value = serde_json::from_slice(&lines[1]).unwrap();
        wrong["chunkId"] = json!("rpc-2");
        assert!(matches!(
            decoder.decode_line(&serde_json::to_vec(&wrong).unwrap()),
            DecodedRpcLine::Malformed(_)
        ));
        assert_eq!(decoder.buffered_bytes(), 0);
    }

    #[test]
    fn find_response_reassembles_a_chunked_response() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stdout.log");
        let event = json!({
            "id": "longhouse-steer-1",
            "type": "response",
            "command": "steer",
            "success": true,
            "data": {"padding": "x".repeat(RPC_FRAME_LIMIT_BYTES)},
        });
        let mut contents = Vec::new();
        for line in chunked_rpc_lines(&event) {
            contents.extend_from_slice(&line);
            contents.push(b'\n');
        }
        std::fs::write(&path, contents).unwrap();
        assert_eq!(find_response(&path, 0, "longhouse-steer-1"), Some(event));
    }

    #[test]
    fn compact_retained_stdout_log_trims_oversized_logs_on_line_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stdout.log");
        let line = format!("{}\n", "x".repeat(1023));
        let count = (MAX_RETAINED_RPC_STDOUT_BYTES as usize / line.len()) + 512;
        std::fs::write(&path, line.repeat(count)).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > MAX_RETAINED_RPC_STDOUT_BYTES);

        compact_retained_stdout_log(&path);

        let compacted = std::fs::read_to_string(&path).unwrap();
        assert!(compacted.len() as u64 <= RETAINED_RPC_STDOUT_TAIL_BYTES);
        assert!(compacted.starts_with('x'));
        assert!(compacted.ends_with('\n'));
    }
}
