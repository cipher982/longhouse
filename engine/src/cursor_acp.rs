//! Turn-scoped Cursor Console adapter over native `cursor-agent acp` (JSON-RPC
//! 2.0 over stdio).
//!
//! One `cursor-agent acp` process runs for the duration of a single Console
//! turn and exits cleanly when the turn finishes (stdin EOF -> rc=0), so zero
//! idle provider processes remain between turns. Follow-up turns spawn a fresh
//! `cursor-agent acp` process and call `session/load` with the stored session
//! id, which restores full model context on real `cursor-agent 2026.11.22`
//! without injecting any synthetic history wrapper into the user prompt.
//!
//! Unlike `cursor_print` (which waits for Cursor's undocumented `store.db` to
//! flush whole at exit and relies on fail-closed receipt alignment), this
//! adapter streams typed ACP `session/update` events straight to the live
//! preview socket and writes clean, timestamped canonical JSONL lines directly
//! to `~/.longhouse/agent/cursor-acp-source/<session_id>/<run_id>.jsonl` so
//! both the Machine Agent and the hosted normalizer render the exact turn with
//! real UTC timestamps.
//!
//! Legacy sessions whose native store already lives under `~/.cursor/chats/`
//! cannot be `session/load`ed by `cursor-agent acp` (ACP stores live under
//! `~/.cursor/acp-sessions/`), so `turn_start` keeps routing those to
//! `cursor_print` while all new and ACP-backed Cursor Console sessions run here.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;
use uuid::Uuid;

use crate::console_adapter::{claim_process_liveness, read_growth, stderr_tail, ClaimLiveness};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;

pub const CURSOR_ACP_ADAPTER: &str = "cursor_acp";

const PROMPTS_SIDECAR: &str = "acp-prompts.jsonl";
const CLOSING_MARKER: &str = "acp-closing";
const ANSWERED_PERMISSIONS_FILE: &str = "answered-permissions.json";
const INITIALIZE_ID: i64 = 1;
const AUTHENTICATE_ID: i64 = 2;
const SESSION_OPEN_ID: i64 = 3;
const SET_MODEL_ID: i64 = 4;
const FIRST_PROMPT_ID: i64 = 5;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(45);

static CURSOR_ACP_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "cursor",
    adapter: CURSOR_ACP_ADAPTER,
    tag: "cursor-acp",
    lifetime: "one_shot",
};

#[derive(Clone, Debug)]
pub struct CursorAcpRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub cursor_bin: String,
    pub prompt: String,
    pub image_paths: Vec<PathBuf>,
    pub resume_provider_thread_id: Option<String>,
    pub model: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct CursorAcpRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: String,
    pub launch_id: String,
    pub pid: u32,
    pub process_group_id: i32,
    pub stdout_path: String,
    pub stderr_path: String,
    pub transcript_path: String,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct CursorAcpSink {
    run: ConsoleRun,
    provider_thread_id: String,
}

impl std::ops::Deref for CursorAcpSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

/// True when `provider_thread_id` belongs to a legacy `~/.cursor/chats/` store
/// (created by `--print` or interactive Helm TUI) rather than ACP. Cursor CLI
/// keeps the two stores separate, so `session/load` rejects legacy chat ids.
pub fn is_legacy_cursor_chat_store(provider_thread_id: &str) -> bool {
    crate::cursor_visibility::configured_cursor_store(provider_thread_id)
        .is_some_and(|db| db.is_file())
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn validate_uuid(value: &str, field: &str) -> Result<()> {
    Uuid::parse_str(value).with_context(|| format!("{field} must be a UUID"))?;
    Ok(())
}

fn set_private_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn private_output_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

fn append_private_line(path: &Path, value: &Value) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

fn create_fifo(path: &Path) -> Result<()> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    if rc != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error).with_context(|| format!("creating FIFO {}", path.display()));
        }
    }
    Ok(())
}

fn open_fifo_rw(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("opening FIFO {}", path.display()))
}

fn write_rpc_line(fifo: &mut File, message: &Value) -> Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    fifo.write_all(&line)?;
    fifo.flush()?;
    Ok(())
}

fn acp_run_dir(session_id: &str, run_id: &str) -> Result<PathBuf> {
    Ok(crate::config::get_agent_dir()?
        .join("cursor-acp")
        .join(session_id)
        .join(run_id))
}

fn acp_transcript_path(session_id: &str, run_id: &str) -> Result<PathBuf> {
    Ok(crate::config::get_agent_dir()?
        .join("cursor-acp-source")
        .join(session_id)
        .join(format!("{run_id}.jsonl")))
}

fn prompt_blocks(text: &str, image_paths: &[PathBuf]) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for path in image_paths {
        let bytes =
            std::fs::read(path).with_context(|| format!("reading image {}", path.display()))?;
        let mime = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("png") => "image/png",
            Some("jpg" | "jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            _ => "application/octet-stream",
        };
        blocks.push(json!({
            "type": "image",
            "data": BASE64_STANDARD.encode(bytes),
            "mimeType": mime,
        }));
    }
    if !text.is_empty() || blocks.is_empty() {
        blocks.push(json!({
            "type": "text",
            "text": text,
        }));
    }
    Ok(blocks)
}

fn select_allow_option(options: &[Value]) -> Option<String> {
    let find = |needle: &str| {
        options.iter().find_map(|option| {
            let id = option.get("optionId").and_then(Value::as_str)?;
            id.contains(needle).then(|| id.to_string())
        })
    };
    find("allow-once")
        .or_else(|| find("allow_once"))
        .or_else(|| find("allow"))
        .or_else(|| {
            options
                .first()
                .and_then(|option| option.get("optionId"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
}

fn resolve_acp_model_id(session_result: &Value, requested: &str) -> Option<String> {
    let wanted = requested.trim();
    if wanted.is_empty() {
        return None;
    }
    let candidates = session_result
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("modelId").and_then(Value::as_str))
        .chain(
            session_result
                .get("configOptions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|opt| opt.get("id").and_then(Value::as_str) == Some("model"))
                .filter_map(|opt| opt.get("options").and_then(Value::as_array))
                .flatten()
                .filter_map(|entry| entry.get("value").and_then(Value::as_str)),
        )
        .collect::<Vec<_>>();
    if let Some(exact) = candidates.iter().copied().find(|id| *id == wanted) {
        return Some(exact.to_string());
    }
    if let Some(prefix_match) = candidates
        .iter()
        .copied()
        .find(|id| id.split('[').next() == Some(wanted))
    {
        return Some(prefix_match.to_string());
    }
    Some(wanted.to_string())
}

fn record_prompt_id(run_dir: &Path, id: i64, kind: &str) -> Result<()> {
    append_private_line(
        &run_dir.join(PROMPTS_SIDECAR),
        &json!({ "id": id, "kind": kind }),
    )
}

fn load_issued_prompt_ids(run_dir: &Path) -> HashSet<i64> {
    let Ok(file) = File::open(run_dir.join(PROMPTS_SIDECAR)) else {
        return HashSet::new();
    };
    let mut ids = HashSet::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(value) = serde_json::from_str::<Value>(&line) {
            if let Some(id) = value.get("id").and_then(Value::as_i64) {
                ids.insert(id);
            }
        }
    }
    ids
}

fn next_prompt_id(run_dir: &Path) -> i64 {
    load_issued_prompt_ids(run_dir)
        .into_iter()
        .max()
        .map_or(FIRST_PROMPT_ID, |id| id + 1)
}

/// Tracks open tool calls and streaming assistant/thinking buffers for one turn
/// so live previews and the durable JSONL transcript stay clean and ordered.
#[derive(Default)]
struct AcpTurnState {
    next_msg_index: u64,
    next_thought_index: u64,
    assistant_buf: String,
    assistant_started_at: Option<String>,
    thought_buf: String,
    thought_started_at: Option<String>,
    tools: HashMap<String, ToolState>,
    emitted_tool_calls: HashSet<String>,
    emitted_tool_results: HashSet<String>,
    prompt_replies: HashMap<i64, String>,
    /// JSON-serialized ids of `session/request_permission` calls already
    /// answered for this turn (persisted in `answered-permissions.json`), so
    /// replaying stdout after a daemon restart never re-answers old prompts
    /// while still answering every unanswered prompt that arrived while down.
    answered_permissions: HashSet<String>,
}

fn load_answered_permissions(run_dir: &Path) -> HashSet<String> {
    let path = run_dir.join(ANSWERED_PERMISSIONS_FILE);
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<HashSet<String>>(&bytes).ok())
        .unwrap_or_default()
}

fn save_answered_permissions(run_dir: &Path, ids: &HashSet<String>) {
    let path = run_dir.join(ANSWERED_PERMISSIONS_FILE);
    let tmp = run_dir.join(format!("{ANSWERED_PERMISSIONS_FILE}.tmp"));
    if let Ok(bytes) = serde_json::to_vec(ids) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

#[derive(Default, Clone)]
struct ToolState {
    title: String,
    kind: String,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    status: String,
}

impl AcpTurnState {
    fn flush_thought(&mut self, transcript_path: &Path, run_id: &str) {
        if self.thought_buf.trim().is_empty() {
            self.thought_buf.clear();
            self.thought_started_at = None;
            return;
        }
        let text = std::mem::take(&mut self.thought_buf);
        let ts = self
            .thought_started_at
            .take()
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        let uuid = format!("{run_id}:thought:{}", self.next_thought_index);
        let _ = append_private_line(
            transcript_path,
            &json!({
                "role": "assistant",
                "uuid": uuid,
                "timestamp": ts,
                "message": { "content": [{ "type": "reasoning", "text": text }] },
            }),
        );
    }

    fn flush_assistant(&mut self, transcript_path: &Path, run_id: &str) {
        if self.assistant_buf.trim().is_empty() {
            self.assistant_buf.clear();
            self.assistant_started_at = None;
            return;
        }
        let text = std::mem::take(&mut self.assistant_buf);
        let ts = self
            .assistant_started_at
            .take()
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        let uuid = format!("{run_id}:assistant:{}", self.next_msg_index);
        let _ = append_private_line(
            transcript_path,
            &json!({
                "role": "assistant",
                "uuid": uuid,
                "timestamp": ts,
                "message": { "content": [{ "type": "text", "text": text }] },
            }),
        );
    }

    fn flush_all(&mut self, transcript_path: &Path, run_id: &str) {
        self.flush_thought(transcript_path, run_id);
        self.flush_assistant(transcript_path, run_id);
    }
}

fn tool_output_text(output: Option<&Value>) -> String {
    let Some(output) = output else {
        return String::new();
    };
    if let Some(text) = output.as_str() {
        return text.to_string();
    }
    if let Some(obj) = output.as_object() {
        for key in ["stdout", "content", "output", "text", "stderr"] {
            if let Some(text) = obj.get(key).and_then(Value::as_str) {
                if !text.is_empty() {
                    return text.to_string();
                }
            }
        }
    }
    serde_json::to_string(output).unwrap_or_default()
}

fn tool_label(state: &ToolState) -> String {
    if !state.kind.trim().is_empty() {
        let mut chars = state.kind.chars();
        if let Some(first) = chars.next() {
            return format!("{}{}", first.to_ascii_uppercase(), chars.as_str());
        }
    }
    if !state.title.trim().is_empty() {
        return state.title.clone();
    }
    "Tool".to_string()
}

fn publish_preview(sink: &CursorAcpSink, seq: u64, mut payload: Value) {
    payload["progress_kind"] = json!("cursor_acp_stream");
    payload["seq"] = json!(seq);
    payload["thread_id"] = json!(sink.thread_id);
    payload["turn_id"] = json!(sink.turn_id);
    payload["client_request_id"] = json!(sink.client_request_id);
    payload["provider_thread_id"] = json!(sink.provider_thread_id);
    let event = sink.run_event(
        "progress_signal",
        &format!("acp:{seq}"),
        sink.with_transport(payload),
    );
    if !crate::control_channel::live_previews::try_send_preview_events(std::slice::from_ref(&event))
    {
        sink.post_event(&event);
    }
}

fn handle_acp_message(
    msg: &Value,
    seq: u64,
    sink: &CursorAcpSink,
    transcript_path: &Path,
    run_dir: Option<&Path>,
    fifo: &mut Option<File>,
    state: &mut AcpTurnState,
    replaying: bool,
) {
    // Handle server-initiated permission prompts immediately (Console bypass),
    // deduplicated by persisted request id so recovery replays never re-answer
    // already-answered prompts while still answering every prompt that arrived
    // while the daemon was down.
    if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
        if let Some(req_id) = msg.get("id") {
            let id_key = req_id.to_string();
            if state.answered_permissions.contains(&id_key) {
                return;
            }
            let options = msg
                .get("params")
                .and_then(|params| params.get("options"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if let Some(option_id) = select_allow_option(options) {
                if let Some(writer) = fifo.as_mut() {
                    if write_rpc_line(
                        writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": { "outcome": { "outcome": "selected", "optionId": option_id } },
                        }),
                    )
                    .is_ok()
                    {
                        state.answered_permissions.insert(id_key);
                        if let Some(dir) = run_dir {
                            save_answered_permissions(dir, &state.answered_permissions);
                        }
                    }
                }
            }
        }
        return;
    }

    // Track JSON-RPC responses for issued `session/prompt` requests.
    if let Some(id) = msg.get("id").and_then(Value::as_i64) {
        if id >= FIRST_PROMPT_ID {
            let stop_reason = msg
                .get("result")
                .and_then(|result| result.get("stopReason"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if msg.get("error").is_some() {
                        "error".to_string()
                    } else {
                        "end_turn".to_string()
                    }
                });
            state.flush_all(transcript_path, &sink.run_id);
            state.prompt_replies.insert(id, stop_reason);
        }
        return;
    }

    if replaying || msg.get("method").and_then(Value::as_str) != Some("session/update") {
        return;
    }
    let Some(update) = msg
        .get("params")
        .and_then(|params| params.get("update"))
        .and_then(Value::as_object)
    else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_thought_chunk" => {
            let delta = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if delta.is_empty() {
                return;
            }
            if state.thought_buf.is_empty() {
                state.next_thought_index += 1;
                state.thought_started_at = Some(Utc::now().to_rfc3339());
            }
            crate::status_slot::append_live_text(&mut state.thought_buf, delta);
            sink.publish_phase("thinking", None, None);
            publish_preview(
                sink,
                seq,
                json!({
                    "preview_kind": "thinking",
                    "tool_call_id": format!("thinking:{}", state.next_thought_index),
                    "live_text": state.thought_buf,
                }),
            );
        }
        "agent_message_chunk" => {
            let delta = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if delta.is_empty() {
                return;
            }
            state.flush_thought(transcript_path, &sink.run_id);
            if state.assistant_buf.is_empty() {
                state.next_msg_index += 1;
                state.assistant_started_at = Some(Utc::now().to_rfc3339());
            }
            crate::status_slot::append_live_text(&mut state.assistant_buf, delta);
            publish_preview(
                sink,
                seq,
                json!({
                    "item_id": format!("{}:assistant:{}", sink.run_id, state.next_msg_index),
                    "live_text": state.assistant_buf,
                }),
            );
        }
        "tool_call" | "tool_call_update" => {
            let Some(call_id) = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return;
            };
            state.flush_all(transcript_path, &sink.run_id);
            let entry = state.tools.entry(call_id.clone()).or_default();
            if let Some(title) = update.get("title").and_then(Value::as_str) {
                entry.title = title.to_string();
            }
            if let Some(tool_kind) = update.get("kind").and_then(Value::as_str) {
                entry.kind = tool_kind.to_string();
            }
            if let Some(raw_input) = update.get("rawInput") {
                if !raw_input.is_null() {
                    entry.raw_input = Some(raw_input.clone());
                }
            }
            if let Some(raw_output) = update.get("rawOutput") {
                if !raw_output.is_null() {
                    entry.raw_output = Some(raw_output.clone());
                }
            }
            if let Some(status) = update.get("status").and_then(Value::as_str) {
                entry.status = status.to_string();
            }
            let tool_name = tool_label(entry);
            let is_done = matches!(entry.status.as_str(), "completed" | "failed");
            let is_failed = entry.status == "failed";
            let has_input = entry
                .raw_input
                .as_ref()
                .and_then(Value::as_object)
                .is_some_and(|map| !map.is_empty());
            if (has_input || is_done) && state.emitted_tool_calls.insert(call_id.clone()) {
                let _ = append_private_line(
                    transcript_path,
                    &json!({
                        "role": "assistant",
                        "uuid": format!("{}:tc:{}", sink.run_id, call_id),
                        "timestamp": Utc::now().to_rfc3339(),
                        "message": {
                            "content": [{
                                "type": "tool-call",
                                "toolCallId": call_id,
                                "toolName": tool_name,
                                "args": entry.raw_input.clone().unwrap_or_else(|| json!({})),
                            }]
                        },
                    }),
                );
            }
            let out_text = tool_output_text(entry.raw_output.as_ref());
            if is_done && state.emitted_tool_results.insert(call_id.clone()) {
                let _ = append_private_line(
                    transcript_path,
                    &json!({
                        "role": "tool",
                        "uuid": format!("{}:tr:{}", sink.run_id, call_id),
                        "timestamp": Utc::now().to_rfc3339(),
                        "message": {
                            "content": [{
                                "type": "tool-result",
                                "toolCallId": call_id,
                                "toolName": tool_name,
                                "result": out_text,
                            }]
                        },
                    }),
                );
            }
            let phase = if is_done { "thinking" } else { "running" };
            sink.publish_phase(phase, (!is_done).then_some(tool_name.as_str()), None);
            let preview_text = if !out_text.trim().is_empty() {
                out_text.trim().to_string()
            } else if !entry.title.trim().is_empty() {
                entry.title.clone()
            } else {
                tool_name.clone()
            };
            let mut payload = json!({
                "preview_kind": "tool",
                "tool_call_id": call_id,
                "tool_name": tool_name,
                "tool_state": if is_failed { "failed" } else if is_done { "completed" } else { "running" },
                "live_text": preview_text,
                "completed": is_done,
            });
            if let Some(input) = entry.raw_input.as_ref().filter(|value| value.is_object()) {
                payload["tool_input"] = input.clone();
            }
            if !out_text.is_empty() {
                payload["tool_output"] = json!(out_text);
            }
            publish_preview(sink, seq, payload);
        }
        "session_info_update" => {
            if let Some(title) = update
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                let event = sink.run_event(
                    "progress_signal",
                    &format!("title:{seq}"),
                    sink.with_transport(json!({
                        "progress_kind": "cursor_acp_title",
                        "title": title,
                    })),
                );
                sink.post_event(&event);
            }
        }
        _ => {}
    }
}

async fn read_rpc_response(
    stdout_path: &Path,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    seq: &mut u64,
    target_id: i64,
    timeout: Duration,
    fifo: &mut File,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(lines) = read_growth(stdout_path, offset, pending) {
            for bytes in lines {
                *seq += 1;
                let Ok(msg) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                if msg.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                    if let Some(req_id) = msg.get("id") {
                        let options = msg
                            .get("params")
                            .and_then(|params| params.get("options"))
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        if let Some(option_id) = select_allow_option(options) {
                            let _ = write_rpc_line(
                                fifo,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req_id,
                                    "result": { "outcome": { "outcome": "selected", "optionId": option_id } },
                                }),
                            );
                        }
                    }
                    continue;
                }
                if msg.get("id").and_then(Value::as_i64) == Some(target_id) {
                    if let Some(err) = msg.get("error") {
                        bail!("cursor-agent acp RPC {target_id} failed: {err}");
                    }
                    return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for cursor-agent acp RPC {target_id}");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub async fn start_cursor_acp_turn(config: CursorAcpRunConfig) -> Result<CursorAcpRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    let resume_id = normalized_optional(&config.resume_provider_thread_id);
    if let Some(value) = resume_id.as_deref() {
        validate_uuid(value, "resume_provider_thread_id")?;
    }

    let launch_id = Uuid::new_v4().to_string();
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "cursor",
            &config.session_id,
            resume_id.as_deref(),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let run_dir = acp_run_dir(&config.session_id, &config.run_id)?;
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let transcript_path = acp_transcript_path(&config.session_id, &config.run_id)?;
    if let Some(parent) = transcript_path.parent() {
        std::fs::create_dir_all(parent)?;
        set_private_dir(parent)?;
    }

    let fifo_path = run_dir.join("stdin.fifo");
    let stdout_path = run_dir.join("stdout.jsonl");
    let stderr_path = run_dir.join("stderr.log");
    create_fifo(&fifo_path)?;
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;
    let child_stdin = open_fifo_rw(&fifo_path)?;
    let mut fifo = open_fifo_rw(&fifo_path)?;

    let argv = vec![config.cursor_bin.clone(), "acp".to_string()];
    crate::console_sink::post_console_turn_start(
        &CURSOR_ACP_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.cursor_bin);
    command
        .arg("acp")
        .current_dir(&config.cwd)
        .stdin(Stdio::from(child_stdin))
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    ManagedIdentity::new(ManagedProvider::Cursor).apply(&mut command, &[]);
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, || Ok(()));
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning `{}` acp", config.cursor_bin))?;
    let pid = child.id().context("cursor-agent acp returned no pid")?;
    let process_group_id = i32::try_from(pid).context("Cursor pid exceeds process-group range")?;

    if let Err(error) = conversation_lock.publish_owner(&config.run_id, pid) {
        if !crate::console_adapter::cleanup_process_group("cursor-acp", Some(process_group_id))
            .await
        {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        return Err(error).context("publishing Cursor ACP owner record");
    }

    let mut offset = 0_u64;
    let mut pending = Vec::new();
    let mut seq = 0_u64;

    let handshake = async {
        write_rpc_line(
            &mut fifo,
            &json!({
                "jsonrpc": "2.0",
                "id": INITIALIZE_ID,
                "method": "initialize",
                "params": {
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    }
                }
            }),
        )?;
        let init_result = read_rpc_response(
            &stdout_path,
            &mut offset,
            &mut pending,
            &mut seq,
            INITIALIZE_ID,
            HANDSHAKE_TIMEOUT,
            &mut fifo,
        )
        .await?;
        if let Some(auth_id) = init_result
            .get("authMethods")
            .and_then(Value::as_array)
            .and_then(|methods| methods.first())
            .and_then(|method| method.get("id"))
            .and_then(Value::as_str)
        {
            write_rpc_line(
                &mut fifo,
                &json!({
                    "jsonrpc": "2.0",
                    "id": AUTHENTICATE_ID,
                    "method": "authenticate",
                    "params": { "methodId": auth_id },
                }),
            )?;
            let _ = read_rpc_response(
                &stdout_path,
                &mut offset,
                &mut pending,
                &mut seq,
                AUTHENTICATE_ID,
                HANDSHAKE_TIMEOUT,
                &mut fifo,
            )
            .await?;
        }
        let (provider_thread_id, session_result) = if let Some(existing_id) = resume_id.as_deref() {
            write_rpc_line(
                &mut fifo,
                &json!({
                    "jsonrpc": "2.0",
                    "id": SESSION_OPEN_ID,
                    "method": "session/load",
                    "params": {
                        "sessionId": existing_id,
                        "cwd": config.cwd.to_string_lossy(),
                        "mcpServers": [],
                    }
                }),
            )?;
            let result = read_rpc_response(
                &stdout_path,
                &mut offset,
                &mut pending,
                &mut seq,
                SESSION_OPEN_ID,
                HANDSHAKE_TIMEOUT,
                &mut fifo,
            )
            .await?;
            (existing_id.to_string(), result)
        } else {
            write_rpc_line(
                &mut fifo,
                &json!({
                    "jsonrpc": "2.0",
                    "id": SESSION_OPEN_ID,
                    "method": "session/new",
                    "params": {
                        "cwd": config.cwd.to_string_lossy(),
                        "mcpServers": [],
                    }
                }),
            )?;
            let result = read_rpc_response(
                &stdout_path,
                &mut offset,
                &mut pending,
                &mut seq,
                SESSION_OPEN_ID,
                HANDSHAKE_TIMEOUT,
                &mut fifo,
            )
            .await?;
            let sid = result
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("cursor-agent acp session/new returned no sessionId")?;
            (sid, result)
        };
        if let Some(requested_model) = normalized_optional(&config.model) {
            if let Some(model_id) = resolve_acp_model_id(&session_result, &requested_model) {
                write_rpc_line(
                    &mut fifo,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": SET_MODEL_ID,
                        "method": "session/set_model",
                        "params": { "sessionId": provider_thread_id, "modelId": model_id },
                    }),
                )?;
                read_rpc_response(
                    &stdout_path,
                    &mut offset,
                    &mut pending,
                    &mut seq,
                    SET_MODEL_ID,
                    HANDSHAKE_TIMEOUT,
                    &mut fifo,
                )
                .await
                .with_context(|| format!("setting Cursor ACP model to {model_id}"))?;
            }
        }
        conversation_lock.bind_native(&provider_thread_id)?;
        record_prompt_id(&run_dir, FIRST_PROMPT_ID, "initial")?;
        let blocks = prompt_blocks(&config.prompt, &config.image_paths)?;
        crate::turn_claims::default_registry()
            .context("opening turn-claim registry before Cursor ACP session/prompt")?
            .record_prompt_write_intended(&config.run_id)
            .context("persisting Cursor ACP pre-write delivery fence")?;
        write_rpc_line(
            &mut fifo,
            &json!({
                "jsonrpc": "2.0",
                "id": FIRST_PROMPT_ID,
                "method": "session/prompt",
                "params": {
                    "sessionId": provider_thread_id,
                    "prompt": blocks,
                }
            }),
        )?;
        Ok::<_, anyhow::Error>(provider_thread_id)
    }
    .await;

    let provider_thread_id = match handshake {
        Ok(id) => id,
        Err(error) => {
            if !crate::console_adapter::cleanup_process_group("cursor-acp", Some(process_group_id))
                .await
            {
                conversation_lock.handoff_for_restart();
            }
            let _ = child.kill().await;
            return Err(error);
        }
    };

    // Record the user prompt with its real UTC timestamp and client_request_id.
    let mut user_line = json!({
        "role": "user",
        "uuid": format!("{}:user:{FIRST_PROMPT_ID}", config.run_id),
        "timestamp": Utc::now().to_rfc3339(),
        "message": { "content": [{ "type": "text", "text": config.prompt }] },
    });
    if let Some(req_id) = normalized_optional(&config.client_request_id) {
        user_line["client_request_id"] = json!(req_id);
    }
    let _ = append_private_line(&transcript_path, &user_line);

    let setup_result: Result<CursorAcpSink> = (|| {
        let runtime_events_outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
        let sink = CursorAcpSink {
            run: ConsoleRun {
                provider: &CURSOR_ACP_CONSOLE,
                session_id: config.session_id.clone(),
                thread_id: config.thread_id.clone(),
                turn_id: config.turn_id.clone(),
                run_id: config.run_id.clone(),
                client_request_id: config.client_request_id.clone(),
                launch_id: launch_id.clone(),
                process_group_id: Some(process_group_id),
                machine_name: config.machine_name.clone(),
                local_db_path: config.local_db_path.clone(),
                runtime_events_outbox_dir,
            },
            provider_thread_id: provider_thread_id.clone(),
        };

        let result = json!({
            "session_id": config.session_id,
            "thread_id": config.thread_id,
            "run_id": config.run_id,
            "provider": "cursor",
            "transport": CURSOR_ACP_ADAPTER,
            "provider_thread_id": provider_thread_id,
            "launch_id": launch_id,
            "pid": pid,
            "process_group_id": process_group_id,
            "stdout_path": stdout_path,
            "stderr_path": stderr_path,
            "transcript_path": transcript_path,
            "cwd": config.cwd,
            "machine_name": config.machine_name,
            "argv": argv,
        });
        let registry = crate::turn_claims::default_registry()?;
        registry.mark_spawned_invocation(
            &config.run_id,
            pid,
            process_group_id,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
            CURSOR_ACP_ADAPTER,
            &launch_id,
            Some(&provider_thread_id),
            &stdout_path.to_string_lossy(),
            &stderr_path.to_string_lossy(),
            result,
        )?;
        let _ = registry.record_prompt_accepted(&config.run_id);
        Ok(sink)
    })();
    let sink = match setup_result {
        Ok(sink) => sink,
        Err(error) => {
            if !crate::console_adapter::cleanup_process_group("cursor-acp", Some(process_group_id))
                .await
            {
                conversation_lock.handoff_for_restart();
            }
            let _ = child.kill().await;
            return Err(error);
        }
    };

    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    #[cfg(test)]
    let monitor_launch_id = launch_id.clone();
    let monitor_sink = sink.clone();
    let monitor_stdout = stdout_path.clone();
    let monitor_stderr = stderr_path.clone();
    let monitor_transcript = transcript_path.clone();
    let monitor_run_dir = run_dir.clone();
    let monitor_task = tokio::spawn(async move {
        monitor_cursor_acp(
            Some(&mut child),
            &monitor_run_dir,
            &monitor_stdout,
            &monitor_stderr,
            &monitor_transcript,
            offset,
            pending,
            seq,
            Some(fifo),
            monitor_sink,
            conversation_lock,
        )
        .await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(CursorAcpRunSummary {
        session_id: config.session_id,
        thread_id: config.thread_id,
        run_id: config.run_id,
        provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        transcript_path: transcript_path.to_string_lossy().to_string(),
        argv,
    })
}

#[allow(clippy::too_many_arguments)]
async fn monitor_cursor_acp(
    mut child: Option<&mut Child>,
    run_dir: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    transcript_path: &Path,
    mut offset: u64,
    mut pending: Vec<u8>,
    mut seq: u64,
    mut fifo: Option<File>,
    sink: CursorAcpSink,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) {
    sink.publish_phase("thinking", None, None);
    let mut state = AcpTurnState {
        answered_permissions: load_answered_permissions(run_dir),
        ..Default::default()
    };
    let terminal_state: &'static str;

    loop {
        if let Ok(lines) = read_growth(stdout_path, &mut offset, &mut pending) {
            for bytes in lines {
                seq += 1;
                if let Ok(msg) = serde_json::from_slice::<Value>(&bytes) {
                    handle_acp_message(
                        &msg,
                        seq,
                        &sink,
                        transcript_path,
                        Some(run_dir),
                        &mut fifo,
                        &mut state,
                        false,
                    );
                }
            }
        }
        let issued = load_issued_prompt_ids(run_dir);
        let all_replied = !issued.is_empty()
            && issued
                .iter()
                .all(|id| state.prompt_replies.contains_key(id));
        if all_replied {
            let _ = std::fs::write(run_dir.join(CLOSING_MARKER), b"done\n");
            let latest_id = issued.iter().copied().max().unwrap_or(FIRST_PROMPT_ID);
            let reason = state
                .prompt_replies
                .get(&latest_id)
                .map(String::as_str)
                .unwrap_or("end_turn");
            terminal_state = match reason {
                "cancelled" => "run_cancelled",
                "error" => "run_failed",
                _ => "run_completed",
            };
            // Drain any remaining bytes, then tear down the turn-scoped process
            // group: `child_stdin` holds the FIFO O_RDWR so the turn survives a
            // Machine Agent restart, which means dropping our handle alone does
            // not send EOF to the child.
            drop(fifo.take());
            break;
        }
        if let Some(proc_child) = child.as_deref_mut() {
            match proc_child.try_wait() {
                Ok(Some(status)) => {
                    terminal_state = if status.success() {
                        "run_completed"
                    } else {
                        "run_failed"
                    };
                    break;
                }
                Ok(None) => {}
                Err(_) => {
                    terminal_state = "run_failed";
                    break;
                }
            }
        } else {
            let claim = crate::turn_claims::default_registry()
                .and_then(|registry| registry.read(&sink.run_id))
                .ok();
            if let Some(claim) = claim {
                if matches!(claim_process_liveness(&claim), ClaimLiveness::Gone) {
                    terminal_state = if claim.cancel_requested_at.is_some() {
                        "run_cancelled"
                    } else {
                        "run_failed"
                    };
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Drain any final bytes and stop the turn-scoped process group (zero idle processes).
    if let Ok(lines) = read_growth(stdout_path, &mut offset, &mut pending) {
        for bytes in lines {
            seq += 1;
            if let Ok(msg) = serde_json::from_slice::<Value>(&bytes) {
                handle_acp_message(
                    &msg,
                    seq,
                    &sink,
                    transcript_path,
                    Some(run_dir),
                    &mut fifo,
                    &mut state,
                    false,
                );
            }
        }
    }
    state.flush_all(transcript_path, &sink.run_id);
    if !crate::console_adapter::cleanup_process_group("cursor-acp", sink.process_group_id).await {
        conversation_lock.handoff_for_restart();
    }
    if let Some(proc_child) = child {
        let _ = proc_child.wait().await;
    }

    let final_state = terminal_state;
    let turn_status = match final_state {
        "run_completed" => "success",
        "run_cancelled" => "aborted",
        _ => "error",
    };
    let _ = append_private_line(
        transcript_path,
        &json!({
            "type": "turn_ended",
            "timestamp": Utc::now().to_rfc3339(),
            "status": turn_status,
        }),
    );
    let stderr = (final_state == "run_failed")
        .then(|| stderr_tail(stderr_path))
        .flatten();
    sink.persist_local_phase("finished", None, Utc::now());
    let mut payload = sink.terminal_payload(final_state, final_state, None, stderr.as_deref());
    payload["provider_thread_id"] = json!(sink.provider_thread_id);
    sink.hand_off_terminal(final_state, payload);
}

pub async fn steer_cursor_acp_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> Result<(), String> {
    let registry = crate::turn_claims::default_registry().map_err(|e| e.to_string())?;
    let claim = registry.read(run_id).map_err(|e| e.to_string())?;
    if claim.session_id != session_id || claim.state != "spawned" {
        return Err("turn_ended".to_string());
    }
    if claim.adapter.as_deref() != Some(CURSOR_ACP_ADAPTER) {
        return Err("provider_unsupported".to_string());
    }
    let Some(provider_thread_id) = claim.provider_thread_id.as_deref() else {
        return Err("turn_not_steerable".to_string());
    };
    let run_dir = acp_run_dir(session_id, run_id).map_err(|e| e.to_string())?;
    if run_dir.join(CLOSING_MARKER).is_file() {
        return Err("turn_ended".to_string());
    }
    let id = next_prompt_id(&run_dir);
    record_prompt_id(&run_dir, id, "steer").map_err(|e| e.to_string())?;
    let blocks = prompt_blocks(text, image_paths).map_err(|e| e.to_string())?;
    let mut fifo = open_fifo_rw(&run_dir.join("stdin.fifo")).map_err(|e| e.to_string())?;
    write_rpc_line(
        &mut fifo,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": { "sessionId": provider_thread_id, "prompt": blocks },
        }),
    )
    .map_err(|e| e.to_string())?;
    if let Ok(transcript_path) = acp_transcript_path(session_id, run_id) {
        let _ = append_private_line(
            &transcript_path,
            &json!({
                "role": "user",
                "uuid": format!("{run_id}:user:{id}"),
                "timestamp": Utc::now().to_rfc3339(),
                "message": { "content": [{ "type": "text", "text": text }] },
            }),
        );
    }
    Ok(())
}

pub async fn interrupt_cursor_acp_turn(
    run_id: &str,
    session_id: &str,
    _thread_id: &str,
    _turn_id: &str,
) -> Result<()> {
    let registry = crate::turn_claims::default_registry()?;
    let claim = registry.read(run_id)?;
    if claim.session_id != session_id || claim.state != "spawned" {
        bail!("Cursor ACP turn {run_id} is not active");
    }
    let provider_thread_id = claim
        .provider_thread_id
        .as_deref()
        .context("Cursor ACP turn has no provider_thread_id")?;
    let _ = registry.mark_cancel_requested(run_id);
    let run_dir = acp_run_dir(session_id, run_id)?;
    if let Ok(mut fifo) = open_fifo_rw(&run_dir.join("stdin.fifo")) {
        let _ = write_rpc_line(
            &mut fifo,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": provider_thread_id },
            }),
        );
    }
    Ok(())
}

pub async fn recover_cursor_acp_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    // List claims BEFORE collecting the process inventory so a process spawned
    // concurrently cannot appear missing from the inventory.
    let claims = registry.list_nonterminal()?;
    let inventory = crate::process_identity::try_collect_process_facts_by_pid();
    let mut recovered = 0;
    for claim in claims {
        if claim.adapter.as_deref() != Some(CURSOR_ACP_ADAPTER)
            || claim.state != "spawned"
            || crate::turn_claims::monitor_is_active(&claim.run_id)
        {
            continue;
        }
        let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
            let _ = registry.mark_terminal(
                &claim.run_id,
                "run_failed",
                Some("Cursor ACP claim has no stdout path".to_string()),
            );
            continue;
        };
        let stderr_path = claim
            .stderr_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
        let provider_thread_id = claim.provider_thread_id.clone().unwrap_or_default();
        let run_dir = acp_run_dir(&claim.session_id, &claim.run_id)?;
        let transcript_path = acp_transcript_path(&claim.session_id, &claim.run_id)?;
        let sink = CursorAcpSink {
            run: ConsoleRun {
                provider: &CURSOR_ACP_CONSOLE,
                session_id: claim.session_id.clone(),
                thread_id: claim.thread_id.clone(),
                turn_id: claim.turn_id.clone(),
                run_id: claim.run_id.clone(),
                client_request_id: claim.client_request_id.clone(),
                launch_id: claim.launch_id.clone().unwrap_or_default(),
                process_group_id: claim.process_group_id,
                machine_name: machine_name.to_string(),
                local_db_path: local_db_path.clone(),
                runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
            },
            provider_thread_id: provider_thread_id.clone(),
        };
        match crate::console_adapter::claim_liveness(&claim, inventory.as_ref()) {
            ClaimLiveness::Unknown => {
                tracing::warn!(
                    run_id = %claim.run_id,
                    "Process inventory unavailable; leaving Cursor ACP turn claim for a later scan"
                );
                continue;
            }
            ClaimLiveness::Gone => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                let final_state = if claim.cancel_requested_at.is_some() {
                    "run_cancelled"
                } else {
                    "run_failed"
                };
                let stderr = stderr_tail(&stderr_path);
                let mut payload =
                    sink.terminal_payload(final_state, final_state, None, stderr.as_deref());
                payload["provider_thread_id"] = json!(sink.provider_thread_id);
                sink.hand_off_terminal(final_state, payload);
                recovered += 1;
                continue;
            }
            ClaimLiveness::Live => {}
        }
        let Some(pid) = claim.pid else {
            tracing::warn!(run_id = %claim.run_id, "Leaving live Cursor ACP claim without PID untouched");
            continue;
        };
        let conversation_lock = match crate::console_lifecycle::adopt_recovered_owner(
            "cursor",
            &claim,
            (!provider_thread_id.is_empty()).then_some(provider_thread_id.as_str()),
            pid,
            inventory.as_ref(),
            local_db_path.as_deref(),
            None,
            &sink.launch_id,
        ) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Cursor ACP ownership");
                continue;
            }
        };
        let fifo = open_fifo_rw(&run_dir.join("stdin.fifo")).ok();
        let monitor = crate::turn_claims::register_monitor(&claim.run_id);
        #[cfg(test)]
        let monitor_launch_id = sink.launch_id.clone();
        let monitor_task = tokio::spawn(async move {
            monitor_cursor_acp(
                None,
                &run_dir,
                &stdout_path,
                &stderr_path,
                &transcript_path,
                0,
                Vec::new(),
                0,
                fifo,
                sink,
                conversation_lock,
            )
            .await;
            drop(monitor);
        });
        #[cfg(test)]
        crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
        #[cfg(not(test))]
        drop(monitor_task);
        recovered += 1;
    }
    Ok(recovered)
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    #[test]
    fn select_allow_option_prefers_allow_once() {
        let opts = vec![
            json!({"optionId": "reject-once"}),
            json!({"optionId": "allow-always"}),
            json!({"optionId": "allow-once"}),
        ];
        assert_eq!(select_allow_option(&opts).as_deref(), Some("allow-once"));
    }

    #[test]
    fn resolve_acp_model_id_matches_prefix_and_exact() {
        let session = json!({
            "models": {
                "availableModels": [
                    {"modelId": "default[]"},
                    {"modelId": "gemini-4-neon[context=300k,reasoning_effort=high]"},
                ]
            }
        });
        assert_eq!(
            resolve_acp_model_id(&session, "gemini-4-neon").as_deref(),
            Some("gemini-4-neon[context=300k,reasoning_effort=high]")
        );
        assert_eq!(
            resolve_acp_model_id(&session, "default[]").as_deref(),
            Some("default[]")
        );
    }

    #[test]
    fn acp_turn_state_writes_timestamped_canonical_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let sink = CursorAcpSink {
            run: ConsoleRun {
                provider: &CURSOR_ACP_CONSOLE,
                session_id: Uuid::new_v4().to_string(),
                thread_id: Uuid::new_v4().to_string(),
                turn_id: None,
                run_id: "run-1".to_string(),
                client_request_id: None,
                launch_id: "launch-1".to_string(),
                process_group_id: None,
                machine_name: "test".to_string(),
                local_db_path: None,
                runtime_events_outbox_dir: dir.path().to_path_buf(),
            },
            provider_thread_id: Uuid::new_v4().to_string(),
        };
        let mut state = AcpTurnState::default();
        let mut fifo = None;
        for (seq, msg) in [
            json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking..."}}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Checking."}}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"c1","kind":"search","title":"grep foo","status":"in_progress","rawInput":{"pattern":"foo"}}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"c1","status":"completed","rawOutput":{"totalMatches":2}}}}),
            json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Found 2."}}}}),
            json!({"jsonrpc":"2.0","id":FIRST_PROMPT_ID,"result":{"stopReason":"end_turn"}}),
        ]
        .into_iter()
        .enumerate()
        {
            handle_acp_message(
                &msg,
                seq as u64,
                &sink,
                &path,
                None,
                &mut fifo,
                &mut state,
                false,
            );
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0]["message"]["content"][0]["type"], "reasoning");
        assert_eq!(lines[1]["message"]["content"][0]["text"], "Checking.");
        assert_eq!(lines[2]["message"]["content"][0]["type"], "tool-call");
        assert_eq!(lines[2]["message"]["content"][0]["toolName"], "Search");
        assert_eq!(lines[3]["message"]["content"][0]["type"], "tool-result");
        assert_eq!(lines[4]["message"]["content"][0]["text"], "Found 2.");
        assert!(lines.iter().all(|line| line.get("timestamp").is_some()));
        assert_eq!(
            state
                .prompt_replies
                .get(&FIRST_PROMPT_ID)
                .map(String::as_str),
            Some("end_turn")
        );
    }

    #[tokio::test]
    async fn start_cursor_acp_turn_completes_loads_and_exits_without_idle_process() {
        use std::os::unix::fs::PermissionsExt;
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let fake_bin = temp.path().join("fake-cursor-acp");
        let script = r#"#!/usr/bin/env python3
import json, sys
if sys.argv[1:] != ["acp"]:
    sys.exit(2)
sid = "11111111-2222-3333-4444-555555555555"
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    rid = msg.get("id")
    meth = msg.get("method")
    if meth == "initialize":
        out = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "authMethods": [{"id": "cursor_login"}]}}
    elif meth == "authenticate":
        out = {"jsonrpc": "2.0", "id": rid, "result": {}}
    elif meth == "session/new":
        out = {"jsonrpc": "2.0", "id": rid, "result": {"sessionId": sid}}
    elif meth == "session/load":
        replay = {"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "REPLAYED_OLD"}}}}
        sys.stdout.write(json.dumps(replay) + "\n")
        sys.stdout.flush()
        out = {"jsonrpc": "2.0", "id": rid, "result": {}}
    elif meth == "session/prompt":
        prompt_text = msg["params"]["prompt"][-1]["text"]
        for u in [
            {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}},
            {"sessionUpdate": "tool_call", "toolCallId": "tc1", "kind": "search", "title": "grep x", "status": "in_progress", "rawInput": {"pattern": "x"}},
            {"sessionUpdate": "tool_call_update", "toolCallId": "tc1", "status": "completed", "rawOutput": {"totalMatches": 1}},
            {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"ECHO:{prompt_text}"}},
        ]:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": u}}) + "\n")
            sys.stdout.flush()
        out = {"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}}
    else:
        continue
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#;
        std::fs::write(&fake_bin, script).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run1 = Uuid::new_v4().to_string();
        let run2 = Uuid::new_v4().to_string();

        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(
                &run1,
                &session_id,
                &thread_id,
                None,
                Some("req-1"),
                "cursor",
            )
            .unwrap();
        let summary1 = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run1.clone(),
            client_request_id: Some("req-1".to_string()),
            cwd: temp.path().to_path_buf(),
            cursor_bin: fake_bin.to_string_lossy().to_string(),
            prompt: "hello".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(
            summary1.provider_thread_id,
            "11111111-2222-3333-4444-555555555555"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while registry.read(&run1).unwrap().state != "terminal" {
            assert!(Instant::now() < deadline, "run1 did not terminate");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        // Confirm child process exited cleanly (no persistent idle process).
        let alive = unsafe { libc::kill(summary1.pid as i32, 0) } == 0;
        assert!(
            !alive,
            "cursor-agent acp pid {} should have exited",
            summary1.pid
        );

        let transcript1 = std::fs::read_to_string(&summary1.transcript_path).unwrap();
        assert!(transcript1.contains("ECHO:hello"));
        assert!(transcript1.contains("\"type\":\"reasoning\""));
        assert!(transcript1.contains("\"type\":\"tool-call\""));
        assert!(transcript1.contains("\"type\":\"tool-result\""));
        assert!(transcript1.contains("\"status\":\"success\""));

        registry
            .claim(
                &run2,
                &session_id,
                &thread_id,
                None,
                Some("req-2"),
                "cursor",
            )
            .unwrap();
        // Second turn loads the session via session/load and ignores replayed history.
        let summary2 = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id,
            thread_id,
            turn_id: None,
            run_id: run2.clone(),
            client_request_id: Some("req-2".to_string()),
            cwd: temp.path().to_path_buf(),
            cursor_bin: fake_bin.to_string_lossy().to_string(),
            prompt: "followup".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(summary1.provider_thread_id),
            model: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while registry.read(&run2).unwrap().state != "terminal" {
            assert!(Instant::now() < deadline, "run2 did not terminate");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let transcript2 = std::fs::read_to_string(&summary2.transcript_path).unwrap();
        assert!(transcript2.contains("ECHO:followup"));
        assert!(!transcript2.contains("REPLAYED_OLD"));

        unsafe {
            match previous_home {
                Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                None => std::env::remove_var("LONGHOUSE_HOME"),
            }
        }
    }

    #[tokio::test]
    async fn fake_cursor_acp_fails_turn_when_set_model_is_rejected() {
        use std::os::unix::fs::PermissionsExt;

        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }

        let prompt_marker = temp.path().join("prompt-called");
        let fake_bin = temp.path().join("fake-cursor-reject-model");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1, "authMethods": []}}}}
    elif method == "session/new":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": "22222222-2222-3333-4444-555555555555"}}}}
    elif method == "session/set_model":
        out = {{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32602, "message": "unknown model bogus-model"}}}}
    elif method == "session/prompt":
        open({:?}, "w").write("should-not-run")
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}}
    else:
        continue
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#,
            prompt_marker.to_string_lossy()
        );
        std::fs::write(&fake_bin, script).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
            .unwrap();
        let err = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id: session_id.clone(),
            thread_id,
            turn_id: None,
            run_id,
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            cursor_bin: fake_bin.to_string_lossy().to_string(),
            prompt: "hello".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: Some("bogus-model".to_string()),
            machine_name: "test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("bogus-model") || msg.contains("set_model"),
            "unexpected error: {msg}"
        );
        assert!(
            !prompt_marker.exists(),
            "session/prompt must never run after session/set_model fails"
        );
        // ConversationLock must have been released on error.
        crate::conversation_lock::ConversationLock::acquire(
            &temp.path().join("longhouse"),
            "cursor",
            &session_id,
            None,
        )
        .expect("conversation lock should be released after set_model failure");

        unsafe {
            match previous_home {
                Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                None => std::env::remove_var("LONGHOUSE_HOME"),
            }
        }
    }

    #[tokio::test]
    async fn fake_cursor_acp_preserves_owner_across_restart_and_recovers_with_fifo() {
        use std::os::unix::fs::PermissionsExt;

        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }

        let release_file = temp.path().join("release");
        let fake_bin = temp.path().join("fake-cursor-restart");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys, time
sid = "33333333-2222-3333-4444-555555555555"
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1, "authMethods": []}}}}
    elif method == "session/new":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": sid}}}}
    elif method == "session/prompt":
        while not os.path.exists({:?}):
            time.sleep(0.05)
        # Emit a permission request after restart to prove recovered monitor reopened stdin.fifo.
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {{"options": [{{"optionId": "allow-once"}}]}}
        }}) + "\n")
        sys.stdout.flush()
        perm_line = sys.stdin.readline()
        perm_resp = json.loads(perm_line)
        assert perm_resp.get("id") == 99
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "RECOVERED_OK"}}}}}}
        }}) + "\n")
        sys.stdout.flush()
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}}
    else:
        continue
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#,
            release_file.to_string_lossy()
        );
        std::fs::write(&fake_bin, script).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
            .unwrap();
        let summary = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id: session_id.clone(),
            thread_id,
            turn_id: None,
            run_id: run_id.clone(),
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            cursor_bin: fake_bin.to_string_lossy().to_string(),
            prompt: "hold".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();

        let owner_path = longhouse_home
            .join("managed-local/conversation-locks/owners/cursor")
            .join(format!("{}.json", summary.pid));
        assert!(owner_path.is_file(), "Cursor ACP must publish owner record");
        assert!(crate::console_lifecycle::owns_pid("cursor", summary.pid));

        // Simulate graceful daemon restart.
        crate::console_lifecycle::handoff_locks_for_daemon_restart();
        crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        assert!(
            owner_path.is_file(),
            "Cursor ACP owner record must survive daemon restart handoff"
        );

        // Recovery must adopt ownership, reopen FIFO, and be idempotent on retry.
        assert_eq!(recover_cursor_acp_turns("test", None).await.unwrap(), 1);
        assert_eq!(recover_cursor_acp_turns("test", None).await.unwrap(), 0);
        assert!(crate::console_lifecycle::owns_pid("cursor", summary.pid));

        // Release the fake process so it asks permission and finishes cleanly.
        std::fs::write(&release_file, b"go").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while registry.read(&run_id).unwrap().state != "terminal" {
            assert!(
                Instant::now() < deadline,
                "recovered Cursor ACP turn did not finish"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let transcript = std::fs::read_to_string(&summary.transcript_path).unwrap();
        assert!(transcript.contains("RECOVERED_OK"), "{transcript}");
        crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;

        unsafe {
            match previous_home {
                Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                None => std::env::remove_var("LONGHOUSE_HOME"),
            }
        }
    }

    #[tokio::test]
    async fn recovered_cursor_acp_keeps_pre_restart_text_and_answers_multiple_pending_permissions_once(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let longhouse_home = temp.path().join("longhouse");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }

        let fake_bin = temp.path().join("fake-cursor-replay");
        let pre_done_file = temp.path().join("pre.done");
        let emit_down_file = temp.path().join("emit_down.go");
        let down_emitted_file = temp.path().join("down_emitted.done");
        let answered_log = temp.path().join("answered.log");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys, time
sid = "44444444-2222-3333-4444-555555555555"
pre_done = {:?}
emit_down = {:?}
down_emitted = {:?}
answered_log = {:?}
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    rid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1, "authMethods": []}}}}
    elif method == "session/new":
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": sid}}}}
    elif method == "session/prompt":
        # Before restart: stream text and receive answer to permission 98.
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "BEFORE_RESTART "}}}}}}
        }}) + "\n")
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "id": 98,
            "method": "session/request_permission",
            "params": {{"options": [{{"optionId": "allow-once"}}]}}
        }}) + "\n")
        sys.stdout.flush()
        first = json.loads(sys.stdin.readline())
        with open(answered_log, "a", encoding="utf-8") as log:
            log.write(str(first.get("id")) + "\n")
        with open(pre_done, "w", encoding="utf-8") as marker:
            marker.write("ok")

        # Wait until the monitor is stopped (simulating daemon down), then emit
        # TWO permission prompts separated by an update.
        while not os.path.exists(emit_down):
            time.sleep(0.02)
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "id": 99,
            "method": "session/request_permission",
            "params": {{"options": [{{"optionId": "allow-once"}}]}}
        }}) + "\n")
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "MID_DOWN "}}}}}}
        }}) + "\n")
        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "id": 100,
            "method": "session/request_permission",
            "params": {{"options": [{{"optionId": "allow-once"}}]}}
        }}) + "\n")
        sys.stdout.flush()
        with open(down_emitted, "w", encoding="utf-8") as marker:
            marker.write("ok")

        seen = set()
        while len(seen) < 2:
            resp = json.loads(sys.stdin.readline())
            with open(answered_log, "a", encoding="utf-8") as log:
                log.write(str(resp.get("id")) + "\n")
            seen.add(resp.get("id"))

        sys.stdout.write(json.dumps({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "RECOVERED_OK"}}}}}}
        }}) + "\n")
        sys.stdout.flush()
        out = {{"jsonrpc": "2.0", "id": rid, "result": {{"stopReason": "end_turn"}}}}
    else:
        continue
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
"#,
            pre_done_file.to_string_lossy(),
            emit_down_file.to_string_lossy(),
            down_emitted_file.to_string_lossy(),
            answered_log.to_string_lossy(),
        );
        std::fs::write(&fake_bin, script).unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
            .unwrap();
        let summary = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id: session_id.clone(),
            thread_id,
            turn_id: None,
            run_id: run_id.clone(),
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            cursor_bin: fake_bin.to_string_lossy().to_string(),
            prompt: "multi-perm".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();

        // Wait until pre-restart text + permission 98 have been processed.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !pre_done_file.exists() {
            assert!(
                Instant::now() < deadline,
                "pre-restart phase never completed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Stop monitor (daemon down), then let fake Cursor emit two prompts.
        crate::console_lifecycle::handoff_locks_for_daemon_restart();
        crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        std::fs::write(&emit_down_file, b"go").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !down_emitted_file.exists() {
            assert!(
                Instant::now() < deadline,
                "down-phase prompts never emitted"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Recover and wait for completion.
        assert_eq!(recover_cursor_acp_turns("test", None).await.unwrap(), 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        while registry.read(&run_id).unwrap().state != "terminal" {
            assert!(
                Instant::now() < deadline,
                "recovered Cursor ACP turn hung on multiple pending permissions"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let transcript = std::fs::read_to_string(&summary.transcript_path).unwrap();
        assert!(
            transcript.contains("BEFORE_RESTART "),
            "pre-restart text was lost: {transcript}"
        );
        assert!(
            transcript.contains("MID_DOWN "),
            "mid-down text was lost: {transcript}"
        );
        assert!(
            transcript.contains("RECOVERED_OK"),
            "post-restart text missing: {transcript}"
        );
        let answered: Vec<String> = std::fs::read_to_string(&answered_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            answered,
            vec!["98", "99", "100"],
            "permission 98 must not be re-answered and both 99 & 100 must be answered once: {answered:?}"
        );
        crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;

        unsafe {
            match previous_home {
                Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                None => std::env::remove_var("LONGHOUSE_HOME"),
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires an authenticated stock cursor-agent and spends provider tokens"]
    async fn installed_cursor_acp_completes_loads_and_exits_cleanly() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let cursor_bin =
            std::env::var("LONGHOUSE_CURSOR_BIN").unwrap_or_else(|_| "cursor-agent".to_string());
        let marker = format!("KIWI_{}", Uuid::new_v4().simple());
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run1 = Uuid::new_v4().to_string();
        let run2 = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(&run1, &session_id, &thread_id, None, Some("r1"), "cursor")
            .unwrap();
        let summary1 = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run1.clone(),
            client_request_id: Some("r1".to_string()),
            cwd: temp.path().to_path_buf(),
            cursor_bin: cursor_bin.clone(),
            prompt: format!(
                "Remember the exact word {marker}. Run shell command `echo acp-live-ok`, then reply with just OK."
            ),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: Some("default[]".to_string()),
            machine_name: "cube-proof".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while registry.read(&run1).unwrap().state != "terminal" {
            assert!(Instant::now() < deadline, "live run1 did not terminate");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            registry.read(&run1).unwrap().result.unwrap()["terminal_state"],
            "run_completed"
        );
        let alive1 = unsafe { libc::kill(summary1.pid as i32, 0) } == 0;
        assert!(
            !alive1,
            "cursor-agent acp pid {} stayed alive",
            summary1.pid
        );
        let t1 = std::fs::read_to_string(&summary1.transcript_path).unwrap();
        assert!(
            t1.contains("acp-live-ok"),
            "missing shell output in transcript: {t1}"
        );
        assert!(
            t1.contains("\"type\":\"tool-call\""),
            "missing tool-call in transcript"
        );
        assert!(
            t1.contains("\"type\":\"tool-result\""),
            "missing tool-result in transcript"
        );
        assert!(
            t1.contains("\"status\":\"success\""),
            "missing turn_ended success"
        );

        registry
            .claim(&run2, &session_id, &thread_id, None, Some("r2"), "cursor")
            .unwrap();
        let summary2 = start_cursor_acp_turn(CursorAcpRunConfig {
            session_id,
            thread_id,
            turn_id: None,
            run_id: run2.clone(),
            client_request_id: Some("r2".to_string()),
            cwd: temp.path().to_path_buf(),
            cursor_bin,
            prompt: "What exact word did I ask you to remember? Reply with just that word."
                .to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(summary1.provider_thread_id.clone()),
            model: Some("default[]".to_string()),
            machine_name: "cube-proof".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while registry.read(&run2).unwrap().state != "terminal" {
            assert!(Instant::now() < deadline, "live run2 did not terminate");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            registry.read(&run2).unwrap().result.unwrap()["terminal_state"],
            "run_completed"
        );
        let alive2 = unsafe { libc::kill(summary2.pid as i32, 0) } == 0;
        assert!(
            !alive2,
            "cursor-agent acp pid {} stayed alive",
            summary2.pid
        );
        let t2 = std::fs::read_to_string(&summary2.transcript_path).unwrap();
        assert!(
            t2.contains(&marker),
            "session/load did not retain {marker}: {t2}"
        );
        assert!(
            !t2.contains("acp-live-ok"),
            "session/load replay leaked into turn 2 transcript: {t2}"
        );
        eprintln!("REAL_CURSOR_ACP_SESSION_ID={}", summary1.provider_thread_id);

        unsafe {
            match previous_home {
                Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                None => std::env::remove_var("LONGHOUSE_HOME"),
            }
        }
    }
}
