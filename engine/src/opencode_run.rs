//! OpenCode Console turns over a Longhouse-owned `opencode serve`.
//!
//! One server per Console turn. The native OpenCode session persists across
//! turns; the server dies with the turn. Longhouse creates (or verifies) the
//! native session, submits the prompt with `prompt_async`, follows the turn on
//! the event stream, and decides the turn is over from OpenCode's own messages
//! (`turn_outcome`), never from a stream or a process ending.
//!
//! The event stream is progress only. A dropped stream costs progress, never
//! the outcome: every tick reconciles from `GET /session/{id}/message` and
//! `/session/status`, and missing evidence reads as unknown, not as finished.
//! The durable transcript comes from OpenCode's own database (`opencode_db`).
//!
//! Why `opencode serve` over HTTP, probed on opencode 1.18.32/33:
//! - `opencode run --attach` is broken upstream (exits 0 after `step_start`
//!   while the server finishes the turn). One transport only: a CLI plus a
//!   server would be two processes with conflicting completion signals.
//! - Use the v1 API (`prompt_async`, `/session/{id}/message`,
//!   `/session/status`, `/event`, `/abort`). The newer `/api/session/*`
//!   surface was unfinished (`wait` answered 503; a session created through it
//!   ran no step in 22 s). Re-probe each release; its durable event log would
//!   be the better recovery primitive if it lands.
//! - `GET /session/status` omits idle sessions, so a session idle at attach has
//!   no status row. Absent means idle (a Helm first send once never dispatched
//!   because this was read as "unknown").
//! - Two serves started in the same instant on a fresh data dir race
//!   (`database is locked`); `--port` is honoured.
//! - Turn end is "status idle and every assistant message parented at a message
//!   this turn submitted (prompt and each steer) is complete with
//!   `finish != tool-calls`". After a steer the continuation is parented at the
//!   steer, so the prompt's reply alone is not the turn.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::process::Child;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::console_adapter::{stderr_tail, ClaimLiveness, ConsoleSteerOutcome};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use crate::opencode_server::{HttpStatusError, OpenCodeServer};

pub const OPENCODE_RUN_ADAPTER: &str = "opencode_run";

/// A prompt was accepted but nothing answered it. OpenCode normally starts in
/// well under a second; this bounds a wedged server.
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// How often the turn is reconciled from the server's own state.
const RECONCILE_EVERY: Duration = Duration::from_secs(1);
/// How long an unreachable server is tolerated before the turn is failed.
const SERVER_DOWN_AFTER: Duration = Duration::from_secs(15);
/// How long "idle before the work finished" must persist before it is a failure:
/// a brief gap between steps is not the end of the turn.
const STALL_GRACE: Duration = Duration::from_secs(5);
/// The newest text preview per part is re-emitted at most this often.
const TEXT_PREVIEW_EVERY: Duration = Duration::from_millis(200);
/// A running tool's output so far is restated at most this often, the rate reply text is posted at.
const TOOL_OUTPUT_PREVIEW_EVERY: Duration = Duration::from_millis(100);

/// The output a running tool part has produced so far (the part's metadata carries it until the tool ends).
fn running_tool_output(part: &Value) -> Option<&str> {
    part.get("state")?
        .get("metadata")?
        .get("output")?
        .as_str()
        .filter(|output| !output.is_empty())
}

#[derive(Clone, Debug)]
pub struct OpenCodeRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub opencode_bin: String,
    pub prompt: String,
    /// Staged image files, sent as inline `file` parts of the prompt.
    pub image_paths: Vec<PathBuf>,
    pub resume_provider_thread_id: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct OpenCodeRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: Option<String>,
    pub launch_id: String,
    pub pid: u32,
    pub process_group_id: i32,
    pub stdout_path: String,
    pub stderr_path: String,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct OpenCodeRunSink {
    run: ConsoleRun,
    expected_provider_thread_id: Option<String>,
}

static OPENCODE_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "opencode",
    adapter: OPENCODE_RUN_ADAPTER,
    tag: "opencode-run",
    lifetime: "one_shot",
};

impl std::ops::Deref for OpenCodeRunSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for OpenCodeRunSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

/// What a restarted engine needs to reconnect to a turn, kept (0600, in the
/// run's private directory) beside its claim.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ServeState {
    server_url: String,
    username: String,
    password: String,
    directory: String,
    provider_session_id: Option<String>,
    /// Every user message this turn submitted, in order: the prompt, then each
    /// steer. Turn end is judged against all of them.
    message_ids: Vec<String>,
    /// The turn has settled and its server is being stopped: a steer arriving
    /// now is refused rather than posted to a session about to be torn down.
    #[serde(default)]
    closed: bool,
    /// The model the turn was started with; a steer carries it too, so the text
    /// never runs under a different one.
    #[serde(default)]
    model: Option<String>,
    /// Message IDs present before prompt submission, so recovery can identify
    /// a newly submitted prompt if the engine restarted before saving
    /// `message_ids`.
    #[serde(default)]
    known_message_ids: Vec<String>,
}

impl ServeState {
    const FILE: &'static str = "serve.json";

    fn server(&self) -> OpenCodeServer {
        OpenCodeServer {
            url: self.server_url.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            directory: self.directory.clone(),
        }
    }

    fn path(run_dir: &Path) -> PathBuf {
        run_dir.join(Self::FILE)
    }

    fn save(&self, run_dir: &Path) -> Result<()> {
        atomic_write_json(&Self::path(run_dir), &serde_json::to_value(self)?)
    }

    fn load(run_dir: &Path) -> Result<Self> {
        let path = Self::path(run_dir);
        serde_json::from_slice(
            &std::fs::read(&path)
                .with_context(|| format!("reading OpenCode server state {}", path.display()))?,
        )
        .context("OpenCode server state is invalid")
    }
}

// ---------------------------------------------------------------------------
// Turn outcome: decided from OpenCode's own messages.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct MessageView {
    id: String,
    role: String,
    parent_id: Option<String>,
    /// `stop`, `tool-calls`, ... once the model finished a step.
    finish: Option<String>,
    /// `(error name, message)` when the message ended in an error.
    error: Option<(String, String)>,
    /// OpenCode's own clock (epoch ms) for when the message was created and, for
    /// a reply, completed: the evidence a steer's outcome rests on.
    created_ms: Option<i64>,
    completed_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnOutcome {
    Running,
    Completed,
    Cancelled,
    /// Idle with work unfinished. Not yet a failure: it must persist for
    /// `STALL_GRACE`, so a gap between steps is not mistaken for the end.
    Stalled(String),
    Failed(String),
    DeliveryUnknown(String),
    AuthFailed(String),
}

fn parse_messages(list: &Value) -> Vec<MessageView> {
    list.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let info = item.get("info")?;
                    let error = info
                        .get("error")
                        .filter(|error| !error.is_null())
                        .map(|error| {
                            let name = error
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("Error")
                                .to_string();
                            let message = error
                                .get("data")
                                .and_then(|data| data.get("message"))
                                .and_then(Value::as_str)
                                .or_else(|| error.get("message").and_then(Value::as_str))
                                .unwrap_or("")
                                .to_string();
                            (name, message)
                        });
                    Some(MessageView {
                        id: info.get("id")?.as_str()?.to_string(),
                        role: info.get("role")?.as_str()?.to_string(),
                        parent_id: info
                            .get("parentID")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        finish: info
                            .get("finish")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        error,
                        created_ms: time_ms(info, "created"),
                        completed_ms: time_ms(info, "completed"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn time_ms(info: &Value, key: &str) -> Option<i64> {
    let value = info.get("time")?.get(key)?;
    value
        .as_i64()
        .or_else(|| value.as_f64().map(|ms| ms as i64))
}

/// Is this an assistant reply to something the turn submitted?
fn answers_submission(message: &MessageView, submitted: &[String]) -> bool {
    message.role == "assistant"
        && message
            .parent_id
            .as_ref()
            .is_some_and(|parent| submitted.contains(parent))
}

/// Nothing has replied since the newest message this turn submitted. After a
/// steer the reply to the prompt is not the end of the turn: the steer is a new
/// user message, and the turn is over only once OpenCode has answered past it
/// (its own loop stops when the last reply is newer than the last user message).
fn awaiting_answer(messages: &[MessageView], submitted: &[String]) -> bool {
    let Some(newest) = messages
        .iter()
        .rposition(|message| submitted.contains(&message.id))
    else {
        return true;
    };
    !messages[newest + 1..]
        .iter()
        .any(|message| answers_submission(message, submitted))
}

/// Is the turn over, and how did it end?
///
/// The assistant messages that answer anything this turn submitted (the prompt
/// and each steer) are the turn: after a steer the continuation is parented at
/// the steer message, not the prompt, so the parent id alone would lose it. An
/// errored answer ends the turn at once. Otherwise the turn is over only when
/// the session is idle, the newest submission has been answered, and the last
/// answer finished with `stop`; `tool-calls` means another step is coming (idle
/// then is `Stalled`, which the caller times out), and no answer yet means the
/// turn has not started (the caller times that out too).
fn turn_outcome(messages: &[MessageView], submitted: &[String], busy: bool) -> TurnOutcome {
    let answers: Vec<&MessageView> = messages
        .iter()
        .filter(|message| answers_submission(message, submitted))
        .collect();
    if let Some((name, message)) = answers.iter().find_map(|message| message.error.as_ref()) {
        return if name == "MessageAbortedError" {
            TurnOutcome::Cancelled
        } else if name == "ProviderAuthError" {
            let reason = if message.is_empty() {
                format!("OpenCode provider error: {name}")
            } else {
                format!("OpenCode provider error: {name}: {message}")
            };
            TurnOutcome::AuthFailed(reason)
        } else if message.is_empty() {
            TurnOutcome::Failed(format!("OpenCode provider error: {name}"))
        } else {
            TurnOutcome::Failed(format!("OpenCode provider error: {name}: {message}"))
        };
    }
    if busy || awaiting_answer(messages, submitted) {
        return TurnOutcome::Running;
    }
    match answers.last().map(|message| message.finish.as_deref()) {
        None => TurnOutcome::Running,
        Some(Some("stop")) => TurnOutcome::Completed,
        Some(Some("tool-calls")) | Some(None) => {
            TurnOutcome::Stalled("OpenCode went idle before it finished its work".to_string())
        }
        Some(Some(other)) => {
            TurnOutcome::Failed(format!("OpenCode ended the turn with finish={other}"))
        }
    }
}

fn terminal_outcome(
    outcome: TurnOutcome,
    cancel_requested: bool,
) -> (&'static str, Option<String>, &'static str) {
    match outcome {
        TurnOutcome::Completed => ("run_completed", None, "run_completed"),
        TurnOutcome::Cancelled => ("run_cancelled", None, "run_cancelled"),
        TurnOutcome::Failed(_) if cancel_requested => ("run_cancelled", None, "run_cancelled"),
        TurnOutcome::DeliveryUnknown(_) if cancel_requested => {
            ("run_cancelled", None, "run_cancelled")
        }
        TurnOutcome::AuthFailed(_) if cancel_requested => ("run_cancelled", None, "run_cancelled"),
        TurnOutcome::Failed(reason) => ("run_failed", Some(reason), "run_failed"),
        TurnOutcome::DeliveryUnknown(reason) => ("run_failed", Some(reason), "delivery_unknown"),
        TurnOutcome::AuthFailed(reason) => (
            "run_failed",
            Some(reason),
            crate::provider_auth::AUTH_REQUIRED,
        ),
        TurnOutcome::Running | TurnOutcome::Stalled(_) => (
            "run_failed",
            Some("OpenCode turn ended without an outcome".to_string()),
            "run_failed",
        ),
    }
}

/// The first user message that was not there before the prompt was posted.
fn new_user_message(messages: &[MessageView], known: &HashSet<String>) -> Option<String> {
    messages
        .iter()
        .find(|message| message.role == "user" && !known.contains(&message.id))
        .map(|message| message.id.clone())
}

/// `provider/model` -> the `{providerID, modelID}` a prompt carries.
fn model_ref(model: &str) -> Option<Value> {
    let (provider, model_id) = model.trim().split_once('/')?;
    (!provider.is_empty() && !model_id.is_empty())
        .then(|| json!({"providerID": provider, "modelID": model_id}))
}

fn mime_for_image(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

fn staged_images(image_paths: &[PathBuf]) -> Vec<crate::input_attachments::StagedAttachment> {
    image_paths
        .iter()
        .map(|path| crate::input_attachments::StagedAttachment {
            path: path.clone(),
            mime_type: mime_for_image(path).to_string(),
        })
        .collect()
}

/// Effective model string for an OpenCode prompt or command. When resuming an
/// existing OpenCode session with Default (`None`), explicitly pass OpenCode's
/// configured default model so OpenCode does not fall back to the session's
/// prior override.
fn effective_opencode_model(config: &OpenCodeRunConfig) -> Option<String> {
    if let Some(explicit) = normalized_optional(&config.model) {
        return Some(explicit);
    }
    if normalized_optional(&config.resume_provider_thread_id).is_some() {
        return crate::provider_models::configured_default("opencode").0;
    }
    None
}

fn prompt_body(config: &OpenCodeRunConfig) -> Result<Value> {
    let images = staged_images(&config.image_paths);
    // Attachment-only turns send no blank text part.
    let text = config.prompt.trim();
    let parts = crate::opencode_control::prompt_parts(text, &images)?;
    let mut body = json!({ "parts": parts, "system": crate::session_note::text() });
    if let Some(model) = effective_opencode_model(config) {
        let resolved = model_ref(&model).with_context(|| {
            format!("OpenCode model {model:?} must be in 'provider/model' format")
        })?;
        body["model"] = resolved;
    }
    if let Some(variant) = normalized_optional(&config.effort) {
        body["variant"] = json!(variant);
    }
    Ok(body)
}

// ---------------------------------------------------------------------------
// Live progress: native events -> the stream events the server already reads.
// ---------------------------------------------------------------------------

enum Action {
    /// A preview event for the timeline: `{type, timestamp, sessionID, part}`.
    Stream(Value),
    /// A permission is pending: Console is bypass-only, so it is approved.
    ApprovePermission(String),
    /// A question has no human to answer it: it is rejected, never left hanging.
    RejectQuestion(String),
    /// Something that can end the turn happened: reconcile now.
    Reconcile,
    /// A compaction's summary message started or finished: the phase, and the
    /// message, whose id keys the phase event so each compaction gets its own.
    CompactionPhase(&'static str, String),
}

struct Projector {
    session_id: String,
    /// message id -> role, from `message.updated`.
    roles: HashMap<String, String>,
    /// (part id, status) already emitted, so a repeated update is one event.
    emitted: HashSet<(String, String)>,
    text: HashMap<String, String>,
    last_text_emit: HashMap<String, Instant>,
    /// part id -> part type, from `message.part.updated`. A delta carries only
    /// the part id, and a reasoning part's deltas are `field: "text"` too, so
    /// this is the only way to tell reply text from reasoning.
    part_types: HashMap<String, String>,
    /// Cumulative reasoning text per reasoning part.
    reasoning: HashMap<String, String>,
    /// Length of the output last restated for each running tool part.
    tool_output_len: HashMap<String, usize>,
    last_tool_emit: HashMap<String, Instant>,
}

impl Projector {
    fn new(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            roles: HashMap::new(),
            emitted: HashSet::new(),
            text: HashMap::new(),
            last_text_emit: HashMap::new(),
            part_types: HashMap::new(),
            reasoning: HashMap::new(),
            tool_output_len: HashMap::new(),
            last_tool_emit: HashMap::new(),
        }
    }

    fn is_ours(&self, value: Option<&Value>) -> bool {
        value.and_then(Value::as_str) == Some(self.session_id.as_str())
    }

    fn assistant_message(&self, message_id: Option<&str>) -> bool {
        // A part can outrun its message.updated; only a known user message is
        // excluded.
        message_id.is_none_or(|id| self.roles.get(id).map(String::as_str) != Some("user"))
    }

    /// True the first time `(part, key)` is delivered, false after.
    fn mark_delivered(&mut self, part_id: &str, key: &str) -> bool {
        self.emitted.insert((part_id.to_string(), key.to_string()))
    }

    /// A restarted engine has not seen what the previous one already logged;
    /// learn it from the stream log so backfill never repeats it.
    fn seed_from_log(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(part) = event.get("part") else {
                continue;
            };
            let Some(id) = part.get("id").and_then(Value::as_str) else {
                continue;
            };
            let key = match event.get("type").and_then(Value::as_str) {
                Some("step_start") => "step_start".to_string(),
                Some("step_finish") => "step_finish".to_string(),
                Some("tool_use") => part
                    .get("state")
                    .and_then(|state| state.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_string(),
                Some("text")
                    if part
                        .get("time")
                        .and_then(|time| time.get("end"))
                        .is_some_and(|end| !end.is_null()) =>
                {
                    "final".to_string()
                }
                _ => continue,
            };
            self.mark_delivered(id, &key);
        }
    }

    fn reasoning_part(
        part_id: &str,
        message_id: Option<&Value>,
        session_id: &str,
        text: &str,
    ) -> Value {
        json!({
            "id": part_id,
            "messageID": message_id,
            "sessionID": session_id,
            "type": "reasoning",
            "text": text,
        })
    }

    fn stream_event(kind: &str, part: &Value) -> Action {
        Action::Stream(json!({
            "type": kind,
            "timestamp": Utc::now().timestamp_millis(),
            "sessionID": part.get("sessionID"),
            "part": part,
        }))
    }

    fn interpret(&mut self, frame: &Value, now: Instant) -> Vec<Action> {
        let props = frame.get("properties").unwrap_or(&Value::Null);
        match frame.get("type").and_then(Value::as_str) {
            Some("message.updated") => {
                let Some(info) = props.get("info") else {
                    return Vec::new();
                };
                if !self.is_ours(info.get("sessionID")) {
                    return Vec::new();
                }
                if let (Some(id), Some(role)) = (
                    info.get("id").and_then(Value::as_str),
                    info.get("role").and_then(Value::as_str),
                ) {
                    self.roles.insert(id.to_string(), role.to_string());
                }
                let finished = info
                    .get("time")
                    .and_then(|time| time.get("completed"))
                    .is_some_and(|completed| !completed.is_null());
                let mut actions = Vec::new();
                // A compaction's summary is an assistant message `summary: true`
                // (opencode_bridge.rs `CompactionTracker` has the captured
                // sequence): compacting until it finishes, then the turn goes on.
                if info.get("role").and_then(Value::as_str) == Some("assistant")
                    && info.get("summary").and_then(Value::as_bool) == Some(true)
                {
                    let id = info.get("id").and_then(Value::as_str).unwrap_or_default();
                    if !finished && self.mark_delivered(id, "compacting") {
                        actions.push(Action::CompactionPhase(
                            crate::managed_phase_contract::PHASE_COMPACTING,
                            id.to_string(),
                        ));
                    } else if finished
                        && self
                            .emitted
                            .contains(&(id.to_string(), "compacting".to_string()))
                        && self.mark_delivered(id, "compacted")
                    {
                        actions.push(Action::CompactionPhase(
                            crate::managed_phase_contract::PHASE_THINKING,
                            id.to_string(),
                        ));
                    }
                }
                if finished {
                    actions.push(Action::Reconcile);
                }
                actions
            }
            Some("message.part.updated") => {
                let Some(part) = props.get("part") else {
                    return Vec::new();
                };
                if !self.is_ours(part.get("sessionID"))
                    || !self.assistant_message(part.get("messageID").and_then(Value::as_str))
                {
                    return Vec::new();
                }
                let part_id = part.get("id").and_then(Value::as_str).unwrap_or_default();
                if let Some(kind) = part.get("type").and_then(Value::as_str) {
                    self.part_types
                        .insert(part_id.to_string(), kind.to_string());
                }
                match part.get("type").and_then(Value::as_str) {
                    Some("step-start") if self.mark_delivered(part_id, "step_start") => {
                        vec![Self::stream_event("step_start", part)]
                    }
                    Some("step-finish") if self.mark_delivered(part_id, "step_finish") => {
                        vec![Self::stream_event("step_finish", part)]
                    }
                    Some("text") => {
                        // The snapshot is authoritative, except an empty one: a
                        // part is announced with no text, possibly after deltas.
                        if let Some(text) = part
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|text| !text.is_empty())
                        {
                            self.text.insert(part_id.to_string(), text.to_string());
                        }
                        let finished = part
                            .get("time")
                            .and_then(|time| time.get("end"))
                            .is_some_and(|end| !end.is_null());
                        if finished {
                            self.mark_delivered(part_id, "final");
                        }
                        vec![Self::stream_event("text", part)]
                    }
                    Some("reasoning") => {
                        // The snapshot is authoritative; a part announced empty keeps what its deltas built,
                        // including deltas that arrived before the part was known to be reasoning.
                        let carried = self.text.remove(part_id);
                        match part.get("text").and_then(Value::as_str) {
                            Some(text) if !text.is_empty() => {
                                self.reasoning.insert(part_id.to_string(), text.to_string());
                            }
                            _ => {
                                if let Some(carried) = carried {
                                    self.reasoning.entry(part_id.to_string()).or_insert(carried);
                                }
                            }
                        }
                        match self.reasoning.get(part_id).filter(|text| !text.is_empty()) {
                            Some(text) => vec![Self::stream_event(
                                "reasoning",
                                &Self::reasoning_part(
                                    part_id,
                                    part.get("messageID"),
                                    &self.session_id,
                                    text,
                                ),
                            )],
                            None => Vec::new(),
                        }
                    }
                    Some("tool") => {
                        let state = part.get("state");
                        let status = state
                            .and_then(|state| state.get("status"))
                            .and_then(Value::as_str)
                            .unwrap_or("pending")
                            .to_string();
                        if self.mark_delivered(part_id, &status) {
                            if status == "running" {
                                self.last_tool_emit.insert(part_id.to_string(), now);
                                self.tool_output_len.insert(
                                    part_id.to_string(),
                                    running_tool_output(part).map_or(0, str::len),
                                );
                            }
                            return vec![Self::stream_event("tool_use", part)];
                        }
                        // A running tool restates its output so far, as often as reply text is restated.
                        let Some(output) = running_tool_output(part).filter(|_| {
                            status == "running"
                                && !crate::qa_fault::mutant("opencode-console-tool-output-forward")
                        }) else {
                            return Vec::new();
                        };
                        if self.tool_output_len.get(part_id) == Some(&output.len())
                            || self.last_tool_emit.get(part_id).is_some_and(|last| {
                                now.duration_since(*last) < TOOL_OUTPUT_PREVIEW_EVERY
                            })
                        {
                            return Vec::new();
                        }
                        self.tool_output_len
                            .insert(part_id.to_string(), output.len());
                        self.last_tool_emit.insert(part_id.to_string(), now);
                        let mut trimmed = part.clone();
                        trimmed["state"]["metadata"]["output"] = json!(
                            crate::status_slot::bounded_tool_tail(output).unwrap_or_default()
                        );
                        match Self::stream_event("tool_use", &trimmed) {
                            // Marked so the phase is not restated for every update.
                            Action::Stream(mut event) => {
                                event["update"] = json!(true);
                                vec![Action::Stream(event)]
                            }
                            other => vec![other],
                        }
                    }
                    _ => Vec::new(),
                }
            }
            Some("message.part.delta") => {
                if !self.is_ours(props.get("sessionID"))
                    || props.get("field").and_then(Value::as_str) != Some("text")
                    || !self.assistant_message(props.get("messageID").and_then(Value::as_str))
                {
                    return Vec::new();
                }
                let (Some(part_id), Some(delta)) = (
                    props.get("partID").and_then(Value::as_str),
                    props.get("delta").and_then(Value::as_str),
                ) else {
                    return Vec::new();
                };
                // Only a part known to be reply text is previewed as reply text.
                // Reasoning and any other part type never is. A delta that
                // outruns its `message.part.updated` is kept and shown once the
                // part is known to be text.
                let known_text = match self.part_types.get(part_id).map(String::as_str) {
                    Some("text") => true,
                    Some("reasoning")
                        if crate::qa_fault::mutant("opencode-console-thinking-as-reply") =>
                    {
                        true
                    }
                    Some("reasoning") => {
                        let text = self.reasoning.entry(part_id.to_string()).or_default();
                        if !crate::qa_fault::mutant("opencode-console-thinking-forward") {
                            crate::status_slot::append_live_text(text, delta);
                        }
                        let due = self
                            .last_text_emit
                            .get(part_id)
                            .is_none_or(|last| now.duration_since(*last) >= TEXT_PREVIEW_EVERY);
                        if !due {
                            return Vec::new();
                        }
                        self.last_text_emit.insert(part_id.to_string(), now);
                        return vec![Self::stream_event(
                            "reasoning",
                            &Self::reasoning_part(
                                part_id,
                                props.get("messageID"),
                                &self.session_id,
                                text,
                            ),
                        )];
                    }
                    Some(_) => return Vec::new(),
                    None => false,
                };
                let text = self.text.entry(part_id.to_string()).or_default();
                text.push_str(delta);
                if !known_text {
                    return Vec::new();
                }
                let due = self
                    .last_text_emit
                    .get(part_id)
                    .is_none_or(|last| now.duration_since(*last) >= TEXT_PREVIEW_EVERY);
                if !due {
                    return Vec::new();
                }
                self.last_text_emit.insert(part_id.to_string(), now);
                let part = json!({
                    "id": part_id,
                    "messageID": props.get("messageID"),
                    "sessionID": self.session_id,
                    "type": "text",
                    "text": text,
                });
                vec![Self::stream_event("text", &part)]
            }
            Some("session.idle") | Some("session.error") => {
                if self.is_ours(props.get("sessionID")) || props.get("sessionID").is_none() {
                    vec![Action::Reconcile]
                } else {
                    Vec::new()
                }
            }
            Some("session.status") => {
                let idle = props
                    .get("status")
                    .and_then(|status| status.get("type"))
                    .and_then(Value::as_str)
                    == Some("idle");
                if idle && self.is_ours(props.get("sessionID")) {
                    vec![Action::Reconcile]
                } else {
                    Vec::new()
                }
            }
            // This server exists for this one turn: any permission it asks for,
            // including a subagent's, is the turn's own.
            Some("permission.asked") => props
                .get("id")
                .and_then(Value::as_str)
                .map(|id| vec![Action::ApprovePermission(id.to_string())])
                .unwrap_or_default(),
            Some("question.asked") => props
                .get("id")
                .and_then(Value::as_str)
                .map(|id| vec![Action::RejectQuestion(id.to_string())])
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }
}

/// What the event pump hands the turn: a frame, or a note that the stream
/// (re)connected so the turn re-reads state it may have missed.
enum Frame {
    Event(Value),
    Connected,
}

async fn pump_events(server: OpenCodeServer, frames: mpsc::Sender<Frame>) {
    loop {
        if let Ok(mut response) = server.events().await {
            if frames.send(Frame::Connected).await.is_err() {
                return;
            }
            let mut pending = String::new();
            while let Ok(Some(chunk)) = response.chunk().await {
                pending.push_str(&String::from_utf8_lossy(&chunk));
                while let Some((boundary, delimiter_len)) =
                    crate::opencode_bridge::sse_frame_boundary(&pending)
                {
                    let frame = pending[..boundary].to_string();
                    pending.drain(..boundary + delimiter_len);
                    for line in frame.lines() {
                        let Some(data) = line.strip_prefix("data:") else {
                            continue;
                        };
                        if let Ok(event) = serde_json::from_str::<Value>(data.trim()) {
                            if frames.send(Frame::Event(event)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        }
        if frames.is_closed() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The stream events Longhouse projected, one JSON object per line: the
/// provider-response evidence a run retains as its `stdout`.
struct StreamLog {
    file: File,
    seq: u64,
}

impl StreamLog {
    fn open(path: &Path) -> Result<Self> {
        Ok(Self {
            file: private_output_file(path)?,
            seq: 0,
        })
    }

    fn append(&mut self, event: &Value) -> Result<u64> {
        self.seq += 1;
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        Ok(self.seq)
    }

    /// Continue a log a previous engine started: append, and count its lines.
    fn reopen(path: &Path) -> Result<Self> {
        let seq = std::fs::read(path)
            .map(|bytes| bytes.iter().filter(|byte| **byte == b'\n').count() as u64)
            .unwrap_or(0);
        Ok(Self {
            file: OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)?,
            seq,
        })
    }

    fn bytes(&self) -> u64 {
        self.file.metadata().map(|meta| meta.len()).unwrap_or(0)
    }
}

struct SpawnedServer {
    child: Child,
    pid: u32,
    process_group_id: i32,
    server: OpenCodeServer,
    argv: Vec<String>,
}

/// Start `opencode serve` in its own process group on a fresh loopback port
/// with a fresh password. Output goes to the given files.
fn spawn_server(
    opencode_bin: &str,
    cwd: &Path,
    stdout: File,
    stderr: File,
) -> Result<SpawnedServer> {
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .context("could not reserve a loopback port for OpenCode")?;
        listener.local_addr()?.port()
    };
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let args = [
        "serve".to_string(),
        "--hostname".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        port.to_string(),
        "--pure".to_string(),
    ];
    let mut command = crate::spawn_responsibility::tokio_provider_command(opencode_bin);
    ManagedIdentity::new(ManagedProvider::Opencode).apply(&mut command, &[]);
    command
        .args(&args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        // The user's own OpenCode configuration applies; only the server
        // credentials are Longhouse's.
        .env_remove("OPENCODE_CONFIG")
        .env_remove("OPENCODE_CONFIG_CONTENT")
        .env("OPENCODE_SERVER_USERNAME", crate::opencode_server::USERNAME)
        .env("OPENCODE_SERVER_PASSWORD", &password);
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, || Ok(()));
    let child = command
        .spawn()
        .with_context(|| format!("spawning `{opencode_bin} serve`"))?;
    let pid = child.id().context("opencode serve returned no pid")?;
    let process_group_id =
        i32::try_from(pid).context("OpenCode pid exceeds process-group range")?;
    let mut argv = vec![opencode_bin.to_string()];
    argv.extend(args);
    Ok(SpawnedServer {
        child,
        pid,
        process_group_id,
        server: OpenCodeServer {
            url: format!("http://127.0.0.1:{port}"),
            username: crate::opencode_server::USERNAME.to_string(),
            password,
            directory: cwd.to_string_lossy().to_string(),
        },
        argv,
    })
}

// ---------------------------------------------------------------------------
// Starting, following and finishing a turn.
// ---------------------------------------------------------------------------

pub async fn start_opencode_run_turn(config: OpenCodeRunConfig) -> Result<OpenCodeRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    let resume_provider_thread_id = normalized_optional(&config.resume_provider_thread_id);
    if let Some(value) = resume_provider_thread_id.as_deref() {
        validate_provider_thread_id(value)?;
    }

    let launch_id = Uuid::new_v4().to_string();
    let conversation_lock = crate::conversation_lock::ConversationLock::acquire_after_own_release(
        &crate::config::get_longhouse_home()?,
        "opencode",
        &config.session_id,
        resume_provider_thread_id.as_deref(),
        crate::conversation_lock::OWN_RELEASE_WAIT,
    )
    .await?;
    let state_root = opencode_console_root()?;
    reserve_binding(
        &state_root,
        &config.session_id,
        &config.thread_id,
        config.turn_id.as_deref(),
        &config.run_id,
        config.client_request_id.as_deref(),
        resume_provider_thread_id.as_deref(),
        &launch_id,
    )?;

    match start_reserved_turn(
        &config,
        resume_provider_thread_id,
        launch_id.clone(),
        conversation_lock,
    )
    .await
    {
        Ok(summary) => Ok(summary),
        Err(error) => {
            rollback_binding(&state_root, &config.session_id, &launch_id);
            Err(error)
        }
    }
}

async fn start_reserved_turn(
    config: &OpenCodeRunConfig,
    resume_provider_thread_id: Option<String>,
    launch_id: String,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) -> Result<OpenCodeRunSummary> {
    let run_dir = crate::config::get_agent_dir()?
        .join("opencode-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    // `stdout.jsonl` is the provider-response evidence: the stream events
    // Longhouse projected, one per line. The server's own output is separate.
    let stdout_path = run_dir.join("stdout.jsonl");
    let stderr_path = run_dir.join("stderr.log");
    let stream = StreamLog::open(&stdout_path)?;
    crate::console_sink::post_console_turn_start(
        &OPENCODE_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let spawned = spawn_server(
        &config.opencode_bin,
        &config.cwd,
        private_output_file(&run_dir.join("server.log"))?,
        private_output_file(&stderr_path)?,
    )?;
    let SpawnedServer {
        child,
        pid,
        process_group_id,
        server,
        argv,
    } = spawned;
    let started = async {
        conversation_lock.publish_owner(&config.run_id, pid)?;
        let state = ServeState {
            server_url: server.url.clone(),
            username: server.username.clone(),
            password: server.password.clone(),
            directory: server.directory.clone(),
            provider_session_id: resume_provider_thread_id.clone(),
            message_ids: Vec::new(),
            closed: false,
            model: normalized_optional(&config.model),
            known_message_ids: Vec::new(),
        };
        state.save(&run_dir)?;
        let model = normalized_optional(&config.model);
        let result = json!({
            "session_id": config.session_id,
            "thread_id": config.thread_id,
            "run_id": config.run_id,
            "provider": "opencode",
            "transport": OPENCODE_RUN_ADAPTER,
            "provider_thread_id": resume_provider_thread_id,
            "launch_id": launch_id,
            "pid": pid,
            "process_group_id": process_group_id,
            "stdout_path": stdout_path,
            "stderr_path": stderr_path,
            "cwd": config.cwd,
            "machine_name": config.machine_name,
            "argv": argv,
            "model": model,
            "server_url": server.url,
            "prompt_delivered": false,
        });
        crate::turn_claims::default_registry()?.mark_spawned_invocation(
            &config.run_id,
            pid,
            process_group_id,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
            OPENCODE_RUN_ADAPTER,
            &launch_id,
            resume_provider_thread_id.as_deref(),
            &stdout_path.to_string_lossy(),
            &stderr_path.to_string_lossy(),
            result,
        )?;
        anyhow::Ok(state)
    }
    .await;
    let state = match started {
        Ok(state) => state,
        Err(error) => {
            if !cleanup_process_group(Some(process_group_id)).await {
                conversation_lock.handoff_for_restart();
            }
            return Err(error);
        }
    };
    let sink = OpenCodeRunSink {
        run: ConsoleRun {
            provider: &OPENCODE_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.clone(),
            process_group_id: Some(process_group_id),
            machine_name: config.machine_name.clone(),
            local_db_path: config.local_db_path.clone(),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        expected_provider_thread_id: resume_provider_thread_id.clone(),
    };
    let turn_config = config.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    #[cfg(test)]
    let test_monitor_launch_id = launch_id.clone();
    let monitor_task = tokio::spawn(async move {
        drive_turn(
            child,
            server,
            state,
            run_dir,
            stream,
            sink,
            turn_config,
            conversation_lock,
        )
        .await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);
    Ok(OpenCodeRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: resume_provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        argv,
    })
}

#[allow(clippy::too_many_arguments)]
async fn drive_turn(
    mut child: Child,
    server: OpenCodeServer,
    mut state: ServeState,
    run_dir: PathBuf,
    mut stream: StreamLog,
    sink: OpenCodeRunSink,
    config: OpenCodeRunConfig,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) {
    let (frames_tx, mut frames) = mpsc::channel::<Frame>(256);
    let mut pump = None;
    let begun = begin_turn(
        &mut child,
        &server,
        &mut state,
        &run_dir,
        &sink,
        &config,
        &frames_tx,
        &mut pump,
        &mut conversation_lock,
    )
    .await;
    let (provider_session_id, posted_at) = match begun {
        Ok(begun) => begun,
        Err(error) => {
            if let Some(pump) = pump {
                pump.abort();
            }
            let session = state.provider_session_id.clone();
            if !finish_turn(
                &server,
                &sink,
                &mut stream,
                &mut Projector::new(session.as_deref().unwrap_or_default()),
                Some(child),
                session.as_deref(),
                &[],
                TurnOutcome::Failed(format!("{error:#}")),
                &run_dir,
            )
            .await
            {
                conversation_lock.handoff_for_restart();
            }
            return;
        }
    };
    let mut projector = Projector::new(&provider_session_id);
    let (outcome, submitted) = follow_turn(
        Some(&mut child),
        &server,
        &sink,
        &mut stream,
        &mut projector,
        &mut frames,
        &provider_session_id,
        &state.message_ids,
        posted_at,
        &run_dir,
    )
    .await;
    if let Some(pump) = pump {
        pump.abort();
    }
    if !finish_turn(
        &server,
        &sink,
        &mut stream,
        &mut projector,
        Some(child),
        Some(&provider_session_id),
        &submitted,
        outcome,
        &run_dir,
    )
    .await
    {
        conversation_lock.handoff_for_restart();
    }
}

/// Readiness, the native session, the subscription, the prompt. Returns the
/// native session id and when the prompt was accepted.
#[allow(clippy::too_many_arguments)]
async fn begin_turn(
    child: &mut Child,
    server: &OpenCodeServer,
    state: &mut ServeState,
    run_dir: &Path,
    sink: &OpenCodeRunSink,
    config: &OpenCodeRunConfig,
    frames: &mpsc::Sender<Frame>,
    pump: &mut Option<tokio::task::JoinHandle<()>>,
    conversation_lock: &mut crate::conversation_lock::ConversationLock,
) -> Result<(String, Instant)> {
    crate::opencode_server::wait_ready(server, child).await?;
    let mut known = HashSet::new();
    let provider_session_id = match normalized_optional(&config.resume_provider_thread_id) {
        Some(id) => {
            // Resume never creates a session behind the user's back.
            match server.get(&format!("/session/{id}")).await {
                Ok(_) => {}
                Err(error) if http_status(&error) == Some(404) => {
                    anyhow::bail!("OpenCode session {id} does not exist in this data directory")
                }
                Err(error) => return Err(error),
            }
            let existing = server.get(&format!("/session/{id}/message")).await?;
            known.extend(
                parse_messages(&existing)
                    .into_iter()
                    .map(|message| message.id),
            );
            id
        }
        None => {
            let created = server
                .post("/session", Some(json!({"title": "Longhouse Console"})))
                .await?;
            let id = created
                .get("id")
                .and_then(Value::as_str)
                .context("OpenCode created a session without an id")?
                .to_string();
            validate_provider_thread_id(&id)?;
            id
        }
    };
    conversation_lock.bind_native(&provider_session_id)?;
    promote_binding(sink, &provider_session_id)?;
    crate::turn_claims::default_registry()?.mark_provider_binding(
        &sink.run_id,
        &provider_session_id,
        None,
    )?;
    sink.post_binding(&provider_session_id).await;
    state.provider_session_id = Some(provider_session_id.clone());
    state.save(run_dir)?;

    // Subscribe before submitting, so the first step's progress is not missed.
    *pump = Some(tokio::spawn(pump_events(server.clone(), frames.clone())));

    // Persist prior message IDs and the durable `WriteIntended` fence BEFORE
    // the HTTP POST so a restart before `message_ids` is saved never falsely
    // reports that the prompt was not submitted.
    state.known_message_ids = known.iter().cloned().collect();
    state.save(run_dir)?;
    crate::turn_claims::default_registry()
        .context("opening turn-claim registry before OpenCode prompt POST")?
        .record_prompt_write_intended(&sink.run_id)
        .context("persisting OpenCode pre-write delivery fence")?;

    submit_console_prompt(server, &provider_session_id, config).await?;
    let posted_at = Instant::now();
    if let Ok(registry) = crate::turn_claims::default_registry() {
        let _ = registry.record_prompt_accepted(&sink.run_id);
    }
    sink.post_prompt_delivered();
    // Launch already reports Working. Only an accepted prompt is evidence
    // that OpenCode has started processing this turn.
    sink.post_phase("thinking", None).await;
    // OpenCode assigns the user message id; the session has one execution owner,
    // so the first user message that was not there before is this turn's.
    let deadline = Instant::now() + Duration::from_secs(10);
    let message_id = loop {
        let list = server
            .get(&format!("/session/{provider_session_id}/message"))
            .await?;
        if let Some(id) = new_user_message(&parse_messages(&list), &known) {
            break id;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "OpenCode accepted the prompt but never recorded it"
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    };
    state.message_ids.push(message_id);
    state.save(run_dir)?;
    Ok((provider_session_id, posted_at))
}

/// Submit the turn's prompt. A slash command OpenCode's server serves (a
/// built-in template, a custom command, an MCP prompt, a skill) runs through
/// `POST /session/{id}/command`, as the TUI runs it on Enter; a command only
/// the TUI has cannot run here, since a Console session has no TUI. Anything
/// else is the prompt (a `//` literal with one slash dropped).
async fn submit_console_prompt(
    server: &OpenCodeServer,
    provider_session_id: &str,
    config: &OpenCodeRunConfig,
) -> Result<()> {
    if let Some(command) = crate::slash_input::command(&config.prompt) {
        let listed = server.get("/command").await?;
        let served = listed
            .as_array()
            .map(|items| {
                items.iter().any(|item| {
                    item.get("name").and_then(Value::as_str) == Some(command.name.as_str())
                })
            })
            .unwrap_or(false);
        if served {
            let mut body = json!({"command": command.name, "arguments": command.args});
            // The command route takes the model as "provider/model".
            if let Some(model) = effective_opencode_model(config) {
                if model_ref(&model).is_none() {
                    anyhow::bail!("OpenCode model {model:?} must be in 'provider/model' format");
                }
                body["model"] = json!(model);
            }
            if let Some(variant) = normalized_optional(&config.effort) {
                body["variant"] = json!(variant);
            }
            // The route answers once the turn is over; the turn is observed
            // like any other, so the request runs in the background.
            let server = server.clone();
            let path = format!("/session/{provider_session_id}/command");
            let request = tokio::spawn(async move { server.post(&path, Some(body)).await });
            match tokio::time::timeout(Duration::from_millis(1500), request).await {
                Ok(Ok(Err(error))) => return Err(error.context("OpenCode refused the command")),
                Ok(Err(join)) => anyhow::bail!("OpenCode command request failed: {join}"),
                _ => {}
            }
            return Ok(());
        }
        if crate::opencode_control::is_tui_command(&command.name) {
            anyhow::bail!(
                "/{} is a command of OpenCode's terminal, which a Console session does not have; run it in an OpenCode Helm session",
                command.name
            );
        }
    }
    let mut body = prompt_body(config)?;
    if let Some(parts) = body.get_mut("parts").and_then(Value::as_array_mut) {
        for part in parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                part["text"] = json!(crate::slash_input::message_text(text));
            }
        }
    }
    server
        .post(
            &format!("/session/{provider_session_id}/prompt_async"),
            Some(body),
        )
        .await
        .context("OpenCode did not accept the prompt")?;
    Ok(())
}

fn http_status(error: &anyhow::Error) -> Option<u16> {
    error
        .downcast_ref::<HttpStatusError>()
        .map(|error| error.status)
}

async fn observe(server: &OpenCodeServer, session_id: &str) -> Result<(Vec<MessageView>, bool)> {
    let list = server
        .get(&format!("/session/{session_id}/message"))
        .await?;
    let statuses = server.get("/session/status").await?;
    // The map lists only sessions that are doing something; absent is idle.
    let busy = statuses
        .get(session_id)
        .and_then(|status| status.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|kind| kind != "idle");
    Ok((parse_messages(&list), busy))
}

/// Approve a permission once; each request id is answered at most once.
fn approve(server: &OpenCodeServer, replied: &mut HashSet<String>, id: String) {
    if replied.insert(id.clone()) {
        spawn_reply(
            server,
            format!("/permission/{id}/reply"),
            Some(json!({"reply": "once"})),
        );
    }
}

/// Reject a question: there is no human to answer it, and it must not hang the turn.
fn reject(server: &OpenCodeServer, replied: &mut HashSet<String>, id: String) {
    if replied.insert(id.clone()) {
        spawn_reply(server, format!("/question/{id}/reject"), None);
    }
}

/// Answer whatever the server is waiting on, asking it directly.
async fn answer_pending(server: &OpenCodeServer, replied: &mut HashSet<String>) {
    for (path, is_permission) in [("/permission", true), ("/question", false)] {
        let Ok(pending) = server.get(path).await else {
            continue;
        };
        for id in pending
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|request| request.get("id").and_then(Value::as_str))
        {
            if is_permission {
                approve(server, replied, id.to_string());
            } else {
                reject(server, replied, id.to_string());
            }
        }
    }
}

fn spawn_reply(server: &OpenCodeServer, path: String, body: Option<Value>) {
    let server = server.clone();
    tokio::spawn(async move {
        if let Err(error) = server.post(&path, body).await {
            eprintln!("[opencode-run] {path} was not answered: {error:#}");
        }
    });
}

async fn emit(
    stream: &mut StreamLog,
    sink: &OpenCodeRunSink,
    event: Value,
    provider_session_id: &str,
) {
    match stream.append(&event) {
        Ok(seq) => {
            sink.post_stream_event(seq, event, Some(provider_session_id))
                .await;
            if let Ok(registry) = crate::turn_claims::default_registry() {
                let _ = registry.mark_projection_checkpoint(&sink.run_id, stream.bytes(), seq);
            }
        }
        Err(error) => eprintln!("[opencode-run] stream log write failed: {error}"),
    }
}

/// Follow the turn until OpenCode's own state says it is over. Returns how it
/// ended (never `Running`) and every message the turn submitted, which grows
/// when a steer is posted while this runs.
#[allow(clippy::too_many_arguments)]
async fn follow_turn(
    mut child: Option<&mut Child>,
    server: &OpenCodeServer,
    sink: &OpenCodeRunSink,
    stream: &mut StreamLog,
    projector: &mut Projector,
    frames: &mut mpsc::Receiver<Frame>,
    provider_session_id: &str,
    submitted: &[String],
    posted_at: Instant,
    run_dir: &Path,
) -> (TurnOutcome, Vec<String>) {
    let mut submitted = submitted.to_vec();
    let mut posted_at = posted_at;
    let mut ticker = tokio::time::interval(RECONCILE_EVERY);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut unreachable_since: Option<Instant> = None;
    let mut stalled_since: Option<Instant> = None;
    let mut replied = HashSet::new();
    loop {
        let mut reconcile = false;
        tokio::select! {
            frame = frames.recv() => match frame {
                Some(Frame::Event(event)) => {
                    for action in projector.interpret(&event, Instant::now()) {
                        match action {
                            Action::Stream(event) => {
                                emit(stream, sink, event, provider_session_id).await;
                            }
                            Action::ApprovePermission(id) => approve(server, &mut replied, id),
                            Action::RejectQuestion(id) => reject(server, &mut replied, id),
                            Action::Reconcile => reconcile = true,
                            Action::CompactionPhase(phase, message_id) => {
                                sink.post_phase_keyed(phase, None, &format!("{phase}:{message_id}"))
                                    .await
                            }
                        }
                    }
                }
                Some(Frame::Connected) => reconcile = true,
                None => {}
            },
            _ = ticker.tick() => reconcile = true,
        }
        if let Some(child) = child.as_deref_mut() {
            if let Ok(Some(status)) = child.try_wait() {
                let tail = stderr_tail(&run_dir.join("stderr.log"))
                    .map(|tail| format!(": {tail}"))
                    .unwrap_or_default();
                return (
                    TurnOutcome::Failed(format!(
                        "OpenCode server exited during the turn ({status}){tail}"
                    )),
                    submitted,
                );
            }
        }
        if !reconcile {
            continue;
        }
        // The stream delivers permission and question requests, but a dropped
        // stream or a restarted engine must not leave one waiting for ever.
        answer_pending(server, &mut replied).await;
        // A steer posted since the last look is part of this turn.
        if let Ok(state) = ServeState::load(run_dir) {
            if state.message_ids.len() > submitted.len() {
                submitted = state.message_ids;
                posted_at = Instant::now();
            }
        }
        match observe(server, provider_session_id).await {
            Ok((messages, busy)) => {
                unreachable_since = None;
                let outcome = turn_outcome(&messages, &submitted, busy);
                if !matches!(outcome, TurnOutcome::Stalled(_)) {
                    stalled_since = None;
                }
                match outcome {
                    TurnOutcome::Running => {
                        if !busy
                            && awaiting_answer(&messages, &submitted)
                            && posted_at.elapsed() > START_TIMEOUT
                        {
                            return (
                                TurnOutcome::Failed(
                                    "OpenCode accepted the prompt but never started the turn"
                                        .to_string(),
                                ),
                                submitted,
                            );
                        }
                    }
                    TurnOutcome::Stalled(reason) => {
                        let since = *stalled_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= STALL_GRACE {
                            return (TurnOutcome::Failed(reason), submitted);
                        }
                    }
                    settled => {
                        // Stop accepting steers, unless one landed as the turn
                        // ended: that one is part of the turn, so follow it.
                        match close_turn(run_dir, &sink.run_id, Some(&submitted)).await {
                            None => return (settled, submitted),
                            Some(latest) => {
                                submitted = latest;
                                posted_at = Instant::now();
                            }
                        }
                    }
                }
            }
            Err(error) => {
                let since = *unreachable_since.get_or_insert_with(Instant::now);
                if since.elapsed() > SERVER_DOWN_AFTER {
                    return (
                        TurnOutcome::Failed(format!(
                            "OpenCode server became unreachable: {error:#}"
                        )),
                        submitted,
                    );
                }
            }
        }
    }
}

/// Anything OpenCode recorded for this turn that the event stream did not
/// deliver (a dropped connection, a turn that finished before it connected), so
/// the retained response evidence never depends on the stream.
fn backfill(list: &Value, submitted: &[String], projector: &mut Projector) -> Vec<Value> {
    let mut events = Vec::new();
    for item in list.as_array().into_iter().flatten() {
        let Some(info) = item.get("info") else {
            continue;
        };
        let answers = info.get("role").and_then(Value::as_str) == Some("assistant")
            && info
                .get("parentID")
                .and_then(Value::as_str)
                .is_some_and(|parent| submitted.iter().any(|id| id == parent));
        if !answers {
            continue;
        }
        for part in item
            .get("parts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = part.get("id").and_then(Value::as_str).unwrap_or_default();
            let kind = match part.get("type").and_then(Value::as_str) {
                Some("step-start") => "step_start",
                Some("step-finish") => "step_finish",
                Some("text") => "text",
                Some("tool") => "tool_use",
                _ => continue,
            };
            let key = match kind {
                "tool_use" => part
                    .get("state")
                    .and_then(|state| state.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_string(),
                "text" => "final".to_string(),
                other => other.to_string(),
            };
            if kind == "text"
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
            {
                continue;
            }
            if projector.mark_delivered(id, &key) {
                if let Action::Stream(event) = Projector::stream_event(kind, part) {
                    events.push(event);
                }
            }
        }
    }
    events
}

#[allow(clippy::too_many_arguments)]
async fn finish_turn(
    server: &OpenCodeServer,
    sink: &OpenCodeRunSink,
    stream: &mut StreamLog,
    projector: &mut Projector,
    child: Option<Child>,
    provider_session_id: Option<&str>,
    submitted: &[String],
    outcome: TurnOutcome,
    run_dir: &Path,
) -> bool {
    // Whatever ended the turn, no steer may be posted from here on.
    close_turn(run_dir, &sink.run_id, None).await;
    if let Some(session_id) = provider_session_id {
        if let Ok(list) = server.get(&format!("/session/{session_id}/message")).await {
            for event in backfill(&list, submitted, projector) {
                emit(stream, sink, event, session_id).await;
            }
        }
    }
    // The server dies with the turn: stop its whole group, verified. The group
    // leader is our child and stays a zombie until reaped, which would keep the
    // group "alive" for the check, so reap it while the group is being stopped.
    let reap = async {
        if let Some(mut child) = child {
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        }
    };
    let (group_gone, ()) = tokio::join!(cleanup_process_group(sink.process_group_id), reap);
    // A Console import can create the database after the watcher started.
    // Wake it on the final WAL flush, as the interactive bridge does.
    if let Some(native) = provider_session_id {
        crate::opencode_bridge::wake_transcript_shipper(&sink.session_id, native).await;
    }
    let cancel_requested = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(&sink.run_id))
        .ok()
        .and_then(|claim| claim.cancel_requested_at)
        .is_some();
    let (terminal, error, terminal_reason) = terminal_outcome(outcome, cancel_requested);
    let error = error.map(|reason| {
        // A server that died leaves its reason on stderr.
        match stderr_tail(&run_dir.join("stderr.log")) {
            Some(tail) if !reason.contains(&tail) => format!("{reason}: {tail}"),
            _ => reason,
        }
    });
    sink.post_terminal_with_reason(terminal, terminal_reason, None, error, provider_session_id)
        .await;
    forget_steer_gate(&sink.run_id);
    group_gone
}

// ---------------------------------------------------------------------------
// Recovery and interruption.
// ---------------------------------------------------------------------------

pub async fn recover_opencode_run_turns(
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
        if claim.adapter.as_deref() != Some(OPENCODE_RUN_ADAPTER)
            || claim.state != "spawned"
            || crate::turn_claims::monitor_is_active(&claim.run_id)
        {
            continue;
        }
        let Some(run_dir) = claim
            .stdout_path
            .as_deref()
            .map(PathBuf::from)
            .and_then(|path| path.parent().map(Path::to_path_buf))
        else {
            let _ = registry.mark_terminal(
                &claim.run_id,
                "run_failed",
                Some("OpenCode Console claim has no run directory".to_string()),
            );
            continue;
        };
        let sink = OpenCodeRunSink {
            run: ConsoleRun {
                provider: &OPENCODE_CONSOLE,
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
            expected_provider_thread_id: claim.provider_thread_id.clone(),
        };
        match crate::console_adapter::claim_liveness(&claim, inventory.as_ref()) {
            ClaimLiveness::Live => {
                let Some(pid) = claim.pid else {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live OpenCode Console claim without PID untouched");
                    continue;
                };
                let conversation_lock = match crate::console_lifecycle::adopt_recovered_owner(
                    "opencode",
                    &claim,
                    claim.provider_thread_id.as_deref(),
                    pid,
                    inventory.as_ref(),
                    local_db_path.as_deref(),
                    None,
                    &sink.run.launch_id,
                ) {
                    Ok(lock) => lock,
                    Err(error) => {
                        tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered OpenCode Console ownership");
                        continue;
                    }
                };
                let monitor = crate::turn_claims::register_monitor(&claim.run_id);
                #[cfg(test)]
                let test_monitor_launch_id = sink.run.launch_id.clone();
                let monitor_task = tokio::spawn(async move {
                    recover_turn(run_dir, sink, conversation_lock).await;
                    drop(monitor);
                });
                #[cfg(test)]
                crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
                #[cfg(not(test))]
                drop(monitor_task);
                recovered += 1;
            }
            ClaimLiveness::Gone => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                sink.post_terminal(
                    "run_failed",
                    None,
                    Some("OpenCode server is gone; the turn can no longer be observed".to_string()),
                    claim.provider_thread_id.as_deref(),
                )
                .await;
            }
            ClaimLiveness::Unknown => tracing::warn!(
                run_id = %claim.run_id,
                "Process inventory unavailable; leaving OpenCode Console turn claim for a later scan"
            ),
        }
    }
    Ok(recovered)
}

/// Reconnect to a turn whose server outlived the engine and settle it from what
/// OpenCode recorded. Nothing is resubmitted: the prompt was either accepted
/// (its message id is in the server state) or the turn never began.
async fn recover_turn(
    run_dir: PathBuf,
    sink: OpenCodeRunSink,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) {
    let state = match ServeState::load(&run_dir) {
        Ok(state) => state,
        Err(error) => {
            if !cleanup_process_group(sink.process_group_id).await {
                conversation_lock.handoff_for_restart();
            }
            sink.post_terminal("run_failed", None, Some(format!("{error:#}")), None)
                .await;
            return;
        }
    };
    let server = state.server();
    let session_id = state
        .provider_session_id
        .clone()
        .or_else(|| sink.expected_provider_thread_id.clone());
    let mut stream = match StreamLog::reopen(&run_dir.join("stdout.jsonl")) {
        Ok(stream) => stream,
        Err(error) => {
            if !cleanup_process_group(sink.process_group_id).await {
                conversation_lock.handoff_for_restart();
            }
            sink.post_terminal("run_failed", None, Some(format!("{error:#}")), None)
                .await;
            return;
        }
    };
    let mut state = state;
    let prompt_write_intended = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(&sink.run_id))
        .is_ok_and(|claim| claim.prompt_fence != crate::turn_claims::PromptFence::Unsent);
    let session_id = match session_id {
        Some(sid) if !state.message_ids.is_empty() => sid,
        Some(sid) if prompt_write_intended => {
            // The engine restarted after recording `WriteIntended` and before
            // saving the provider message ID. Probe OpenCode before deciding.
            let known: HashSet<String> = state.known_message_ids.iter().cloned().collect();
            let discovered = server
                .get(&format!("/session/{sid}/message"))
                .await
                .ok()
                .and_then(|list| new_user_message(&parse_messages(&list), &known));
            if let Some(message_id) = discovered {
                state.message_ids.push(message_id);
                let _ = state.save(&run_dir);
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.record_prompt_accepted(&sink.run_id);
                }
                sink.post_prompt_delivered();
                sid
            } else {
                if !finish_turn(
                    &server,
                    &sink,
                    &mut stream,
                    &mut Projector::new(&sid),
                    None,
                    Some(&sid),
                    &[],
                    TurnOutcome::DeliveryUnknown(
                        "the engine restarted after prompt submission began; check the session before retrying"
                            .to_string(),
                    ),
                    &run_dir,
                )
                .await
                {
                    conversation_lock.handoff_for_restart();
                }
                return;
            }
        }
        _ => {
            if !finish_turn(
                &server,
                &sink,
                &mut stream,
                &mut Projector::new(""),
                None,
                None,
                &[],
                TurnOutcome::Failed(
                    "the engine restarted before the prompt was submitted".to_string(),
                ),
                &run_dir,
            )
            .await
            {
                conversation_lock.handoff_for_restart();
            }
            return;
        }
    };
    let (frames_tx, mut frames) = mpsc::channel::<Frame>(256);
    let pump = tokio::spawn(pump_events(server.clone(), frames_tx));
    let mut projector = Projector::new(&session_id);
    projector.seed_from_log(&run_dir.join("stdout.jsonl"));
    let (outcome, submitted) = follow_turn(
        None,
        &server,
        &sink,
        &mut stream,
        &mut projector,
        &mut frames,
        &session_id,
        &state.message_ids,
        Instant::now(),
        &run_dir,
    )
    .await;
    pump.abort();
    if !finish_turn(
        &server,
        &sink,
        &mut stream,
        &mut projector,
        None,
        Some(&session_id),
        &submitted,
        outcome,
        &run_dir,
    )
    .await
    {
        conversation_lock.handoff_for_restart();
    }
}

/// Stop the running turn: ask OpenCode to abort it. The turn's monitor then
/// sees the aborted reply and settles the run as cancelled. If the server
/// cannot be asked, the identity-checked process group is interrupted instead.
pub async fn interrupt_opencode_run_turn(
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<()> {
    let registry = crate::turn_claims::default_registry()?;
    let claim = registry.read(run_id)?;
    if claim.session_id != session_id
        || claim.thread_id != thread_id
        || claim.turn_id.as_deref() != Some(turn_id)
        || claim.provider != "opencode"
    {
        anyhow::bail!(
            "OpenCode Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if claim.adapter.as_deref() != Some(OPENCODE_RUN_ADAPTER) || claim.state != "spawned" {
        anyhow::bail!("OpenCode Console turn is not active");
    }
    let run_dir = claim
        .stdout_path
        .as_deref()
        .map(PathBuf::from)
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .context("OpenCode Console turn has no run directory")?;
    let served = ServeState::load(&run_dir).ok().and_then(|state| {
        let session = state.provider_session_id.clone()?;
        Some((state, session))
    });
    let Some((state, session)) = served else {
        // Nothing to ask (no native session yet, or the server state is
        // unreadable): stop the identity-checked process group instead.
        return interrupt_server_group(&registry, &claim);
    };
    registry.mark_cancel_requested(run_id)?;
    match state
        .server()
        .post(&format!("/session/{session}/abort"), None)
        .await
    {
        Ok(_) => Ok(()),
        // The server answered and refused: that is the answer.
        Err(error) if http_status(&error).is_some() => Err(error),
        Err(error) => {
            // The abort can land and the turn's own monitor can settle the run and
            // stop the server before the reply is written, which drops this
            // connection. A run that has settled is a run that stopped.
            for _ in 0..20 {
                if registry
                    .read(run_id)
                    .map_or(true, |claim| claim.state != "spawned")
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // The server did not answer and the run is still going: stop the
            // process group it lives in.
            eprintln!(
                "[opencode-run] abort request failed, interrupting the process group: {error:#}"
            );
            interrupt_server_group(&registry, &claim)
        }
    }
}

fn interrupt_server_group(
    registry: &crate::turn_claims::TurnClaimRegistry,
    claim: &crate::turn_claims::TurnClaim,
) -> Result<()> {
    let pid = claim
        .pid
        .context("OpenCode Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("OpenCode Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("OpenCode Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("OpenCode Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("OpenCode Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("OpenCode Console provider process-group identity changed");
    }
    // Only a group whose identity was just proven is signalled or marked.
    registry.mark_cancel_requested(&claim.run_id)?;
    if unsafe { libc::killpg(pgid, libc::SIGINT) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("interrupting OpenCode Console process group");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Steer.
// ---------------------------------------------------------------------------
//
// OpenCode has one endpoint for a follow-up and a steer, `prompt_async`. Posted
// while the session is busy, the running loop consumes it at its next step (the
// tool finishes, then the steer parents the next reply). Posted to an idle
// session it starts a turn, and v1 has no "only while a turn runs" flag the way
// Codex has `expectedTurnId`. So a steer cannot be refused atomically; it can
// only be reported honestly. After posting, the outcome is read from OpenCode's
// own messages (`classify_steer`): `Steered` only with proof the session never
// went idle, `StartedNewTurn` when the turn had already produced its final
// answer, and neither when the evidence is missing (`steer_outcome_unknown`).
// Never compensated with an abort: the text was delivered, and the run simply
// follows the turn it started (post-then-abort is compensation, not atomicity).
// Known upstream races, both milliseconds wide: the gap between the busy check
// and the post, and a steer landing between a step finishing and the loop's
// next read, which OpenCode can mark answered without the model seeing it.

/// How long a posted steer may take to show up in the session's messages.
const STEER_VISIBLE_WITHIN: Duration = Duration::from_secs(5);

/// One lock per run orders a steer against the monitor settling the turn: the
/// steer records and posts its message under it, and the monitor closes the turn
/// under it, so a steer is either followed by the monitor or refused, never
/// posted to a server that is about to be stopped.
fn steer_gates() -> &'static std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>> {
    static GATES: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::OnceLock::new();
    GATES.get_or_init(Default::default)
}

fn steer_gate(run_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    steer_gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(run_id.to_string())
        .or_default()
        .clone()
}

fn forget_steer_gate(run_id: &str) {
    steer_gates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(run_id);
}

/// Close the turn to steers. With `seen`, only if nothing was submitted beyond
/// it; otherwise the ids the turn must follow are returned and it stays open.
async fn close_turn(run_dir: &Path, run_id: &str, seen: Option<&[String]>) -> Option<Vec<String>> {
    let gate = steer_gate(run_id);
    let _held = gate.lock().await;
    let mut state = ServeState::load(run_dir).ok()?;
    if let Some(seen) = seen {
        if state.message_ids != seen {
            return Some(state.message_ids);
        }
    }
    state.closed = true;
    if let Err(error) = state.save(run_dir) {
        eprintln!("[opencode-run] could not close run {run_id} to steers: {error:#}");
    }
    None
}

/// A message id OpenCode's own loop will not mistake for stale. Its ids are
/// `msg_`, twelve hex digits of `(epoch ms << 12) | counter`, then fourteen
/// base62 characters, and its loop stops as soon as the newest reply sorts
/// after the newest user message, so a steer id must sort after everything in
/// the session. The counter is the largest a millisecond holds: OpenCode's own
/// ids in the same millisecond count up from one.
fn mint_message_id() -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default();
    let stamp = ((millis << 12) | 0xfff) & 0xffff_ffff_ffff;
    let suffix: String = Uuid::new_v4().as_bytes()[..14]
        .iter()
        .map(|byte| ALPHABET[*byte as usize % ALPHABET.len()] as char)
        .collect();
    format!("msg_{stamp:012x}{suffix}")
}

/// What a steer did, from OpenCode's own message timestamps. The steer was
/// posted only after the session was observed busy (`steerable`), so a loop that
/// stalled idle never reaches this. Judged on the last reply to something this
/// turn submitted that came before the steer:
///
/// - still being written, or finished with `tool-calls`: the loop must run
///   another step, so it cannot have stopped: `Steered`;
/// - finished (any reason) after the steer was created: it was mid-step when the
///   steer arrived, and the loop re-reads the session before it stops: `Steered`;
/// - finished before the steer was created, or ended in an error or abort: the
///   turn had already produced its final answer, so the text began a new turn:
///   `StartedNewTurn`.
///
/// Anything else (no earlier reply, missing timestamps, both in the same
/// millisecond) proves neither, and the caller must not claim either.
fn classify_steer(
    messages: &[MessageView],
    steer_id: &str,
    prior_submitted: &[String],
) -> Option<ConsoleSteerOutcome> {
    let at = messages.iter().position(|message| message.id == steer_id)?;
    let created = messages[at].created_ms?;
    let prior = messages[..at]
        .iter()
        .rev()
        .find(|message| answers_submission(message, prior_submitted))?;
    if prior.error.is_some() {
        return Some(ConsoleSteerOutcome::StartedNewTurn);
    }
    match (prior.finish.as_deref(), prior.completed_ms) {
        (None, None) | (Some("tool-calls"), _) => Some(ConsoleSteerOutcome::Steered),
        (Some(_), Some(completed)) if completed > created => Some(ConsoleSteerOutcome::Steered),
        (Some(_), Some(completed)) if completed < created => {
            Some(ConsoleSteerOutcome::StartedNewTurn)
        }
        // The same millisecond orders nothing.
        (None, Some(_)) | (Some(_), _) => None,
    }
}

/// Has the turn already ended, as far as OpenCode's messages and status say?
fn turn_is_over(messages: &[MessageView], submitted: &[String], busy: bool) -> bool {
    matches!(
        turn_outcome(messages, submitted, busy),
        TurnOutcome::Completed
            | TurnOutcome::Cancelled
            | TurnOutcome::Failed(_)
            | TurnOutcome::AuthFailed(_)
    )
}

/// May a steer be posted now? Only to a session observed busy and not over. An
/// idle session starts a turn for whatever is posted to it, so a steer is never
/// posted to one: idle after the turn ended, idle while it stalls, and idle in
/// the instant before its loop starts are all refused here (the last is the
/// start race `steer_opencode_console_turn` waits out). Busy is not enough
/// either: the loop goes busy before it creates its first reply, and a steer
/// posted then sorts before that reply, so `classify_steer` finds nothing it
/// came after and can only call it unknown (Terminal Truth `steer_early`,
/// 2026-12-09), although the loop does take it. So a steer also waits for the
/// turn's first reply to exist. What remains is the gap between this look and
/// the post, which `classify_steer` reports rather than hides.
fn steerable(messages: &[MessageView], submitted: &[String], busy: bool) -> bool {
    busy && !turn_is_over(messages, submitted, busy)
        && messages
            .iter()
            .any(|message| answers_submission(message, submitted))
}

enum Submission {
    /// The message is in the session; these are its messages now.
    Admitted(Vec<MessageView>),
    /// The server answered and refused: nothing was admitted.
    Refused(String),
    /// No answer, or the message never appeared: it may or may not have landed.
    Unknown(String),
}

/// Post one steer with a caller-chosen id and wait for it to appear. The id is
/// never posted twice: a second post with an existing id appends to the stored
/// message rather than being ignored, so a lost reply is settled by looking.
async fn submit_steer(
    server: &OpenCodeServer,
    session_id: &str,
    steer_id: &str,
    text: &str,
    image_paths: &[PathBuf],
    model: Option<&str>,
) -> Submission {
    let parts = match crate::opencode_control::prompt_parts(text, &staged_images(image_paths)) {
        Ok(parts) => parts,
        Err(error) => return Submission::Refused(format!("{error:#}")),
    };
    // The newest user message's `system` applies, so a steer repeats the note.
    let mut body =
        json!({"messageID": steer_id, "parts": parts, "system": crate::session_note::text()});
    if let Some(model) = model.and_then(model_ref) {
        body["model"] = model;
    }
    let posted = server
        .post(&format!("/session/{session_id}/prompt_async"), Some(body))
        .await;
    if let Err(error) = &posted {
        if http_status(error).is_some_and(|status| (400..500).contains(&status)) {
            return Submission::Refused(format!("{error:#}"));
        }
    }
    let deadline = Instant::now() + STEER_VISIBLE_WITHIN;
    loop {
        if let Ok(list) = server.get(&format!("/session/{session_id}/message")).await {
            let messages = parse_messages(&list);
            if messages.iter().any(|message| message.id == steer_id) {
                return Submission::Admitted(messages);
            }
        }
        if Instant::now() >= deadline {
            return Submission::Unknown(match posted {
                Ok(_) => "OpenCode accepted the steer but never recorded it".to_string(),
                Err(error) => format!("{error:#}"),
            });
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Steer a running Console turn. Errors are the codes a Console steer speaks:
/// `turn_not_steerable` (the turn is over or not yet steerable; nothing was
/// posted), `steer_failed` (nothing was posted) and `steer_outcome_unknown`
/// (the text may have landed, or landed and could not be classified).
pub async fn steer_opencode_console_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<ConsoleSteerOutcome, String> {
    let not_steerable = || "turn_not_steerable".to_string();
    let registry = crate::turn_claims::default_registry().map_err(|error| error.to_string())?;
    // The start race: the host serves the turn as running from the moment it
    // is sent, while this machine may not have claimed it, `opencode serve` may
    // still be booting, the prompt may not be recorded, and OpenCode is idle
    // for a moment after the prompt lands, before its loop starts. A steer then
    // is for this turn, so it waits for the turn to open; only a run that is
    // over, or not this session's OpenCode run, is refused at once.
    let started = Instant::now();
    let deadline = started + crate::console_adapter::STEER_START_GRACE;
    let refuse = |why: &str| {
        eprintln!(
            "[opencode-run] steer refused on run {run_id} after {} ms: {why}",
            started.elapsed().as_millis()
        );
        not_steerable()
    };
    let mut waiting_on = "the run's claim";
    let (_held, run_dir, mut state, native_session, server, messages) = loop {
        if let Ok(claim) = registry.read(run_id) {
            if claim.session_id != session_id
                || claim.provider != "opencode"
                || claim.state == "terminal"
                || claim.state == "failed"
                || claim.terminal_event.is_some()
            {
                return Err(refuse(&format!("the run is {} here", claim.state)));
            }
            waiting_on = "the run to spawn";
            let run_dir = claim
                .stdout_path
                .as_deref()
                .map(PathBuf::from)
                .and_then(|path| path.parent().map(Path::to_path_buf));
            let spawned =
                claim.state == "spawned" && claim.adapter.as_deref() == Some(OPENCODE_RUN_ADAPTER);
            let liveness = if spawned {
                crate::console_adapter::claim_process_liveness(&claim)
            } else {
                ClaimLiveness::Unknown
            };
            if liveness == ClaimLiveness::Gone {
                return Err(refuse("its OpenCode process is gone"));
            }
            if let (Some(run_dir), ClaimLiveness::Live) = (run_dir, liveness) {
                let held = steer_gate(run_id).lock_owned().await;
                waiting_on = "the run's serve state";
                if let Ok(state) = ServeState::load(&run_dir) {
                    if state.closed {
                        return Err(refuse("the turn is closed to steers"));
                    }
                    waiting_on = "the prompt to be recorded";
                    let native_session = state
                        .provider_session_id
                        .clone()
                        .filter(|_| !state.message_ids.is_empty());
                    if let Some(native_session) = native_session {
                        let server = state.server();
                        let (messages, busy) =
                            observe(&server, &native_session).await.map_err(|error| {
                                eprintln!(
                                    "[opencode-run] steer not posted, the session could not be read: {error:#}"
                                );
                                "steer_failed".to_string()
                            })?;
                        if steerable(&messages, &state.message_ids, busy) {
                            break (held, run_dir, state, native_session, server, messages);
                        }
                        // Idle with nothing answered yet is the instant before
                        // the loop starts; idle with an answer is a turn that
                        // ended or stalled.
                        let outcome = turn_outcome(&messages, &state.message_ids, busy);
                        if !matches!(outcome, TurnOutcome::Running) {
                            return Err(refuse(&format!("the turn is {outcome:?}")));
                        }
                        waiting_on = "OpenCode to start the turn";
                    }
                }
            }
        }
        if Instant::now() >= deadline
            || (waiting_on == "the run's claim"
                && started.elapsed() >= crate::console_adapter::steer_claim_grace())
        {
            return Err(refuse(&format!("still waiting for {waiting_on}")));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let steer_id = mint_message_id();
    if messages.iter().any(|message| message.id >= steer_id) {
        eprintln!("[opencode-run] steer not posted: {steer_id} would not sort after the session");
        return Err("steer_failed".to_string());
    }
    let messages = match submit_steer(
        &server,
        &native_session,
        &steer_id,
        text,
        image_paths,
        state.model.as_deref(),
    )
    .await
    {
        Submission::Admitted(messages) => messages,
        Submission::Refused(reason) => {
            eprintln!("[opencode-run] steer refused by OpenCode: {reason}");
            return Err("steer_failed".to_string());
        }
        Submission::Unknown(reason) => {
            eprintln!("[opencode-run] steer outcome unknown: {reason}");
            return Err("steer_outcome_unknown".to_string());
        }
    };
    // In the session, so part of this turn from here on: the monitor follows it.
    let prior = state.message_ids.clone();
    state.message_ids.push(steer_id.clone());
    if let Err(error) = state.save(&run_dir) {
        eprintln!("[opencode-run] steer {steer_id} landed but was not recorded: {error:#}");
        return Err("steer_outcome_unknown".to_string());
    }
    let outcome = classify_steer(&messages, &steer_id, &prior);
    eprintln!("[opencode-run] steer {steer_id} on run {run_id}: {outcome:?}");
    outcome.ok_or_else(|| "steer_outcome_unknown".to_string())
}

/// A stand-in for `opencode serve`, speaking the slice of the v1 API the adapter
/// uses, for tests that drive the real adapter end to end (here and in the
/// control channel). Modes, from `OPENCODE_FAKE_MODE`: `ok` answers at once,
/// `error` answers with a provider error, `missing` has no such session,
/// `permission` waits for a permission reply, `hold` waits for an abort,
/// `restart` emits output mid-turn and waits for simulated recovery, `steer`
/// runs a two-second tool that a steer posted meanwhile is consumed after
/// (the reply parented at the steer), and `flip` has the running turn end just
/// as the steer arrives, so the steer starts a turn of its own.
/// Requests are appended to `OPENCODE_FAKE_LOG`. Message ids are OpenCode's
/// ascending shape and carry its timestamps, which a steer's outcome rests on.
#[cfg(test)]
pub(crate) mod fake_server {
    pub(crate) const SESSION: &str = "ses_console_test";
    pub(crate) const SCRIPT: &str = r##"#!/usr/bin/env python3
import json, os, sys, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

port = int(sys.argv[sys.argv.index("--port") + 1])
SES = "ses_console_test"
mode = os.environ.get("OPENCODE_FAKE_MODE", "ok")
log_path = os.environ.get("OPENCODE_FAKE_LOG")
lock = threading.Lock()
state = {"messages": [], "busy": False, "loops": 0, "permissions": [], "steers": [],
         "reply": None, "flipped": False, "counter": 0, "released": threading.Event(),
         "aborted": False, "events": []}


def record(line):
    if log_path:
        with lock, open(log_path, "a") as handle:
            handle.write(line + "\n")


def now():
    return int(time.time() * 1000)
def publish(kind, properties):
    state["events"].append(json.loads(json.dumps({"type": kind, "properties": properties})))


def mid(kind):
    state["counter"] += 1
    stamp = ((now() << 12) + state["counter"]) & 0xffffffffffff
    return "msg_%012x%s" % (stamp, ("%s%d" % (kind, state["counter"])).ljust(14, "0"))


def add_user(user_id):
    state["messages"].append({"info": {"id": user_id, "role": "user", "sessionID": SES,
                                       "time": {"created": now()}},
                              "parts": [{"id": "prt_" + user_id, "type": "text", "text": "prompt"}]})


def start_reply(parent):
    info = {"id": mid("a"), "role": "assistant", "parentID": parent, "sessionID": SES,
            "time": {"created": now()}}
    message = {"info": info, "parts": []}
    state["messages"].append(message)
    publish("message.updated", {"info": info})
    return message


def finish_reply(message, finish, text=None, error=None, completed=None):
    info = message["info"]
    if error:
        info["error"] = error
    else:
        info["finish"] = finish
        info["time"]["completed"] = completed or now()
    if text:
        part = {"id": "prt_" + info["id"], "type": "text", "text": text,
                "sessionID": SES, "messageID": info["id"], "time": {"end": 2}}
        message["parts"].append(part)
        publish("message.part.updated", {"part": part})
    publish("message.updated", {"info": info})

def run_loop(loop_no, reply):
    time.sleep(0.15)
    if mode == "error":
        with lock:
            finish_reply(reply, None, error={"name": "APIError", "data": {"message": "boom"}})
    elif mode == "hold":
        state["released"].wait(60)
        with lock:
            finish_reply(reply, None, error={"name": "MessageAbortedError", "data": {"message": "aborted"}})
    elif mode == "restart":
        with lock:
            part = {"id": "prt_before_restart", "type": "text", "text": "before restart",
                    "sessionID": SES, "messageID": reply["info"]["id"], "time": {"end": 2}}
            reply["parts"].append(part)
            publish("message.part.updated", {"part": part})
        state["released"].wait(60)
        with lock:
            if state["aborted"]:
                finish_reply(reply, None, error={"name": "MessageAbortedError",
                                                  "data": {"message": "aborted"}})
            elif state["steers"]:
                finish_reply(reply, "tool-calls")
                follow = start_reply(state["steers"][-1])
                finish_reply(follow, "stop", text="after restart")
            else:
                finish_reply(reply, "stop", text="after restart")
    elif mode == "permission":
        state["permissions"].append({"id": "per_1", "sessionID": SES, "permission": "bash",
                                     "patterns": [], "metadata": {}, "always": []})
        state["released"].wait(60)
        with lock:
            finish_reply(reply, "stop", text="done")
    elif mode == "steer":
        time.sleep(2.0)
        with lock:
            if state["steers"]:
                finish_reply(reply, "tool-calls")
                follow = start_reply(state["steers"][-1])
                finish_reply(follow, "stop", text="steered")
            else:
                finish_reply(reply, "stop", text="done")
    elif mode == "flip" and loop_no == 1:
        state["released"].wait(8)
        with lock:
            if state["flipped"]:
                return
            finish_reply(reply, "stop", text="done")
    else:
        with lock:
            finish_reply(reply, "stop", text="done")
    with lock:
        if state["loops"] == loop_no:
            state["busy"] = False


def prompt(body):
    user_id = body.get("messageID") or mid("u")
    with lock:
        if state["busy"] and mode == "flip" and not state["flipped"]:
            # The running loop ended a moment before this arrived.
            finish_reply(state["reply"], "stop", text="done", completed=now() - 40)
            state["flipped"] = True
            state["busy"] = False
            state["released"].set()
        add_user(user_id)
        if state["busy"]:
            # The running loop reads the session again before its next step.
            state["steers"].append(user_id)
            return
        state["busy"] = True
        state["loops"] += 1
        state["reply"] = start_reply(user_id)
        loop_no, reply = state["loops"], state["reply"]
    threading.Thread(target=run_loop, args=(loop_no, reply), daemon=True).start()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, code, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        path = self.path.split("?")[0]
        record("GET " + path)
        if path == "/global/health":
            return self.send_json(200, {"healthy": True})
        if path == "/session/status":
            return self.send_json(200, {SES: {"type": "busy"}} if state["busy"] else {})
        if path == "/permission":
            return self.send_json(200, state["permissions"])
        if path == "/question":
            return self.send_json(200, [])
        if path == "/session/" + SES:
            if mode == "missing":
                return self.send_json(404, {"name": "NotFoundError"})
            return self.send_json(200, {"id": SES})
        if path == "/session/%s/message" % SES:
            with lock:
                return self.send_json(200, json.loads(json.dumps(state["messages"])))
        if path == "/event":
            with lock:
                cursor = len(state["events"])
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b'data: {"type":"server.connected","properties":{}}\n\n')
            self.wfile.flush()
            while True:
                with lock:
                    pending = state["events"][cursor:]
                    cursor = len(state["events"])
                for event in pending:
                    self.wfile.write(b"data: " + json.dumps(event).encode() + b"\n\n")
                if pending:
                    self.wfile.flush()
                time.sleep(0.05)
        self.send_json(404, {"name": "NotFoundError"})

    def do_POST(self):
        path = self.path.split("?")[0]
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length)
        record("POST " + path)
        if path == "/session":
            return self.send_json(200, {"id": SES})
        if path == "/session/%s/prompt_async" % SES:
            body = json.loads(raw or b"{}")
            record("MESSAGE_ID " + str(body.get("messageID")))
            record("PARTS " + ",".join(
                part.get("type", "?") + ":" + str(part.get("mime", ""))
                + (":data" if str(part.get("url", "")).startswith("data:") else "")
                for part in body.get("parts", [])))
            model = body.get("model") or {}
            record("MODEL %s/%s" % (model.get("providerID"), model.get("modelID")))
            prompt(body)
            self.send_response(204)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if path == "/session/%s/abort" % SES:
            state["aborted"] = True
            state["released"].set()
            return self.send_json(200, True)
        if path == "/fake/release":
            state["released"].set()
            return self.send_json(200, True)
        if path == "/permission/per_1/reply":
            state["permissions"] = []
            state["released"].set()
            return self.send_json(200, True)
        self.send_json(404, {"name": "NotFoundError"})


server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
server.daemon_threads = True
server.serve_forever()
"##;
}

// ---------------------------------------------------------------------------
// Claim, binding and file helpers.
// ---------------------------------------------------------------------------

fn validate_provider_thread_id(value: &str) -> Result<()> {
    if !value.starts_with("ses_") || value.len() <= 4 {
        anyhow::bail!("OpenCode provider session id must be an opaque ses_... identity");
    }
    Ok(())
}

#[must_use]
async fn cleanup_process_group(process_group_id: Option<i32>) -> bool {
    crate::console_adapter::cleanup_process_group("opencode-run", process_group_id).await
}

fn opencode_console_root() -> Result<PathBuf> {
    Ok(crate::config::get_longhouse_home()?
        .join("managed-local")
        .join("opencode-console"))
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    use std::io::Write;
    let parent = path.parent().context("state path has no parent")?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("state"),
        Uuid::new_v4()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    std::fs::rename(temporary, path)?;
    Ok(())
}

fn private_output_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?)
}

fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn validate_uuid(value: &str, label: &str) -> Result<()> {
    Uuid::parse_str(value).with_context(|| format!("{label} must be a UUID"))?;
    Ok(())
}

fn promote_binding(sink: &OpenCodeRunSink, provider_thread_id: &str) -> Result<()> {
    let root = opencode_console_root()?;
    let pending = root
        .join("binding-probes")
        .join(format!("{}.json", sink.session_id));
    let existing: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    if existing.get("status").and_then(Value::as_str) != Some("pending")
        || existing.get("launch_id").and_then(Value::as_str) != Some(&sink.launch_id)
        || existing.get("session_id").and_then(Value::as_str) != Some(&sink.session_id)
    {
        anyhow::bail!("OpenCode stream identity does not match its pending Console binding");
    }
    if let Some(expected) = existing.get("provider_session_id").and_then(Value::as_str) {
        if expected != provider_thread_id {
            anyhow::bail!("OpenCode stream identity does not match requested resume identity");
        }
    }
    atomic_write_json(
        &pending,
        &json!({
            "schema_version": 1,
            "provider": "opencode",
            "adapter": OPENCODE_RUN_ADAPTER,
            "status": "observed",
            "session_id": sink.session_id,
            "thread_id": sink.thread_id,
            "turn_id": sink.turn_id,
            "run_id": sink.run_id,
            "client_request_id": sink.client_request_id,
            "provider_session_id": provider_thread_id,
            "launch_id": sink.launch_id,
            "observed_at": Utc::now().to_rfc3339(),
        }),
    )?;
    persist_identity(
        &sink.session_id,
        &sink.thread_id,
        provider_thread_id,
        &sink.launch_id,
    )
}

// OpenCode import makes a complete session visible immediately. Reserve
// the exact ID before spawning the importer so the watcher never ships
// it as a separate, unmanaged session.
pub(crate) fn persist_identity(
    session_id: &str,
    thread_id: &str,
    provider_thread_id: &str,
    launch_id: &str,
) -> Result<()> {
    validate_uuid(session_id, "session_id")?;
    validate_provider_thread_id(provider_thread_id)?;
    let managed_root =
        crate::config::get_longhouse_home()?.join("managed-local/opencode/bridge/sessions");
    std::fs::create_dir_all(&managed_root)?;
    set_private_dir(&managed_root)?;
    atomic_write_json(
        &managed_root.join(format!("{}.json", session_id)),
        &json!({
            "schema_version": 1,
            "provider": "opencode",
            "longhouse_session_id": session_id,
            "thread_id": thread_id,
            "provider_session_id": provider_thread_id,
            "adapter": OPENCODE_RUN_ADAPTER,
            "launch_id": launch_id,
            "updated_at": Utc::now().to_rfc3339(),
        }),
    )
}

#[allow(clippy::too_many_arguments)]
fn reserve_binding(
    root: &Path,
    session_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
    run_id: &str,
    client_request_id: Option<&str>,
    provider_thread_id: Option<&str>,
    launch_id: &str,
) -> Result<()> {
    let bindings = root.join("binding-probes");
    std::fs::create_dir_all(&bindings)?;
    set_private_dir(&bindings)?;
    atomic_write_json(
        &bindings.join(format!("{session_id}.json")),
        &json!({
            "schema_version": 1,
            "provider": "opencode",
            "adapter": OPENCODE_RUN_ADAPTER,
            "status": "pending",
            "session_id": session_id,
            "thread_id": thread_id,
            "turn_id": turn_id,
            "run_id": run_id,
            "client_request_id": client_request_id,
            "provider_session_id": provider_thread_id,
            "launch_id": launch_id,
            "expires_at": (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
        }),
    )
}

fn rollback_binding(root: &Path, session_id: &str, launch_id: &str) {
    let target = root
        .join("binding-probes")
        .join(format!("{session_id}.json"));
    let matches = std::fs::read(&target)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|value| {
            value.get("status").and_then(Value::as_str) == Some("pending")
                && value.get("launch_id").and_then(Value::as_str) == Some(launch_id)
        });
    if matches {
        let _ = std::fs::remove_file(target);
    }
}

impl OpenCodeRunSink {
    async fn post_binding(&self, provider_thread_id: &str) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": provider_thread_id,
        })));
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>) {
        self.post_phase_keyed(phase, tool_name, phase).await;
    }

    /// `key` makes the event unique within the run: a phase that recurs (the
    /// turn after a compaction thinks again) needs a key of its own.
    async fn post_phase_keyed(&self, phase: &str, tool_name: Option<String>, key: &str) {
        // OpenCode reports phases on the durable queue, not a status slot.
        let observed_at = Utc::now();
        self.persist_local_phase(phase, tool_name.as_deref(), observed_at);
        let mut event = self.event(
            OPENCODE_RUN_ADAPTER,
            "phase_signal",
            observed_at.to_rfc3339(),
            format!(
                "opencode-run:{}:{}:phase:{key}",
                self.session_id, self.run_id
            ),
            self.with_transport(json!({})),
        );
        event["phase"] = json!(phase);
        event["tool_name"] = json!(tool_name);
        self.post_event(&event);
    }

    async fn post_stream_event(&self, seq: u64, event: Value, provider_thread_id: Option<&str>) {
        if event.get("type").and_then(Value::as_str) == Some("tool_use")
            && event.get("update").and_then(Value::as_bool) != Some(true)
        {
            let part = event.get("part").and_then(Value::as_object);
            let status = part
                .and_then(|part| part.get("state"))
                .and_then(Value::as_object)
                .and_then(|state| state.get("status"))
                .and_then(Value::as_str);
            let phase = if matches!(status, Some("completed" | "error")) {
                "thinking"
            } else {
                "running"
            };
            self.post_phase(
                phase,
                part.and_then(|part| part.get("tool"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            )
            .await;
        }
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("stdout:{seq}"),
            self.with_transport(json!({
                "progress_kind": "opencode_run_stream",
                "seq": seq,
                "thread_id": self.thread_id,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "provider_thread_id": provider_thread_id,
                "event": event,
            })),
        ));
    }

    async fn post_terminal(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        error: Option<String>,
        provider_thread_id: Option<&str>,
    ) {
        self.post_terminal_with_reason(
            terminal_state,
            terminal_state,
            exit_code,
            error,
            provider_thread_id,
        )
        .await;
    }

    fn post_prompt_delivered(&self) {
        let event = self.run.run_event(
            "progress_signal",
            "prompt_delivered",
            self.run.with_transport(json!({
                "progress_kind": crate::omp_print::PROMPT_DELIVERED_PROGRESS,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
            })),
        );
        self.run.post_event(&event);
    }

    async fn post_terminal_with_reason(
        &self,
        terminal_state: &str,
        terminal_reason: &str,
        exit_code: Option<i32>,
        error: Option<String>,
        provider_thread_id: Option<&str>,
    ) {
        self.persist_local_phase("finished", None, Utc::now());
        let mut payload =
            self.terminal_payload(terminal_state, terminal_reason, exit_code, error.as_deref());
        payload["provider_thread_id"] = json!(provider_thread_id);
        if crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&self.run_id))
            .is_ok_and(|claim| claim.prompt_fence == crate::turn_claims::PromptFence::Accepted)
        {
            payload["prompt_delivered"] = json!(true);
        }
        self.run.hand_off_terminal(terminal_state, payload);
    }
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    fn golden_opencode_sink(home: &crate::console_sink_golden::GoldenHome) -> OpenCodeRunSink {
        use crate::console_sink_golden::*;
        OpenCodeRunSink {
            run: ConsoleRun {
                provider: &OPENCODE_CONSOLE,
                session_id: SESSION.to_string(),
                thread_id: THREAD.to_string(),
                turn_id: Some(TURN.to_string()),
                run_id: RUN.to_string(),
                client_request_id: Some(CLIENT_REQUEST.to_string()),
                launch_id: LAUNCH.to_string(),
                process_group_id: None,
                machine_name: MACHINE.to_string(),
                local_db_path: Some(home.local_db()),
                runtime_events_outbox_dir: home.outbox(),
            },
            expected_provider_thread_id: Some(PROVIDER_THREAD.to_string()),
        }
    }

    #[test]
    fn console_sink_golden_opencode() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("opencode");
        let sink = golden_opencode_sink(&home);
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_binding(PROVIDER_THREAD).await;
            sink.post_stream_event(
                1,
                json!({"type": "tool_use", "part": {"tool": "bash", "state": {"status": "running"}}}),
                Some(PROVIDER_THREAD),
            )
            .await;
            sink.post_stream_event(
                2,
                json!({"type": "tool_use", "part": {"tool": "bash", "state": {"status": "completed"}}}),
                Some(PROVIDER_THREAD),
            )
            .await;
            sink.post_stream_event(3, json!({"type": "text"}), None).await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal("run_failed", Some(1), Some("boom".to_string()), Some(PROVIDER_THREAD))
                .await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("opencode", &captured);
    }
    use tokio::process::Command;

    fn view(id: &str, role: &str, parent: Option<&str>, finish: Option<&str>) -> MessageView {
        MessageView {
            id: id.to_string(),
            role: role.to_string(),
            parent_id: parent.map(str::to_string),
            finish: finish.map(str::to_string),
            error: None,
            created_ms: None,
            completed_ms: None,
        }
    }

    /// A message with OpenCode's own timestamps, for the steer evidence.
    fn timed(mut message: MessageView, created: i64, completed: Option<i64>) -> MessageView {
        message.created_ms = Some(created);
        message.completed_ms = completed;
        message
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn a_turn_is_over_when_the_session_is_idle_and_its_last_answer_stopped() {
        let messages = vec![
            view("msg_u1", "user", None, None),
            view("msg_a1", "assistant", Some("msg_u1"), Some("stop")),
        ];
        assert_eq!(
            turn_outcome(&messages, &ids(&["msg_u1"]), false),
            TurnOutcome::Completed
        );
        // A busy session is not over, whatever the last reply says.
        assert_eq!(
            turn_outcome(&messages, &ids(&["msg_u1"]), true),
            TurnOutcome::Running
        );
        // No answer yet is not over either; the caller times that out.
        assert_eq!(
            turn_outcome(&messages[..1], &ids(&["msg_u1"]), false),
            TurnOutcome::Running
        );
    }

    #[test]
    fn a_reply_to_someone_elses_message_does_not_settle_this_turn() {
        // The older exchange in a resumed session finished; this turn has not.
        let messages = vec![
            view("msg_old", "user", None, None),
            view("msg_olda", "assistant", Some("msg_old"), Some("stop")),
            view("msg_u2", "user", None, None),
        ];
        assert_eq!(
            turn_outcome(&messages, &ids(&["msg_u2"]), false),
            TurnOutcome::Running
        );
    }

    #[test]
    fn a_steered_turn_ends_with_the_reply_parented_at_the_steer() {
        // Verified live: the reply after a steer is parented at the steer
        // message, and the first reply finished with tool-calls.
        let messages = vec![
            view("msg_u1", "user", None, None),
            view("msg_a1", "assistant", Some("msg_u1"), Some("tool-calls")),
            view("msg_s1", "user", None, None),
            view("msg_a2", "assistant", Some("msg_s1"), Some("stop")),
        ];
        assert_eq!(
            turn_outcome(&messages, &ids(&["msg_u1", "msg_s1"]), false),
            TurnOutcome::Completed
        );
        // Until the steer's reply exists the last answer is a tool-calls step
        // and an idle session is stalled mid-work (a failure only if it lasts).
        assert!(matches!(
            turn_outcome(&messages[..2], &ids(&["msg_u1", "msg_s1"]), false),
            TurnOutcome::Stalled(_)
        ));
    }

    #[test]
    fn errors_end_the_turn_at_once_and_an_abort_is_a_cancellation() {
        let mut aborted = view("msg_a1", "assistant", Some("msg_u1"), None);
        aborted.error = Some(("MessageAbortedError".to_string(), String::new()));
        let mut failed = view("msg_a1", "assistant", Some("msg_u1"), None);
        failed.error = Some(("APIError".to_string(), "rate limited".to_string()));
        let user = view("msg_u1", "user", None, None);
        assert_eq!(
            turn_outcome(&[user.clone(), aborted], &ids(&["msg_u1"]), true),
            TurnOutcome::Cancelled
        );
        assert_eq!(
            turn_outcome(&[user, failed], &ids(&["msg_u1"]), true),
            TurnOutcome::Failed("OpenCode provider error: APIError: rate limited".to_string())
        );
    }

    #[test]
    fn provider_auth_error_fixture_becomes_a_typed_failed_turn() {
        let messages: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/provider_auth/opencode-provider-auth-error.json"
        ))
        .unwrap();
        let outcome = turn_outcome(&parse_messages(&messages), &ids(&["msg-user"]), true);
        assert_eq!(
            outcome,
            TurnOutcome::AuthFailed(
                "OpenCode provider error: ProviderAuthError: Authentication required for provider openai"
                    .to_string()
            )
        );
        let (state, _error, reason) = terminal_outcome(outcome, false);
        assert_eq!(state, "run_failed");
        assert_eq!(reason, crate::provider_auth::AUTH_REQUIRED);
    }

    #[test]
    fn other_finishes_are_failures_not_completions() {
        let messages = vec![
            view("msg_u1", "user", None, None),
            view("msg_a1", "assistant", Some("msg_u1"), Some("length")),
        ];
        assert_eq!(
            turn_outcome(&messages, &ids(&["msg_u1"]), false),
            TurnOutcome::Failed("OpenCode ended the turn with finish=length".to_string())
        );
    }

    #[test]
    fn messages_parse_from_the_server_list_shape() {
        // The shape `GET /session/{id}/message` returned on 1.18.32.
        let list = json!([
            {"info": {"id": "msg_1", "role": "user", "sessionID": "ses_1"}, "parts": []},
            {"info": {"id": "msg_2", "role": "assistant", "parentID": "msg_1", "finish": "stop",
                      "time": {"completed": 1}}, "parts": []},
            {"info": {"id": "msg_3", "role": "assistant", "parentID": "msg_1",
                      "error": {"name": "MessageAbortedError", "data": {"message": "aborted"}}},
             "parts": []}
        ]);
        let messages = parse_messages(&list);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].finish.as_deref(), Some("stop"));
        assert_eq!(messages[1].parent_id.as_deref(), Some("msg_1"));
        assert_eq!(
            messages[2].error,
            Some(("MessageAbortedError".to_string(), "aborted".to_string()))
        );
        assert!(parse_messages(&json!({"not": "a list"})).is_empty());
    }

    #[test]
    fn message_times_come_from_the_time_block() {
        let list = json!([
            {"info": {"id": "msg_1", "role": "user", "time": {"created": 1000}}, "parts": []},
            {"info": {"id": "msg_2", "role": "assistant", "parentID": "msg_1",
                      "time": {"created": 1001, "completed": 1500.0}}, "parts": []},
            {"info": {"id": "msg_3", "role": "assistant", "parentID": "msg_1"}, "parts": []}
        ]);
        let messages = parse_messages(&list);
        assert_eq!(
            (messages[0].created_ms, messages[0].completed_ms),
            (Some(1000), None)
        );
        assert_eq!(
            (messages[1].created_ms, messages[1].completed_ms),
            (Some(1001), Some(1500))
        );
        assert_eq!(
            (messages[2].created_ms, messages[2].completed_ms),
            (None, None)
        );
    }

    #[test]
    fn a_steer_is_steered_only_with_proof_the_session_never_went_idle() {
        let prior = ids(&["msg_u1"]);
        let steer = timed(view("msg_s1", "user", None, None), 1_000, None);
        let case = |finish: Option<&str>, completed: Option<i64>| {
            let reply = timed(
                view("msg_a1", "assistant", Some("msg_u1"), finish),
                100,
                completed,
            );
            classify_steer(
                &[view("msg_u1", "user", None, None), reply, steer.clone()],
                "msg_s1",
                &prior,
            )
        };
        use ConsoleSteerOutcome::{StartedNewTurn, Steered};
        // The reply was still being written when the steer arrived.
        assert_eq!(case(None, None), Some(Steered));
        // A step that leads to another cannot be the last.
        assert_eq!(case(Some("tool-calls"), Some(900)), Some(Steered));
        // It finished only after the steer existed, and the loop reads the
        // session again before it stops.
        assert_eq!(case(Some("stop"), Some(1_050)), Some(Steered));
        // The final answer was complete before the steer was created.
        assert_eq!(case(Some("stop"), Some(900)), Some(StartedNewTurn));
        assert_eq!(case(Some("length"), Some(900)), Some(StartedNewTurn));
        // Finished without a completion time, completed without a finish, or
        // completed in the very millisecond the steer was created: none of
        // these orders the two, so neither is claimed.
        assert_eq!(case(Some("stop"), None), None);
        assert_eq!(case(None, Some(900)), None);
        assert_eq!(case(Some("stop"), Some(1_000)), None);
    }

    #[test]
    fn a_steer_after_an_errored_or_aborted_reply_started_a_new_turn() {
        let mut aborted = timed(view("msg_a1", "assistant", Some("msg_u1"), None), 100, None);
        aborted.error = Some(("MessageAbortedError".to_string(), String::new()));
        let steer = timed(view("msg_s1", "user", None, None), 1_000, None);
        assert_eq!(
            classify_steer(&[aborted, steer], "msg_s1", &ids(&["msg_u1"])),
            Some(ConsoleSteerOutcome::StartedNewTurn)
        );
    }

    #[test]
    fn a_steer_without_evidence_is_never_called_steered() {
        let prior = ids(&["msg_u1"]);
        let reply = timed(
            view("msg_a1", "assistant", Some("msg_u1"), Some("tool-calls")),
            100,
            Some(200),
        );
        let steer = timed(view("msg_s1", "user", None, None), 1_000, None);
        // No reply before the steer: nothing shows the turn was running.
        assert_eq!(
            classify_steer(
                &[view("msg_u1", "user", None, None), steer.clone()],
                "msg_s1",
                &prior
            ),
            None
        );
        // No creation time on the steer.
        assert_eq!(
            classify_steer(
                &[reply.clone(), view("msg_s1", "user", None, None)],
                "msg_s1",
                &prior
            ),
            None
        );
        // The steer is not in the session.
        assert_eq!(classify_steer(&[reply], "msg_s1", &prior), None);
    }

    #[test]
    fn a_second_steer_is_judged_against_the_reply_before_it() {
        // The reply to the first steer is the prior answer for the second.
        let messages = vec![
            view("msg_u1", "user", None, None),
            timed(
                view("msg_a1", "assistant", Some("msg_u1"), Some("tool-calls")),
                100,
                Some(500),
            ),
            timed(view("msg_s1", "user", None, None), 400, None),
            timed(
                view("msg_a2", "assistant", Some("msg_s1"), Some("stop")),
                600,
                Some(900),
            ),
            timed(view("msg_s2", "user", None, None), 1_000, None),
        ];
        assert_eq!(
            classify_steer(&messages, "msg_s2", &ids(&["msg_u1", "msg_s1"])),
            Some(ConsoleSteerOutcome::StartedNewTurn)
        );
    }

    #[test]
    fn a_steer_the_session_has_not_answered_keeps_the_turn_open() {
        let mut messages = vec![
            view("msg_u1", "user", None, None),
            view("msg_a1", "assistant", Some("msg_u1"), Some("stop")),
            view("msg_s1", "user", None, None),
        ];
        let submitted = ids(&["msg_u1", "msg_s1"]);
        // The first reply stopped, but the steer after it has no answer yet.
        assert!(awaiting_answer(&messages, &submitted));
        assert_eq!(
            turn_outcome(&messages, &submitted, false),
            TurnOutcome::Running
        );
        messages.push(view("msg_a2", "assistant", Some("msg_s1"), Some("stop")));
        assert!(!awaiting_answer(&messages, &submitted));
        assert_eq!(
            turn_outcome(&messages, &submitted, false),
            TurnOutcome::Completed
        );
    }

    #[test]
    fn a_steer_is_only_posted_to_a_session_observed_busy_and_not_over() {
        let user = view("msg_u1", "user", None, None);
        let stopped = view("msg_a1", "assistant", Some("msg_u1"), Some("stop"));
        let working = view("msg_a1", "assistant", Some("msg_u1"), None);
        let tool_step = view("msg_a1", "assistant", Some("msg_u1"), Some("tool-calls"));
        let submitted = ids(&["msg_u1"]);
        // Running: busy, and a reply still being written or leading to another.
        assert!(steerable(
            &[user.clone(), working.clone()],
            &submitted,
            true
        ));
        assert!(steerable(
            &[user.clone(), tool_step.clone()],
            &submitted,
            true
        ));
        // Over, idle after its final answer.
        assert!(turn_is_over(
            &[user.clone(), stopped.clone()],
            &submitted,
            false
        ));
        assert!(!steerable(
            &[user.clone(), stopped.clone()],
            &submitted,
            false
        ));
        // Idle is never posted to, whatever the messages say: a stalled loop
        // (idle with a tool step) and a loop that has not started yet would each
        // start a turn for the steer.
        assert!(!steerable(&[user.clone(), tool_step], &submitted, false));
        assert!(!steerable(&[user.clone(), working], &submitted, false));
        assert!(!steerable(std::slice::from_ref(&user), &submitted, false));
        // Busy before its first reply exists: the loop has not opened a step,
        // and a steer posted now would sort before that reply, so it waits.
        assert!(!steerable(&[user], &submitted, true));
        // Busy but already errored or aborted: over.
        let mut aborted = view("msg_a1", "assistant", Some("msg_u1"), None);
        aborted.error = Some(("MessageAbortedError".to_string(), String::new()));
        assert!(!steerable(
            &[view("msg_u1", "user", None, None), aborted],
            &submitted,
            true
        ));
    }

    #[test]
    fn a_steer_id_sorts_after_everything_opencode_minted_in_that_millisecond() {
        let id = mint_message_id();
        assert!(id.starts_with("msg_") && id.len() == 4 + 12 + 14, "{id}");
        assert!(id[4..16]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        let stamp = u64::from_str_radix(&id[4..16], 16).unwrap();
        // OpenCode counts up from one within a millisecond; ours is the top.
        let same_ms = format!("msg_{:012x}{}", stamp - 1, "z".repeat(14));
        let next_ms = format!("msg_{:012x}{}", stamp + 1, "0".repeat(14));
        assert!(same_ms < id && id < next_ms);
        assert_ne!(mint_message_id(), mint_message_id());
    }

    #[test]
    fn our_user_message_is_the_first_one_that_was_not_there_before() {
        let known: HashSet<String> = ["msg_old".to_string()].into();
        let messages = vec![
            view("msg_old", "user", None, None),
            view("msg_olda", "assistant", Some("msg_old"), Some("stop")),
        ];
        assert_eq!(new_user_message(&messages, &known), None);
        let mut with_ours = messages;
        with_ours.push(view("msg_new", "user", None, None));
        assert_eq!(
            new_user_message(&with_ours, &known),
            Some("msg_new".to_string())
        );
    }

    #[test]
    fn the_model_travels_as_provider_and_model_id() {
        assert_eq!(
            model_ref("openrouter/deepseek/deepseek-v4.1-flash"),
            Some(json!({"providerID": "openrouter", "modelID": "deepseek/deepseek-v4.1-flash"}))
        );
        assert_eq!(model_ref("no-slash"), None);
        assert_eq!(model_ref("/x"), None);
    }

    #[test]
    fn the_prompt_carries_text_and_the_selected_model_and_no_message_id() {
        let config = OpenCodeRunConfig {
            session_id: "s".into(),
            thread_id: "t".into(),
            turn_id: None,
            run_id: "r".into(),
            client_request_id: None,
            cwd: PathBuf::from("/tmp"),
            opencode_bin: "opencode".into(),
            prompt: "  hello  ".into(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: Some("openrouter/deepseek/deepseek-v4.1-flash".into()),
            effort: Some("high".into()),
            machine_name: "m".into(),
            local_db_path: None,
        };
        let body = prompt_body(&config).unwrap();
        assert_eq!(body["parts"][0]["type"], "text");
        assert_eq!(body["parts"][0]["text"], "hello");
        assert_eq!(body["model"]["providerID"], "openrouter");
        assert_eq!(body["variant"], "high");
        assert_eq!(body["system"], crate::session_note::text());
        // A re-posted id appends to the stored message, so none is ever sent.
        assert!(body.get("messageID").is_none());
    }

    #[test]
    fn native_session_ids_are_opaque_not_uuids() {
        assert!(validate_provider_thread_id("ses_f158d8f99ffeektbJlv1YFCmGj").is_ok());
        assert!(validate_provider_thread_id("not-a-session").is_err());
        assert!(validate_provider_thread_id("ses_").is_err());
    }

    fn frame(kind: &str, properties: Value) -> Value {
        json!({"id": "evt_1", "type": kind, "properties": properties})
    }

    #[test]
    fn a_compaction_summary_reads_as_compacting_until_it_finishes() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        let summary = |completed: Value| {
            frame(
                "message.updated",
                json!({"info": {"id": "msg_sum", "role": "assistant", "sessionID": "ses_1",
                                "summary": true, "time": {"created": 1, "completed": completed}}}),
            )
        };
        let phases = |actions: Vec<Action>| -> Vec<&'static str> {
            actions
                .into_iter()
                .filter_map(|action| match action {
                    Action::CompactionPhase(phase, message_id) => {
                        assert_eq!(message_id, "msg_sum");
                        Some(phase)
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            phases(projector.interpret(&summary(Value::Null), now)),
            ["compacting"]
        );
        assert!(phases(projector.interpret(&summary(Value::Null), now)).is_empty());
        let finished = projector.interpret(&summary(json!(2)), now);
        assert!(finished
            .iter()
            .any(|action| matches!(action, Action::Reconcile)));
        assert_eq!(phases(finished), ["thinking"]);
        // OpenCode restates the finished message; the phase is stated once.
        assert!(phases(projector.interpret(&summary(json!(2)), now)).is_empty());
        // An ordinary assistant message, or another session's summary, states no phase.
        let plain = frame(
            "message.updated",
            json!({"info": {"id": "msg_a", "role": "assistant", "sessionID": "ses_1", "time": {"created": 1}}}),
        );
        assert!(phases(projector.interpret(&plain, now)).is_empty());
        let mut child = summary(Value::Null);
        child["properties"]["info"]["sessionID"] = json!("ses_child");
        assert!(phases(projector.interpret(&child, now)).is_empty());
    }

    #[test]
    fn parts_of_this_session_become_the_stream_events_the_server_reads() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        projector.interpret(
            &frame(
                "message.updated",
                json!({"info": {"id": "msg_u", "role": "user", "sessionID": "ses_1"}}),
            ),
            now,
        );
        projector.interpret(
            &frame(
                "message.updated",
                json!({"info": {"id": "msg_a", "role": "assistant", "sessionID": "ses_1"}}),
            ),
            now,
        );
        let text = projector.interpret(
            &frame(
                "message.part.updated",
                json!({"part": {"id": "prt_1", "messageID": "msg_a", "sessionID": "ses_1",
                                "type": "text", "text": "LH_MARKER", "time": {"end": 2}}}),
            ),
            now,
        );
        let Some(Action::Stream(event)) = text.first() else {
            panic!("a text part is a stream event");
        };
        assert_eq!(event["type"], "text");
        assert_eq!(event["part"]["text"], "LH_MARKER");
        // The user's own message parts are not the assistant's stream.
        assert!(projector
            .interpret(
                &frame(
                    "message.part.updated",
                    json!({"part": {"id": "prt_u", "messageID": "msg_u", "sessionID": "ses_1",
                                    "type": "text", "text": "the prompt"}}),
                ),
                now,
            )
            .is_empty());
        // Another session on the same server (a subagent) is not this stream.
        assert!(projector
            .interpret(
                &frame(
                    "message.part.updated",
                    json!({"part": {"id": "prt_c", "messageID": "msg_c", "sessionID": "ses_child",
                                    "type": "text", "text": "child"}}),
                ),
                now,
            )
            .is_empty());
    }

    #[test]
    fn a_tool_is_one_event_per_status_and_a_step_is_one_event() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        let tool = |status: &str| {
            frame(
                "message.part.updated",
                json!({"part": {"id": "prt_t", "messageID": "msg_a", "sessionID": "ses_1",
                                "type": "tool", "tool": "bash", "callID": "c1",
                                "state": {"status": status}}}),
            )
        };
        assert_eq!(projector.interpret(&tool("running"), now).len(), 1);
        assert_eq!(projector.interpret(&tool("running"), now).len(), 0);
        assert_eq!(projector.interpret(&tool("completed"), now).len(), 1);
        let step = frame(
            "message.part.updated",
            json!({"part": {"id": "prt_s", "messageID": "msg_a", "sessionID": "ses_1",
                            "type": "step-start"}}),
        );
        assert_eq!(projector.interpret(&step, now).len(), 1);
        assert_eq!(projector.interpret(&step, now).len(), 0);
    }

    #[test]
    fn streamed_text_is_throttled_and_accumulated() {
        let mut projector = Projector::new("ses_1");
        let start = Instant::now();
        let delta = |text: &str| {
            frame(
                "message.part.delta",
                json!({"sessionID": "ses_1", "messageID": "msg_a", "partID": "prt_1",
                       "field": "text", "delta": text}),
            )
        };
        projector.interpret(
            &frame(
                "message.part.updated",
                json!({"part": {"id": "prt_1", "messageID": "msg_a", "sessionID": "ses_1",
                                "type": "text", "text": ""}}),
            ),
            start,
        );
        let first = projector.interpret(&delta("Hel"), start);
        assert_eq!(first.len(), 1);
        // Within the interval nothing is re-emitted, but nothing is lost.
        assert!(projector.interpret(&delta("lo"), start).is_empty());
        let later = projector.interpret(&delta("!"), start + TEXT_PREVIEW_EVERY);
        let Some(Action::Stream(event)) = later.first() else {
            panic!("a due preview is emitted");
        };
        assert_eq!(event["part"]["text"], "Hello!");
    }

    #[test]
    fn a_running_tool_restates_its_output_and_a_finished_one_is_stated_once() {
        let mut projector = Projector::new("ses_1");
        let start = Instant::now();
        let tool = |status: &str, output: &str| {
            frame(
                "message.part.updated",
                json!({"part": {"id": "prt_tool", "messageID": "msg_a", "sessionID": "ses_1",
                                "type": "tool", "tool": "bash", "callID": "call_1",
                                "state": {"status": status, "input": {"command": "ls"},
                                          "metadata": {"output": output}}}}),
            )
        };
        let first = projector.interpret(&tool("running", ""), start);
        assert!(
            matches!(first.as_slice(), [Action::Stream(event)] if event.get("update").is_none())
        );
        // New output inside the interval is held; after it the output so far is restated, marked as an update.
        assert!(projector
            .interpret(&tool("running", "one\n"), start)
            .is_empty());
        let grown = projector.interpret(
            &tool("running", "one\ntwo\n"),
            start + TOOL_OUTPUT_PREVIEW_EVERY,
        );
        let [Action::Stream(event)] = grown.as_slice() else {
            panic!("the output so far is restated");
        };
        assert_eq!(event["update"], true);
        assert_eq!(event["part"]["state"]["metadata"]["output"], "one\ntwo\n");
        // The same output again is nothing.
        assert!(projector
            .interpret(
                &tool("running", "one\ntwo\n"),
                start + TOOL_OUTPUT_PREVIEW_EVERY * 3
            )
            .is_empty());
        let done = projector.interpret(&tool("completed", "one\ntwo\n"), start);
        assert!(
            matches!(done.as_slice(), [Action::Stream(event)] if event.get("update").is_none())
        );
    }

    #[test]
    fn reasoning_deltas_are_never_previewed_as_reply_text() {
        let mut projector = Projector::new("ses_1");
        let start = Instant::now();
        let part = |id: &str, kind: &str| {
            frame(
                "message.part.updated",
                json!({"part": {"id": id, "messageID": "msg_a", "sessionID": "ses_1",
                                "type": kind, "text": ""}}),
            )
        };
        let delta = |id: &str, text: &str| {
            frame(
                "message.part.delta",
                json!({"sessionID": "ses_1", "messageID": "msg_a", "partID": id,
                       "field": "text", "delta": text}),
            )
        };
        projector.interpret(&part("prt_r", "reasoning"), start);
        projector.interpret(&part("prt_t", "text"), start);
        // Reasoning is its own event type, so the host never reads it as the reply.
        let thought = projector.interpret(&delta("prt_r", "pondering"), start);
        let Some(Action::Stream(thought)) = thought.first() else {
            panic!("reasoning is previewed as reasoning");
        };
        assert_eq!(thought["type"], "reasoning");
        assert_eq!(thought["part"]["text"], "pondering");
        let reply = projector.interpret(&delta("prt_t", "Answer"), start);
        let Some(Action::Stream(event)) = reply.first() else {
            panic!("reply text is previewed");
        };
        assert_eq!(event["part"]["id"], "prt_t");
        assert_eq!(event["part"]["text"], "Answer");
        // A delta ahead of its part is held, then shown once the part is text.
        assert!(projector
            .interpret(&delta("prt_n", "early "), start)
            .is_empty());
        projector.interpret(&part("prt_n", "text"), start);
        let held = projector.interpret(&delta("prt_n", "late"), start);
        let Some(Action::Stream(event)) = held.first() else {
            panic!("held text is previewed");
        };
        assert_eq!(event["part"]["text"], "early late");
    }

    #[test]
    fn permissions_are_approved_and_questions_rejected_for_any_session() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        // A subagent's permission belongs to the turn too.
        let asked = projector.interpret(
            &frame(
                "permission.asked",
                json!({"id": "per_1", "sessionID": "ses_child", "permission": "bash"}),
            ),
            now,
        );
        assert!(matches!(asked.first(), Some(Action::ApprovePermission(id)) if id == "per_1"));
        let question = projector.interpret(
            &frame(
                "question.asked",
                json!({"id": "que_1", "sessionID": "ses_1"}),
            ),
            now,
        );
        assert!(matches!(question.first(), Some(Action::RejectQuestion(id)) if id == "que_1"));
    }

    #[test]
    fn only_events_that_can_end_the_turn_ask_for_a_reconcile() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        let idle = projector.interpret(
            &frame(
                "session.status",
                json!({"sessionID": "ses_1", "status": {"type": "idle"}}),
            ),
            now,
        );
        assert!(matches!(idle.first(), Some(Action::Reconcile)));
        let busy = projector.interpret(
            &frame(
                "session.status",
                json!({"sessionID": "ses_1", "status": {"type": "busy"}}),
            ),
            now,
        );
        assert!(busy.is_empty());
        let other = projector.interpret(
            &frame("session.idle", json!({"sessionID": "ses_child"})),
            now,
        );
        assert!(other.is_empty());
    }

    #[test]
    fn backfill_delivers_what_the_stream_missed_and_nothing_twice() {
        let list = json!([
            {"info": {"id": "msg_u", "role": "user"}, "parts": []},
            {"info": {"id": "msg_a", "role": "assistant", "parentID": "msg_u", "finish": "stop"},
             "parts": [
                {"id": "prt_s", "type": "step-start", "sessionID": "ses_1"},
                {"id": "prt_1", "type": "text", "text": "LH_MARKER", "sessionID": "ses_1"},
                {"id": "prt_f", "type": "step-finish", "sessionID": "ses_1"}
             ]}
        ]);
        let mut projector = Projector::new("ses_1");
        let submitted = ids(&["msg_u"]);
        let kinds: Vec<String> = backfill(&list, &submitted, &mut projector)
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["step_start", "text", "step_finish"]);
        // Delivered once; a second pass adds nothing.
        assert!(backfill(&list, &submitted, &mut projector).is_empty());
        // A reply to something this turn did not submit is not backfilled.
        let mut other = Projector::new("ses_1");
        assert!(backfill(&list, &ids(&["msg_x"]), &mut other).is_empty());
    }

    #[test]
    fn a_text_the_stream_already_finished_is_not_backfilled() {
        let mut projector = Projector::new("ses_1");
        let now = Instant::now();
        projector.interpret(
            &frame(
                "message.part.updated",
                json!({"part": {"id": "prt_1", "messageID": "msg_a", "sessionID": "ses_1",
                                "type": "text", "text": "LH_MARKER", "time": {"end": 2}}}),
            ),
            now,
        );
        let list = json!([
            {"info": {"id": "msg_a", "role": "assistant", "parentID": "msg_u"},
             "parts": [{"id": "prt_1", "type": "text", "text": "LH_MARKER", "sessionID": "ses_1"}]}
        ]);
        assert!(backfill(&list, &ids(&["msg_u"]), &mut projector).is_empty());
    }

    #[test]
    fn the_stream_log_counts_lines_and_a_reopened_log_continues_them() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stdout.jsonl");
        let mut log = StreamLog::open(&path).unwrap();
        assert_eq!(log.append(&json!({"type": "text"})).unwrap(), 1);
        assert_eq!(log.append(&json!({"type": "step_finish"})).unwrap(), 2);
        drop(log);
        let mut reopened = StreamLog::reopen(&path).unwrap();
        assert_eq!(reopened.append(&json!({"type": "text"})).unwrap(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 3);
    }

    #[test]
    fn the_server_state_round_trips_privately() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let state = ServeState {
            server_url: "http://127.0.0.1:4096".into(),
            username: "opencode".into(),
            password: "secret".into(),
            directory: "/work".into(),
            provider_session_id: Some("ses_1".into()),
            message_ids: ids(&["msg_1"]),
            closed: false,
            model: None,
            known_message_ids: Vec::new(),
        };
        state.save(temp.path()).unwrap();
        let mode = std::fs::metadata(ServeState::path(temp.path()))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "the password file must be private");
        let loaded = ServeState::load(temp.path()).unwrap();
        assert_eq!(loaded.message_ids, ids(&["msg_1"]));
        assert_eq!(loaded.server().password, "secret");
    }

    /// The fake server, the process environment that points the adapter at it,
    /// and the lock that serializes tests sharing that environment.
    struct FakeOpenCode {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
        temp: tempfile::TempDir,
        bin: PathBuf,
        log: PathBuf,
        workspace: PathBuf,
        session_id: String,
        thread_id: String,
    }

    impl FakeOpenCode {
        fn new(mode: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let lock = crate::console_adapter::agent_state_guard();
            let temp = tempfile::tempdir().unwrap();
            let bin = temp.path().join("opencode");
            std::fs::write(&bin, fake_server::SCRIPT).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            let log = temp.path().join("requests.log");
            let workspace = temp.path().join("workspace");
            std::fs::create_dir(&workspace).unwrap();
            let mut saved = Vec::new();
            for (key, value) in [
                (
                    "LONGHOUSE_HOME",
                    temp.path().join("longhouse").into_os_string(),
                ),
                ("OPENCODE_FAKE_MODE", mode.into()),
                ("OPENCODE_FAKE_LOG", log.clone().into_os_string()),
            ] {
                saved.push((key, std::env::var_os(key)));
                unsafe { std::env::set_var(key, value) };
            }
            Self {
                _lock: lock,
                saved,
                temp,
                bin,
                log,
                workspace,
                session_id: Uuid::new_v4().to_string(),
                thread_id: Uuid::new_v4().to_string(),
            }
        }

        /// Claim a run and start its turn.
        async fn start(&self, resume: Option<&str>) -> (String, String, OpenCodeRunSummary) {
            let (run_id, turn_id, summary) = self.try_start(resume).await;
            (run_id, turn_id, summary.unwrap())
        }

        async fn try_start(
            &self,
            resume: Option<&str>,
        ) -> (String, String, Result<OpenCodeRunSummary>) {
            let run_id = Uuid::new_v4().to_string();
            let turn_id = Uuid::new_v4().to_string();
            let request_id = format!("fake-{run_id}");
            assert!(matches!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .claim(
                        &run_id,
                        &self.session_id,
                        &self.thread_id,
                        Some(&turn_id),
                        Some(&request_id),
                        "opencode",
                    )
                    .unwrap(),
                crate::turn_claims::ClaimOutcome::Acquired
            ));
            let summary = start_opencode_run_turn(OpenCodeRunConfig {
                session_id: self.session_id.clone(),
                thread_id: self.thread_id.clone(),
                turn_id: Some(turn_id.clone()),
                run_id: run_id.clone(),
                client_request_id: Some(request_id),
                cwd: self.workspace.clone(),
                opencode_bin: self.bin.display().to_string(),
                prompt: "reply once".to_string(),
                image_paths: Vec::new(),
                resume_provider_thread_id: resume.map(str::to_string),
                model: Some("fake/model-1".to_string()),
                effort: None,
                machine_name: "fake-opencode".to_string(),
                local_db_path: None,
            })
            .await;
            (run_id, turn_id, summary)
        }

        async fn terminal(&self, run_id: &str) -> crate::turn_claims::TurnClaim {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let claim = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(run_id)
                    .unwrap();
                if claim.state == "terminal" {
                    return claim;
                }
                assert!(tokio::time::Instant::now() < deadline, "turn never settled");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        async fn release(&self, summary: &OpenCodeRunSummary) {
            served_state(summary)
                .server()
                .post("/fake/release", None)
                .await
                .unwrap();
        }

        fn requests(&self) -> Vec<String> {
            std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        /// Wait until the server has been asked for this many turns or steers.
        async fn wait_for_prompts(&self, count: usize) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            while self
                .requests()
                .iter()
                .filter(|line| line.ends_with("/prompt_async"))
                .count()
                < count
            {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "prompt never reached the server"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Steer, retrying while the turn is not steerable: the adapter waits
        /// out the start race only for its grace, and a loaded test machine
        /// can take longer to record the prompt.
        async fn steer(
            &self,
            run_id: &str,
            text: &str,
        ) -> std::result::Result<ConsoleSteerOutcome, String> {
            self.steer_with_images(run_id, text, &[]).await
        }

        async fn steer_with_images(
            &self,
            run_id: &str,
            text: &str,
            images: &[PathBuf],
        ) -> std::result::Result<ConsoleSteerOutcome, String> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
            loop {
                match steer_opencode_console_turn(run_id, &self.session_id, text, images).await {
                    Err(code) if code == "turn_not_steerable" => {
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "turn never became steerable"
                        );
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    other => return other,
                }
            }
        }
    }

    impl Drop for FakeOpenCode {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
            let _ = &self.temp;
        }
    }

    fn terminal_state(claim: &crate::turn_claims::TurnClaim) -> String {
        claim
            .result
            .as_ref()
            .and_then(|result| result["terminal_state"].as_str())
            .unwrap_or_default()
            .to_string()
    }

    #[tokio::test]
    async fn a_turn_completes_on_an_owned_server_and_retains_the_reply() {
        let fake = FakeOpenCode::new("ok");
        let (run_id, _turn, summary) = fake.start(None).await;
        let claim = fake.terminal(&run_id).await;
        assert_eq!(terminal_state(&claim), "run_completed");
        assert_eq!(
            claim.provider_thread_id.as_deref(),
            Some(fake_server::SESSION)
        );
        // A server was started, not a `run`, and the model never rides on argv.
        assert!(summary.argv.iter().any(|arg| arg == "serve"));
        assert!(!summary
            .argv
            .iter()
            .any(|arg| matches!(arg.as_str(), "run" | "--auto")));
        // The reply is in the retained stream evidence.
        let stream = std::fs::read_to_string(&summary.stdout_path).unwrap();
        assert!(
            stream.contains("\"type\":\"text\"") && stream.contains("done"),
            "{stream}"
        );
        // The server died with the turn, and its credentials are private.
        assert_ne!(unsafe { libc::killpg(summary.process_group_id, 0) }, 0);
        let state_path = ServeState::path(Path::new(&summary.stdout_path).parent().unwrap());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(state_path).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    #[tokio::test]
    async fn resume_verifies_the_native_session_and_never_creates_one() {
        let fake = FakeOpenCode::new("ok");
        let (first, _turn, _summary) = fake.start(None).await;
        let claim = fake.terminal(&first).await;
        let native = claim.provider_thread_id.unwrap();
        let (second, _turn, _summary) = fake.start(Some(&native)).await;
        assert_eq!(
            terminal_state(&fake.terminal(&second).await),
            "run_completed"
        );
        let requests = fake.requests();
        // One session was created, by the first turn; the second only looked.
        assert_eq!(
            requests
                .iter()
                .filter(|line| *line == "POST /session")
                .count(),
            1
        );
        assert!(requests
            .iter()
            .any(|line| *line == format!("GET /session/{native}")));
    }

    #[tokio::test]
    async fn resuming_a_session_the_server_does_not_have_fails_the_turn() {
        let fake = FakeOpenCode::new("missing");
        let (run_id, _turn, _summary) = fake.start(Some(fake_server::SESSION)).await;
        assert_eq!(terminal_state(&fake.terminal(&run_id).await), "run_failed");
        // Never a silent new session.
        assert!(!fake.requests().iter().any(|line| line == "POST /session"));
    }

    #[tokio::test]
    async fn a_provider_error_fails_the_turn() {
        let fake = FakeOpenCode::new("error");
        let (run_id, _turn, _summary) = fake.start(None).await;
        assert_eq!(terminal_state(&fake.terminal(&run_id).await), "run_failed");
    }

    #[tokio::test]
    async fn a_pending_permission_is_approved_even_when_the_stream_never_says_so() {
        // The fake's event stream carries no permission event; the turn only
        // completes because the adapter asks the server what it is waiting on.
        let fake = FakeOpenCode::new("permission");
        let (run_id, _turn, _summary) = fake.start(None).await;
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        assert!(fake
            .requests()
            .iter()
            .any(|line| line == "POST /permission/per_1/reply"));
    }

    #[tokio::test]
    async fn interrupt_aborts_the_session_and_the_run_settles_cancelled() {
        let fake = FakeOpenCode::new("hold");
        let (run_id, turn_id, summary) = fake.start(None).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !fake
            .requests()
            .iter()
            .any(|line| line.ends_with("/prompt_async"))
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "prompt never reached the server"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        interrupt_opencode_run_turn(&run_id, &fake.session_id, &fake.thread_id, &turn_id)
            .await
            .unwrap();
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_cancelled"
        );
        assert!(fake
            .requests()
            .iter()
            .any(|line| line == &format!("POST /session/{}/abort", fake_server::SESSION)));
        assert_ne!(unsafe { libc::killpg(summary.process_group_id, 0) }, 0);
    }

    #[test]
    fn recovery_learns_what_the_previous_engine_logged_and_backfills_nothing_twice() {
        let temp = tempfile::tempdir().unwrap();
        let log = temp.path().join("stdout.jsonl");
        let mut stream = StreamLog::open(&log).unwrap();
        stream
            .append(&json!({"type": "step_start", "part": {"id": "prt_s", "type": "step-start"}}))
            .unwrap();
        stream
            .append(
                &json!({"type": "text", "part": {"id": "prt_1", "type": "text",
                            "text": "LH_MARKER", "time": {"end": 2}}}),
            )
            .unwrap();
        let list = json!([
            {"info": {"id": "msg_u", "role": "user"}, "parts": []},
            {"info": {"id": "msg_a", "role": "assistant", "parentID": "msg_u", "finish": "stop"},
             "parts": [
                {"id": "prt_s", "type": "step-start", "sessionID": "ses_1"},
                {"id": "prt_1", "type": "text", "text": "LH_MARKER", "sessionID": "ses_1"},
                {"id": "prt_f", "type": "step-finish", "sessionID": "ses_1"}
             ]}
        ]);
        let submitted = ids(&["msg_u"]);
        // A fresh projector would replay everything; a seeded one only the gap.
        let mut fresh = Projector::new("ses_1");
        assert_eq!(backfill(&list, &submitted, &mut fresh).len(), 3);
        let mut seeded = Projector::new("ses_1");
        seeded.seed_from_log(&log);
        let kinds: Vec<String> = backfill(&list, &submitted, &mut seeded)
            .iter()
            .map(|event| event["type"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["step_finish"]);
    }

    fn served_state(summary: &OpenCodeRunSummary) -> ServeState {
        ServeState::load(Path::new(&summary.stdout_path).parent().unwrap()).unwrap()
    }

    async fn wait_for_stream_text(summary: &OpenCodeRunSummary, expected: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let stream = std::fs::read_to_string(&summary.stdout_path).unwrap_or_default();
            if stream.contains(expected) {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stream never contained {expected:?}: {stream}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn console_restart_contract() {
        {
            let fake = FakeOpenCode::new("restart");
            let (run_id, _turn_id, summary) = fake.start(None).await;
            fake.wait_for_prompts(1).await;
            wait_for_stream_text(&summary, "before restart").await;

            let registry = crate::turn_claims::default_registry().unwrap();
            let claim = registry.read(&run_id).unwrap();
            assert_eq!(claim.state, "spawned");
            let process_group_id = claim.process_group_id.unwrap();
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
            assert!(crate::process_group::group_is_alive(process_group_id));

            assert_eq!(
                recover_opencode_run_turns("fake-opencode", None)
                    .await
                    .unwrap(),
                1
            );
            assert!(crate::process_group::group_is_alive(process_group_id));
            assert_eq!(
                fake.steer(&run_id, "steer after recovery").await,
                Ok(ConsoleSteerOutcome::Steered)
            );
            fake.release(&summary).await;

            let completed = fake.terminal(&run_id).await;
            assert_eq!(terminal_state(&completed), "run_completed");
            let stream = std::fs::read_to_string(&summary.stdout_path).unwrap();
            assert_eq!(
                stream.matches("\"text\":\"before restart\"").count(),
                1,
                "recovery must not duplicate output already projected: {stream}"
            );
            assert_eq!(
                stream.matches("\"text\":\"after restart\"").count(),
                1,
                "recovery must retain output produced after restart: {stream}"
            );
            let requests = fake.requests();
            assert_eq!(
                requests
                    .iter()
                    .filter(|line| line.ends_with("/prompt_async"))
                    .count(),
                2,
                "recovery must not resubmit the original prompt: {requests:?}"
            );
            assert!(!requests.iter().any(|line| line.ends_with("/abort")));
            assert_eq!(served_state(&summary).message_ids.len(), 2);
        }

        {
            let fake = FakeOpenCode::new("restart");
            let (run_id, turn_id, summary) = fake.start(None).await;
            fake.wait_for_prompts(1).await;
            wait_for_stream_text(&summary, "before restart").await;
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&run_id)
                .unwrap();
            let process_group_id = claim.process_group_id.unwrap();
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
            assert_eq!(
                recover_opencode_run_turns("fake-opencode", None)
                    .await
                    .unwrap(),
                1
            );

            interrupt_opencode_run_turn(&run_id, &fake.session_id, &fake.thread_id, &turn_id)
                .await
                .unwrap();
            assert_eq!(
                terminal_state(&fake.terminal(&run_id).await),
                "run_cancelled"
            );
            assert!(fake
                .requests()
                .iter()
                .any(|line| line == &format!("POST /session/{}/abort", fake_server::SESSION)));
            crate::process_group::assert_group_gone(process_group_id, "stopped").await;
        }

        {
            let fake = FakeOpenCode::new("restart");
            let (run_id, _turn_id, summary) = fake.start(None).await;
            fake.wait_for_prompts(1).await;
            wait_for_stream_text(&summary, "before restart").await;
            let registry = crate::turn_claims::default_registry().unwrap();
            let claim = registry.read(&run_id).unwrap();
            let pid = claim.pid.unwrap();
            let process_group_id = claim.process_group_id.unwrap();
            let launch_id = claim.launch_id.clone().unwrap();
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
            let reads_before = fake
                .requests()
                .iter()
                .filter(|line| *line == &format!("GET /session/{}/message", fake_server::SESSION))
                .count();
            registry
                .mark_spawned_invocation(
                    &claim.run_id,
                    pid,
                    process_group_id,
                    Some("reused-pid-with-a-different-start-time".to_string()),
                    OPENCODE_RUN_ADAPTER,
                    &launch_id,
                    claim.provider_thread_id.as_deref(),
                    claim.stdout_path.as_deref().unwrap(),
                    claim.stderr_path.as_deref().unwrap(),
                    claim.result.clone().unwrap(),
                )
                .unwrap();

            assert_eq!(
                recover_opencode_run_turns("fake-opencode", None)
                    .await
                    .unwrap(),
                0,
                "a reused pid with a different start time must not be adopted"
            );
            assert_eq!(terminal_state(&fake.terminal(&run_id).await), "run_failed");
            assert!(
                crate::process_group::group_is_alive(process_group_id),
                "recovery must not signal a process whose recorded identity mismatches"
            );
            let reads_after = fake
                .requests()
                .iter()
                .filter(|line| *line == &format!("GET /session/{}/message", fake_server::SESSION))
                .count();
            assert_eq!(
                reads_after, reads_before,
                "mismatched process was not adopted"
            );
            assert!(crate::process_group::shutdown_group(
                process_group_id,
                crate::process_group::DEFAULT_GRACE
            )
            .await
            .is_gone());
        }
    }

    #[tokio::test]
    async fn a_steer_while_the_session_is_busy_is_steered_and_the_run_follows_it() {
        let fake = FakeOpenCode::new("steer");
        let (run_id, _turn, summary) = fake.start(None).await;
        fake.wait_for_prompts(1).await;
        assert_eq!(
            fake.steer(&run_id, "change of plan").await,
            Ok(ConsoleSteerOutcome::Steered)
        );
        // The run is not over until OpenCode has answered the steer.
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        let stream = std::fs::read_to_string(&summary.stdout_path).unwrap();
        assert!(stream.contains("steered"), "{stream}");
        // The steer carried a caller-chosen id, was posted once, and nothing
        // was aborted.
        let requests = fake.requests();
        let ids: Vec<&String> = requests
            .iter()
            .filter(|line| line.starts_with("MESSAGE_ID "))
            .collect();
        assert_eq!(ids.len(), 2, "{requests:?}");
        assert!(ids[1].starts_with("MESSAGE_ID msg_"), "{requests:?}");
        assert!(!requests.iter().any(|line| line.ends_with("/abort")));
        // The steer runs under the model the turn was started with.
        let models: Vec<&String> = requests
            .iter()
            .filter(|line| line.starts_with("MODEL "))
            .collect();
        assert_eq!(models, ["MODEL fake/model-1", "MODEL fake/model-1"]);
        let state = served_state(&summary);
        assert_eq!(state.message_ids.len(), 2);
        assert!(state.closed, "a settled run refuses further steers");
    }

    /// The host serves the turn as running as soon as the launch is
    /// acknowledged; a steer sent before the prompt is recorded, or while
    /// OpenCode has not yet started its loop, waits for the turn and enters it.
    #[tokio::test]
    async fn a_steer_sent_the_moment_the_turn_starts_waits_for_it_and_is_steered() {
        let fake = FakeOpenCode::new("steer");
        let (run_id, _turn, summary) = fake.start(None).await;
        assert_eq!(
            steer_opencode_console_turn(&run_id, &fake.session_id, "change of plan", &[]).await,
            Ok(ConsoleSteerOutcome::Steered)
        );
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        assert_eq!(served_state(&summary).message_ids.len(), 2);
    }

    #[tokio::test]
    async fn a_steer_with_images_posts_native_file_parts() {
        let fake = FakeOpenCode::new("steer");
        let (run_id, _turn, summary) = fake.start(None).await;
        fake.wait_for_prompts(1).await;
        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("shot.png");
        std::fs::write(&image, [1u8, 2, 3]).unwrap();
        assert_eq!(
            fake.steer_with_images(&run_id, "look at this", &[image])
                .await,
            Ok(ConsoleSteerOutcome::Steered)
        );
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        let requests = fake.requests();
        let parts: Vec<&String> = requests
            .iter()
            .filter(|line| line.starts_with("PARTS "))
            .collect();
        assert_eq!(parts.len(), 2, "{requests:?}");
        assert_eq!(parts[1], "PARTS text:,file:image/png:data", "{requests:?}");
        assert_eq!(served_state(&summary).message_ids.len(), 2);
    }

    #[tokio::test]
    async fn a_steer_that_arrives_after_the_turn_ended_starts_a_new_turn_and_says_so() {
        let fake = FakeOpenCode::new("flip");
        let (run_id, _turn, summary) = fake.start(None).await;
        fake.wait_for_prompts(1).await;
        assert_eq!(
            fake.steer(&run_id, "one more thing").await,
            Ok(ConsoleSteerOutcome::StartedNewTurn)
        );
        // No abort compensates: the turn it started is the run's to finish, and
        // its answer is retained beside the first one.
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        let stream = std::fs::read_to_string(&summary.stdout_path).unwrap();
        assert_eq!(stream.matches("\"text\":\"done\"").count(), 2, "{stream}");
        assert!(!fake.requests().iter().any(|line| line.ends_with("/abort")));
        assert_eq!(served_state(&summary).message_ids.len(), 2);
    }

    #[tokio::test]
    async fn a_closed_turn_refuses_a_steer_without_posting_it() {
        let fake = FakeOpenCode::new("hold");
        let (run_id, turn_id, summary) = fake.start(None).await;
        fake.wait_for_prompts(1).await;
        let run_dir = Path::new(&summary.stdout_path)
            .parent()
            .unwrap()
            .to_path_buf();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while ServeState::load(&run_dir).is_ok_and(|state| state.message_ids.is_empty()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "prompt never recorded"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // What the monitor does when it settles the turn.
        assert_eq!(close_turn(&run_dir, &run_id, None).await, None);
        assert_eq!(
            steer_opencode_console_turn(&run_id, &fake.session_id, "too late", &[]).await,
            Err("turn_not_steerable".to_string())
        );
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|line| line.ends_with("/prompt_async"))
                .count(),
            1
        );
        interrupt_opencode_run_turn(&run_id, &fake.session_id, &fake.thread_id, &turn_id)
            .await
            .unwrap();
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_cancelled"
        );
    }

    /// A turn started the moment the previous one reports its terminal must
    /// not find the conversation still locked by the previous monitor.
    /// Repeated, because the window is short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_started_right_after_the_last_one_ends_is_never_refused_for_the_lock() {
        let fake = FakeOpenCode::new("ok");
        let registry = crate::turn_claims::default_registry().unwrap();
        let mut refused = Vec::new();
        let mut previous: Option<String> = None;
        for round in 0..12 {
            if let Some(run_id) = previous.as_ref() {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                while registry.read(run_id).unwrap().state != "terminal" {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "round {round} never ended"
                    );
                    tokio::task::yield_now().await;
                }
            }
            let (run_id, _turn, started) = fake.try_start(None).await;
            match started {
                Ok(_) => previous = Some(run_id),
                Err(error) => {
                    refused.push(format!("round {round}: {error:#}"));
                    break;
                }
            }
        }
        if let Some(run_id) = previous {
            fake.terminal(&run_id).await;
        }
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[tokio::test]
    async fn a_steer_for_a_run_that_has_settled_is_not_steerable() {
        let fake = FakeOpenCode::new("ok");
        let (run_id, _turn, _summary) = fake.start(None).await;
        assert_eq!(
            terminal_state(&fake.terminal(&run_id).await),
            "run_completed"
        );
        assert_eq!(
            steer_opencode_console_turn(&run_id, &fake.session_id, "late", &[]).await,
            Err("turn_not_steerable".to_string())
        );
        assert_eq!(
            fake.requests()
                .iter()
                .filter(|line| line.ends_with("/prompt_async"))
                .count(),
            1
        );
    }

    /// Stops a real `opencode serve` the test started, however the test ends.
    struct ServerGroup(i32);

    impl Drop for ServerGroup {
        fn drop(&mut self) {
            unsafe { libc::killpg(self.0, libc::SIGKILL) };
        }
    }

    /// A steer proven against stock opencode: the running-turn side through the
    /// whole production adapter, the idle side (which the adapter refuses up
    /// front, so it can only be provoked directly) on a real server. Run under a
    /// scratch HOME/XDG (see the docket: never David's real OpenCode state).
    #[tokio::test]
    #[ignore = "requires an authenticated stock opencode and spends provider tokens"]
    async fn installed_opencode_steer_reports_what_happened() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe { std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse")) };
        let bin =
            std::env::var("LONGHOUSE_OPENCODE_BIN").unwrap_or_else(|_| "opencode".to_string());
        let tag = Uuid::new_v4().simple().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let cwd = temp.path().join("work");
        std::fs::create_dir(&cwd).unwrap();

        // 1. A steer while a real tool runs enters the turn and the run follows it.
        let turn_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let request_id = format!("steer-live-{tag}");
        assert!(matches!(
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(
                    &run_id,
                    &session_id,
                    &thread_id,
                    Some(&turn_id),
                    Some(&request_id),
                    "opencode"
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let steer_marker = format!("LH_STEERED_{tag}");
        let summary = start_opencode_run_turn(OpenCodeRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: Some(turn_id),
            run_id: run_id.clone(),
            client_request_id: Some(request_id),
            cwd: cwd.clone(),
            opencode_bin: bin.clone(),
            prompt: "Use the bash tool to run exactly: sleep 20. Wait for it to finish, then reply with exactly LH_ORIGINAL and nothing else."
                .to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            model: std::env::var("LONGHOUSE_OPENCODE_MODEL").ok(),
            effort: None,
            machine_name: "opencode-steer-live".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let tool_deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let stream = std::fs::read_to_string(&summary.stdout_path).unwrap_or_default();
            if stream.contains("\"type\":\"tool_use\"") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < tool_deadline,
                "the tool never started: {stream}\n{}",
                std::fs::read_to_string(&summary.stderr_path).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let outcome = steer_opencode_console_turn(
            &run_id,
            &session_id,
            &format!("Change of plan: when the command finishes, reply with exactly {steer_marker} and nothing else."),
            &[],
        )
        .await;
        assert_eq!(outcome, Ok(ConsoleSteerOutcome::Steered));
        let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(180);
        let claim = loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&run_id)
                .unwrap();
            if claim.state == "terminal" {
                break claim;
            }
            assert!(
                tokio::time::Instant::now() < settle_deadline,
                "the steered run never settled"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        let stream = std::fs::read_to_string(&summary.stdout_path).unwrap();
        assert_eq!(terminal_state(&claim), "run_completed", "{stream}");
        assert!(stream.contains(&steer_marker), "{stream}");
        assert_eq!(served_state(&summary).message_ids.len(), 2);
        let native_session = claim.provider_thread_id.clone().unwrap();
        assert_ne!(unsafe { libc::killpg(summary.process_group_id, 0) }, 0);

        // 2. A prompt posted after the turn ended starts a turn of its own, and
        // the classification says so from the real timestamps.
        let spawned = spawn_server(
            &bin,
            &cwd,
            private_output_file(&temp.path().join("idle-server.log")).unwrap(),
            private_output_file(&temp.path().join("idle-server.err")).unwrap(),
        )
        .unwrap();
        let SpawnedServer {
            mut child,
            process_group_id,
            server,
            ..
        } = spawned;
        let _group = ServerGroup(process_group_id);
        crate::opencode_server::wait_ready(&server, &mut child)
            .await
            .unwrap();
        let path = format!("/session/{native_session}/message");
        let first_id = mint_message_id();
        let second_marker = format!("LH_NEW_TURN_{tag}");
        let admitted = |submission: Submission| match submission {
            Submission::Admitted(messages) => messages,
            Submission::Refused(reason) | Submission::Unknown(reason) => panic!("{reason}"),
        };
        admitted(
            submit_steer(
                &server,
                &native_session,
                &first_id,
                "Reply with exactly LH_FIRST and nothing else.",
                &[],
                None,
            )
            .await,
        );
        let mut submitted = vec![first_id.clone()];
        let over_deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let (messages, busy) = observe(&server, &native_session).await.unwrap();
            if turn_is_over(&messages, &submitted, busy) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < over_deadline,
                "the first prompt never finished"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let second_id = mint_message_id();
        let messages = admitted(
            submit_steer(
                &server,
                &native_session,
                &second_id,
                &format!("Reply with exactly {second_marker} and nothing else."),
                &[],
                None,
            )
            .await,
        );
        assert_eq!(
            classify_steer(&messages, &second_id, &submitted),
            Some(ConsoleSteerOutcome::StartedNewTurn)
        );
        submitted.push(second_id.clone());
        let new_turn_deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let (messages, busy) = observe(&server, &native_session).await.unwrap();
            let answered = messages.iter().any(|message| {
                message.role == "assistant"
                    && message.parent_id.as_deref() == Some(second_id.as_str())
            });
            if answered && turn_is_over(&messages, &submitted, busy) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < new_turn_deadline,
                "the text posted after the turn ended never started a turn"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let raw = server.get(&path).await.unwrap().to_string();
        assert!(raw.contains(&second_marker), "{raw}");

        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    #[tokio::test]
    #[ignore = "requires an authenticated stock opencode and spends provider tokens"]
    async fn installed_opencode_completes_and_resumes_through_production_console_adapter() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let opencode_bin =
            std::env::var("LONGHOUSE_OPENCODE_BIN").unwrap_or_else(|_| "opencode".to_string());
        let help = Command::new(&opencode_bin)
            .args(["serve", "--help"])
            .output()
            .await
            .unwrap();
        assert!(help.status.success());
        let marker = format!("LH_OPENCODE_CONSOLE_{}", Uuid::new_v4().simple());
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();

        async fn run_turn(
            opencode_bin: &str,
            cwd: &Path,
            session_id: &str,
            thread_id: &str,
            prompt: String,
            resume: Option<String>,
        ) -> (OpenCodeRunSummary, crate::turn_claims::TurnClaim) {
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();
            let request_id = format!("canary-{}", Uuid::new_v4());
            assert!(matches!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .claim(
                        &run_id,
                        session_id,
                        thread_id,
                        Some(&turn_id),
                        Some(&request_id),
                        "opencode",
                    )
                    .unwrap(),
                crate::turn_claims::ClaimOutcome::Acquired
            ));
            let summary = start_opencode_run_turn(OpenCodeRunConfig {
                session_id: session_id.to_string(),
                thread_id: thread_id.to_string(),
                turn_id: Some(turn_id),
                run_id,
                client_request_id: Some(request_id),
                cwd: cwd.to_path_buf(),
                opencode_bin: opencode_bin.to_string(),
                prompt,
                image_paths: Vec::new(),
                resume_provider_thread_id: resume,
                model: None,
                effort: None,
                machine_name: "opencode-console-canary".to_string(),
                local_db_path: None,
            })
            .await
            .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
            loop {
                let claim = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&summary.run_id)
                    .unwrap();
                if claim.state == "terminal" {
                    assert_eq!(
                        claim.result.as_ref().unwrap()["terminal_state"],
                        "run_completed",
                        "stream={}\nstderr={}",
                        std::fs::read_to_string(&summary.stdout_path).unwrap_or_default(),
                        std::fs::read_to_string(&summary.stderr_path).unwrap_or_default(),
                    );
                    return (summary, claim);
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "OpenCode Console canary timed out"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let (first, first_claim) = run_turn(
            &opencode_bin,
            temp.path(),
            &session_id,
            &thread_id,
            format!("Remember {marker}. Reply with exactly {marker} and nothing else."),
            None,
        )
        .await;
        let provider_thread_id = first_claim.provider_thread_id.unwrap();
        assert!(provider_thread_id.starts_with("ses_"));
        assert!(std::fs::read_to_string(&first.stdout_path)
            .unwrap()
            .contains(&marker));
        // The server died with the turn.
        assert_ne!(unsafe { libc::killpg(first.process_group_id, 0) }, 0);

        let (second, second_claim) = run_turn(
            &opencode_bin,
            temp.path(),
            &session_id,
            &thread_id,
            "Reply with exactly the marker I asked you to remember in the previous turn."
                .to_string(),
            Some(provider_thread_id.clone()),
        )
        .await;
        assert_eq!(
            second_claim.provider_thread_id.as_deref(),
            Some(provider_thread_id.as_str())
        );
        assert!(std::fs::read_to_string(&second.stdout_path)
            .unwrap()
            .contains(&marker));

        let interrupt_turn_id = Uuid::new_v4().to_string();
        let interrupt_run_id = Uuid::new_v4().to_string();
        assert!(matches!(
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(
                    &interrupt_run_id,
                    &session_id,
                    &thread_id,
                    Some(&interrupt_turn_id),
                    Some("canary-interrupt"),
                    "opencode",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let interrupted = start_opencode_run_turn(OpenCodeRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: Some(interrupt_turn_id.clone()),
            run_id: interrupt_run_id.clone(),
            client_request_id: Some("canary-interrupt".to_string()),
            cwd: temp.path().to_path_buf(),
            opencode_bin: opencode_bin.clone(),
            prompt: "Use the bash tool to run exactly: sleep 30. Do not finish before the command finishes."
                .to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(provider_thread_id.clone()),
            model: None,
            effort: None,
            machine_name: "opencode-console-canary".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let tool_deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        loop {
            let stream = std::fs::read_to_string(&interrupted.stdout_path).unwrap_or_default();
            if stream.contains("\"type\":\"tool_use\"") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < tool_deadline,
                "OpenCode did not begin the interrupt canary tool"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        interrupt_opencode_run_turn(
            &interrupt_run_id,
            &session_id,
            &thread_id,
            &interrupt_turn_id,
        )
        .await
        .unwrap();
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&interrupt_run_id)
                .unwrap();
            if claim.state == "terminal" {
                assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
                break;
            }
            assert!(
                tokio::time::Instant::now() < cancel_deadline,
                "OpenCode interrupt did not settle"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_ne!(unsafe { libc::killpg(interrupted.process_group_id, 0) }, 0);

        let post_cancel_marker = format!("LH_OPENCODE_AFTER_CANCEL_{}", Uuid::new_v4().simple());
        let (post_cancel, post_cancel_claim) = run_turn(
            &opencode_bin,
            temp.path(),
            &session_id,
            &thread_id,
            format!("Reply with exactly {post_cancel_marker} and nothing else."),
            Some(provider_thread_id.clone()),
        )
        .await;
        assert_eq!(
            post_cancel_claim.provider_thread_id.as_deref(),
            Some(provider_thread_id.as_str())
        );
        assert!(std::fs::read_to_string(&post_cancel.stdout_path)
            .unwrap()
            .contains(&post_cancel_marker));

        if let Some(value) = previous_home {
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", value);
            }
        } else {
            unsafe {
                std::env::remove_var("LONGHOUSE_HOME");
            }
        }
    }

    #[test]
    fn prompt_body_rejects_model_without_provider_slash_instead_of_dropping_it() {
        let config = OpenCodeRunConfig {
            session_id: Uuid::new_v4().to_string(),
            thread_id: Uuid::new_v4().to_string(),
            turn_id: None,
            run_id: Uuid::new_v4().to_string(),
            client_request_id: None,
            cwd: PathBuf::from("/tmp"),
            opencode_bin: "opencode".to_string(),
            prompt: "hello".to_string(),
            image_paths: Vec::new(),
            model: Some("claude-sonnet-4-5".to_string()),
            effort: None,
            resume_provider_thread_id: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        };
        let err = prompt_body(&config).unwrap_err();
        assert!(
            err.to_string().contains("provider/model"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn opencode_resume_with_none_model_uses_configured_default() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let oc_cfg = temp.path().join("xdg-config/opencode");
        std::fs::create_dir_all(&oc_cfg).unwrap();
        std::fs::write(
            oc_cfg.join("opencode.json"),
            r#"{"model":"anthropic/claude-opus-5-5"}"#,
        )
        .unwrap();
        temp_env::with_var(
            "XDG_CONFIG_HOME",
            Some(temp.path().join("xdg-config")),
            || {
                let config = OpenCodeRunConfig {
                    session_id: Uuid::new_v4().to_string(),
                    thread_id: Uuid::new_v4().to_string(),
                    turn_id: None,
                    run_id: Uuid::new_v4().to_string(),
                    client_request_id: None,
                    cwd: temp.path().to_path_buf(),
                    opencode_bin: "opencode".to_string(),
                    prompt: "hello".to_string(),
                    image_paths: Vec::new(),
                    model: None,
                    effort: None,
                    resume_provider_thread_id: Some("ses_123456".to_string()),
                    machine_name: "test".to_string(),
                    local_db_path: None,
                };
                let body = prompt_body(&config).unwrap();
                assert_eq!(
                    body["model"],
                    json!({"providerID": "anthropic", "modelID": "claude-opus-5-5"})
                );
            },
        );
    }

    #[test]
    fn opencode_terminal_outcome_maps_delivery_unknown_distinctly() {
        let (state, detail, reason) = terminal_outcome(
            TurnOutcome::DeliveryUnknown("restarted after submit".to_string()),
            false,
        );
        assert_eq!(state, "run_failed");
        assert_eq!(reason, "delivery_unknown");
        assert_eq!(detail.as_deref(), Some("restarted after submit"));
    }

    #[tokio::test]
    async fn opencode_recover_turn_after_prompt_submitted_reports_delivery_unknown() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let home = crate::console_sink_golden::GoldenHome::new("opencode-recover-submitted");
        let run_dir = home.temp.path().join("run");
        std::fs::create_dir_all(&run_dir).unwrap();
        // Bind then drop a loopback port so GET /session/.../message fails cleanly.
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let state = ServeState {
            server_url: format!("http://127.0.0.1:{port}"),
            username: "opencode".into(),
            password: "secret".into(),
            directory: run_dir.to_string_lossy().into_owned(),
            provider_session_id: Some("ses_submitted".into()),
            message_ids: Vec::new(),
            closed: false,
            model: None,
            known_message_ids: Vec::new(),
        };
        state.save(&run_dir).unwrap();
        let sink = golden_opencode_sink(&home);
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(
                &sink.run_id,
                &sink.session_id,
                &sink.thread_id,
                sink.turn_id.as_deref(),
                sink.client_request_id.as_deref(),
                "opencode",
            )
            .unwrap();
        registry.record_prompt_write_intended(&sink.run_id).unwrap();
        let outbox = sink.run.runtime_events_outbox_dir.clone();
        let lock = crate::conversation_lock::ConversationLock::acquire(
            home.temp.path(),
            &sink.session_id,
            "opencode",
            None,
        )
        .unwrap();
        recover_turn(run_dir, sink, lock).await;
        let events: Vec<Value> = std::fs::read_dir(&outbox)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .filter_map(|raw| serde_json::from_str(&raw).ok())
            .collect();
        let term = events
            .iter()
            .find(|e| e["kind"] == "terminal_signal")
            .expect("expected terminal_signal in outbox");
        assert_eq!(term["payload"]["terminal_state"], "run_failed");
        assert_eq!(term["payload"]["terminal_reason"], "delivery_unknown");
        assert!(
            !term["payload"]["stderr_tail"]
                .as_str()
                .unwrap_or("")
                .contains("before the prompt was submitted"),
            "must not claim prompt was not submitted after prompt_submitted=true"
        );
    }
}
