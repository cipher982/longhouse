//! Session file parser for Claude Code, Codex, Antigravity, and legacy Gemini sessions.
//!
//! Extracts meaningful events (user messages, assistant text, tool calls,
//! tool results) plus compaction-adjacent metadata boundaries from session
//! files and converts them to a normalized format.
//!
//! Supported formats (dispatched by file extension):
//! - **Claude** (`.jsonl`): `{type: "user"|"assistant", message: {content: ...}}`
//! - **Codex** (`.jsonl`): `{type: "response_item", payload: {type: "message"|"function_call"|..., role: ..., content: [...]}}`
//! - **Antigravity** (`.jsonl`): `{step_index, source, type, created_at, content, tool_calls}`
//! - **Legacy Antigravity JSON** (`.json`): `{sessionId, messages: [{type: "user"|"gemini", content, toolCalls: [...]}]}`
//!
//! Gemini files are full JSON documents rewritten in-place (not JSONL appended),
//! so they are always parsed from offset 0. The backend deduplicates events by hash.

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::path::PathBuf;

use anyhow::{Context, Result};

pub use crate::pipeline::items::ItemFacts;
use crate::pipeline::items::{
    description_intent, phase_from_stop_reason, EndReason, Phase, PhaseSource, ToolOutcome,
    Visibility,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use uuid::Uuid;

use super::source::{FileSource, FileWitness, SourceBytes, SourceFormat, Witness};
use crate::codex_source::{parse_codex_subagent_source, parse_codex_subagent_source_str};
use crate::media_redaction::{redact_source_line_with_media, InlineImageRedaction};

/// Files above this size go through the byte-oriented `parse_large_file` (1 MB).
const LARGE_FILE_THRESHOLD: u64 = 1_048_576;
const EMPTY_TOOL_RESULT_PLACEHOLDER: &str = "[empty tool result]";

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
    System,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParsedEvent {
    pub uuid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_uuid: Option<String>,
    pub session_id: String,
    pub timestamp: DateTime<Utc>,
    pub role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_input_json: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_output_text: Option<String>,
    /// Cross-provider call/result linkage ID.
    /// - Claude tool_use call:   item.id  (e.g. "toolu_bdrk_01...")
    /// - Claude tool_result:     item.tool_use_id
    /// - Codex function_call:    payload.call_id
    /// - Codex function_output:  payload.call_id
    /// - Gemini tool_call:       tc.id
    /// - Antigravity tool_call:  synthetic step/name id when no provider id is available
    ///
    /// None for all non-tool events and where provider doesn't emit an ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    pub source_offset: u64,
    pub raw_type: String,
    /// Canonical item facts the parser asserts (phase, reasoning visibility,
    /// tool intent, turn end); empty for most rows.
    #[serde(skip_serializing_if = "ItemFacts::is_empty")]
    pub item: ItemFacts,
    /// Only the first event per source line carries raw_line (dedup).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_line: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ParsedSourceLine {
    pub source_offset: u64,
    /// Full source line bytes decoded as UTF-8, without trailing newline.
    pub raw_line: String,
}

#[derive(Debug, Clone, Serialize)]
#[allow(dead_code)] // Phase 2 media store/upload consumes this parser side channel.
pub struct ParsedMediaObject {
    pub source_offset: u64,
    pub sha256: String,
    pub mime_type: String,
    pub byte_size: usize,
    pub original_chars: usize,
    pub original_line_sha256: String,
    #[serde(skip_serializing)]
    pub bytes: Vec<u8>,
}

/// A provider-authored fact beside the transcript (turn duration, recap,
/// title). Emitted for lines the render surface does not show; never widens
/// `ParsedEvent`. `payload` is the provider's own fields, bounded per kind.
#[derive(Debug, Clone, Serialize)]
pub struct ParsedProviderFact {
    pub kind: String,
    pub at: DateTime<Utc>,
    pub source_offset: u64,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct SessionMetadata {
    pub session_id: String,
    pub provider_session_id: Option<String>,
    pub forked_from_session_id: Option<String>,
    pub lineage_kind: Option<String>,
    pub subagent_id: Option<String>,
    pub subagent_prompt_id: Option<String>,
    pub subagent_tool_use_id: Option<String>,
    /// How deep a worker sits below its root agent, when the provider says.
    /// Codex stamps it on every subagent spawn; without it a nested worker and
    /// a direct child are the same shape.
    pub subagent_depth: Option<u32>,
    /// The provider's own name for the worker (Codex calls it a nickname).
    /// Preferred over anything inferred from the prompt it was handed.
    pub subagent_name: Option<String>,
    /// Claude dynamic-workflow run id, derived from the
    /// `.../subagents/workflows/<run>/agent-*.jsonl` path segment.
    pub workflow_run_id: Option<String>,
    /// `attributionAgent` from workflow subagent assistant lines (e.g.
    /// "workflow-subagent"); identifies the agent kind within a run.
    pub attribution_agent: Option<String>,
    /// `attributionSkill` from workflow subagent assistant lines (e.g.
    /// "deep-research"); identifies the workflow/skill that spawned the run.
    pub attribution_skill: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub git_repo: Option<String>,
    pub project: Option<String>,
    pub environment: Option<String>,
    pub origin_kind: Option<String>,
    pub launch_actor: Option<String>,
    pub launch_surface: Option<String>,
    pub hatch_run_id: Option<String>,
    pub parent_longhouse_session_id: Option<String>,
    pub parent_thread_id: Option<String>,
    pub parent_provider_session_id: Option<String>,
    pub version: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    /// Provider-backed session activity when messages have no individual clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub is_sidechain: bool,
    /// True when a path binding exists that names *this* provider thread, so
    /// the managed session it points at genuinely owns this transcript. A
    /// binding a managed parent left on whatever file appeared next does not
    /// qualify. Set by the shipper after the binding is read, never by parsing.
    pub managed_binding_is_exact: bool,
}

impl SessionMetadata {
    /// A conversation someone forked, as opposed to a worker the model spawned.
    /// Codex marks both with a parent id; only the subagent is a sidechain.
    pub fn is_plain_fork(&self) -> bool {
        self.forked_from_session_id.is_some() && !self.is_sidechain
    }

    /// Whether this transcript belongs behind its parent rather than in the
    /// timeline. Provider subagents always do. A plain fork does only when no
    /// binding names this thread — that is, when Longhouse did not start it.
    pub fn is_hidden_child(&self) -> bool {
        self.is_sidechain || (self.is_plain_fork() && !self.managed_binding_is_exact)
    }

    /// Whether a managed session id supplied for this path may be trusted to
    /// name the session that owns this transcript.
    pub fn honors_managed_binding(&self) -> bool {
        !self.is_sidechain && (!self.is_plain_fork() || self.managed_binding_is_exact)
    }
}

pub struct ParseResult {
    pub events: Vec<ParsedEvent>,
    pub source_lines: Vec<ParsedSourceLine>,
    #[allow(dead_code)] // Phase 2 media store/upload consumes this parser side channel.
    pub media_objects: Vec<ParsedMediaObject>,
    /// Provider facts parsed from non-transcript lines (see `ParsedProviderFact`).
    pub provider_facts: Vec<ParsedProviderFact>,
    pub last_good_offset: u64,
    pub metadata: SessionMetadata,
    /// Number of records that appeared to contain parseable content.
    /// Used by the shipper to detect suspicious zero-event outcomes:
    /// if candidate_records > 0 but events is empty, something likely went wrong.
    pub candidate_records: usize,
    /// The clock the last clocked record in this parse carried, which the next
    /// parse of the same source starts from.
    pub last_clock: Option<DateTime<Utc>>,
}

// ---------------------------------------------------------------------------
// Raw deserialization types (minimal — only fields we need)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawOrigin {
    kind: Option<String>,
}

fn deserialize_release_version<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // Pi's numeric header version describes its file schema, not its CLI release.
    Ok(
        Option::<Value>::deserialize(deserializer)?.and_then(|value| match value {
            Value::String(version) => Some(version),
            _ => None,
        }),
    )
}

#[derive(Deserialize)]
struct RawLine {
    r#type: Option<String>,
    /// Cursor's current agent-transcript JSONL format uses a top-level role
    /// alongside the same `{message:{content:...}}` envelope as Claude.
    role: Option<String>,
    /// Antigravity transcript format.
    step_index: Option<u64>,
    source: Option<String>,
    created_at: Option<String>,
    timestamp: Option<String>,
    uuid: Option<String>,
    id: Option<String>,
    #[serde(rename = "parentSession")]
    parent_session: Option<String>,
    /// OMP/Pi `custom` and `custom_message` records: the extension-defined kind
    /// (`tool_execution_start`, `user_todo_edit`, `goal-mode-context`, ...).
    #[serde(rename = "customType")]
    custom_type: Option<String>,
    /// OMP/Pi `custom` and `mode_change` payloads. Raw so another provider's
    /// same-named field of a different shape never fails the line.
    data: Option<Box<RawValue>>,
    /// OMP `mode_change`: the session mode entered (`goal`, `plan`, `none`).
    mode: Option<Box<RawValue>>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    #[serde(rename = "parentId")]
    parent_id: Option<String>,
    /// Claude task notifications identify themselves outside the message body.
    // Keep this raw so an unrelated provider shape under `origin` cannot make
    // the whole line unparsable. The notification helper decodes only the
    // object form it owns.
    origin: Option<Box<RawValue>>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "agentId")]
    agent_id: Option<String>,
    #[serde(rename = "promptId")]
    prompt_id: Option<String>,
    cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
    #[serde(default, deserialize_with = "deserialize_release_version")]
    version: Option<String>,
    provider: Option<String>,
    #[serde(rename = "modelId", alias = "model")]
    model_id: Option<String>,
    #[serde(rename = "thinkingLevel")]
    thinking_level: Option<String>,
    label: Option<String>,
    name: Option<String>,
    title: Option<String>,
    reason: Option<String>,
    #[serde(rename = "tokensBefore")]
    tokens_before: Option<u64>,
    #[serde(rename = "isSidechain")]
    is_sidechain: Option<bool>,
    /// Claude user rows carry these flags for provider-authored metadata such
    /// as compaction summaries and local-command caveats.
    #[serde(rename = "isMeta")]
    is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
    /// Workflow subagent attribution (assistant lines): agent kind + skill.
    #[serde(rename = "attributionAgent")]
    attribution_agent: Option<String>,
    #[serde(rename = "attributionSkill")]
    attribution_skill: Option<String>,
    /// Claude assistant lines: the effort the request ran at.
    effort: Option<String>,
    /// Claude summary title/body line written during/after compaction.
    summary: Option<String>,
    /// Claude system-message subtype (e.g. compact_boundary).
    subtype: Option<String>,
    /// System-message content field.
    content: Option<Value>,
    /// Claude `queue-operation` action (`enqueue`, `popAll`, etc.).
    operation: Option<String>,
    /// Claude `system/turn_duration` count of active background subagents still running.
    #[serde(rename = "pendingBackgroundAgentCount")]
    pending_background_agent_count: Option<u64>,
    /// Claude `user` tool result structured metadata (contains agentId, status, etc.).
    #[serde(rename = "toolUseResult")]
    tool_use_result: Option<Box<RawValue>>,
    /// File-history snapshot payload.
    snapshot: Option<FileHistorySnapshot>,
    /// Claude attachment rows (hook output, queued commands, images).
    attachment: Option<Value>,
    /// Optional compaction metadata payloads on system boundary lines.
    #[serde(rename = "compactMetadata")]
    compact_metadata: Option<Box<RawValue>>,
    #[serde(rename = "microcompactMetadata")]
    microcompact_metadata: Option<Box<RawValue>>,
    /// Claude format: `{message: {content: ...}}`
    message: Option<RawMessage>,
    /// Codex format: `{payload: {type: ..., role: ..., content: [...]}}`
    payload: Option<CodexPayload>,
    /// Antigravity format: model response records can carry proposed tool calls.
    tool_calls: Option<Vec<AntigravityToolCall>>,
    /// Antigravity `PLANNER_RESPONSE`: the model's reasoning text, the model
    /// that answered and that call's token counts. Held as raw values: other
    /// providers' lines may carry a same-named field of another shape, and one
    /// of them must never fail the whole line.
    thinking: Option<Value>,
    input_tokens: Option<Value>,
    cache_read_tokens: Option<Value>,
    output_tokens: Option<Value>,
    /// Cursor transcript `turn_ended`: `success`, `error` or `aborted`.
    /// Raw, because Antigravity uses the same name for its step status.
    status: Option<Value>,
    /// Antigravity `SYSTEM/ERROR_MESSAGE`: `API error (attempt N): ...`.
    error: Option<Value>,
    /// Claude: the assistant line Claude Code writes in place of a reply when
    /// the API refused the request for good (credits, auth, model, ...). Its
    /// text is Claude's own sentence; `error` names the class (`billing_error`)
    /// and `apiErrorStatus` the HTTP status.
    #[serde(rename = "isApiErrorMessage")]
    is_api_error_message: Option<bool>,
    #[serde(rename = "apiErrorStatus")]
    api_error_status: Option<u64>,
}

#[derive(Deserialize)]
struct RawMessage {
    /// Kept as raw JSON — avoids building a full serde_json::Value DOM tree.
    /// Parsed on-demand in extraction functions via ContentItem.
    #[serde(default)]
    content: Box<RawValue>,
    /// pi carries the role inside the envelope: `{type:"message",
    /// message:{role, content}}`. Claude encodes it as the line type and Cursor
    /// puts it at the top level, so this is the third of three placements.
    role: Option<String>,
    provider: Option<String>,
    #[serde(rename = "modelId", alias = "model")]
    model_id: Option<String>,
    #[serde(rename = "stopReason", alias = "stop_reason")]
    stop_reason: Option<String>,
    #[serde(rename = "errorMessage")]
    error_message: Option<String>,
    timestamp: Option<Value>,
    summary: Option<String>,
    command: Option<String>,
    output: Option<String>,
    #[serde(rename = "toolCallId")]
    tool_call_id: Option<String>,
    #[serde(rename = "toolName")]
    tool_name: Option<String>,
    #[serde(rename = "isError")]
    is_error: Option<bool>,
    /// OMP toolResult structured details (e.g. `todo` phases snapshot).
    details: Option<Box<RawValue>>,
    /// Claude assistant lines: the provider's own model/usage accounting.
    /// Kept raw; each model response line with usage becomes one `step.usage` fact.
    usage: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct FileHistorySnapshot {
    timestamp: Option<String>,
}

// ---------------------------------------------------------------------------
// Codex-specific types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CodexGitInfo {
    branch: Option<String>,
    repository_url: Option<String>,
}

#[derive(Deserialize)]
struct CodexPayload {
    r#type: Option<String>,
    role: Option<String>,
    /// For message types: array of content items
    content: Option<Vec<CodexContentItem>>,
    /// session_meta: session UUID
    id: Option<String>,
    /// session_meta: parent provider session UUID for forked subagents
    forked_from_id: Option<String>,
    /// session_meta: Codex source object, including current subagent lineage.
    source: Option<Box<RawValue>>,
    /// session_meta: working directory
    cwd: Option<String>,
    /// session_meta: git info (branch + remote URL)
    git: Option<CodexGitInfo>,
    /// session_meta: CLI version
    cli_version: Option<String>,
    /// function_call: tool name
    name: Option<String>,
    /// function_call: JSON-encoded arguments (a string); tool_search_call: an
    /// object. A string-only field made every tool_search_call line fail to
    /// parse.
    /// Raw, not an untagged enum: serde cannot buffer a `RawValue` inside one.
    arguments: Option<Box<RawValue>>,
    /// web_search_call: provider-reported status. Kept raw, like `action` and
    /// `tools`: other payload types may carry same-named fields of another
    /// shape, and a typed field that fails to match drops the whole line.
    status: Option<Box<RawValue>>,
    /// web_search_call: what was searched (`{type, query, queries}`).
    action: Option<Box<RawValue>>,
    /// tool_search_output: the tools the search returned.
    tools: Option<Box<RawValue>>,
    /// custom_tool_call: arbitrary JSON input (often a plain command string).
    input: Option<Box<RawValue>>,
    /// function_call / function_call_output: call correlation ID
    call_id: Option<String>,
    /// event_msg: provider reason for lifecycle/control artifacts.
    reason: Option<String>,
    /// task_complete: the failure that ended the turn (`{message,
    /// codex_error_info}`), present when the model request failed for good.
    /// Raw: only its presence decides the turn end here.
    error: Option<Box<RawValue>>,
    /// compacted / event_msg: optional compaction notice string (kept raw so
    /// non-string payload.message fields on other event types never fail).
    message: Option<Box<RawValue>>,
    /// message (assistant): `commentary` or `final_answer`. Raw, like the other
    /// shared names, so another payload type's field never fails the line.
    phase: Option<Box<RawValue>>,
    /// reasoning: `[{type: summary_text, text}]` when the model shared a summary.
    summary: Option<Box<RawValue>>,
    /// reasoning: the withheld reasoning, encrypted.
    encrypted_content: Option<Box<RawValue>>,
    /// function_call_output: result. Codex emits a plain string for text tool
    /// results, but an array of content items for image-bearing results (e.g.
    /// `view_image` -> [{type: input_image, image_url: data:...}]). Accept both
    /// so image-only results do not fail the whole line's deserialization.
    output: Option<CodexFunctionOutput>,
}

/// Codex tool arguments as a JSON object: function_call sends them as a
/// JSON-encoded string, tool_search_call as the object itself. Anything that is
/// not an object is not shown as input.
fn codex_arguments_object(raw: &RawValue) -> Option<Box<RawValue>> {
    let text = raw.get().trim();
    if text.starts_with('{') {
        return RawValue::from_string(text.to_string()).ok();
    }
    let decoded: String = serde_json::from_str(text).ok()?;
    let decoded = decoded.trim();
    decoded
        .starts_with('{')
        .then(|| RawValue::from_string(decoded.to_string()).ok())
        .flatten()
}

/// Codex `function_call_output.output`: either opaque result text or an array of
/// content items. Image content (`image_url`) is intentionally ignored here --
/// inline image bytes are captured by source-line media redaction, not by this
/// struct, so we never pull megabyte base64 into the parse DOM.
#[derive(Deserialize)]
#[serde(untagged)]
enum CodexFunctionOutput {
    Text(String),
    Items(Vec<CodexContentItem>),
}

#[derive(Debug, Clone)]
struct ScannedCodexSessionMeta {
    session_id: String,
    forked_from_session_id: Option<String>,
    is_sidechain: bool,
}

#[derive(Debug, Clone)]
struct ScannedPiSessionHeader {
    session_id: String,
    cwd: Option<String>,
    timestamp: Option<String>,
    parent_session: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NativeFlavor {
    Pi,
    Omp,
}

#[derive(Debug, Default)]
#[allow(dead_code)]
struct CodexPayloadParentage {
    forked_from_session_id: Option<String>,
    is_sidechain: bool,
    /// Native spawn metadata stays separate. The session metadata projection
    /// intentionally has only one display-name slot, while the provider fact
    /// carries every field Codex supplied.
    subagent_depth: Option<u32>,
    subagent_name: Option<String>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
    agent_path: Option<String>,
}

#[derive(Deserialize)]
struct CodexContentItem {
    r#type: Option<String>,
    text: Option<String>,
}

// ---------------------------------------------------------------------------
// Antigravity-specific types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct AntigravityToolCall {
    name: Option<String>,
    args: Option<Box<RawValue>>,
}

// ---------------------------------------------------------------------------
// Gemini-specific types
// ---------------------------------------------------------------------------

/// Top-level Gemini session document.
#[derive(Deserialize)]
struct GeminiSession {
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    #[serde(rename = "startTime")]
    start_time: Option<String>,
    messages: Option<Vec<GeminiMessage>>,
}

/// A single message in a Gemini session.
#[derive(Deserialize)]
struct GeminiMessage {
    id: Option<String>,
    #[serde(rename = "messageId")]
    message_id: Option<serde_json::Value>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    timestamp: Option<String>,
    /// Common observed values: "user", "gemini", "info", "error"
    r#type: Option<String>,
    /// Content is normally a string but may be an object/array in newer Gemini
    /// CLI versions. Accept any JSON value and extract text defensively.
    content: Option<serde_json::Value>,
    /// Legacy Antigravity/Gemini `logs.json` calls this field `message`.
    message: Option<serde_json::Value>,
    #[serde(rename = "toolCalls")]
    tool_calls: Option<Vec<GeminiToolCall>>,
}

/// Extract a plain-text string from a Gemini content value.
/// Returns `None` (skip event) if no text can be extracted.
fn extract_gemini_text(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => {
            let t = s.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        serde_json::Value::Array(arr) => {
            // Try to concatenate "text" fields from a parts array
            let text = arr
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("");
            if text.trim().is_empty() {
                None
            } else {
                Some(text.trim().to_string())
            }
        }
        serde_json::Value::Object(obj) => {
            // Try common text field names
            obj.get("text")
                .or_else(|| obj.get("parts"))
                .and_then(extract_gemini_text)
        }
        _ => None,
    }
}

/// A tool call inside a Gemini message.
#[derive(Deserialize)]
struct GeminiToolCall {
    id: Option<String>,
    name: Option<String>,
    args: Option<serde_json::Value>,
    status: Option<String>,
    timestamp: Option<String>,
    result: Option<serde_json::Value>,
}

fn extract_gemini_tool_result_text(v: &serde_json::Value) -> Option<String> {
    fn value_to_text(v: &serde_json::Value) -> Option<String> {
        match v {
            serde_json::Value::String(s) => {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            serde_json::Value::Number(_) | serde_json::Value::Bool(_) => Some(v.to_string()),
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                serde_json::to_string(v).ok().and_then(|s| {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                })
            }
            _ => None,
        }
    }

    fn collect_result_parts(v: &serde_json::Value, parts: &mut Vec<String>) {
        match v {
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_result_parts(item, parts);
                }
            }
            serde_json::Value::Object(obj) => {
                // Gemini CLI result shape:
                // {"functionResponse":{"response":{"output":"..."} | {"error":"..."}}}
                if let Some(fr) = obj.get("functionResponse") {
                    if let Some(resp) = fr.get("response") {
                        if let Some(output) = resp.get("output").and_then(value_to_text) {
                            parts.push(output);
                        }
                        if let Some(error) = resp.get("error").and_then(value_to_text) {
                            parts.push(error);
                        }
                    }
                }

                // Generic fallback for less common shapes.
                if let Some(output) = obj.get("output").and_then(value_to_text) {
                    parts.push(output);
                }
                if let Some(error) = obj.get("error").and_then(value_to_text) {
                    parts.push(error);
                }
            }
            _ => {
                if let Some(text) = value_to_text(v) {
                    parts.push(text);
                }
            }
        }
    }

    let mut parts = Vec::new();
    collect_result_parts(v, &mut parts);

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

fn hex_value(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some((b - b'0') as u16),
        b'a'..=b'f' => Some((b - b'a' + 10) as u16),
        b'A'..=b'F' => Some((b - b'A' + 10) as u16),
        _ => None,
    }
}

fn parse_u_escape(bytes: &[u8], i: usize) -> Option<u16> {
    if i + 6 > bytes.len() || bytes[i] != b'\\' || bytes[i + 1] != b'u' {
        return None;
    }
    let mut v = 0u16;
    for j in 0..4 {
        v = (v << 4) | hex_value(bytes[i + 2 + j])?;
    }
    Some(v)
}

fn sanitize_invalid_surrogate_escapes(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut out: Vec<u8> = Vec::with_capacity(input.len());
    let mut changed = false;

    while i < bytes.len() {
        if let Some(code_unit) = parse_u_escape(bytes, i) {
            let is_high = (0xD800..=0xDBFF).contains(&code_unit);
            let is_low = (0xDC00..=0xDFFF).contains(&code_unit);

            if is_high {
                if let Some(next_code_unit) = parse_u_escape(bytes, i + 6) {
                    if (0xDC00..=0xDFFF).contains(&next_code_unit) {
                        out.extend_from_slice(&bytes[i..i + 12]);
                        i += 12;
                        continue;
                    }
                }
                out.extend_from_slice(br"\uFFFD");
                changed = true;
                i += 6;
                continue;
            }

            if is_low {
                out.extend_from_slice(br"\uFFFD");
                changed = true;
                i += 6;
                continue;
            }

            out.extend_from_slice(&bytes[i..i + 6]);
            i += 6;
            continue;
        }

        out.push(bytes[i]);
        i += 1;
    }

    if changed {
        String::from_utf8(out).ok()
    } else {
        None
    }
}

/// Targeted deserialization of a single content array item.
/// Only the fields we actually use are extracted; everything else is skipped.
#[derive(Deserialize)]
struct ContentItem {
    r#type: Option<String>,
    /// Text content (for "text" items)
    text: Option<String>,
    /// Thinking block text (Claude extended thinking)
    thinking: Option<String>,
    /// Cryptographic thinking signature (present even when thinking text is withheld)
    signature: Option<String>,
    /// Tool name (for "tool_use" items)
    name: Option<String>,
    /// Tool call ID (for "tool_use" items)
    id: Option<String>,
    /// Tool input — kept as raw JSON, never parsed into a Value tree.
    input: Option<Box<RawValue>>,
    /// Tool use ID (for "tool_result" items)
    tool_use_id: Option<String>,
    /// Tool result content — kept as raw JSON, parsed lazily for text extraction.
    #[serde(rename = "content")]
    result_content: Option<Box<RawValue>>,
    /// Error flag on tool_result items (true = tool call failed/rejected)
    is_error: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SubagentSidecarMeta {
    agent_type: Option<String>,
    description: Option<String>,
    model: Option<String>,
    picked_effort_model: Option<String>,
    is_fork: Option<bool>,
    is_built_in: Option<bool>,
    tool_use_id: Option<String>,
    spawn_depth: Option<u32>,
    parent_agent_id: Option<String>,
    finished: Option<bool>,
    request_shape: Option<String>,
    request_non_interactive: Option<bool>,
}

pub(crate) fn sanitize_subagent_meta_witness(raw: &str) -> Option<String> {
    let sidecar = serde_json::from_str::<SubagentSidecarMeta>(raw).ok()?;
    let mut map = serde_json::Map::new();
    if let Some(id) = non_empty_trimmed(sidecar.tool_use_id.as_deref()) {
        map.insert("toolUseId".to_string(), Value::from(bounded_text(id, 255)));
    }
    if let Some(agent_type) = non_empty_trimmed(sidecar.agent_type.as_deref()) {
        map.insert(
            "agentType".to_string(),
            Value::from(bounded_text(agent_type, 64)),
        );
    }
    if let Some(description) = non_empty_trimmed(sidecar.description.as_deref()) {
        map.insert(
            "description".to_string(),
            Value::from(bounded_text(description, 255)),
        );
    }
    if let Some(model) = non_empty_trimmed(sidecar.model.as_deref()) {
        map.insert("model".to_string(), Value::from(bounded_text(model, 128)));
    }
    if let Some(picked) = non_empty_trimmed(sidecar.picked_effort_model.as_deref()) {
        map.insert(
            "pickedEffortModel".to_string(),
            Value::from(bounded_text(picked, 128)),
        );
    }
    if let Some(is_fork) = sidecar.is_fork {
        map.insert("isFork".to_string(), Value::from(is_fork));
    }
    if let Some(is_built_in) = sidecar.is_built_in {
        map.insert("isBuiltIn".to_string(), Value::from(is_built_in));
    }
    if let Some(spawn_depth) = sidecar.spawn_depth {
        map.insert("spawnDepth".to_string(), Value::from(spawn_depth));
    }
    if let Some(parent_agent_id) = non_empty_trimmed(sidecar.parent_agent_id.as_deref()) {
        map.insert(
            "parentAgentId".to_string(),
            Value::from(bounded_text(parent_agent_id, 128)),
        );
    }
    if let Some(finished) = sidecar.finished {
        map.insert("finished".to_string(), Value::from(finished));
    }
    if let Some(request_shape) = non_empty_trimmed(sidecar.request_shape.as_deref()) {
        map.insert(
            "requestShape".to_string(),
            Value::from(bounded_text(request_shape, 64)),
        );
    }
    if let Some(request_non_interactive) = sidecar.request_non_interactive {
        map.insert(
            "requestNonInteractive".to_string(),
            Value::from(request_non_interactive),
        );
    }
    (!map.is_empty()).then(|| Value::Object(map).to_string())
}

#[derive(Debug, Clone, Default)]
struct ClaudeParseState {}

#[derive(Debug, Clone, Default)]
struct ParsedTaskNotification {
    task_id: Option<String>,
    tool_use_id: Option<String>,
    output_file: Option<String>,
    status: Option<String>,
    summary: Option<String>,
    result: Option<String>,
    duration_ms: Option<u64>,
    subagent_tokens: Option<u64>,
    tool_uses: Option<u64>,
    note: Option<String>,
    /// What a Monitor event said: the `<event>` body, newlines kept.
    event: Option<String>,
    /// True when the notice reports an interim pause (e.g. a subagent waiting
    /// on its own background work) rather than a terminal exit.
    interim: bool,
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

fn claude_subagent_id_from_label(label: &str) -> Option<String> {
    let path = Path::new(label);
    let in_subagents = path
        .components()
        .any(|component| component.as_os_str() == "subagents");
    if !in_subagents {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    let id = stem.strip_prefix("agent-")?;
    (!id.trim().is_empty()).then(|| id.trim().to_string())
}

fn build_claude_delegation_metadata_fact(
    meta_raw: &str,
    metadata: &mut SessionMetadata,
    label: &str,
    emit_offset: Option<u64>,
) -> Option<ParsedProviderFact> {
    let sidecar = serde_json::from_str::<SubagentSidecarMeta>(meta_raw).ok()?;
    if metadata.subagent_depth.is_none() {
        metadata.subagent_depth = sidecar.spawn_depth;
    }
    if metadata.subagent_name.is_none() {
        metadata.subagent_name = non_empty_trimmed(sidecar.description.as_deref())
            .or_else(|| non_empty_trimmed(sidecar.agent_type.as_deref()))
            .map(|text| bounded_text(text, 255));
    }
    if sidecar.spawn_depth.unwrap_or(0) >= 2 {
        if let Some(parent_agent_id) = non_empty_trimmed(sidecar.parent_agent_id.as_deref()) {
            if metadata.parent_provider_session_id.is_none() {
                metadata.parent_provider_session_id = Some(parent_agent_id.to_string());
            }
        }
    }
    let source_offset = emit_offset?;
    if !metadata.is_sidechain {
        return None;
    }
    let child_agent_id = non_empty_trimmed(metadata.subagent_id.as_deref())
        .map(str::to_string)
        .or_else(|| claude_subagent_id_from_label(label))?;

    let mut sidecar_meta = serde_json::Map::new();
    if let Some(agent_type) = non_empty_trimmed(sidecar.agent_type.as_deref()) {
        sidecar_meta.insert(
            "agent_type".to_string(),
            Value::from(bounded_text(agent_type, 64)),
        );
    }
    if let Some(description) = non_empty_trimmed(sidecar.description.as_deref()) {
        sidecar_meta.insert(
            "description".to_string(),
            Value::from(bounded_text(description, 255)),
        );
    }
    if let Some(model) = non_empty_trimmed(sidecar.picked_effort_model.as_deref())
        .or_else(|| non_empty_trimmed(sidecar.model.as_deref()))
    {
        sidecar_meta.insert("model".to_string(), Value::from(bounded_text(model, 128)));
    }
    if let Some(picked) = non_empty_trimmed(sidecar.picked_effort_model.as_deref()) {
        sidecar_meta.insert(
            "picked_effort_model".to_string(),
            Value::from(bounded_text(picked, 128)),
        );
    }
    if let Some(is_fork) = sidecar.is_fork {
        sidecar_meta.insert("is_fork".to_string(), Value::from(is_fork));
    }
    if let Some(is_built_in) = sidecar.is_built_in {
        sidecar_meta.insert("is_built_in".to_string(), Value::from(is_built_in));
    }
    if let Some(parent_agent_id) = non_empty_trimmed(sidecar.parent_agent_id.as_deref()) {
        sidecar_meta.insert(
            "parent_agent_id".to_string(),
            Value::from(bounded_text(parent_agent_id, 128)),
        );
    }
    if let Some(spawn_depth) = sidecar.spawn_depth {
        sidecar_meta.insert("spawn_depth".to_string(), Value::from(spawn_depth));
    }
    if let Some(finished) = sidecar.finished {
        sidecar_meta.insert("finished".to_string(), Value::from(finished));
    }
    if let Some(tool_use_id) = non_empty_trimmed(metadata.subagent_tool_use_id.as_deref())
        .or_else(|| non_empty_trimmed(sidecar.tool_use_id.as_deref()))
    {
        sidecar_meta.insert(
            "tool_use_id".to_string(),
            Value::from(bounded_text(tool_use_id, 255)),
        );
    }
    if let Some(request_shape) = non_empty_trimmed(sidecar.request_shape.as_deref()) {
        sidecar_meta.insert(
            "request_shape".to_string(),
            Value::from(bounded_text(request_shape, 64)),
        );
    }
    if let Some(request_non_interactive) = sidecar.request_non_interactive {
        sidecar_meta.insert(
            "request_non_interactive".to_string(),
            Value::from(request_non_interactive),
        );
    }

    let mut payload = serde_json::Map::new();
    payload.insert(
        "provider_session_id".to_string(),
        Value::from(child_agent_id),
    );
    if let Some(parent_provider_session_id) = metadata
        .parent_provider_session_id
        .as_deref()
        .or(metadata.forked_from_session_id.as_deref())
        .and_then(|value| non_empty_trimmed(Some(value)))
    {
        payload.insert(
            "parent_provider_session_id".to_string(),
            Value::from(parent_provider_session_id),
        );
    }
    payload.insert("metadata".to_string(), Value::Object(sidecar_meta));
    let at = metadata.started_at.unwrap_or_else(carried_clock);
    Some(ParsedProviderFact {
        kind: "delegation.metadata".to_string(),
        at,
        source_offset,
        payload: Value::Object(payload),
    })
}

/// An Antigravity conversation its parent recorded spawning is a worker: it
/// belongs behind the parent, under its own native id, with the parent named
/// natively so the host can bind it on its first commit whichever side ships
/// first. The tool call that spawned it still comes from the parent's
/// `delegation.spawn` facts.
///
/// `delegation.metadata` goes out with every batch, not only the first: an
/// `invoke_subagent` child's sidecar stays `ALIVE` after it answers, so the
/// only statement that it finished is a later batch ending in its answer. The
/// host reads these facts oldest first, so the newest batch speaks.
fn apply_antigravity_child(
    result: &mut ParseResult,
    child: &crate::antigravity_subagents::AntigravityChild,
) {
    let child_id = result.metadata.session_id.clone();
    let parent_id = child.parent_conversation_id.trim();
    if child_id.is_empty() || parent_id.is_empty() || parent_id == child_id {
        return;
    }
    let metadata = &mut result.metadata;
    metadata.is_sidechain = true;
    metadata.subagent_id.get_or_insert_with(|| child_id.clone());
    metadata
        .provider_session_id
        .get_or_insert_with(|| child_id.clone());
    metadata
        .parent_provider_session_id
        .get_or_insert_with(|| parent_id.to_string());
    if metadata.subagent_name.is_none() {
        metadata.subagent_name = child.role.clone();
    }

    let (Some(first), Some(last)) = (
        result.source_lines.first().map(|line| line.source_offset),
        result.events.iter().max_by_key(|event| event.source_offset),
    ) else {
        return;
    };
    // The batch ends in the child's answer: a planner step that called no
    // tool. A batch ending in a call, a result or a swarm wait is work still
    // under way, as far as this batch can say. The answer's record also yields
    // its turn end, so look at every event of that last record.
    let answered = result
        .events
        .iter()
        .filter(|event| event.source_offset == last.source_offset)
        .any(|event| {
            event.role == Role::Assistant
                && event.tool_call_id.is_none()
                && event.item.phase == Some(Phase::Final)
        });
    let mut fields = serde_json::Map::new();
    if let Some(agent_type) = child.agent_type() {
        fields.insert("agent_type".to_string(), Value::from(agent_type));
    }
    if let Some(role) = child.role.as_deref() {
        fields.insert("description".to_string(), Value::from(role));
    }
    fields.insert(
        "finished".to_string(),
        Value::from(child.killed() || answered),
    );
    let at = last.timestamp;
    push_bounded_provider_fact(
        &mut result.provider_facts,
        "delegation.metadata",
        at,
        first,
        json!({
            "provider_session_id": child_id,
            "parent_provider_session_id": parent_id,
            "metadata": Value::Object(fields),
        }),
    );
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Parse a session file starting from a byte offset.
///
/// Dispatches to the appropriate parser based on file extension:
/// - `.json` → Gemini full-document parser (offset is ignored; always parses from 0)
/// - `.jsonl` (or any other) → JSONL line-by-line parser (Claude/Codex)
///
/// Returns events, the last good byte offset (excluding partial lines),
/// and session metadata.
pub fn parse_session_file(path: &Path, offset: u64) -> Result<ParseResult> {
    parse_session_file_with_provider(path, offset, None)
}

/// Parse a source with an explicit provider authority. OMP must take this path
/// so records that resemble Pi's native JSONL still receive OMP identity and
/// taxonomy rather than silently becoming Pi events.
pub fn parse_session_file_with_provider(
    path: &Path,
    offset: u64,
    provider: Option<&str>,
) -> Result<ParseResult> {
    parse_session_file_bounded(path, offset, None, provider)
}

/// Parse at most the bytes up to `end_limit` (exclusive), when given.
///
/// The shipper captures a bounded raw batch and then needs the rendered events
/// for exactly that range. Parsing the whole remaining file instead made the two
/// reads independent — unbounded work, and a rewrite between them could publish
/// raw bytes from one version with events from another. Bounding the parse to
/// the captured range means both halves describe the same bytes.
pub fn parse_session_file_bounded(
    path: &Path,
    offset: u64,
    end_limit: Option<u64>,
    provider: Option<&str>,
) -> Result<ParseResult> {
    parse_source(
        &FileSource::new(path),
        &FileWitness::new(path),
        offset,
        end_limit,
        provider,
    )
}

/// Parse a transcript from its bytes and an explicit witness for everything
/// outside them. `parse_session_file_bounded` is this with the laptop's file
/// and disk; a host passes stored raw records and what was shipped beside them.
pub fn parse_source(
    source: &dyn SourceBytes,
    witness: &dyn Witness,
    offset: u64,
    end_limit: Option<u64>,
    provider: Option<&str>,
) -> Result<ParseResult> {
    let _clock = FallbackClock::set(witness.fallback_time());
    let mut result = parse_source_clocked(source, witness, offset, end_limit, provider)?;
    for event in &mut result.events {
        if event.role == Role::User {
            if let Some(stripped) = event
                .content_text
                .as_deref()
                .and_then(strip_longhouse_continuation_wrapper)
            {
                event.content_text = Some(stripped.to_string());
            }
        }
    }
    result.last_clock = LAST_CLOCK.with(|cell| cell.get());
    Ok(result)
}

pub(crate) fn strip_longhouse_continuation_wrapper(text: &str) -> Option<&str> {
    const CTX_OPEN: &str = "<longhouse_continuation_context>";
    const CTX_CLOSE: &str = "</longhouse_continuation_context>";
    const MSG_OPEN: &str = "<longhouse_user_message>";
    const MSG_CLOSE: &str = "</longhouse_user_message>";

    let trimmed = text.trim();
    if !trimmed.starts_with(CTX_OPEN) {
        return None;
    }
    // Use the LAST `<longhouse_user_message>` delimiter that immediately follows
    // a closing `</longhouse_continuation_context>` tag so quoted tags inside
    // the brief cannot hijack unwrapping.
    let mut search_end = trimmed.len();
    let msg_open_idx = loop {
        let candidate = trimmed[..search_end].rfind(MSG_OPEN)?;
        let before = trimmed[..candidate].trim_end();
        if before.ends_with(CTX_CLOSE) {
            break candidate;
        }
        if candidate == 0 {
            return None;
        }
        search_end = candidate;
    };
    let after_open = &trimmed[msg_open_idx + MSG_OPEN.len()..];
    let body = after_open.strip_prefix('\n').unwrap_or(after_open);
    let body = body.trim_end().strip_suffix(MSG_CLOSE)?;
    let body = body.strip_suffix('\n').unwrap_or(body);
    Some(body)
}

fn parse_source_clocked(
    source: &dyn SourceBytes,
    witness: &dyn Witness,
    offset: u64,
    end_limit: Option<u64>,
    provider: Option<&str>,
) -> Result<ParseResult> {
    let identity = source.identity();
    let native_flavor = match provider.map(|value| value.to_ascii_lowercase()).as_deref() {
        Some("omp") => Some(NativeFlavor::Omp),
        Some("pi") => Some(NativeFlavor::Pi),
        _ => None,
    };
    if native_flavor == Some(NativeFlavor::Omp) {
        // Do not let an incomplete OMP file acquire a filename-derived
        // Longhouse identity. The shipper repeats this fence before enqueueing.
        source.omp_header()?;
    }
    let is_gemini = identity.format == SourceFormat::JsonDocument;

    // The location's session id (Antigravity brain id, UUID stem, or a UUID
    // derived from the full path) unless OMP's header names one.
    let mut session_id = if native_flavor == Some(NativeFlavor::Omp) {
        crate::pipeline::omp_header::deterministic_session_id(&source.omp_header()?.native_id)
    } else {
        identity.location_session_id.clone()
    };

    // Incremental parses can start after the initial session_meta line.
    // Recover canonical Codex session ID (and fork lineage) from the header
    // so replays do not fall back to filename-derived UUIDs.
    let scanned_session_meta = if offset > 0 {
        scan_codex_session_meta(source)
    } else {
        None
    };
    let scanned_pi_header = match native_flavor {
        Some(NativeFlavor::Omp) => scan_omp_session_header(source),
        _ => scan_pi_session_header(source),
    };
    if let Some(scanned) = scanned_pi_header.as_ref() {
        if native_flavor == Some(NativeFlavor::Omp) {
            session_id = crate::pipeline::omp_header::deterministic_session_id(&scanned.session_id);
        } else if Uuid::parse_str(&scanned.session_id).is_ok() {
            session_id = scanned.session_id.clone();
        }
    } else if let Some(scanned) = scanned_session_meta.as_ref() {
        session_id = scanned.session_id.clone();
    }

    // Gemini: full JSON document, always parse from 0 (file is rewritten in place)
    if is_gemini {
        return parse_gemini_json(source, &session_id);
    }

    let file_size = source.len()?;

    let bytes_to_read = file_size.saturating_sub(offset);

    if bytes_to_read == 0 {
        return Ok(ParseResult {
            events: Vec::new(),
            source_lines: Vec::new(),
            media_objects: Vec::new(),
            provider_facts: Vec::new(),
            last_good_offset: offset,
            candidate_records: 0,
            last_clock: None,
            metadata: SessionMetadata {
                session_id,
                forked_from_session_id: scanned_session_meta
                    .as_ref()
                    .and_then(|item| item.forked_from_session_id.clone()),
                is_sidechain: scanned_session_meta
                    .as_ref()
                    .map(|item| item.is_sidechain)
                    .unwrap_or(false),
                ..Default::default()
            },
        });
    }

    let cursor_timestamps = witness.cursor_transcript_timestamps();
    let cursor_order_anchor = cursor_timestamps.map(|(started_at, _)| started_at);
    // JSONL: stream a large span, buffer a small one. The span is the bytes
    // this parse covers, not the whole file, so a laptop reading a file that
    // has since grown and a host holding only the shipped bytes choose alike.
    let span = end_limit
        .unwrap_or(file_size)
        .min(file_size)
        .saturating_sub(offset);
    let mut result = if span > LARGE_FILE_THRESHOLD {
        parse_large_file(
            source,
            witness,
            offset,
            end_limit,
            &session_id,
            cursor_order_anchor,
            native_flavor,
        )?
    } else {
        parse_buffered(
            source,
            witness,
            offset,
            end_limit,
            &session_id,
            cursor_order_anchor,
            native_flavor,
        )?
    };
    if let Some((started_at, last_activity_at)) = cursor_timestamps {
        result.metadata.started_at = Some(
            result
                .metadata
                .started_at
                .map_or(started_at, |value| value.min(started_at)),
        );
        result.metadata.last_activity_at = Some(last_activity_at);
    }

    if let Some(scanned) = scanned_session_meta.as_ref() {
        result.metadata.session_id = scanned.session_id.clone();
        if result.metadata.forked_from_session_id.is_none() {
            result.metadata.forked_from_session_id = scanned.forked_from_session_id.clone();
        }
        if scanned.is_sidechain {
            result.metadata.is_sidechain = true;
        }
    }

    if let Some(scanned) = scanned_pi_header.as_ref() {
        if result.metadata.provider_session_id.is_none() {
            result.metadata.provider_session_id = Some(scanned.session_id.clone());
        }
        if result.metadata.cwd.is_none() {
            result.metadata.cwd = scanned.cwd.clone();
        }
        if result.metadata.started_at.is_none() {
            result.metadata.started_at = scanned.timestamp.as_deref().and_then(parse_timestamp);
        }
        if result.metadata.parent_provider_session_id.is_none()
            && native_flavor == Some(NativeFlavor::Omp)
        {
            result.metadata.parent_provider_session_id = scanned.parent_session.clone();
            if result.metadata.parent_provider_session_id.is_some() {
                // Native OMP `parentSession` is the provider's authoritative
                // child marker. Preserve the raw value for host-side path
                // resolution and keep the child off the root timeline.
                result.metadata.is_sidechain = true;
            }
        }
        if native_flavor != Some(NativeFlavor::Omp) && Uuid::parse_str(&scanned.session_id).is_ok()
        {
            result.metadata.session_id = scanned.session_id.clone();
        }
    }

    // Workflow run id comes from the on-disk path, not the line contents.
    if result.metadata.workflow_run_id.is_none() {
        result.metadata.workflow_run_id = identity.workflow_run_id.clone();
    }

    // A Task/Agent subagent names its own spawning tool call in a sidecar
    // beside the transcript. Nothing inside the transcript carries it, so
    // without this read the child can never be bound to the row that spawned
    // it. Workflow children have no sidecar; their binding runs through the
    // run id and the parent's tool result instead.
    if result.metadata.subagent_tool_use_id.is_none() {
        result.metadata.subagent_tool_use_id = witness
            .subagent_meta()
            .as_deref()
            .and_then(subagent_tool_use_id_from_meta);
    }
    if result.metadata.is_sidechain && result.metadata.subagent_id.is_none() {
        result.metadata.subagent_id = claude_subagent_id_from_label(&source.identity().label);
    }
    if let Some(meta_raw) = witness.subagent_meta() {
        let emit_offset = (offset == 0)
            .then(|| result.source_lines.first().map(|line| line.source_offset))
            .flatten();
        if let Some(mut fact) = build_claude_delegation_metadata_fact(
            &meta_raw,
            &mut result.metadata,
            &source.identity().label,
            emit_offset,
        ) {
            if let Some(first_event) = result.events.first() {
                fact.at = first_event.timestamp;
            }
            result.provider_facts.insert(0, fact);
        }
    }

    if let Some(child) = witness.antigravity_child() {
        apply_antigravity_child(&mut result, &child);
    }

    let canonical_session_id = result.metadata.session_id.clone();
    if result
        .events
        .iter()
        .any(|event| event.session_id != canonical_session_id)
    {
        for event in &mut result.events {
            event.session_id = canonical_session_id.clone();
        }
    }

    Ok(result)
}

thread_local! {
    static FALLBACK_TIME: std::cell::Cell<Option<DateTime<Utc>>> = const { std::cell::Cell::new(None) };
    static LAST_CLOCK: std::cell::Cell<Option<DateTime<Utc>>> = const { std::cell::Cell::new(None) };
}

/// The time given to a record that carries no clock of its own: the last
/// clock an earlier record in this parse carried, else the witness's
/// fallback (the source epoch's opening time). Both are fixed by the bytes
/// and the witness, so a rebuild reproduces them; the wall clock at parse
/// time, used before, did not, and sorted such a record away from its
/// neighbours.
fn carried_clock() -> DateTime<Utc> {
    LAST_CLOCK
        .with(|cell| cell.get())
        .or_else(|| FALLBACK_TIME.with(|cell| cell.get()))
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// A record's own clock, remembered for the clockless records after it.
fn observed_clock(time: DateTime<Utc>) -> DateTime<Utc> {
    LAST_CLOCK.with(|cell| cell.set(Some(time)));
    time
}

/// Scopes the fallback and the carried clock to one parse.
struct FallbackClock(Option<DateTime<Utc>>, Option<DateTime<Utc>>);

impl FallbackClock {
    fn set(time: DateTime<Utc>) -> Self {
        Self(
            FALLBACK_TIME.with(|cell| cell.replace(Some(time))),
            LAST_CLOCK.with(|cell| cell.replace(None)),
        )
    }
}

impl Drop for FallbackClock {
    fn drop(&mut self) {
        FALLBACK_TIME.with(|cell| cell.set(self.0));
        LAST_CLOCK.with(|cell| cell.set(self.1));
    }
}

/// Read `toolUseId` from the `agent-<id>.meta.json` sidecar Claude writes beside
/// a Task/Agent subagent transcript.
///
/// Fail-closed: a missing, unreadable, oversized, or malformed sidecar yields
/// no binding, and the child renders as an unattached subagent rather than
/// being attached to a guess.
pub(crate) fn subagent_tool_use_id_from_meta(raw: &str) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_str(raw).ok()?;
    let tool_use_id = parsed.get("toolUseId")?.as_str()?.trim();
    (!tool_use_id.is_empty()).then(|| tool_use_id.to_string())
}

/// Extract the dynamic-workflow run id from a Claude workflow subagent path:
/// `.../subagents/workflows/<run>/agent-*.jsonl` -> `<run>`.
pub(crate) fn workflow_run_id_from_path(path: &Path) -> Option<String> {
    let components: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    for window in components.windows(3) {
        if window[0] == "subagents" && window[1] == "workflows" && !window[2].is_empty() {
            return Some(window[2].to_string());
        }
    }
    None
}

/// Seed the antigravity pending-call queue at an incremental resume `offset`.
///
/// Antigravity tool results inherit their call id from the planner that proposed
/// them, and a planner's results land one record at a time while the session is
/// live, so a flush boundary can fall after any of them. Walk back from `offset`
/// to the last `PLANNER_RESPONSE` that carried tool calls and replay the records
/// from there to `offset` through the same extractor the forward parse uses. The
/// queue then holds exactly the calls whose results have not appeared, and
/// `next_result_step` sits after the last result seen. Scan windows double from
/// 256 KiB up to `SEED_MAX_WINDOW_BYTES` (results can be tens of KiB each); a
/// planner beyond that, or any read or parse failure, yields an empty queue
/// (fail closed). Non-antigravity files cost one 256 KiB read at most.
fn seed_antigravity_pending(source: &dyn SourceBytes, offset: u64) -> AntigravityPending {
    const SEED_MIN_WINDOW_BYTES: u64 = 256 * 1024;
    const SEED_MAX_WINDOW_BYTES: u64 = 8 * 1024 * 1024;
    if offset == 0 {
        return AntigravityPending::default();
    }
    let mut window_size = SEED_MIN_WINDOW_BYTES;
    loop {
        let window = window_size.min(offset);
        let start = offset - window;
        let buf = match source.read_range(start, offset) {
            Ok(buf) if buf.len() as u64 == window => buf,
            _ => return AntigravityPending::default(),
        };
        // Drop a possibly-partial leading line when we started mid-file.
        let complete: &[u8] = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => &buf[nl + 1..],
                None => &[],
            }
        } else {
            &buf[..]
        };
        let mut records: Vec<RawLine> = Vec::new();
        for line in complete.split(|&b| b == b'\n') {
            let line = trim_bytes(line);
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<RawLine>(line) {
                Ok(obj) => records.push(obj),
                Err(_) => return AntigravityPending::default(),
            }
        }
        match records.last() {
            Some(last) if is_antigravity_line(last) => {}
            _ => return AntigravityPending::default(),
        }
        let planner = records.iter().rposition(|obj| {
            is_antigravity_line(obj) && obj.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
        });
        if let Some(planner) = planner {
            let mut pending = AntigravityPending::default();
            let (mut events, mut facts) = (Vec::new(), Vec::new());
            for obj in &records[planner..] {
                if !is_antigravity_line(obj) {
                    return AntigravityPending::default();
                }
                extract_antigravity_events(obj, "", 0, "", &mut events, &mut facts, &mut pending);
                events.clear();
                facts.clear();
            }
            return pending;
        }
        if start == 0 || window_size >= SEED_MAX_WINDOW_BYTES {
            return AntigravityPending::default();
        }
        window_size *= 2;
    }
}

pub(crate) fn antigravity_session_id_from_path(path: &Path) -> Option<String> {
    let components: Vec<&str> = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    for window in components.windows(2) {
        if window[0] == "brain" && Uuid::parse_str(window[1]).is_ok() {
            return Some(window[1].to_string());
        }
    }
    None
}
pub(crate) fn cursor_session_id_from_path(path: &Path) -> Option<String> {
    if !path
        .components()
        .any(|part| part.as_os_str() == "agent-transcripts")
    {
        return None;
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| Uuid::parse_str(stem).ok())
        .map(|uuid| uuid.to_string())
}

/// Scan the start of a JSONL file for Codex `session_meta` identity fields.
///
/// This is intentionally bounded to avoid large-file overhead on every parse.
fn scan_codex_session_meta(source: &dyn SourceBytes) -> Option<ScannedCodexSessionMeta> {
    const SESSION_META_SCAN_LIMIT_BYTES: usize = 256 * 1024;

    let mut reader = BufReader::with_capacity(16 * 1024, source.reader(0, u64::MAX).ok()?);
    let mut line = String::new();
    let mut bytes_scanned = 0usize;

    while bytes_scanned < SESSION_META_SCAN_LIMIT_BYTES {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            break;
        }
        bytes_scanned += n;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let obj: RawLine = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => continue,
        };

        if obj.r#type.as_deref() != Some("session_meta") {
            continue;
        }

        let payload = obj.payload.as_ref()?;
        let id = payload.id.as_ref()?;
        if Uuid::parse_str(id).is_ok() {
            let parentage = codex_payload_parentage(payload);
            return Some(ScannedCodexSessionMeta {
                session_id: id.clone(),
                forked_from_session_id: parentage.forked_from_session_id,
                is_sidechain: parentage.is_sidechain,
            });
        }
    }

    None
}

/// Recover Pi's canonical session identity and header metadata when an
/// incremental batch starts after the header. The header is authoritative;
/// filenames are only a fallback for malformed or non-Pi JSONL.
fn scan_pi_session_header(source: &dyn SourceBytes) -> Option<ScannedPiSessionHeader> {
    const PI_HEADER_SCAN_LIMIT_BYTES: usize = 256 * 1024;
    let mut reader = BufReader::with_capacity(
        1024,
        source.reader(0, PI_HEADER_SCAN_LIMIT_BYTES as u64).ok()?,
    );
    let mut line = String::new();
    let mut bytes_scanned = 0usize;

    while bytes_scanned < PI_HEADER_SCAN_LIMIT_BYTES {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        bytes_scanned = bytes_scanned.saturating_add(n);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(trimmed).ok()?;
        if value.get("type").and_then(Value::as_str) != Some("session") {
            return None;
        }
        let session_id = value.get("id").and_then(Value::as_str)?.trim();
        if session_id.is_empty() {
            return None;
        }
        return Some(ScannedPiSessionHeader {
            session_id: session_id.to_string(),
            cwd: value.get("cwd").and_then(Value::as_str).map(str::to_string),
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string),
            parent_session: None,
        });
    }
    None
}

fn scan_omp_session_header(source: &dyn SourceBytes) -> Option<ScannedPiSessionHeader> {
    let header = source.omp_header().ok()?;
    Some(ScannedPiSessionHeader {
        session_id: header.native_id,
        cwd: Some(header.cwd),
        timestamp: header.timestamp,
        parent_session: header.parent_session,
    })
}

fn codex_payload_parentage(payload: &CodexPayload) -> CodexPayloadParentage {
    let forked_from_session_id = payload
        .forked_from_id
        .as_ref()
        .filter(|candidate| Uuid::parse_str(candidate).is_ok())
        .cloned();

    // Codex stamps `forked_from_id` on both a provider subagent and an ordinary
    // fork, and only the subagent carries `source.subAgent`. Reading
    // `forked_from_id` first therefore classified every fork as a hidden
    // sidechain — which is right for a worker the model spawned and wrong for a
    // conversation someone deliberately branched. The source is the
    // discriminator, so it has to be consulted first.
    if let Some(source) = payload
        .source
        .as_ref()
        .and_then(|source| parse_codex_subagent_source_str(source.get()))
    {
        return CodexPayloadParentage {
            forked_from_session_id: source
                .parent_thread_id
                .clone()
                .filter(|candidate| Uuid::parse_str(candidate).is_ok())
                .or(forked_from_session_id),
            is_sidechain: true,
            subagent_depth: source.depth,
            subagent_name: source.agent_nickname.clone().or(source.agent_role.clone()),
            agent_nickname: source.agent_nickname,
            agent_role: source.agent_role,
            agent_path: source.agent_path,
        };
    }

    // A plain fork keeps its parent pointer and is not a sidechain. Whether it
    // is *visible* is decided later, by whether a binding names this thread:
    // Longhouse-initiated forks are sessions of their own, and a fork taken by
    // hand outside Longhouse stays hidden as it does today.
    CodexPayloadParentage {
        forked_from_session_id,
        is_sidechain: false,
        subagent_depth: None,
        subagent_name: None,
        agent_nickname: None,
        agent_role: None,
        agent_path: None,
    }
}

// ---------------------------------------------------------------------------
// Gemini JSON parser
// ---------------------------------------------------------------------------

/// Parse a Gemini session file (full JSON document, not JSONL).
///
/// Gemini stores one session per `.json` file inside
/// `~/.gemini/tmp/<projectHash>/chats/session-<timestamp>-<id>.json`.
/// The file is a single JSON object with a `messages` array — it is
/// rewritten in its entirety on every update (not appended).  We
/// therefore always parse from offset 0 and return `file_size` as
/// `last_good_offset`.  The ingest backend deduplicates events by hash,
/// so re-shipping an unchanged session is harmless.
fn parsed_media_objects(
    source_offset: u64,
    original_line_sha256: &str,
    media: Vec<InlineImageRedaction>,
) -> Vec<ParsedMediaObject> {
    media
        .into_iter()
        .map(|item| ParsedMediaObject {
            source_offset,
            sha256: item.sha256,
            mime_type: item.mime_type,
            byte_size: item.byte_size,
            original_chars: item.original_chars,
            original_line_sha256: original_line_sha256.to_string(),
            bytes: item.bytes,
        })
        .collect()
}

fn capture_text_source_lines(content: &str) -> (Vec<ParsedSourceLine>, Vec<ParsedMediaObject>) {
    if content.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut source_lines = Vec::new();
    let mut media_objects = Vec::new();
    let mut offset = 0u64;
    for chunk in content.split_inclusive('\n') {
        let trimmed = chunk.strip_suffix('\n').unwrap_or(chunk);
        let raw_line = trimmed.strip_suffix('\r').unwrap_or(trimmed);
        let redacted = redact_source_line_with_media(raw_line, None);
        media_objects.extend(parsed_media_objects(
            offset,
            &redacted.original_line_sha256,
            redacted.media,
        ));
        source_lines.push(ParsedSourceLine {
            source_offset: offset,
            raw_line: redacted.raw_line,
        });
        offset += chunk.len() as u64;
    }
    (source_lines, media_objects)
}

fn empty_gemini_result(session_id: &str, file_size: u64) -> ParseResult {
    ParseResult {
        events: Vec::new(),
        source_lines: Vec::new(),
        media_objects: Vec::new(),
        provider_facts: Vec::new(),
        last_good_offset: file_size,
        candidate_records: 0,
        last_clock: None,
        metadata: SessionMetadata {
            session_id: session_id.to_string(),
            ..Default::default()
        },
    }
}

fn parse_gemini_json(source: &dyn SourceBytes, session_id: &str) -> Result<ParseResult> {
    let label = source.identity().label.as_str();
    // A document too large to ship arrives as its stand-in: a skipped-record
    // notice, then whitespace. Read only the notice, never the whole stand-in.
    let notice_prefix = format!("{{\"type\":\"{}\"", crate::raw_records::SKIPPED_RECORD_TYPE);
    let head = source.read_range(0, notice_prefix.len() as u64)?;
    if head == notice_prefix.as_bytes() {
        let first_line = source.read_range(0, crate::raw_records::SKIPPED_FILL_LINE_BYTES)?;
        let notice_end = first_line
            .iter()
            .position(|byte| *byte == b'\n')
            .unwrap_or(first_line.len());
        let notice = String::from_utf8_lossy(&first_line[..notice_end]);
        let mut result = empty_gemini_result(session_id, source.len()?);
        result.candidate_records = 1;
        result
            .events
            .push(skipped_record_event(session_id, 0, notice.trim_end()));
        return Ok(result);
    }
    let content = source
        .read_to_string()
        .with_context(|| format!("Failed to read {label}"))?;
    let file_size = content.len() as u64;
    let (source_lines, media_objects) = capture_text_source_lines(&content);

    let document: serde_json::Value = match serde_json::from_str(&content) {
        Ok(value) => value,
        Err(primary_error) => {
            if let Some(sanitized) = sanitize_invalid_surrogate_escapes(&content) {
                match serde_json::from_str(&sanitized) {
                    Ok(value) => {
                        tracing::debug!(
                            path = %label,
                            error = %primary_error,
                            "Recovered Gemini JSON after surrogate-escape repair"
                        );
                        value
                    }
                    Err(repaired_error) => {
                        tracing::debug!(
                            path = %label,
                            error = %primary_error,
                            repaired_error = %repaired_error,
                            "Failed to parse Gemini JSON (including repaired payload)"
                        );
                        return Ok(empty_gemini_result(session_id, file_size));
                    }
                }
            } else {
                tracing::debug!(path = %label, error = %primary_error, "Failed to parse Gemini JSON");
                return Ok(empty_gemini_result(session_id, file_size));
            }
        }
    };

    let (document_session_id, document_start_time, messages) = if document.is_array() {
        let messages: Vec<GeminiMessage> = match serde_json::from_value(document) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::debug!(path = %label, error = %error, "Failed to parse Gemini logs array");
                return Ok(empty_gemini_result(session_id, file_size));
            }
        };
        (
            messages
                .iter()
                .find_map(|message| message.session_id.clone()),
            None,
            messages,
        )
    } else {
        let session: GeminiSession = match serde_json::from_value(document) {
            Ok(session) => session,
            Err(error) => {
                tracing::debug!(path = %label, error = %error, "Failed to parse Gemini session document");
                return Ok(empty_gemini_result(session_id, file_size));
            }
        };
        (
            session.session_id,
            session.start_time,
            session.messages.unwrap_or_default(),
        )
    };

    // Use the sessionId from the document if it's a valid UUID; otherwise keep stem-derived.
    let canonical_session_id = document_session_id
        .as_deref()
        .filter(|id| Uuid::parse_str(id).is_ok())
        .unwrap_or(session_id)
        .to_string();

    let mut events = Vec::new();
    let mut metadata = SessionMetadata {
        session_id: canonical_session_id.clone(),
        ..Default::default()
    };

    if let Some(start_time) = document_start_time.as_deref() {
        metadata.started_at = parse_timestamp(start_time);
    }
    let mut candidate_records = 0;

    for (message_index, msg) in messages.into_iter().enumerate() {
        let msg_type = msg.r#type.as_deref().unwrap_or("");
        let msg_id = if let Some(id) = msg.id.as_deref().filter(|id| Uuid::parse_str(id).is_ok()) {
            id.to_string()
        } else {
            let key = msg
                .message_id
                .as_ref()
                .and_then(|value| match value {
                    serde_json::Value::String(value) => {
                        (!value.is_empty()).then_some(value.clone())
                    }
                    serde_json::Value::Number(value) => Some(value.to_string()),
                    _ => None,
                })
                .unwrap_or_else(|| message_index.to_string());
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("gemini:{}:{}", canonical_session_id, key).as_bytes(),
            )
            .to_string()
        };

        let timestamp = msg
            .timestamp
            .as_deref()
            .and_then(parse_timestamp)
            .map_or_else(carried_clock, observed_clock);

        // Track session end time
        match metadata.ended_at {
            Some(ref existing) if timestamp > *existing => metadata.ended_at = Some(timestamp),
            None => metadata.ended_at = Some(timestamp),
            _ => {}
        }

        match msg_type {
            "user" => {
                candidate_records += 1;
                let text = msg
                    .content
                    .as_ref()
                    .or(msg.message.as_ref())
                    .and_then(extract_gemini_text);
                if let Some(text) = text {
                    events.push(ParsedEvent {
                        item: Default::default(),
                        uuid: msg_id.clone(),
                        parent_uuid: None,
                        session_id: canonical_session_id.clone(),
                        timestamp,
                        role: Role::User,
                        content_text: Some(text),
                        tool_name: None,
                        tool_input_json: None,
                        tool_output_text: None,
                        tool_call_id: None,
                        source_offset: 0,
                        raw_type: "gemini_user".to_string(),
                        raw_line: None,
                    });
                }
            }
            "gemini" => {
                candidate_records += 1;
                // Assistant text response
                let text = msg
                    .content
                    .as_ref()
                    .or(msg.message.as_ref())
                    .and_then(extract_gemini_text);
                if let Some(text) = text {
                    events.push(ParsedEvent {
                        item: Default::default(),
                        uuid: msg_id.clone(),
                        parent_uuid: None,
                        session_id: canonical_session_id.clone(),
                        timestamp,
                        role: Role::Assistant,
                        content_text: Some(text),
                        tool_name: None,
                        tool_input_json: None,
                        tool_output_text: None,
                        tool_call_id: None,
                        source_offset: 0,
                        raw_type: "gemini_assistant".to_string(),
                        raw_line: None,
                    });
                }

                // Tool calls embedded in the assistant message
                for (idx, tc) in msg.tool_calls.unwrap_or_default().into_iter().enumerate() {
                    let tc_name = tc.name.as_deref().unwrap_or("").to_string();
                    if tc_name.is_empty() {
                        continue;
                    }
                    let tc_id = tc
                        .id
                        .as_deref()
                        .map(|id| id.to_string())
                        .unwrap_or_else(|| format!("{}", idx));

                    let tool_input = tc
                        .args
                        .and_then(|v| RawValue::from_string(v.to_string()).ok());

                    let tc_timestamp = tc
                        .timestamp
                        .as_deref()
                        .and_then(parse_timestamp)
                        .unwrap_or(timestamp);

                    let tool_output_text = tc
                        .result
                        .as_ref()
                        .and_then(extract_gemini_tool_result_text)
                        .or_else(|| match tc.status.as_deref() {
                            Some("error") => Some("[tool error]".to_string()),
                            Some("cancelled") => Some("[tool cancelled]".to_string()),
                            _ => None,
                        });

                    let gemini_tc_id = tc
                        .id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string());
                    events.push(ParsedEvent {
                        item: Default::default(),
                        uuid: format!("{}-tool-{}", msg_id, tc_id),
                        parent_uuid: None,
                        session_id: canonical_session_id.clone(),
                        timestamp: tc_timestamp,
                        role: Role::Assistant,
                        content_text: None,
                        tool_name: Some(tc_name),
                        tool_input_json: tool_input,
                        tool_output_text: None,
                        tool_call_id: gemini_tc_id.clone(),
                        source_offset: 0,
                        raw_type: "gemini_tool_call".to_string(),
                        raw_line: None,
                    });

                    if let Some(output_text) = tool_output_text {
                        events.push(ParsedEvent {
                            item: Default::default(),
                            uuid: format!("{}-result-{}", msg_id, tc_id),
                            parent_uuid: None,
                            session_id: canonical_session_id.clone(),
                            timestamp: tc_timestamp,
                            role: Role::Tool,
                            content_text: None,
                            tool_name: None,
                            tool_input_json: None,
                            tool_output_text: Some(output_text),
                            tool_call_id: gemini_tc_id,
                            source_offset: 0,
                            raw_type: "gemini_tool_result".to_string(),
                            raw_line: None,
                        });
                    }
                }
            }
            _ => {
                // Unknown message type — skip
            }
        }
    }

    Ok(ParseResult {
        events,
        source_lines,
        media_objects,
        provider_facts: Vec::new(),
        last_good_offset: file_size,
        candidate_records,
        last_clock: None,
        metadata,
    })
}

// ---------------------------------------------------------------------------
// Git repo detection
// ---------------------------------------------------------------------------

/// Walk up from `cwd` to find the nearest Git directory. Worktrees store a
/// `.git` pointer file rather than a directory, so resolve that pointer to the
/// per-worktree Git directory before returning.
fn find_git_dir(cwd: &Path) -> Option<std::path::PathBuf> {
    let mut dir = cwd;
    loop {
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if candidate.is_file() {
            let pointer = std::fs::read_to_string(&candidate).ok()?;
            let raw_git_dir = pointer.trim().strip_prefix("gitdir:")?.trim();
            let git_dir = Path::new(raw_git_dir);
            return Some(if git_dir.is_absolute() {
                git_dir.to_path_buf()
            } else {
                dir.join(git_dir)
            });
        }
        dir = dir.parent()?;
    }
}

/// Resolve the shared Git directory for a linked worktree. Its `commondir`
/// points back to the repository's canonical `.git` directory, which owns the
/// remote config and gives all worktrees the same repository identity.
fn find_common_git_dir(git_dir: &Path) -> std::path::PathBuf {
    let Ok(raw_common_dir) = std::fs::read_to_string(git_dir.join("commondir")) else {
        return git_dir.to_path_buf();
    };
    let common_dir = Path::new(raw_common_dir.trim());
    let resolved = if common_dir.is_absolute() {
        common_dir.to_path_buf()
    } else {
        git_dir.join(common_dir)
    };
    resolved.canonicalize().unwrap_or(resolved)
}

/// Parse the `url` of the `[remote "origin"]` section from a `.git/config` file.
fn read_git_remote_url(git_config: &std::path::Path) -> Option<String> {
    let content = std::fs::read_to_string(git_config).ok()?;
    let mut in_origin = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_origin = trimmed == r#"[remote "origin"]"#;
            continue;
        }
        if in_origin {
            if let Some(rest) = trimmed.strip_prefix("url") {
                if let Some(url) = rest.trim_start().strip_prefix('=') {
                    return Some(url.trim().to_string());
                }
            }
        }
    }
    None
}

/// Resolve `git_repo` (remote origin URL) and the canonical `project` name
/// (git root folder name) from a working directory path.
///
/// Returns `(project, git_repo)` — either may be `None`.
///
/// Providers that keep their working directory outside the transcript stream
/// (Cursor's sibling `meta.json`, Antigravity's conversation store) recover the
/// cwd from their own sidecar and then call this, so that every provider lands
/// on one project derivation instead of growing a parallel one.
pub fn resolve_git_info(cwd: &Path) -> (Option<String>, Option<String>) {
    let git_dir = match find_git_dir(cwd) {
        Some(d) => d,
        None => {
            // No git repo — fall back to cwd basename, but do not promote
            // generic temp workspace directories into report-level projects.
            let project = project_from_cwd_basename(cwd);
            return (project, None);
        }
    };

    let common_git_dir = find_common_git_dir(&git_dir);

    // git root = parent of the canonical/shared .git directory
    let git_root = common_git_dir.parent().unwrap_or(cwd);
    let project = git_root
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());

    // Read remote URL from .git/config
    let git_repo = read_git_remote_url(&common_git_dir.join("config"));

    (project, git_repo)
}

/// Directory basenames that name a container, not a project.
///
/// Providers and the provider factory run sessions inside generic scratch
/// directories (`.../workspace`, `/run/lhq/sandbox-home/c/w`). Promoting that
/// basename to a project name files unrelated sessions under one invented
/// project, so every attribution path refuses it rather than each path growing
/// its own rule. This is a heuristic over basenames — the durable fix is for
/// ephemeral run directories to carry no project at all.
pub fn is_generic_workspace_label(label: &str) -> bool {
    matches!(label.trim(), "" | "workspace" | "ws" | "w")
}

fn project_from_cwd_basename(cwd: &Path) -> Option<String> {
    // A session started in the home directory is not a session about a project
    // called after the user. Antigravity resolves eight of its sessions to
    // `$HOME`, and "davidrose" is not a project.
    if std::env::var_os("HOME")
        .map(PathBuf::from)
        .is_some_and(|home| home == cwd)
    {
        return None;
    }
    let label = cwd.file_name().and_then(|s| s.to_str())?.trim();
    if is_generic_workspace_label(label) {
        return None;
    }
    Some(label.to_string())
}

// ---------------------------------------------------------------------------
// Byte-oriented parser (large files)
// ---------------------------------------------------------------------------

/// Read line by line from `offset` up to `end_limit` (or the file's length when
/// opened). This used to memory-map the file, which turned a transcript that
/// another process truncated mid-parse into a SIGBUS; a short read here just
/// ends the batch at the last complete line. Lines are bytes, so a line that is
/// not UTF-8 is still consumed rather than stopping the parse.
#[cfg(test)]
pub(super) fn parse_buffered_and_large_for_test(
    source: &dyn SourceBytes,
    witness: &dyn Witness,
    offset: u64,
    end_limit: Option<u64>,
    provider: Option<&str>,
) -> Result<(ParseResult, ParseResult)> {
    let native_flavor = match provider.map(|value| value.to_ascii_lowercase()).as_deref() {
        Some("omp") => Some(NativeFlavor::Omp),
        Some("pi") => Some(NativeFlavor::Pi),
        _ => None,
    };
    let session_id = if native_flavor == Some(NativeFlavor::Omp) {
        crate::pipeline::omp_header::deterministic_session_id(&source.omp_header()?.native_id)
    } else {
        source.identity().location_session_id.clone()
    };
    let cursor_order_anchor = witness
        .cursor_transcript_timestamps()
        .map(|(started_at, _)| started_at);
    let buffered = {
        let _clock = FallbackClock::set(witness.fallback_time());
        let mut r = parse_buffered(
            source,
            witness,
            offset,
            end_limit,
            &session_id,
            cursor_order_anchor,
            native_flavor,
        )?;
        r.last_clock = LAST_CLOCK.with(|cell| cell.get());
        r
    };
    let large = {
        let _clock = FallbackClock::set(witness.fallback_time());
        let mut r = parse_large_file(
            source,
            witness,
            offset,
            end_limit,
            &session_id,
            cursor_order_anchor,
            native_flavor,
        )?;
        r.last_clock = LAST_CLOCK.with(|cell| cell.get());
        r
    };
    Ok((buffered, large))
}

fn parse_large_file(
    source: &dyn SourceBytes,
    witness: &dyn Witness,
    offset: u64,
    end_limit: Option<u64>,
    session_id: &str,
    cursor_order_anchor: Option<DateTime<Utc>>,
    native_flavor: Option<NativeFlavor>,
) -> Result<ParseResult> {
    let file_len = source.len()?;

    let limit = end_limit
        .map(|value| value.min(file_len))
        .unwrap_or(file_len);
    let mut reader = if offset < limit {
        BufReader::with_capacity(1024 * 1024, source.reader(offset, limit)?)
    } else {
        return Ok(ParseResult {
            events: Vec::new(),
            source_lines: Vec::new(),
            media_objects: Vec::new(),
            provider_facts: Vec::new(),
            last_good_offset: offset,
            candidate_records: 0,
            last_clock: None,
            metadata: SessionMetadata {
                session_id: session_id.to_string(),
                ..Default::default()
            },
        });
    };

    let mut events = Vec::new();
    let mut source_lines = Vec::new();
    let mut media_objects = Vec::new();
    let mut provider_facts: Vec<ParsedProviderFact> = Vec::new();
    let mut metadata = SessionMetadata::default();
    let mut min_ts: Option<DateTime<Utc>> = None;
    let mut max_ts: Option<DateTime<Utc>> = None;
    let mut last_good_offset = offset;
    let mut candidate_lines: usize = 0;
    // Antigravity tool result records inherit their call id from the adjacent
    // preceding planner. On incremental resume (offset > 0) the planner may live in
    // the prior batch, so seed from the record before `offset`.
    let mut antigravity_pending = seed_antigravity_pending(source, offset);
    let mut codex_pending = CodexPending::default();
    let mut codex_facts = codex_fact_state_for(source, offset);
    let mut claude_state = ClaudeParseState::default();
    // Pi and OMP keep pasted images in a blob store beside their transcripts;
    // only those providers can produce a reference worth resolving.
    let blob_lookup = matches!(
        native_flavor,
        Some(NativeFlavor::Pi) | Some(NativeFlavor::Omp)
    )
    .then_some(|reference: &str, mime_type: &str| witness.blob(reference, mime_type));

    let mut line_buf: Vec<u8> = Vec::new();
    let mut next_line_offset = offset;
    loop {
        line_buf.clear();
        let bytes_read = match reader.read_until(b'\n', &mut line_buf) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(offset = next_line_offset, error = %e, "Failed to read line");
                break; // IO error — stop processing
            }
        };
        if bytes_read == 0 || line_buf.last() != Some(&b'\n') {
            // No newline — partial line at EOF (or at end_limit), don't advance offset
            break;
        }

        let line_offset = next_line_offset;
        let after_line = line_offset + bytes_read as u64; // past the \n
        next_line_offset = after_line;

        // Without its newline and a CR before it, as the buffered path reads it.
        let line_bytes = &line_buf[..bytes_read - 1];
        let line_bytes = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);

        let (redacted_line, original_line_sha256) =
            if let Ok(line_str) = std::str::from_utf8(line_bytes) {
                let redacted =
                    redact_source_line_with_media(line_str, blob_lookup.as_ref().map(|f| f as _));
                media_objects.extend(parsed_media_objects(
                    line_offset,
                    &redacted.original_line_sha256,
                    redacted.media,
                ));
                source_lines.push(ParsedSourceLine {
                    source_offset: line_offset,
                    raw_line: redacted.raw_line.clone(),
                });
                (redacted.raw_line, redacted.original_line_sha256)
            } else {
                // Not text: consumed, and said so on the timeline. The raw
                // record still carries its exact bytes to the archive.
                if !trim_bytes(line_bytes).is_empty() {
                    candidate_lines += 1;
                    if native_flavor == Some(NativeFlavor::Omp) {
                        push_omp_malformed_event(session_id, line_offset, "", &mut events);
                    } else {
                        events.push(unreadable_line_event(
                            session_id,
                            line_offset,
                            line_bytes.len(),
                        ));
                    }
                }
                last_good_offset = after_line;
                continue;
            };

        // Skip empty/whitespace lines
        let trimmed = trim_bytes(line_bytes);
        if trimmed.is_empty() {
            last_good_offset = after_line;
            continue;
        }

        candidate_lines += 1;

        // Parse JSON
        let obj: RawLine = match serde_json::from_slice(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(offset = line_offset, error = %e, "Failed to parse JSON line");
                if native_flavor == Some(NativeFlavor::Omp) {
                    push_omp_malformed_event(session_id, line_offset, &redacted_line, &mut events);
                }
                // Still advance — the line is complete, just malformed
                last_good_offset = after_line;
                continue;
            }
        };

        last_good_offset = after_line;

        // Collect metadata
        collect_metadata(&obj, &mut metadata, &mut min_ts, &mut max_ts, native_flavor);

        extract_events(
            &obj,
            session_id,
            line_offset,
            &redacted_line,
            &mut events,
            &mut provider_facts,
            &mut antigravity_pending,
            &mut codex_pending,
            &mut claude_state,
            cursor_order_anchor,
            native_flavor,
        );
        antigravity_line_media(
            &obj,
            trimmed,
            line_offset,
            &original_line_sha256,
            witness,
            &mut events,
            &mut media_objects,
        );
        extract_provider_facts(
            &obj,
            trimmed,
            line_offset,
            &mut provider_facts,
            &mut codex_facts,
            &mut claude_state,
            native_flavor,
        );
    }

    // Finalize metadata
    metadata.started_at = min_ts;
    metadata.ended_at = max_ts;
    if metadata.session_id.is_empty() {
        metadata.session_id = session_id.to_string();
    }
    finalize_workspace_metadata(&mut metadata, witness);

    Ok(ParseResult {
        events,
        source_lines,
        media_objects,
        provider_facts,
        last_good_offset,
        candidate_records: candidate_lines,
        last_clock: None,
        metadata,
    })
}

// ---------------------------------------------------------------------------
// Buffered reader parser (small files)
// ---------------------------------------------------------------------------

fn parse_buffered(
    source: &dyn SourceBytes,
    witness: &dyn Witness,
    offset: u64,
    end_limit: Option<u64>,
    session_id: &str,
    cursor_order_anchor: Option<DateTime<Utc>>,
    native_flavor: Option<NativeFlavor>,
) -> Result<ParseResult> {
    let reader_end = end_limit.unwrap_or(u64::MAX);
    let mut reader = BufReader::with_capacity(64 * 1024, source.reader(offset, reader_end)?);

    let mut events = Vec::new();
    let mut source_lines = Vec::new();
    let mut media_objects = Vec::new();
    let mut provider_facts: Vec<ParsedProviderFact> = Vec::new();
    let mut metadata = SessionMetadata::default();
    let mut min_ts: Option<DateTime<Utc>> = None;
    let mut max_ts: Option<DateTime<Utc>> = None;
    let mut current_offset = offset;
    let mut candidate_lines: usize = 0;
    // See parse_large_file: seed antigravity call/result pairing across the resume boundary.
    let mut antigravity_pending = seed_antigravity_pending(source, offset);
    let mut codex_pending = CodexPending::default();
    let mut codex_facts = codex_fact_state_for(source, offset);
    let mut claude_state = ClaudeParseState::default();
    // See parse_large_file: only the Pi lineage keeps a blob store beside its transcripts.
    let blob_lookup = matches!(
        native_flavor,
        Some(NativeFlavor::Pi) | Some(NativeFlavor::Omp)
    )
    .then_some(|reference: &str, mime_type: &str| witness.blob(reference, mime_type));
    let mut line = String::new();
    let mut line_bytes: Vec<u8> = Vec::new();

    loop {
        if end_limit.is_some_and(|limit| current_offset >= limit) {
            break;
        }
        line.clear();
        line_bytes.clear();
        let bytes_read = match reader.read_until(b'\n', &mut line_bytes) {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(offset = current_offset, error = %e, "Failed to read line");
                break; // IO error — stop processing
            }
        };
        if bytes_read == 0 {
            break;
        }

        if line_bytes.last() != Some(&b'\n') {
            // Partial line at EOF — do not advance offset or process it yet.
            break;
        }

        // A complete line that is not UTF-8 is consumed and parses to
        // nothing, as in parse_large_file. Stopping here instead held the
        // cursor before it, so no later line of the transcript ever shipped.
        match std::str::from_utf8(&line_bytes) {
            Ok(text) => line.push_str(text),
            Err(_) => {
                let line_offset = current_offset;
                current_offset += bytes_read as u64;
                let body = line_bytes.strip_suffix(b"\n").unwrap_or(&line_bytes);
                let body = body.strip_suffix(b"\r").unwrap_or(body);
                if !trim_bytes(body).is_empty() {
                    candidate_lines += 1;
                    if native_flavor == Some(NativeFlavor::Omp) {
                        push_omp_malformed_event(session_id, line_offset, "", &mut events);
                    } else {
                        events.push(unreadable_line_event(session_id, line_offset, body.len()));
                    }
                }
                continue;
            }
        }

        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }

        let line_offset = current_offset;
        current_offset += bytes_read as u64;

        let redacted = redact_source_line_with_media(&line, blob_lookup.as_ref().map(|f| f as _));
        media_objects.extend(parsed_media_objects(
            line_offset,
            &redacted.original_line_sha256,
            redacted.media,
        ));
        let original_line_sha256 = redacted.original_line_sha256;
        let redacted_line = redacted.raw_line;
        source_lines.push(ParsedSourceLine {
            source_offset: line_offset,
            raw_line: redacted_line.clone(),
        });

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        candidate_lines += 1;

        let obj: RawLine = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(offset = line_offset, error = %e, "Failed to parse JSON line");
                if native_flavor == Some(NativeFlavor::Omp) {
                    push_omp_malformed_event(session_id, line_offset, &redacted_line, &mut events);
                }
                continue;
            }
        };

        collect_metadata(&obj, &mut metadata, &mut min_ts, &mut max_ts, native_flavor);

        extract_events(
            &obj,
            session_id,
            line_offset,
            &redacted_line,
            &mut events,
            &mut provider_facts,
            &mut antigravity_pending,
            &mut codex_pending,
            &mut claude_state,
            cursor_order_anchor,
            native_flavor,
        );
        antigravity_line_media(
            &obj,
            trimmed.as_bytes(),
            line_offset,
            &original_line_sha256,
            witness,
            &mut events,
            &mut media_objects,
        );
        extract_provider_facts(
            &obj,
            trimmed.as_bytes(),
            line_offset,
            &mut provider_facts,
            &mut codex_facts,
            &mut claude_state,
            native_flavor,
        );
    }

    metadata.started_at = min_ts;
    metadata.ended_at = max_ts;
    if metadata.session_id.is_empty() {
        metadata.session_id = session_id.to_string();
    }
    finalize_workspace_metadata(&mut metadata, witness);

    Ok(ParseResult {
        events,
        source_lines,
        media_objects,
        provider_facts,
        last_good_offset: current_offset,
        candidate_records: candidate_lines,
        last_clock: None,
        metadata,
    })
}

// ---------------------------------------------------------------------------
// Shared extraction logic
// ---------------------------------------------------------------------------

/// Resolve `project` and `git_repo` once every record has been read.
///
/// Providers that never write a working directory into the transcript get one
/// last chance here, from their own sidecars, before the session is filed with
/// no project at all. Recovery feeds `metadata.cwd` and then goes through the
/// same `resolve_git_info` every other provider uses, so there is one project
/// derivation rather than one per provider.
fn finalize_workspace_metadata(metadata: &mut SessionMetadata, witness: &dyn Witness) {
    if metadata.cwd.is_none() {
        if let Some(workspace) = witness.workspace() {
            metadata.cwd = Some(workspace.cwd);
            if metadata.project.is_none() {
                metadata.project = workspace.project;
            }
            if metadata.git_repo.is_none() {
                metadata.git_repo = workspace.git_repo;
            }
        }
    }

    let Some(ref cwd) = metadata.cwd else {
        return;
    };
    let (project, git_repo) = witness.git_info(cwd);
    metadata.project = project;
    // Only use disk-resolved git_repo if the transcript or a sidecar already
    // provided one (e.g. Codex carries it in session_meta).
    if metadata.git_repo.is_none() {
        metadata.git_repo = git_repo;
    }
}

fn collect_metadata(
    obj: &RawLine,
    meta: &mut SessionMetadata,
    min_ts: &mut Option<DateTime<Utc>>,
    max_ts: &mut Option<DateTime<Utc>>,
    native_flavor: Option<NativeFlavor>,
) {
    // Pi's first line is the only durable provider-thread identity. Keep it
    // separate from Longhouse's session UUID while still using it to replace
    // filename-derived identity during full and incremental parses.
    if obj.r#type.as_deref() == Some("session") {
        if let Some(id) = obj.id.as_deref().filter(|id| !id.trim().is_empty()) {
            if meta.provider_session_id.is_none() {
                meta.provider_session_id = Some(id.to_string());
            }
            if meta.session_id.is_empty() {
                if native_flavor == Some(NativeFlavor::Omp) {
                    // OMP ids are opaque provider identifiers. The Longhouse
                    // UUID is assigned once by the source-aware entrypoint.
                } else if Uuid::parse_str(id).is_ok() {
                    meta.session_id = id.to_string();
                }
            }
        }
        if meta.cwd.is_none() {
            meta.cwd = obj.cwd.clone();
        }
    }

    // Claude metadata fields: track dynamic cwd and git_branch across lines.
    // Root sessions ignore inline isSidechain:true rows, while sidechain files
    // (where the transcript itself is a sidechain) still track updates.
    let accept_dynamic_claude_meta = meta.is_sidechain || !obj.is_sidechain.unwrap_or(false);
    if let Some(ref cwd) = obj.cwd {
        if !cwd.trim().is_empty() && (accept_dynamic_claude_meta || meta.cwd.is_none()) {
            meta.cwd = Some(cwd.clone());
        }
    }
    if let Some(ref branch) = obj.git_branch {
        if let Some(normalized) = normalize_git_branch(branch) {
            if accept_dynamic_claude_meta || meta.git_branch.is_none() {
                meta.git_branch = Some(normalized);
            }
        }
    }
    if meta.version.is_none() {
        if let Some(ref ver) = obj.version {
            meta.version = Some(ver.clone());
        }
    }

    // Codex session_meta: extract cwd, version, session_id, and git info from payload
    if obj.r#type.as_deref() == Some("session_meta") {
        if let Some(ref payload) = obj.payload {
            if meta.cwd.is_none() {
                if let Some(ref cwd) = payload.cwd {
                    meta.cwd = Some(cwd.clone());
                }
            }
            if meta.version.is_none() {
                if let Some(ref ver) = payload.cli_version {
                    meta.version = Some(ver.clone());
                }
            }
            // Codex's session_meta payload id is the provider-native identity for
            // this rollout. In a native child payload.session_id points back to
            // the parent, so never use that shared tree pointer as the child's
            // provider alias.
            if meta.provider_session_id.is_none() {
                if let Some(id) = payload
                    .id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    meta.provider_session_id = Some(id.to_string());
                }
            }
            // Override session_id with the canonical one from session_meta
            if meta.session_id.is_empty() {
                if let Some(ref id) = payload.id {
                    if Uuid::parse_str(id).is_ok() {
                        meta.session_id = id.clone();
                    }
                }
            }
            if meta.forked_from_session_id.is_none() {
                let parentage = codex_payload_parentage(payload);
                if let Some(parent_thread_id) = parentage.forked_from_session_id {
                    meta.forked_from_session_id = Some(parent_thread_id);
                }
                if parentage.is_sidechain {
                    meta.is_sidechain = true;
                }
                if meta.subagent_depth.is_none() {
                    meta.subagent_depth = parentage.subagent_depth;
                }
                if meta.subagent_name.is_none() {
                    meta.subagent_name = parentage.subagent_name;
                }
            }
            // Extract git branch and remote URL directly from session_meta.
            // These are authoritative — no need to read .git/config from disk.
            if let Some(ref git) = payload.git {
                if meta.git_branch.is_none() {
                    if let Some(ref branch) = git.branch {
                        meta.git_branch = normalize_git_branch(branch);
                    }
                }
                if meta.git_repo.is_none() {
                    if let Some(ref url) = git.repository_url {
                        meta.git_repo = Some(url.clone());
                    }
                }
            }
        }
    }

    // Once-true-stays-true: any line with isSidechain:true marks the whole session
    if obj.is_sidechain == Some(true) {
        meta.is_sidechain = true;
        if meta.forked_from_session_id.is_none() {
            if let Some(parent_session_id) = obj
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|candidate| Uuid::parse_str(candidate).is_ok())
            {
                meta.forked_from_session_id = Some(parent_session_id.to_string());
            }
        }
        if meta.subagent_id.is_none() {
            if let Some(agent_id) = obj
                .agent_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                meta.subagent_id = Some(agent_id.to_string());
            }
        }
        if meta.subagent_prompt_id.is_none() {
            if let Some(prompt_id) = obj
                .prompt_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                meta.subagent_prompt_id = Some(prompt_id.to_string());
            }
        }
    }

    // Workflow attribution lives on assistant lines, independent of the
    // isSidechain gate above. First non-empty value wins for the session.
    if meta.attribution_agent.is_none() {
        if let Some(agent) = obj
            .attribution_agent
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            meta.attribution_agent = Some(agent.to_string());
        }
    }
    if meta.attribution_skill.is_none() {
        if let Some(skill) = obj
            .attribution_skill
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            meta.attribution_skill = Some(skill.to_string());
        }
    }

    if let Some(ts) = obj
        .timestamp
        .as_deref()
        .or(obj.created_at.as_deref())
        .and_then(parse_timestamp)
    {
        match min_ts {
            Some(ref existing) if ts < *existing => *min_ts = Some(ts),
            None => *min_ts = Some(ts),
            _ => {}
        }
        match max_ts {
            Some(ref existing) if ts > *existing => *max_ts = Some(ts),
            None => *max_ts = Some(ts),
            _ => {}
        }
    }
}

fn normalize_git_branch(branch: &str) -> Option<String> {
    let trimmed = branch.trim();

    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("HEAD") {
        return None;
    }
    Some(trimmed.to_string())
}
const MAX_PROVIDER_FACT_PAYLOAD_CHARS: usize = 8_192;

/// Add one source fact without allowing a replay or a provider record that
/// repeats a discriminator to mint duplicate `(source_position, kind)` rows.
/// Provider facts are evidence, so oversized optional prose is omitted by the
/// caller rather than silently changing native identifiers.
fn json_chars(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|encoded| encoded.chars().count())
        .unwrap_or(usize::MAX / 2)
}

fn push_bounded_provider_fact(
    facts: &mut Vec<ParsedProviderFact>,
    kind: &str,
    at: DateTime<Utc>,
    source_offset: u64,
    payload: Value,
) {
    if facts
        .iter()
        .any(|fact| fact.source_offset == source_offset && fact.kind == kind)
    {
        return;
    }
    let Ok(encoded) = serde_json::to_string(&payload) else {
        return;
    };
    if encoded.chars().count() > MAX_PROVIDER_FACT_PAYLOAD_CHARS {
        return;
    }
    facts.push(ParsedProviderFact {
        kind: kind.to_string(),
        at,
        source_offset,
        payload,
    });
}

const MAX_CHECKLIST_ITEMS: usize = 64;
const MAX_CHECKLIST_TITLE_CHARS: usize = 200;
const MAX_CHECKLIST_GROUP_CHARS: usize = 120;
const MAX_CHECKLIST_ID_CHARS: usize = 64;
const MAX_GOAL_OBJECTIVE_CHARS: usize = 4000;
const MAX_CHECKLIST_EXPLANATION_CHARS: usize = 240;
const MAX_CHECKLIST_PAYLOAD_CHARS: usize = 7_800;

#[derive(Debug, Clone)]
pub(crate) struct ChecklistItemDraft {
    pub id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub active_title: Option<String>,
    pub group: Option<String>,
}

pub(crate) fn normalize_checklist_status(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "done" | "completed" | "complete" => "completed".to_string(),
        "in_progress" | "in-progress" | "inprogress" | "running" | "active" => {
            "in_progress".to_string()
        }
        "pending" | "todo" | "not_started" | "queued" | "" => "pending".to_string(),
        "skipped" | "cancelled" | "canceled" | "abandoned" => "skipped".to_string(),
        "failed" | "error" => "failed".to_string(),
        "deleted" | "removed" => "deleted".to_string(),
        other => bounded_text(other, 32),
    }
}

fn json_string_or_number(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

pub(crate) fn extract_checklist_from_array(
    raw: &Value,
    title_keys: &[&str],
) -> Vec<ChecklistItemDraft> {
    let parsed_owned: Value;
    let array = match raw {
        Value::Array(items) => items,
        Value::String(text) => {
            let Ok(val) = serde_json::from_str::<Value>(text.trim()) else {
                return Vec::new();
            };
            parsed_owned = val;
            let Some(items) = parsed_owned.as_array() else {
                return Vec::new();
            };
            items
        }
        _ => return Vec::new(),
    };
    let mut out = Vec::with_capacity(array.len().min(MAX_CHECKLIST_ITEMS + 1));
    for entry in array {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let id = obj.get("id").and_then(json_string_or_number);
        let title = title_keys.iter().find_map(|key| {
            obj.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let active_title = obj
            .get("activeForm")
            .or_else(|| obj.get("active_title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let group = obj
            .get("group")
            .or_else(|| obj.get("phase"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        out.push(ChecklistItemDraft {
            id,
            title,
            status,
            active_title,
            group,
        });
    }
    out
}

pub(crate) fn build_checklist_fact_payload(
    op: &str,
    provider_tool: &str,
    items: Vec<ChecklistItemDraft>,
    explanation: Option<&str>,
    tool_call_id: Option<&str>,
) -> Option<Value> {
    let is_upsert = op == "upsert";
    let mut truncated = items.len() > MAX_CHECKLIST_ITEMS;
    let mut built: Vec<Value> = Vec::new();
    for draft in items.into_iter().take(MAX_CHECKLIST_ITEMS) {
        let id = draft
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(s, MAX_CHECKLIST_ID_CHARS));
        let title = draft
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(s, MAX_CHECKLIST_TITLE_CHARS));
        let status = draft
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_checklist_status);
        let active_title = draft
            .active_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(s, MAX_CHECKLIST_TITLE_CHARS));
        let group = draft
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(s, MAX_CHECKLIST_GROUP_CHARS));

        if is_upsert {
            if id.is_none() && title.is_none() {
                continue;
            }
            if title.is_none() && status.is_none() && active_title.is_none() && group.is_none() {
                continue;
            }
        } else if title.is_none() {
            continue;
        }

        let mut item_map = serde_json::Map::new();
        if let Some(id) = id {
            item_map.insert("id".to_string(), Value::from(id));
        }
        if let Some(title) = title {
            item_map.insert("title".to_string(), Value::from(title));
        }
        if let Some(status) = status {
            item_map.insert("status".to_string(), Value::from(status));
        } else if !is_upsert {
            item_map.insert("status".to_string(), Value::from("pending"));
        }
        if let Some(active_title) = active_title {
            item_map.insert("active_title".to_string(), Value::from(active_title));
        }
        if let Some(group) = group {
            item_map.insert("group".to_string(), Value::from(group));
        }
        built.push(Value::Object(item_map));
    }

    if built.is_empty() {
        return None;
    }

    let mut clean_explanation = explanation
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| bounded_text(s, MAX_CHECKLIST_EXPLANATION_CHARS));
    let clean_call_id = tool_call_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| bounded_text(s, 128));

    let assemble = |items_vec: &[Value], expl: &Option<String>, is_trunc: bool| -> Value {
        let mut map = serde_json::Map::new();
        map.insert("op".to_string(), Value::from(op));
        map.insert(
            "provider_tool".to_string(),
            Value::from(bounded_text(provider_tool, 64)),
        );
        map.insert("items".to_string(), Value::Array(items_vec.to_vec()));
        if let Some(text) = expl {
            map.insert("explanation".to_string(), Value::from(text.clone()));
        }
        if is_trunc {
            map.insert("truncated".to_string(), Value::from(true));
        }
        if let Some(call_id) = &clean_call_id {
            map.insert("tool_call_id".to_string(), Value::from(call_id.clone()));
        }
        Value::Object(map)
    };

    loop {
        let candidate = assemble(&built, &clean_explanation, truncated);
        let Ok(encoded) = serde_json::to_string(&candidate) else {
            return None;
        };
        if encoded.chars().count() <= MAX_CHECKLIST_PAYLOAD_CHARS {
            return Some(candidate);
        }
        if built.len() > 1 {
            built.pop();
            truncated = true;
            continue;
        }
        if clean_explanation.is_some() {
            clean_explanation = None;
            truncated = true;
            continue;
        }
        return None;
    }
}

fn emit_checklist_fact(
    facts: &mut Vec<ParsedProviderFact>,
    at: DateTime<Utc>,
    source_offset: u64,
    payload: Value,
) {
    push_bounded_provider_fact(facts, "session.checklist", at, source_offset, payload);
}

/// Provider text bounded by characters, never splitting a UTF-8 scalar.
pub(crate) fn bounded_text(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Single-pass decode of XML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`,
/// `&apos;`, decimal `&#NNN;`, hex `&#xHHH;`). Unknown entities stay verbatim
/// and decoded text is never re-scanned.
fn decode_xml_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        let decoded = after_amp
            .as_bytes()
            .iter()
            .take(13)
            .position(|&b| b == b';')
            .and_then(|semi| {
                if semi == 0 {
                    return None;
                }
                let entity = &after_amp[..semi];
                let ch = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .filter(|&code| code != 0)
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => entity[1..]
                        .parse::<u32>()
                        .ok()
                        .filter(|&code| code != 0)
                        .and_then(char::from_u32),
                    _ => None,
                }?;
                Some((ch, semi + 1))
            });
        if let Some((ch, consumed)) = decoded {
            out.push(ch);
            rest = &after_amp[consumed..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

fn claude_task_notification_is_interim(summary: Option<&str>, note: Option<&str>) -> bool {
    if summary.is_some_and(|s| {
        let lower = s.trim().to_ascii_lowercase();
        lower.ends_with("is waiting on its own background work")
    }) {
        return true;
    }
    note.is_some_and(|n| {
        let lower = n.to_ascii_lowercase();
        lower.contains("stopped with background work of its own still running")
            || lower.contains("result below may be interim")
    })
}

fn claude_task_tag_value(body: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = body.find(&open)? + open.len();
    let end = body[start..].find(&close)? + start;
    let decoded = decode_xml_entities(&body[start..end]);
    let value = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    (!value.is_empty()).then_some(bounded_text(&value, 2_000))
}

fn claude_task_tag_values(body: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut remaining = body;
    let mut values = Vec::new();
    while let Some(start) = remaining.find(&open) {
        let after_open = &remaining[start + open.len()..];
        let Some(end) = after_open.find(&close) else {
            break;
        };
        let value = after_open[..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !value.is_empty() {
            values.push(bounded_text(&value, 2_000));
        }
        remaining = &after_open[end + close.len()..];
    }
    values
}

fn claude_task_notification_summary_from_body(body: &str) -> String {
    let task_ids = claude_task_tag_values(body, "task-id");
    if task_ids
        .iter()
        .any(|task_id| task_id.starts_with("__orphan_summary__:"))
    {
        let ids = task_ids
            .iter()
            .filter(|task_id| !task_id.starts_with("__orphan_summary__:"))
            .cloned()
            .collect::<Vec<_>>();
        return if ids.is_empty() {
            "Background tasks from the previous run were no longer running".to_string()
        } else {
            bounded_text(
                &format!(
                    "Background tasks from the previous run were no longer running: {}",
                    ids.join(", ")
                ),
                2_000,
            )
        };
    }
    if let Some(summary) = claude_task_tag_value(body, "summary") {
        return summary;
    }
    if let Some(status) = claude_task_tag_value(body, "status") {
        return bounded_text(&format!("Background task {status}"), 2_000);
    }
    "Background task update".to_string()
}

fn claude_verified_task_notification_summary(content: &str) -> Option<String> {
    let trimmed = content.trim();
    let body_and_tail = trimmed.strip_prefix("<task-notification>")?;
    let close = body_and_tail.find("</task-notification>")?;
    Some(claude_task_notification_summary_from_body(
        body_and_tail[..close].trim(),
    ))
}

fn claude_task_tag_slice<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let (_, after_open) = body.split_once(&open)?;
    let end = after_open.find(&close)?;
    Some(after_open[..end].trim())
}

fn strip_claude_system_reminders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<system-reminder>") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + "<system-reminder>".len()..];
        if let Some(end) = after_open.find("</system-reminder>") {
            rest = &after_open[end + "</system-reminder>".len()..];
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn parse_claude_task_notifications(content: &str) -> Vec<ParsedTaskNotification> {
    let trimmed = content.trim();
    if !trimmed.starts_with("<task-notification>") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut remaining = trimmed;
    while let Some(after_open) = remaining.trim_start().strip_prefix("<task-notification>") {
        let Some(close) = after_open.find("</task-notification>") else {
            break;
        };
        let body = &after_open[..close];
        let usage_body = claude_task_tag_slice(body, "usage");
        let summary = claude_task_tag_slice(body, "summary")
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(&decode_xml_entities(s), 1_000));
        let result = claude_task_tag_slice(body, "result")
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(&decode_xml_entities(s), 4_000));
        let note = claude_task_tag_slice(body, "note")
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(&decode_xml_entities(s), 1_000));
        let event = claude_task_tag_slice(body, "event")
            .filter(|s| !s.is_empty())
            .map(|s| bounded_text(&decode_xml_entities(s), 2_000));
        let interim = claude_task_notification_is_interim(summary.as_deref(), note.as_deref());
        out.push(ParsedTaskNotification {
            task_id: claude_task_tag_slice(body, "task-id")
                .filter(|s| !s.is_empty())
                .map(|s| bounded_text(s, 255)),
            tool_use_id: claude_task_tag_slice(body, "tool-use-id")
                .filter(|s| !s.is_empty())
                .map(|s| bounded_text(s, 255)),
            output_file: claude_task_tag_slice(body, "output-file")
                .filter(|s| !s.is_empty())
                .map(|s| bounded_text(s, 512)),
            status: claude_task_tag_slice(body, "status")
                .filter(|s| !s.is_empty())
                .map(|s| bounded_text(s, 64)),
            summary,
            result,
            duration_ms: usage_body
                .and_then(|u| claude_task_tag_slice(u, "duration_ms"))
                .and_then(|s| s.parse::<u64>().ok()),
            subagent_tokens: usage_body
                .and_then(|u| {
                    claude_task_tag_slice(u, "subagent_tokens")
                        .or_else(|| claude_task_tag_slice(u, "total_tokens"))
                })
                .and_then(|s| s.parse::<u64>().ok()),
            tool_uses: usage_body
                .and_then(|u| claude_task_tag_slice(u, "tool_uses"))
                .and_then(|s| s.parse::<u64>().ok()),
            note,
            event,
            interim,
        });
        remaining = &after_open[close + "</task-notification>".len()..];
    }
    if out.is_empty() {
        return out;
    }
    let cleaned_tail = decode_xml_entities(&strip_claude_system_reminders(remaining));
    if out.len() == 1 && !cleaned_tail.is_empty() {
        let note = bounded_text(&cleaned_tail, 1_000);
        if let Some(item) = out.first_mut() {
            if item.note.is_none() {
                item.note = Some(note);
            }
            if !item.interim {
                item.interim = claude_task_notification_is_interim(
                    item.summary.as_deref(),
                    item.note.as_deref(),
                );
            }
        }
    }
    out
}

/// One notice per task, status and event text: a Monitor's events share a
/// task id and carry no status, so the event text keeps them apart.
/// The key that marks two notices in one record as copies of one notice. A
/// Monitor event has none: a Monitor repeats its text ("GPU unavailable") and
/// every repeat is its own event.
fn claude_task_notification_dedupe_key(notif: &ParsedTaskNotification) -> Option<(String, String)> {
    if notif.event.is_some() {
        return None;
    }
    let task_id = non_empty_trimmed(notif.task_id.as_deref())?;
    Some((
        task_id.to_string(),
        notif.status.as_deref().unwrap_or("").trim().to_string(),
    ))
}

fn claude_task_notification_content(obj: &RawLine) -> Option<String> {
    if obj.r#type.as_deref() == Some("queue-operation") {
        let op = obj.operation.as_deref().unwrap_or("");
        if !matches!(op, "enqueue" | "popAll") {
            return None;
        }
        return obj
            .content
            .as_ref()
            .and_then(Value::as_str)
            .filter(|text| text.trim_start().starts_with("<task-notification>"))
            .map(str::to_string);
    }
    let origin = obj
        .origin
        .as_ref()
        .and_then(|raw| serde_json::from_str::<RawOrigin>(raw.get()).ok());
    if origin.as_ref()?.kind.as_deref() != Some("task-notification") {
        return None;
    }
    if !matches!(obj.r#type.as_deref(), None | Some("user") | Some("message")) {
        return None;
    }
    let message = obj.message.as_ref()?;
    if message.role.as_deref().is_some_and(|role| role != "user") {
        return None;
    }
    // Claude Code may put its own preamble ("[SYSTEM NOTIFICATION - NOT USER
    // INPUT] ...") before the block; the notification is the block itself.
    let text = extract_text_from_raw_content(message.content.get())?;
    let start = text.find("<task-notification>")?;
    Some(text[start..].to_string())
}

fn claude_task_notification_display(obj: &RawLine) -> Option<String> {
    let content = claude_task_notification_content(obj)?;
    claude_verified_task_notification_summary(&content)
}

fn claude_task_notification_payload(
    notif: &ParsedTaskNotification,
    source: &str,
) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if let Some(ref task_id) = notif.task_id {
        map.insert("task_id".to_string(), Value::from(task_id.clone()));
    }
    if let Some(ref tool_use_id) = notif.tool_use_id {
        map.insert("tool_use_id".to_string(), Value::from(tool_use_id.clone()));
    }
    if let Some(ref output_file) = notif.output_file {
        map.insert("output_file".to_string(), Value::from(output_file.clone()));
    }
    if let Some(ref status) = notif.status {
        map.insert("status".to_string(), Value::from(status.clone()));
    }
    if let Some(ref summary) = notif.summary {
        map.insert("summary".to_string(), Value::from(summary.clone()));
    }
    if let Some(ref result) = notif.result {
        map.insert("result".to_string(), Value::from(result.clone()));
    }
    if let Some(duration_ms) = notif.duration_ms {
        map.insert("duration_ms".to_string(), Value::from(duration_ms));
    }
    if let Some(subagent_tokens) = notif.subagent_tokens {
        map.insert("subagent_tokens".to_string(), Value::from(subagent_tokens));
    }
    if let Some(tool_uses) = notif.tool_uses {
        map.insert("tool_uses".to_string(), Value::from(tool_uses));
    }
    if let Some(ref note) = notif.note {
        map.insert("note".to_string(), Value::from(note.clone()));
    }
    if let Some(ref event) = notif.event {
        map.insert("event".to_string(), Value::from(event.clone()));
    }
    if notif.interim {
        map.insert("interim".to_string(), Value::from(true));
    }
    if let Some((kind, label)) = notif.summary.as_deref().and_then(claude_task_stream) {
        map.insert("stream_kind".to_string(), Value::from(kind));
        map.insert("stream_label".to_string(), Value::from(label));
        let expired = kind == "monitor"
            && notif
                .event
                .as_deref()
                .is_some_and(|event| event.trim_start().starts_with("[Monitor expired"));
        if expired && notif.status.is_none() {
            map.insert("status".to_string(), Value::from("expired"));
        }
    }
    map.insert("source".to_string(), Value::from(source));
    Value::Object(map)
}

/// Which background task a Claude notice is about, from Claude Code's fixed
/// summary phrasing: `Monitor event: "X"`, `Monitor "X" stream ended`,
/// `Background command "X" completed`, `Agent "X" finished`. Clients group a
/// task's notices into one row by it, so none of them parses provider text.
fn claude_task_stream(summary: &str) -> Option<(&'static str, String)> {
    let summary = summary.trim();
    let kind = if summary.starts_with("Monitor event: \"") || summary.starts_with("Monitor \"") {
        "monitor"
    } else if summary.starts_with("Background command \"") {
        "shell"
    } else if summary.starts_with("Agent \"") {
        "agent"
    } else {
        return None;
    };
    let start = summary.find('"')? + 1;
    let end = summary.rfind('"')?;
    let label = summary.get(start..end)?.trim();
    (!label.is_empty()).then(|| (kind, bounded_text(label, 255)))
}

fn claude_native_meta_record(obj: &RawLine) -> bool {
    obj.is_meta == Some(true)
        && matches!(obj.r#type.as_deref(), None | Some("user"))
        && obj
            .message
            .as_ref()
            .and_then(|message| message.role.as_deref())
            .is_none_or(|role| role == "user")
}

fn claude_command_record_text(content: &str) -> bool {
    let mut remainder = content.trim();
    let Some(after_open) = remainder.strip_prefix("<command-name>") else {
        return false;
    };
    let Some(command_end) = after_open.find("</command-name>") else {
        return false;
    };
    remainder = &after_open[command_end + "</command-name>".len()..];
    for (open, close) in [
        ("<command-message>", "</command-message>"),
        ("<command-args>", "</command-args>"),
    ] {
        let candidate = remainder.trim_start();
        if !candidate.starts_with(open) {
            continue;
        }
        let Some(body) = candidate.strip_prefix(open) else {
            return false;
        };
        let Some(end) = body.find(close) else {
            return false;
        };
        remainder = &body[end + close.len()..];
    }
    remainder.trim().is_empty()
}

fn claude_native_local_command_meta_record(obj: &RawLine) -> bool {
    if !claude_native_meta_record(obj) {
        return false;
    }
    let Some(content) = obj
        .message
        .as_ref()
        .and_then(|message| extract_text_from_raw_content(message.content.get()))
    else {
        return false;
    };
    let content = content.trim();
    if claude_command_record_text(content) {
        return true;
    }
    if content.starts_with("<local-command-stdout>") && content.ends_with("</local-command-stdout>")
    {
        return true;
    }
    let Some(caveat_end) = content.find("</local-command-caveat>") else {
        return false;
    };
    let tail = content[caveat_end + "</local-command-caveat>".len()..].trim();
    content.starts_with("<local-command-caveat>")
        && (tail.is_empty() || tail.starts_with("<command-name>"))
}

fn claude_provider_system_record(obj: &RawLine) -> bool {
    if claude_task_notification_display(obj).is_some() {
        return false;
    }
    let origin = obj
        .origin
        .as_ref()
        .and_then(|raw| serde_json::from_str::<RawOrigin>(raw.get()).ok());
    if origin.as_ref().and_then(|value| value.kind.as_deref()) == Some("channel") {
        return false;
    }
    obj.is_compact_summary == Some(true)
        || (claude_native_meta_record(obj) && !claude_native_local_command_meta_record(obj))
}

/// Provider facts live on lines the transcript surface never renders. Match
/// on the cheap discriminators first; only a matched line is re-parsed as a
/// JSON tree, so the hot path pays nothing for ordinary user/assistant rows.
fn extract_provider_facts(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    codex: &mut CodexFactState,
    claude: &mut ClaudeParseState,
    native_flavor: Option<NativeFlavor>,
) {
    if native_flavor == Some(NativeFlavor::Omp) {
        if is_omp_line(obj) {
            extract_omp_provider_facts(obj, line_offset, facts);
        }
        return;
    }
    if is_native_line(obj, native_flavor) {
        extract_pi_provider_facts(obj, line_offset, facts);
        return;
    }

    if obj.r#type.as_deref() == Some("session_meta") {
        extract_codex_delegation_metadata(obj, trimmed, line_offset, facts);
        return;
    }

    // Codex rollout lines carry their discriminator under `payload.type`;
    // these top-level types are Codex's alone.
    if matches!(
        obj.r#type.as_deref(),
        Some("event_msg") | Some("turn_context") | Some("compacted")
    ) {
        extract_codex_provider_facts(obj, trimmed, line_offset, facts, codex);
        return;
    }
    extract_claude_provider_facts(obj, trimmed, line_offset, facts, claude);
}

#[derive(Deserialize)]
struct ToolIntentInput {
    description: Option<String>,
    intent: Option<String>,
    i: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeToolUseResultMeta {
    agent_id: Option<String>,
    status: Option<String>,
    is_async: Option<bool>,
    description: Option<String>,
    resolved_model: Option<String>,
    model: Option<String>,
    output_file: Option<String>,
    total_tokens: Option<u64>,
    total_duration_ms: Option<u64>,
    total_tool_use_count: Option<u64>,
}

fn push_claude_fact(
    facts: &mut Vec<ParsedProviderFact>,
    kind: &str,
    at: DateTime<Utc>,
    source_offset: u64,
    payload: serde_json::Value,
) {
    facts.push(ParsedProviderFact {
        kind: kind.to_string(),
        at,
        source_offset,
        payload,
    });
}

fn claude_user_has_interrupt_marker(obj: &RawLine) -> bool {
    let Some(message) = obj.message.as_ref() else {
        return false;
    };
    let raw = message.content.get();
    if !raw.contains("[Request interrupted by user") {
        return false;
    }
    if let Ok(text) = serde_json::from_str::<String>(raw) {
        let trimmed = text.trim();
        return trimmed == "[Request interrupted by user]"
            || trimmed == "[Request interrupted by user for tool use]";
    }
    if let Ok(items) = serde_json::from_str::<Vec<ContentItem>>(raw) {
        return items.iter().any(|item| {
            item.r#type.as_deref() == Some("text")
                && item.text.as_deref().map(str::trim).is_some_and(|t| {
                    t == "[Request interrupted by user]"
                        || t == "[Request interrupted by user for tool use]"
                })
        });
    }
    false
}

fn push_claude_terminal_api_error(
    obj: &RawLine,
    message: &RawMessage,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let text = serde_json::from_str::<Vec<ContentItem>>(message.content.get())
        .ok()
        .map(|items| {
            items
                .iter()
                .filter(|item| item.r#type.as_deref() == Some("text"))
                .filter_map(|item| item.text.as_deref())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|text| !text.is_empty());
    let mut payload = serde_json::Map::new();
    payload.insert(
        "error".to_string(),
        Value::from(bounded_text(
            text.as_deref().unwrap_or("API request failed"),
            500,
        )),
    );
    if let Some(kind) = obj.error.as_ref().and_then(Value::as_str) {
        payload.insert("error_type".to_string(), Value::from(kind));
    }
    if let Some(status) = obj.api_error_status {
        payload.insert("status_code".to_string(), Value::from(status));
    }
    payload.insert("terminal".to_string(), Value::from(true));
    push_claude_fact(
        facts,
        "step.api_error",
        at,
        line_offset,
        Value::Object(payload),
    );
}

fn extract_claude_assistant_facts(
    obj: &RawLine,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Some(message) = obj.message.as_ref() else {
        return;
    };

    // A request Claude gave up on: the line is Claude's error sentence, not a
    // reply, and its zero usage under model `<synthetic>` is no model step.
    if obj.is_api_error_message == Some(true) {
        push_claude_terminal_api_error(obj, message, at, line_offset, facts);
        return;
    }

    if let Some(usage) = message
        .usage
        .as_deref()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw.get()).ok())
    {
        let mut payload = serde_json::Map::new();
        if let Some(model) = message.model_id.as_deref() {
            payload.insert("model".to_string(), Value::from(model));
        }
        if let Some(effort) = obj.effort.as_deref() {
            payload.insert("effort".to_string(), Value::from(effort));
        }
        if let Some(stop_reason) = non_empty_trimmed(message.stop_reason.as_deref()) {
            payload.insert("stop_reason".to_string(), Value::from(stop_reason));
        }
        for key in [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "output_tokens",
        ] {
            if let Some(count) = usage.get(key).and_then(|v| v.as_u64()) {
                payload.insert(key.to_string(), Value::from(count));
            }
        }
        if let Some(thinking) = usage
            .get("output_tokens_details")
            .and_then(|d| d.get("thinking_tokens"))
            .and_then(|v| v.as_u64())
        {
            payload.insert("thinking_tokens".to_string(), Value::from(thinking));
        }
        for key in ["service_tier", "speed"] {
            if let Some(text) = usage.get(key).and_then(|v| v.as_str()) {
                payload.insert(key.to_string(), Value::from(text));
            }
        }
        if payload.contains_key("output_tokens") {
            let context_tokens: u64 = [
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .filter_map(|key| payload.get(*key).and_then(|v| v.as_u64()))
            .sum();
            payload.insert("context_tokens".to_string(), Value::from(context_tokens));
            push_claude_fact(facts, "step.usage", at, line_offset, Value::Object(payload));
        }
    }

    let Ok(items) = serde_json::from_str::<Vec<ContentItem>>(message.content.get()) else {
        return;
    };

    let mut has_non_empty_text = false;
    let mut visible_thinking_chars = 0usize;
    let mut visible_thinking_blocks = 0usize;
    let mut withheld_thinking_blocks = 0usize;
    let mut tool_intents: Vec<serde_json::Value> = Vec::new();
    let mut last_checklist: Option<Value> = None;

    for item in &items {
        match item.r#type.as_deref() {
            Some("text") => {
                if item.text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                    has_non_empty_text = true;
                }
            }
            Some("thinking") => {
                let text = item.thinking.as_deref().unwrap_or("");
                if !text.trim().is_empty() {
                    visible_thinking_blocks += 1;
                    visible_thinking_chars =
                        visible_thinking_chars.saturating_add(text.chars().count());
                } else if item
                    .signature
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    withheld_thinking_blocks += 1;
                }
            }
            Some("redacted_thinking") => {
                withheld_thinking_blocks += 1;
            }
            Some("tool_use") => {
                if item
                    .name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("TodoWrite"))
                {
                    if let Some(raw_input) = item.input.as_deref() {
                        if let Ok(parsed) = serde_json::from_str::<Value>(raw_input.get()) {
                            if let Some(todos) = parsed.get("todos") {
                                let drafts = extract_checklist_from_array(
                                    todos,
                                    &["content", "title", "subject"],
                                );
                                if let Some(payload) = build_checklist_fact_payload(
                                    "replace",
                                    "TodoWrite",
                                    drafts,
                                    None,
                                    item.id.as_deref(),
                                ) {
                                    last_checklist = Some(payload);
                                }
                            }
                        }
                    }
                }
                if tool_intents.len() < 32 {
                    if let Some(raw_input) = item.input.as_deref() {
                        if let Ok(parsed_input) =
                            serde_json::from_str::<ToolIntentInput>(raw_input.get())
                        {
                            if let Some(intent) =
                                non_empty_trimmed(parsed_input.description.as_deref())
                                    .or_else(|| non_empty_trimmed(parsed_input.intent.as_deref()))
                                    .or_else(|| non_empty_trimmed(parsed_input.i.as_deref()))
                            {
                                let mut entry = serde_json::Map::new();
                                if let Some(id) = non_empty_trimmed(item.id.as_deref()) {
                                    entry.insert("tool_call_id".to_string(), Value::from(id));
                                }
                                if let Some(name) = non_empty_trimmed(item.name.as_deref()) {
                                    entry.insert("tool_name".to_string(), Value::from(name));
                                }
                                entry.insert(
                                    "intent".to_string(),
                                    Value::from(bounded_text(intent, 300)),
                                );
                                tool_intents.push(Value::Object(entry));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let total_thinking_blocks = visible_thinking_blocks + withheld_thinking_blocks;
    if total_thinking_blocks > 0 {
        let withheld = visible_thinking_blocks == 0 && withheld_thinking_blocks > 0;
        push_claude_fact(
            facts,
            "step.thinking",
            at,
            line_offset,
            serde_json::json!({
                "withheld": withheld,
                "block_count": total_thinking_blocks,
                "chars": visible_thinking_chars,
            }),
        );
    }

    if has_non_empty_text {
        if let Some(stop_reason) = non_empty_trimmed(message.stop_reason.as_deref()) {
            let phase = match stop_reason {
                "tool_use" => Some("commentary"),
                "end_turn" | "stop_sequence" | "max_tokens" => Some("final_answer"),
                _ => None,
            };
            if let Some(phase) = phase {
                push_claude_fact(
                    facts,
                    "message.phase",
                    at,
                    line_offset,
                    serde_json::json!({
                        "phase": phase,
                        "stop_reason": stop_reason,
                    }),
                );
            }
        }
    }

    if !tool_intents.is_empty() {
        let mut payload = serde_json::Map::new();
        if let Some(first) = tool_intents.first().and_then(Value::as_object) {
            for key in ["tool_call_id", "tool_name", "intent"] {
                if let Some(v) = first.get(key) {
                    payload.insert(key.to_string(), v.clone());
                }
            }
        }
        payload.insert("items".to_string(), Value::Array(tool_intents));
        push_claude_fact(
            facts,
            "tool.intent",
            at,
            line_offset,
            Value::Object(payload),
        );
    }

    if let Some(payload) = last_checklist {
        emit_checklist_fact(facts, at, line_offset, payload);
    }
}

fn emit_claude_task_notification_facts(
    notif_raw: &str,
    source: &str,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    _claude: &mut ClaudeParseState,
) {
    let notifications = parse_claude_task_notifications(notif_raw);
    let mut seen_in_line = HashSet::new();
    let mut unseen = Vec::new();
    for notif in notifications {
        if let Some(key) = claude_task_notification_dedupe_key(&notif) {
            if !seen_in_line.insert(key) {
                continue;
            }
        }
        unseen.push(notif);
    }
    let Some(first) = unseen.first() else {
        return;
    };
    let mut payload = match claude_task_notification_payload(first, source) {
        Value::Object(map) => map,
        _ => return,
    };
    if unseen.len() > 1 {
        // A batch of long Monitor events can pass the fact size cap, and a
        // fact over the cap is dropped whole. The extra items share what is
        // left: an event that does not fit is shortened, one that still does
        // not fit is counted.
        let budget = MAX_PROVIDER_FACT_PAYLOAD_CHARS - 256;
        let mut used = json_chars(&Value::Object(payload.clone()));
        let mut extra = Vec::new();
        let mut omitted = 0u64;
        for notif in unseen.iter().skip(1) {
            let mut item = claude_task_notification_payload(notif, source);
            let mut size = json_chars(&item);
            if used + size + 1 > budget {
                if let Some(event) = item.get("event").and_then(Value::as_str) {
                    let over = used + size + 1 - budget;
                    let keep = event.chars().count().saturating_sub(over * 2);
                    let shortened = format!("{}…", bounded_text(event, keep));
                    item["event"] = Value::String(shortened);
                    size = json_chars(&item);
                }
            }
            if used + size + 1 > budget {
                omitted += 1;
                continue;
            }
            used += size + 1;
            extra.push(item);
        }
        payload.insert("additional_items".to_string(), Value::Array(extra));
        if omitted > 0 {
            payload.insert("omitted_items".to_string(), Value::from(omitted));
        }
    }
    push_claude_fact(
        facts,
        "delegation.task_notification",
        at,
        line_offset,
        Value::Object(payload),
    );
}

fn extract_claude_provider_facts(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    claude: &mut ClaudeParseState,
) {
    let line_type = obj.r#type.as_deref().unwrap_or("");
    let subtype = obj.subtype.as_deref();

    if line_type == "assistant" {
        let Some(at) = obj.timestamp.as_deref().and_then(parse_timestamp) else {
            return;
        };
        extract_claude_assistant_facts(obj, at, line_offset, facts);
        return;
    }

    let wanted = match (line_type, subtype) {
        (
            "system",
            Some(
                "turn_duration"
                | "stop_hook_summary"
                | "scheduled_task_fire"
                | "away_summary"
                | "api_error"
                | "compact_boundary"
                | "microcompact_boundary",
            ),
        ) => true,
        (
            "ai-title" | "agent-name" | "custom-title" | "cost-state" | "permission-mode"
            | "worktree-state" | "queue-operation",
            _,
        ) => true,
        ("user", _) => {
            obj.tool_use_result.is_some()
                || claude_task_notification_content(obj).is_some()
                || claude_user_has_interrupt_marker(obj)
        }
        _ => false,
    };
    if !wanted {
        return;
    }

    let at = match obj.timestamp.as_deref().and_then(parse_timestamp) {
        Some(at) => at,
        None if matches!(line_type, "ai-title" | "agent-name" | "custom-title") => {
            DateTime::<Utc>::UNIX_EPOCH
        }
        None if matches!(
            line_type,
            "cost-state" | "permission-mode" | "worktree-state" | "queue-operation"
        ) =>
        {
            carried_clock()
        }
        None => return,
    };

    let Ok(value) = serde_json::from_slice::<serde_json::Value>(trimmed) else {
        return;
    };

    match (line_type, subtype) {
        ("system", Some("turn_duration")) => {
            let Some(duration_ms) = value.get("durationMs").and_then(|v| v.as_u64()) else {
                return;
            };
            let mut payload = serde_json::Map::new();
            payload.insert("duration_ms".to_string(), Value::from(duration_ms));
            if let Some(count) = value.get("messageCount").and_then(|v| v.as_u64()) {
                payload.insert("message_count".to_string(), Value::from(count));
            }
            for (wire, ours) in [
                ("pendingBackgroundAgentCount", "pending_background_agents"),
                ("pendingWorkflowCount", "pending_workflows"),
            ] {
                if let Some(count) = value.get(wire).and_then(|v| v.as_u64()) {
                    payload.insert(ours.to_string(), Value::from(count));
                }
            }
            push_claude_fact(
                facts,
                "turn.duration",
                at,
                line_offset,
                Value::Object(payload),
            );
            push_claude_fact(
                facts,
                "turn.end",
                at,
                line_offset,
                serde_json::json!({
                    "outcome": "completed",
                    "source": "turn_duration",
                    "duration_ms": duration_ms,
                }),
            );
            if let Some(pending_bg) = value
                .get("pendingBackgroundAgentCount")
                .and_then(|v| v.as_u64())
                .filter(|count| *count > 0)
            {
                let bg_payload = serde_json::json!({
                    "pending_background_agents": pending_bg,
                });
                push_claude_fact(
                    facts,
                    "delegation.background",
                    at,
                    line_offset,
                    bg_payload.clone(),
                );
                push_claude_fact(facts, "delegation.waiting", at, line_offset, bg_payload);
            }
        }
        ("system", Some("stop_hook_summary")) => {
            let prevented = value
                .get("preventedContinuation")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let outcome = if prevented {
                "stop_hook_continued"
            } else {
                "stop_hook_summary"
            };
            let mut payload = serde_json::Map::new();
            payload.insert("outcome".to_string(), Value::from(outcome));
            payload.insert("source".to_string(), Value::from("stop_hook_summary"));
            payload.insert("prevented_continuation".to_string(), Value::from(prevented));
            if let Some(stop_reason) = value
                .get("stopReason")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                payload.insert(
                    "stop_reason".to_string(),
                    Value::from(bounded_text(stop_reason, 255)),
                );
            }
            if let Some(count) = value.get("hookCount").and_then(Value::as_u64) {
                payload.insert("hook_count".to_string(), Value::from(count));
            }
            if let Some(has_output) = value.get("hasOutput").and_then(Value::as_bool) {
                payload.insert("has_output".to_string(), Value::from(has_output));
            }
            if let Some(tool_use_id) = value
                .get("toolUseID")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                payload.insert(
                    "tool_use_id".to_string(),
                    Value::from(bounded_text(tool_use_id, 255)),
                );
            }
            push_claude_fact(facts, "turn.end", at, line_offset, Value::Object(payload));
        }
        ("system", Some("scheduled_task_fire")) => {
            let mut payload = serde_json::Map::new();
            for (wire, ours, cap) in [
                ("taskId", "task_id", 255usize),
                ("taskKind", "task_kind", 64),
                ("cron", "cron", 128),
                ("cronKind", "cron_kind", 64),
                ("prompt", "prompt", 500),
                ("content", "content", 500),
            ] {
                if let Some(text) = value
                    .get(wire)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    payload.insert(ours.to_string(), Value::from(bounded_text(text, cap)));
                }
            }
            if !payload.is_empty() {
                push_claude_fact(
                    facts,
                    "delegation.scheduled",
                    at,
                    line_offset,
                    Value::Object(payload),
                );
            }
        }
        ("system", Some("away_summary")) => {
            if let Some(text) = value
                .get("content")
                .and_then(|v| v.as_str())
                .map(|t| t.trim_end_matches("(disable recaps in /config)").trim())
                .filter(|t| !t.is_empty())
            {
                push_claude_fact(
                    facts,
                    "session.recap",
                    at,
                    line_offset,
                    serde_json::json!({ "text": bounded_text(text, 2_000) }),
                );
            }
        }
        ("system", Some("api_error")) => {
            let mut payload = serde_json::Map::new();
            if let Some(error) = value.get("error").and_then(|v| v.as_str()) {
                payload.insert("error".to_string(), Value::from(bounded_text(error, 500)));
            }
            for (wire, ours) in [
                ("retryAttempt", "retry_attempt"),
                ("maxRetries", "max_retries"),
                ("retryInMs", "retry_in_ms"),
            ] {
                if let Some(count) = value.get(wire).and_then(|v| v.as_u64()) {
                    payload.insert(ours.to_string(), Value::from(count));
                }
            }
            if !payload.is_empty() {
                push_claude_fact(
                    facts,
                    "step.api_error",
                    at,
                    line_offset,
                    Value::Object(payload),
                );
            }
        }
        ("system", Some(sub @ ("compact_boundary" | "microcompact_boundary"))) => {
            let meta = value
                .get("compactMetadata")
                .or_else(|| value.get("microcompactMetadata"))
                .and_then(|v| v.as_object());
            let Some(meta) = meta else {
                return;
            };
            let mut payload = serde_json::Map::new();
            if let Some(trigger) = meta.get("trigger").and_then(|v| v.as_str()) {
                payload.insert("trigger".to_string(), Value::from(trigger));
            }
            for (wire, ours) in [
                ("preTokens", "pre_tokens"),
                ("postTokens", "post_tokens"),
                ("durationMs", "duration_ms"),
                ("tokensSaved", "tokens_saved"),
            ] {
                if let Some(count) = meta.get(wire).and_then(|v| v.as_u64()) {
                    payload.insert(ours.to_string(), Value::from(count));
                }
            }
            if sub == "microcompact_boundary" {
                payload.insert("boundary_kind".to_string(), Value::from("microcompact"));
            }
            let has_metric = [
                "pre_tokens",
                "post_tokens",
                "replacement_items",
                "tokens_saved",
            ]
            .iter()
            .any(|key| payload.contains_key(*key));
            if has_metric {
                push_claude_fact(
                    facts,
                    "context.compaction",
                    at,
                    line_offset,
                    Value::Object(payload),
                );
            }
        }
        ("ai-title", _) => {
            if let Some(title) = value
                .get("aiTitle")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                push_claude_fact(
                    facts,
                    "session.title",
                    at,
                    line_offset,
                    serde_json::json!({
                        "title": bounded_text(title, 255),
                        "source": "provider",
                    }),
                );
            }
        }
        // `/rename` (typed, or run from the Longhouse app) saves the session's
        // custom title; it is the user's own name for the session.
        ("custom-title", _) => {
            if let Some(title) = value
                .get("customTitle")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                push_claude_fact(
                    facts,
                    "session.title",
                    at,
                    line_offset,
                    serde_json::json!({
                        "title": bounded_text(title, 255),
                        "source": "user",
                    }),
                );
            }
        }
        ("agent-name", _) => {
            if let Some(name) = value
                .get("agentName")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                push_claude_fact(
                    facts,
                    "session.title",
                    at,
                    line_offset,
                    serde_json::json!({
                        "title": bounded_text(name, 255),
                        "source": "user",
                    }),
                );
            }
        }
        ("cost-state", _) => {
            let mut payload = serde_json::Map::new();
            if let Some(cost) = value.get("totalCostUSD").and_then(Value::as_f64) {
                if cost.is_finite() {
                    payload.insert("total_cost_usd".to_string(), Value::from(cost));
                }
            }
            for (wire, ours) in [
                ("totalDuration", "total_duration_ms"),
                ("totalAPIDuration", "total_api_duration_ms"),
                (
                    "totalAPIDurationWithoutRetries",
                    "total_api_duration_no_retries_ms",
                ),
                ("totalToolDuration", "total_tool_duration_ms"),
                ("totalLinesAdded", "lines_added"),
                ("totalLinesRemoved", "lines_removed"),
            ] {
                if let Some(count) = value.get(wire).and_then(Value::as_u64) {
                    payload.insert(ours.to_string(), Value::from(count));
                }
            }
            if let Some(unknown) = value.get("hasUnknownModelCost").and_then(Value::as_bool) {
                payload.insert("has_unknown_model_cost".to_string(), Value::from(unknown));
            }
            if let Some(model_usage) = value.get("modelUsage").filter(|v| v.is_object()) {
                if let Ok(serialized) = serde_json::to_string(model_usage) {
                    if serialized.len() <= 4_096 {
                        payload.insert("model_usage".to_string(), model_usage.clone());
                    }
                }
            }
            if !payload.is_empty() {
                push_claude_fact(
                    facts,
                    "session.cost",
                    at,
                    line_offset,
                    Value::Object(payload),
                );
            }
        }
        ("permission-mode", _) => {
            if let Some(mode) = value
                .get("permissionMode")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                push_claude_fact(
                    facts,
                    "session.permission_mode",
                    at,
                    line_offset,
                    serde_json::json!({ "permission_mode": bounded_text(mode, 64) }),
                );
            }
        }
        ("worktree-state", _) => {
            if let Some(ws) = value.get("worktreeSession") {
                let mut payload = serde_json::Map::new();
                if let Some(ws_obj) = ws.as_object() {
                    payload.insert("active".to_string(), Value::from(true));
                    for (wire, ours, cap) in [
                        ("worktreePath", "worktree_path", 512usize),
                        ("worktreeBranch", "worktree_branch", 255),
                        ("worktreeName", "worktree_name", 255),
                        ("originalCwd", "original_cwd", 512),
                    ] {
                        if let Some(text) = ws_obj
                            .get(wire)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            payload.insert(ours.to_string(), Value::from(bounded_text(text, cap)));
                        }
                    }
                } else if ws.is_null() {
                    payload.insert("active".to_string(), Value::from(false));
                }
                if !payload.is_empty() {
                    push_claude_fact(
                        facts,
                        "session.worktree",
                        at,
                        line_offset,
                        Value::Object(payload),
                    );
                }
            }
        }
        ("queue-operation", _) => {
            let op = obj.operation.as_deref().unwrap_or("");
            let content_str = value.get("content").and_then(Value::as_str);
            let has_task_notif =
                content_str.is_some_and(|text| !parse_claude_task_notifications(text).is_empty());
            if op == "enqueue" || has_task_notif {
                let mut payload = serde_json::Map::new();
                if !op.is_empty() {
                    payload.insert("operation".to_string(), Value::from(bounded_text(op, 64)));
                }
                payload.insert(
                    "absorbed_task_notification".to_string(),
                    Value::from(has_task_notif),
                );
                if let Some(reason) = obj.reason.as_deref().filter(|s| !s.trim().is_empty()) {
                    payload.insert("reason".to_string(), Value::from(bounded_text(reason, 255)));
                }
                if let Some(delivery_id) = value
                    .get("deliveryId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    payload.insert(
                        "delivery_id".to_string(),
                        Value::from(bounded_text(delivery_id, 255)),
                    );
                }
                push_claude_fact(
                    facts,
                    "input.queue",
                    at,
                    line_offset,
                    Value::Object(payload),
                );
            }
            // `remove` repeats an `enqueue` it absorbed: only the records that
            // become rows (enqueue, popAll) carry the notice's facts.
            if has_task_notif && matches!(op, "enqueue" | "popAll") {
                if let Some(text) = content_str {
                    emit_claude_task_notification_facts(
                        text,
                        "queue_operation",
                        at,
                        line_offset,
                        facts,
                        claude,
                    );
                }
            }
        }
        ("user", _) => {
            if let Some(notif_raw) = claude_task_notification_content(obj) {
                emit_claude_task_notification_facts(
                    &notif_raw,
                    "user_message",
                    at,
                    line_offset,
                    facts,
                    claude,
                );
            }
            if let Some(raw_result) = obj.tool_use_result.as_deref() {
                if let Ok(meta) = serde_json::from_str::<ClaudeToolUseResultMeta>(raw_result.get())
                {
                    if let Some(agent_id) = non_empty_trimmed(meta.agent_id.as_deref()) {
                        let parent_tool_call_id = obj
                            .message
                            .as_ref()
                            .and_then(|msg| {
                                serde_json::from_str::<Vec<ContentItem>>(msg.content.get()).ok()
                            })
                            .and_then(|items| {
                                items.into_iter().find_map(|item| {
                                    (item.r#type.as_deref() == Some("tool_result"))
                                        .then_some(item.tool_use_id)
                                        .flatten()
                                        .filter(|id| !id.trim().is_empty())
                                })
                            });
                        let mut child_meta = serde_json::Map::new();
                        child_meta.insert(
                            "agent_id".to_string(),
                            Value::from(bounded_text(agent_id, 128)),
                        );
                        if let Some(status) = non_empty_trimmed(meta.status.as_deref()) {
                            child_meta.insert(
                                "status".to_string(),
                                Value::from(bounded_text(status, 64)),
                            );
                        }
                        if let Some(is_async) = meta.is_async {
                            child_meta.insert("is_async".to_string(), Value::from(is_async));
                        }
                        if let Some(description) = non_empty_trimmed(meta.description.as_deref()) {
                            child_meta.insert(
                                "description".to_string(),
                                Value::from(bounded_text(description, 255)),
                            );
                        }
                        if let Some(model) = non_empty_trimmed(meta.resolved_model.as_deref())
                            .or_else(|| non_empty_trimmed(meta.model.as_deref()))
                        {
                            child_meta
                                .insert("model".to_string(), Value::from(bounded_text(model, 128)));
                        }
                        if let Some(output_file) = non_empty_trimmed(meta.output_file.as_deref()) {
                            child_meta.insert(
                                "output_file".to_string(),
                                Value::from(bounded_text(output_file, 512)),
                            );
                        }
                        if let Some(tokens) = meta.total_tokens {
                            child_meta.insert("total_tokens".to_string(), Value::from(tokens));
                        }
                        if let Some(duration_ms) = meta.total_duration_ms {
                            child_meta
                                .insert("total_duration_ms".to_string(), Value::from(duration_ms));
                        }
                        if let Some(tool_uses) = meta.total_tool_use_count {
                            child_meta
                                .insert("total_tool_use_count".to_string(), Value::from(tool_uses));
                        }
                        let mut child = serde_json::Map::new();
                        child.insert(
                            "provider_session_id".to_string(),
                            Value::from(bounded_text(agent_id, 255)),
                        );
                        if let Some(tool_call_id) = parent_tool_call_id {
                            child.insert(
                                "parent_tool_call_id".to_string(),
                                Value::from(bounded_text(&tool_call_id, 255)),
                            );
                        }
                        child.insert("metadata".to_string(), Value::Object(child_meta));
                        push_claude_fact(
                            facts,
                            "delegation.spawn",
                            at,
                            line_offset,
                            serde_json::json!({ "children": [Value::Object(child)] }),
                        );
                    }
                }
                if let Ok(result_val) = serde_json::from_str::<Value>(raw_result.get()) {
                    let parent_tool_call_id = obj
                        .message
                        .as_ref()
                        .and_then(|msg| {
                            serde_json::from_str::<Vec<ContentItem>>(msg.content.get()).ok()
                        })
                        .and_then(|items| {
                            items.into_iter().find_map(|item| {
                                (item.r#type.as_deref() == Some("tool_result"))
                                    .then_some(item.tool_use_id)
                                    .flatten()
                                    .filter(|id| !id.trim().is_empty())
                            })
                        });
                    if let Some(task) = result_val.get("task").and_then(Value::as_object) {
                        let id = task.get("id").and_then(json_string_or_number);
                        let title = task
                            .get("subject")
                            .or_else(|| task.get("title"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        if id.is_some() && title.is_some() {
                            let status = task
                                .get("status")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                                .or_else(|| Some("pending".to_string()));
                            let active_title = task
                                .get("activeForm")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if let Some(payload) = build_checklist_fact_payload(
                                "upsert",
                                "TaskCreate",
                                vec![ChecklistItemDraft {
                                    id,
                                    title,
                                    status,
                                    active_title,
                                    group: None,
                                }],
                                None,
                                parent_tool_call_id.as_deref(),
                            ) {
                                emit_checklist_fact(facts, at, line_offset, payload);
                            }
                        }
                    } else if result_val.get("success").and_then(Value::as_bool) != Some(false) {
                        if let Some(task_id) =
                            result_val.get("taskId").and_then(json_string_or_number)
                        {
                            let status = result_val
                                .get("statusChange")
                                .and_then(|sc| sc.get("to"))
                                .or_else(|| result_val.get("status"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let title = result_val
                                .get("subject")
                                .or_else(|| result_val.get("title"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let active_title = result_val
                                .get("activeForm")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            if let Some(payload) = build_checklist_fact_payload(
                                "upsert",
                                "TaskUpdate",
                                vec![ChecklistItemDraft {
                                    id: Some(task_id),
                                    title,
                                    status,
                                    active_title,
                                    group: None,
                                }],
                                None,
                                parent_tool_call_id.as_deref(),
                            ) {
                                emit_checklist_fact(facts, at, line_offset, payload);
                            }
                        }
                    }
                }
            }
            if claude_user_has_interrupt_marker(obj) {
                push_claude_fact(
                    facts,
                    "turn.end",
                    at,
                    line_offset,
                    serde_json::json!({
                        "outcome": "interrupted",
                        "source": "user_interrupt",
                    }),
                );
            }
        }
        _ => {}
    }
}

fn is_pi_line(obj: &RawLine) -> bool {
    matches!(
        obj.r#type.as_deref(),
        Some(
            "session"
                | "message"
                | "model_change"
                | "thinking_level_change"
                | "compaction"
                | "branch_summary"
                | "custom"
                | "custom_message"
                | "label"
                | "session_info",
        )
    )
}

fn is_omp_line(obj: &RawLine) -> bool {
    matches!(
        obj.r#type.as_deref(),
        Some(
            "title"
                | "session"
                | "message"
                | "model_change"
                | "thinking_level_change"
                | "service_tier_change"
                | "compaction"
                | "branch_summary"
                | "custom"
                | "custom_message"
                | "label"
                | "session_info"
                | "title_change"
                | "reset_boundary"
                | "session_init"
                | "mode_change"
                | "ttsr_injection"
                | "credential_pin"
        )
    )
}

fn is_native_line(obj: &RawLine, native_flavor: Option<NativeFlavor>) -> bool {
    match native_flavor {
        Some(NativeFlavor::Omp) => is_omp_line(obj),
        Some(NativeFlavor::Pi) => is_pi_line(obj),
        None => is_pi_line(obj),
    }
}

fn pi_timestamp(obj: &RawLine) -> DateTime<Utc> {
    obj.timestamp
        .as_deref()
        .and_then(parse_timestamp)
        .or_else(|| {
            obj.message
                .as_ref()
                .and_then(|message| message.timestamp.as_ref().and_then(Value::as_i64))
                .and_then(DateTime::<Utc>::from_timestamp_millis)
        })
        .map_or_else(carried_clock, observed_clock)
}

fn pi_blocks(raw: &RawValue) -> Vec<Value> {
    match serde_json::from_str::<Value>(raw.get()).ok() {
        Some(Value::Array(items)) => items,
        Some(Value::String(text)) => vec![json!({"type": "text", "text": text})],
        Some(value) => vec![value],
        None => Vec::new(),
    }
}

fn pi_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.trim().is_empty()).then(|| text.to_string()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .filter(|text| !text.trim().is_empty())
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

/// OMP folds an `@<image>` file argument into the user message as a
/// `<file name="...">[Image: ...]</file>` line beside the image block. The
/// image block already becomes the row's marker and media, so the tag (and
/// the staged path it names) is not something the user wrote.
fn strip_omp_image_file_tags(text: &str) -> String {
    const OPEN: &str = "<file name=\"";
    const CLOSE: &str = "</file>";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        let after_open = &rest[start..];
        let Some(tag_end) = after_open.find("\">") else {
            break;
        };
        let body = &after_open[tag_end + 2..];
        let Some(close) = body.find(CLOSE) else { break };
        if !body[..close].starts_with("[Image:") {
            out.push_str(&rest[..start + tag_end + 2]);
            rest = body;
            continue;
        }
        out.push_str(&rest[..start]);
        rest = &body[close + CLOSE.len()..];
        rest = rest.strip_prefix('\n').unwrap_or(rest);
    }
    out.push_str(rest);
    out
}

/// A tool result's text as the timeline shows it: its text blocks, an image
/// placeholder per image, or a marker when it has neither.
fn pi_tool_result_output(blocks: Vec<Value>, is_error: bool) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if let Some(text) = block.get("text").and_then(Value::as_str) {
            if !text.trim().is_empty() {
                parts.push(text.to_string());
            }
        } else if let Some(placeholder) = pi_image_placeholder(&block, true) {
            parts.push(placeholder);
        }
    }
    if !parts.is_empty() {
        parts.join("\n")
    } else if is_error {
        "[tool error]".to_string()
    } else {
        EMPTY_TOOL_RESULT_PLACEHOLDER.to_string()
    }
}

fn pi_image_placeholder(value: &Value, result: bool) -> Option<String> {
    if value.get("type").and_then(Value::as_str) != Some("image") {
        return None;
    }
    let mime = value
        .get("mimeType")
        .and_then(Value::as_str)
        .filter(|mime| !mime.trim().is_empty())
        .unwrap_or("image");
    // The provider's own pointer (`blob:sha256:...`) stays in the raw line for
    // the media lane. It is never row content: the terminal showed an image,
    // not an internal reference, and a served row that quotes one is a leak of
    // provider internals that no client can resolve.
    Some(if result {
        format!("[image result: {mime}]")
    } else {
        format!("[image attached: {mime}]")
    })
}

fn pi_raw_value(value: &Value) -> Option<Box<RawValue>> {
    RawValue::from_string(value.to_string()).ok()
}

#[allow(clippy::too_many_arguments)]
fn push_pi_event(
    obj: &RawLine,
    session_id: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    first_raw_line: &mut bool,
    suffix: &str,
    role: Role,
    content_text: Option<String>,
    tool_name: Option<String>,
    tool_input_json: Option<Box<RawValue>>,
    tool_output_text: Option<String>,
    tool_call_id: Option<String>,
    raw_type: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let base_id = obj
        .id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("pi-offset-{line_offset}"));
    let uuid = if suffix.is_empty() || *first_raw_line {
        base_id
    } else {
        format!("{base_id}-{suffix}")
    };
    events.push(ParsedEvent {
        item: Default::default(),
        uuid,
        parent_uuid: obj.parent_id.clone(),
        session_id: session_id.to_string(),
        timestamp,
        role,
        content_text,
        tool_name,
        tool_input_json,
        tool_output_text,
        tool_call_id,
        source_offset: line_offset,
        raw_type: raw_type.to_string(),
        raw_line: if *first_raw_line {
            *first_raw_line = false;
            Some(raw_line.to_string())
        } else {
            None
        },
    });
}

fn extract_pi_message_events(
    obj: &RawLine,
    message: &RawMessage,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let timestamp = pi_timestamp(obj);
    let mut first_raw_line = true;
    let role = message.role.as_deref().unwrap_or("");
    match role {
        "user" | "assistant" => {
            let blocks = pi_blocks(&message.content);
            // One user message is one timeline row. Pi/OMP archives a pasted
            // image as an extra `image` content block beside the text, and each
            // block used to become its own user event — rendering the same
            // prompt as two `you` bubbles. The image marker joins the message
            // content here; the raw line keeps the provider pointer untouched
            // for the media lane.
            if role == "user" {
                let mut parts: Vec<String> = Vec::new();
                for block in &blocks {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                let text = strip_omp_image_file_tags(text);
                                if !text.trim().is_empty() {
                                    parts.push(text);
                                }
                            }
                        }
                        "image" => {
                            if let Some(marker) = pi_image_placeholder(block, false) {
                                parts.push(marker);
                            }
                        }
                        _ => {}
                    }
                }
                let content = parts.join("\n\n");
                if !content.trim().is_empty() {
                    push_pi_event(
                        obj,
                        session_id,
                        timestamp,
                        line_offset,
                        raw_line,
                        &mut first_raw_line,
                        "",
                        Role::User,
                        Some(content),
                        None,
                        None,
                        None,
                        None,
                        "pi_user",
                        events,
                    );
                }
                return;
            }
            for (index, block) in blocks.into_iter().enumerate() {
                let kind = block.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "text" => {
                        let Some(text) = block.get("text").and_then(Value::as_str) else {
                            continue;
                        };
                        if text.trim().is_empty() {
                            continue;
                        }
                        let suffix = if index == 0 {
                            String::new()
                        } else {
                            format!("text-{index}")
                        };
                        push_pi_event(
                            obj,
                            session_id,
                            timestamp,
                            line_offset,
                            raw_line,
                            &mut first_raw_line,
                            &suffix,
                            Role::Assistant,
                            Some(text.to_string()),
                            None,
                            None,
                            None,
                            None,
                            if role == "user" {
                                "pi_user"
                            } else {
                                "pi_assistant"
                            },
                            events,
                        );
                    }
                    "thinking" => {
                        let text = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|text| !text.trim().is_empty());
                        // A signature with no text is reasoning the provider
                        // withheld: a row with no text, so it is not lost.
                        if text.is_none()
                            && block
                                .get("thinkingSignature")
                                .and_then(Value::as_str)
                                .is_none_or(|signature| signature.is_empty())
                        {
                            continue;
                        }
                        push_pi_event(
                            obj,
                            session_id,
                            timestamp,
                            line_offset,
                            raw_line,
                            &mut first_raw_line,
                            &format!("thinking-{index}"),
                            Role::System,
                            text.map(str::to_string),
                            None,
                            None,
                            None,
                            None,
                            "pi_thinking",
                            events,
                        );
                    }
                    "image" => {
                        let Some(text) = pi_image_placeholder(&block, false) else {
                            continue;
                        };
                        push_pi_event(
                            obj,
                            session_id,
                            timestamp,
                            line_offset,
                            raw_line,
                            &mut first_raw_line,
                            &format!("image-{index}"),
                            Role::Assistant,
                            Some(text),
                            None,
                            None,
                            None,
                            None,
                            "pi_image",
                            events,
                        );
                    }
                    "toolCall" => {
                        let Some(name) = block.get("name").and_then(Value::as_str) else {
                            continue;
                        };
                        let call_id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.trim().is_empty())
                            .map(str::to_string);
                        let call_suffix = call_id.clone().unwrap_or_else(|| index.to_string());
                        push_pi_event(
                            obj,
                            session_id,
                            timestamp,
                            line_offset,
                            raw_line,
                            &mut first_raw_line,
                            &format!("tool-{call_suffix}"),
                            Role::Assistant,
                            None,
                            Some(name.to_string()),
                            block.get("arguments").and_then(pi_raw_value),
                            None,
                            call_id,
                            "pi_tool_call",
                            events,
                        );
                    }
                    _ => {}
                }
            }
        }
        "toolResult" => {
            let output =
                pi_tool_result_output(pi_blocks(&message.content), message.is_error == Some(true));
            push_pi_event(
                obj,
                session_id,
                timestamp,
                line_offset,
                raw_line,
                &mut first_raw_line,
                "",
                Role::Tool,
                None,
                message.tool_name.clone(),
                None,
                Some(output),
                message.tool_call_id.clone(),
                "pi_tool_result",
                events,
            );
        }
        "custom" | "custom_message" => {
            let content = serde_json::from_str::<Value>(message.content.get())
                .ok()
                .and_then(|value| pi_value_text(&value));
            push_pi_event(
                obj,
                session_id,
                timestamp,
                line_offset,
                raw_line,
                &mut first_raw_line,
                "",
                Role::System,
                content,
                None,
                None,
                None,
                None,
                if role == "custom" {
                    "pi_custom"
                } else {
                    "pi_custom_message"
                },
                events,
            );
        }
        "bashExecution" => {
            let text = message
                .command
                .as_deref()
                .map(|command| match message.output.as_deref() {
                    Some(output) if !output.is_empty() => format!("Ran `{command}`\n{output}"),
                    _ => format!("Ran `{command}`"),
                });
            push_pi_event(
                obj,
                session_id,
                timestamp,
                line_offset,
                raw_line,
                &mut first_raw_line,
                "",
                Role::System,
                text,
                None,
                None,
                None,
                None,
                "pi_bash_execution",
                events,
            );
        }
        "branchSummary" | "compactionSummary" => {
            let text = message.summary.clone().or_else(|| {
                serde_json::from_str::<Value>(message.content.get())
                    .ok()
                    .and_then(|value| pi_value_text(&value))
            });
            push_pi_event(
                obj,
                session_id,
                timestamp,
                line_offset,
                raw_line,
                &mut first_raw_line,
                "",
                Role::System,
                text,
                None,
                None,
                None,
                None,
                if role == "branchSummary" {
                    "pi_branch_summary"
                } else {
                    "pi_compaction_summary"
                },
                events,
            );
        }
        // Pi records what the model was given as a message of its own: the
        // system prompt (`content`, `sections`) and the tool definitions
        // (`toolsAdded`), first at the head of the session and again wherever
        // either changes. That is the provider's state, not something said in
        // the conversation, so it makes no event. The source line stays
        // archived, and the next message keeps this line's id as its parent.
        "system" => {}
        _ => {}
    }
}

fn model_change_text(obj: &RawLine, omp: bool) -> Option<String> {
    let (provider, model) = if omp {
        (
            obj.message
                .as_ref()
                .and_then(|message| message.provider.as_deref())
                .or(obj.provider.as_deref()),
            obj.message
                .as_ref()
                .and_then(|message| message.model_id.as_deref())
                .or(obj.model_id.as_deref()),
        )
    } else {
        (obj.provider.as_deref(), obj.model_id.as_deref())
    };
    Some(format!(
        "Model changed to {}/{}",
        provider.unwrap_or("unknown"),
        model.unwrap_or("unknown")
    ))
}

fn extract_pi_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let timestamp = pi_timestamp(obj);
    let mut first_raw_line = true;
    match obj.r#type.as_deref() {
        Some("message") => {
            if let Some(message) = obj.message.as_ref() {
                let start = events.len();
                extract_pi_message_events(obj, message, session_id, line_offset, raw_line, events);
                if message.role.as_deref() == Some("assistant") {
                    assert_pi_assistant_items(
                        message,
                        session_id,
                        timestamp,
                        line_offset,
                        start,
                        events,
                    );
                }
            }
        }
        Some("session") => {}
        Some("model_change") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            model_change_text(obj, false),
            None,
            None,
            None,
            None,
            "pi_model_change",
            events,
        ),
        Some("thinking_level_change") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.thinking_level
                .as_ref()
                .map(|level| format!("Thinking level: {level}")),
            None,
            None,
            None,
            None,
            "pi_thinking_level_change",
            events,
        ),
        Some("compaction") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.summary
                .clone()
                .or_else(|| Some("Conversation compacted".to_string())),
            None,
            None,
            None,
            None,
            "pi_compaction",
            events,
        ),
        Some("branch_summary") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.summary.clone(),
            None,
            None,
            None,
            None,
            "pi_branch_summary",
            events,
        ),
        Some("custom") | Some("custom_message") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.content.as_ref().and_then(pi_value_text),
            None,
            None,
            None,
            None,
            if obj.r#type.as_deref() == Some("custom") {
                "pi_custom"
            } else {
                "pi_custom_message"
            },
            events,
        ),
        Some("label") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.label.clone().map(|label| format!("Label: {label}")),
            None,
            None,
            None,
            None,
            "pi_label",
            events,
        ),
        Some("session_info") => push_pi_event(
            obj,
            session_id,
            timestamp,
            line_offset,
            raw_line,
            &mut first_raw_line,
            "",
            Role::System,
            obj.name.clone().map(|name| format!("Session: {name}")),
            None,
            None,
            None,
            None,
            "pi_session_info",
            events,
        ),
        _ => {}
    }
}

/// Pi and OMP item facts, read from the assistant message the rows came from:
/// its `stopReason` splits commentary (`toolUse`) from the answer (`stop`) and
/// says whether and why the turn ended; OMP states each call's purpose.
fn assert_pi_assistant_items(
    message: &RawMessage,
    session_id: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    start: usize,
    events: &mut Vec<ParsedEvent>,
) {
    let stop_reason = message.stop_reason.as_deref();
    let phase = phase_from_stop_reason(stop_reason);
    let intents: std::collections::HashMap<String, String> =
        serde_json::from_str::<Vec<Value>>(message.content.get())
            .unwrap_or_default()
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("toolCall"))
            .filter_map(|block| {
                let id = block.get("id").and_then(Value::as_str)?;
                let intent = block
                    .get("intent")
                    .and_then(Value::as_str)
                    .or_else(|| block.pointer("/arguments/i").and_then(Value::as_str))?;
                Some((id.to_string(), intent.to_string()))
            })
            .collect();
    for event in &mut events[start..] {
        if event.raw_type.ends_with("_thinking") {
            event.item = ItemFacts::reasoning(if event.content_text.is_some() {
                Visibility::Full
            } else {
                Visibility::Withheld
            });
        } else if event.role == Role::Assistant && event.tool_name.is_none() {
            if let Some(phase) = &phase {
                event.item = phase.clone();
            }
        } else if let Some(intent) = event
            .tool_call_id
            .as_ref()
            .filter(|_| event.role == Role::Assistant)
            .and_then(|id| intents.get(id))
        {
            event.item = ItemFacts::intent(Some(intent));
        }
    }
    let reason = match stop_reason {
        Some("stop") => EndReason::Completed,
        Some("aborted") => EndReason::Aborted,
        Some("error") => EndReason::Error,
        Some("length") => EndReason::Length,
        _ => return,
    };
    let uuid = events[start..]
        .first()
        .map(|event| format!("{}-turn-end", event.uuid))
        .unwrap_or_else(|| format!("line-{line_offset}-turn-end"));
    events.push(turn_end_event(
        uuid,
        None,
        session_id,
        timestamp,
        line_offset,
        None,
        reason,
        "pi_turn_end",
    ));
}

fn extract_omp_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let start = events.len();
    let known = is_omp_line(obj);
    if known && push_omp_tool_start_event(obj, session_id, line_offset, raw_line, events) {
        // Announced tool call; the shared rename below still applies.
    } else if known && push_omp_job_result_event(obj, session_id, line_offset, raw_line, events) {
        // A background job's last frame settles its call's result.
    } else if known {
        if obj.r#type.as_deref() == Some("model_change") {
            let mut first_raw_line = true;
            push_pi_event(
                obj,
                session_id,
                pi_timestamp(obj),
                line_offset,
                raw_line,
                &mut first_raw_line,
                "",
                Role::System,
                model_change_text(obj, true),
                None,
                None,
                None,
                None,
                "pi_model_change",
                events,
            );
        } else {
            // OMP shares the proven content-block projection with Pi, but its
            // event namespace remains distinct for downstream taxonomy.
            extract_pi_events(obj, session_id, line_offset, raw_line, events);
        }
    }
    if events.len() == start {
        let event_type = obj.r#type.as_deref();
        let is_valid_header = match event_type {
            Some("session") => {
                obj.id.as_deref().is_some_and(|id| !id.trim().is_empty())
                    && obj.cwd.as_deref().is_some_and(|cwd| !cwd.trim().is_empty())
            }
            Some("title") => obj
                .title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty()),
            _ => false,
        };
        let lifecycle_record = matches!(
            event_type,
            Some("title_change")
                | Some("reset_boundary")
                | Some("session_init")
                | Some("mode_change")
                | Some("service_tier_change")
                | Some("ttsr_injection")
                | Some("credential_pin")
        );
        if is_valid_header {
            // Session and title headers are represented by metadata/provider
            // facts. Their source lines remain archived verbatim.
        } else if lifecycle_record {
            push_omp_record_event(obj, session_id, line_offset, raw_line, false, events);
        } else {
            push_omp_record_event(obj, session_id, line_offset, raw_line, true, events);
        }
    }
    for event in &mut events[start..] {
        if let Some(pi_type) = event.raw_type.strip_prefix("pi_") {
            event.raw_type = format!("omp_{pi_type}");
        }
        if let Some(pi_id) = event.uuid.strip_prefix("pi-offset-") {
            event.uuid = format!("omp-offset-{pi_id}");
        }
    }
}

/// OMP 19 writes `{type:"custom", customType:"tool_execution_start",
/// data:{toolCallId, toolName, args, intent?, startedAt}}` the moment a tool
/// starts. A Cursor-backed turn writes nothing else until the turn ends, so
/// this is the only durable sign of its tools while it runs. The row is a
/// provisional tool call (`item.kind = tool_start`); its `args` are a trimmed
/// summary, so readers keep the complete call from the final message instead
/// once it lands. Returns false when the record is not a usable tool start.
fn push_omp_tool_start_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) -> bool {
    if obj.r#type.as_deref() != Some("custom")
        || obj.custom_type.as_deref() != Some("tool_execution_start")
    {
        return false;
    }
    let Some(data) = obj
        .data
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
    else {
        return false;
    };
    let non_blank = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (Some(tool_name), Some(call_id)) = (non_blank("toolName"), non_blank("toolCallId")) else {
        return false;
    };
    let timestamp = non_blank("startedAt")
        .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
        .map(|at| at.with_timezone(&Utc))
        .unwrap_or_else(|| pi_timestamp(obj));
    let mut first_raw_line = true;
    push_pi_event(
        obj,
        session_id,
        timestamp,
        line_offset,
        raw_line,
        &mut first_raw_line,
        "",
        Role::Assistant,
        None,
        Some(tool_name),
        data.get("args")
            .filter(|args| args.is_object())
            .and_then(pi_raw_value),
        None,
        Some(call_id),
        "pi_tool_execution_start",
        events,
    );
    if let Some(event) = events.last_mut() {
        event.item = ItemFacts {
            kind: Some(crate::pipeline::items::ItemKind::ToolStart),
            ..ItemFacts::intent(non_blank("intent").as_deref())
        };
    }
    true
}

/// OMP 19.4.9 writes `{type:"custom", customType:"job_result",
/// data:{toolCallId, toolName, result:{content, details, isError}}}` when a
/// call that went to the background settles after it returned. The call's own
/// `toolResult` only says the job started ("Backgrounded early ..."); OMP's
/// transcript settles the call's card with this frame instead. The row is a
/// tool result on the same call id, so it replaces the earlier one wherever
/// results pair by id. Returns false when the record is not a usable result.
fn push_omp_job_result_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) -> bool {
    if obj.r#type.as_deref() != Some("custom") || obj.custom_type.as_deref() != Some("job_result") {
        return false;
    }
    let Some(data) = obj
        .data
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
    else {
        return false;
    };
    let non_blank = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let (Some(tool_name), Some(call_id)) = (non_blank("toolName"), non_blank("toolCallId")) else {
        return false;
    };
    let Some(result) = data.get("result").filter(|result| result.is_object()) else {
        return false;
    };
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        return false;
    };
    let is_error = result.get("isError").and_then(Value::as_bool) == Some(true);
    let output = pi_tool_result_output(blocks.clone(), is_error);
    let mut first_raw_line = true;
    push_pi_event(
        obj,
        session_id,
        pi_timestamp(obj),
        line_offset,
        raw_line,
        &mut first_raw_line,
        "",
        Role::Tool,
        None,
        Some(tool_name),
        None,
        Some(output),
        Some(call_id),
        "pi_job_result",
        events,
    );
    true
}

fn omp_type_token(event_type: Option<&str>) -> String {
    let token = event_type.unwrap_or("record");
    let token: String = token
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let token = token.trim_matches('_');
    if token.is_empty() {
        "record".to_string()
    } else {
        bounded_text(token, 64)
    }
}

fn push_omp_record_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    unknown: bool,
    events: &mut Vec<ParsedEvent>,
) {
    let token = omp_type_token(obj.r#type.as_deref());
    let raw_type = if unknown {
        format!("omp_unknown_{token}")
    } else {
        format!("omp_{token}")
    };
    events.push(ParsedEvent {
        item: Default::default(),
        uuid: obj
            .id
            .as_deref()
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("omp-offset-{line_offset}")),
        parent_uuid: obj.parent_id.clone(),
        session_id: session_id.to_string(),
        timestamp: pi_timestamp(obj),
        role: Role::System,
        content_text: None,
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type,
        raw_line: Some(raw_line.to_string()),
    });
}

/// The `raw_type` of the notice for a transcript line that is not UTF-8.
pub(crate) const UNREADABLE_LINE_TYPE: &str = "longhouse_unreadable_line";

/// The visible notice for a transcript line that is not UTF-8 text. The line
/// cannot be parsed, but its raw bytes ship and stay in the archive.
fn unreadable_line_event(session_id: &str, line_offset: u64, byte_len: usize) -> ParsedEvent {
    ParsedEvent {
        item: Default::default(),
        uuid: Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("longhouse:unreadable-line:{session_id}:{line_offset}").as_bytes(),
        )
        .to_string(),
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp: carried_clock(),
        role: Role::System,
        content_text: Some(format!(
            "A transcript line that was not valid text ({byte_len} bytes) could not be shown. Its raw bytes are kept in the archive."
        )),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: UNREADABLE_LINE_TYPE.to_string(),
        raw_line: None,
    }
}

/// The visible notice for a source record the Machine Agent could not ship
/// because it was over the host's per-record limit.
fn skipped_record_event(session_id: &str, line_offset: u64, raw_line: &str) -> ParsedEvent {
    let skipped_bytes = serde_json::from_str::<Value>(raw_line)
        .ok()
        .and_then(|value| value.get("skipped_bytes").and_then(Value::as_u64));
    let size = skipped_bytes
        .map(|bytes| format!(" ({:.1} MiB)", bytes as f64 / (1024.0 * 1024.0)))
        .unwrap_or_default();
    ParsedEvent {
        item: Default::default(),
        uuid: Uuid::new_v5(
            &Uuid::NAMESPACE_URL,
            format!("longhouse:skipped-record:{session_id}:{line_offset}").as_bytes(),
        )
        .to_string(),
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp: carried_clock(),
        role: Role::System,
        content_text: Some(format!(
            "A transcript record too large to sync{size} was skipped. The rest of this session synced normally."
        )),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: crate::raw_records::SKIPPED_RECORD_TYPE.to_string(),
        raw_line: Some(raw_line.trim_end().to_string()),
    }
}

fn push_omp_malformed_event(
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    events.push(ParsedEvent {
        item: Default::default(),
        uuid: format!("omp-offset-{line_offset}"),
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp: carried_clock(),
        role: Role::System,
        content_text: None,
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: "omp_unknown_malformed".to_string(),
        raw_line: Some(raw_line.to_string()),
    });
}

fn extract_pi_provider_facts(obj: &RawLine, line_offset: u64, facts: &mut Vec<ParsedProviderFact>) {
    let at = pi_timestamp(obj);
    let mut push = |kind: &str, payload: Value| {
        facts.push(ParsedProviderFact {
            kind: kind.to_string(),
            at,
            source_offset: line_offset,
            payload,
        });
    };
    match obj.r#type.as_deref() {
        Some("message") => {
            let Some(message) = obj.message.as_ref() else {
                return;
            };
            if let Some(usage) = message
                .usage
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .filter(|usage| usage.get("output").and_then(Value::as_u64).is_some())
            {
                let mut payload = serde_json::Map::new();
                for (native, canonical) in [
                    ("input", "input_tokens"),
                    ("output", "output_tokens"),
                    ("cacheRead", "cache_read_input_tokens"),
                    ("cacheWrite", "cache_creation_input_tokens"),
                    ("reasoning", "thinking_tokens"),
                ] {
                    if let Some(count) = usage.get(native).and_then(Value::as_u64) {
                        payload.insert(canonical.to_string(), json!(count));
                    }
                }
                let context_tokens: u64 = ["input", "cacheRead", "cacheWrite"]
                    .iter()
                    .filter_map(|key| usage.get(*key).and_then(Value::as_u64))
                    .sum();
                payload.insert("context_tokens".to_string(), json!(context_tokens));
                if let Some(model) = message.model_id.as_deref() {
                    payload.insert("model".to_string(), json!(model));
                }
                push("step.usage", Value::Object(payload));
            }
            // `aborted` is an interruption, not a provider failure: a person
            // pressed Esc ("Interrupted by user", "Request was aborted"), or OMP,
            // starting again, closed a turn its last process left open
            // ("Previous OMP process exited before completing the turn.", written
            // just before the next message and after turns that finished fine).
            // Counting it put a false "Provider crashed" on the next turn.
            if message.stop_reason.as_deref() == Some("error")
                || (message.stop_reason.as_deref() != Some("aborted")
                    && message
                        .error_message
                        .as_deref()
                        .is_some_and(|value| !value.trim().is_empty()))
            {
                push(
                    "step.api_error",
                    json!({
                        "error": bounded_text(message.error_message.as_deref().unwrap_or("Provider request failed"), 500),
                        "stop_reason": message.stop_reason,
                    }),
                );
            }
        }
        Some("compaction") => {
            if let Some(tokens) = obj.tokens_before {
                push("context.compaction", json!({"pre_tokens": tokens}));
            }
        }
        Some("session_info") => {
            if let Some(name) = obj.name.as_deref().filter(|name| !name.trim().is_empty()) {
                push("session.title", json!({"title": bounded_text(name, 255)}));
            }
        }
        _ => {}
    }
}
/// The checklist an OMP todo snapshot (`{phases:[{name,tasks:[...]}]}`) holds,
/// as a replace fact payload. Both the `todo` tool result's `details` and the
/// `user_todo_edit` record's `data` carry this shape.
fn omp_checklist_payload(snapshot: &Value, tool_call_id: Option<&str>) -> Option<Value> {
    let phases = snapshot.get("phases").and_then(Value::as_array)?;
    let mut drafts = Vec::new();
    for phase in phases {
        let group = phase
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(tasks) = phase.get("tasks").and_then(Value::as_array) else {
            continue;
        };
        for task in tasks {
            let Some(task) = task.as_object() else {
                continue;
            };
            let id = task.get("id").and_then(json_string_or_number);
            let title = task
                .get("content")
                .or_else(|| task.get("title"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let status = task
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string);
            drafts.push(ChecklistItemDraft {
                id,
                title,
                status,
                active_title: None,
                group: group.clone(),
            });
        }
    }
    build_checklist_fact_payload("replace", "todo", drafts, None, tool_call_id)
}

/// An OMP `mode_change` as a `session.goal` fact. Goal modes (`goal`,
/// `goal_paused`) carry the goal (`data.goal`: id, objective, status
/// active/paused/complete, tokensUsed, tokenBudget, timeUsedSeconds), rewritten
/// as it progresses; a mode with no goal (`none`, `plan`) clears it.
fn omp_goal_payload(obj: &RawLine) -> Option<Value> {
    let mode = obj
        .mode
        .as_deref()
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())?;
    let mode = mode.trim();
    if mode.is_empty() {
        return None;
    }
    let mut payload = serde_json::Map::new();
    payload.insert("provider".to_string(), json!("omp"));
    payload.insert("mode".to_string(), json!(bounded_text(mode, 32)));
    let goal = obj
        .data
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
        .and_then(|data| data.get("goal").cloned());
    let objective = goal.as_ref().and_then(|goal| {
        goal.get("objective")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    });
    // `goal_paused` still carries its goal; only a mode without one (`none`,
    // `plan`) means no goal is set.
    let (Some(goal), Some(objective)) = (goal, objective) else {
        payload.insert("status".to_string(), json!("cleared"));
        return Some(Value::Object(payload));
    };
    let objective = objective.as_str();
    payload.insert(
        "objective".to_string(),
        json!(bounded_text(objective, MAX_GOAL_OBJECTIVE_CHARS)),
    );
    let status = goal
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("active");
    payload.insert("status".to_string(), json!(bounded_text(status, 32)));
    if let Some(id) = goal
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    {
        payload.insert("goal_id".to_string(), json!(bounded_text(id, 128)));
    }
    for (native, canonical) in [
        ("tokensUsed", "tokens_used"),
        ("tokenBudget", "token_budget"),
        ("timeUsedSeconds", "time_used_seconds"),
    ] {
        if let Some(value) = goal.get(native).and_then(Value::as_u64) {
            payload.insert(canonical.to_string(), json!(value));
        }
    }
    Some(Value::Object(payload))
}

fn extract_omp_provider_facts(
    obj: &RawLine,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let start = facts.len();
    if matches!(obj.r#type.as_deref(), Some("title") | Some("title_change")) {
        if let Some(title) = obj
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            facts.push(ParsedProviderFact {
                kind: "session.title".to_string(),
                at: if obj.r#type.as_deref() == Some("title") {
                    DateTime::<Utc>::UNIX_EPOCH
                } else {
                    pi_timestamp(obj)
                },
                source_offset: line_offset,
                payload: json!({"title": bounded_text(title, 255), "provider": "omp"}),
            });
        }
        return;
    }
    if obj.r#type.as_deref() == Some("session") {
        let provider_session_id = obj
            .id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let parent_provider_session_id = obj
            .parent_session
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let (Some(provider_session_id), Some(parent_provider_session_id)) =
            (provider_session_id, parent_provider_session_id)
        {
            // `parentSession` is an authoritative native edge, but it says
            // nothing about whether delegated work is currently active. Keep
            // it as metadata evidence only; do not mint an activity/count.
            if provider_session_id != parent_provider_session_id {
                push_bounded_provider_fact(
                    facts,
                    "delegation.metadata",
                    pi_timestamp(obj),
                    line_offset,
                    json!({
                        "provider_session_id": provider_session_id,
                        "parent_provider_session_id": parent_provider_session_id,
                        "metadata": {
                            "source": "session_header/parentSession",
                            "parentSession": parent_provider_session_id,
                        },
                    }),
                );
            }
        }
        return;
    }
    if obj.r#type.as_deref() == Some("message") {
        if let Some(message) = obj.message.as_ref() {
            if message.role.as_deref() == Some("toolResult")
                && message
                    .tool_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("todo"))
            {
                if let Some(payload) = message
                    .details
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                    .and_then(|details| {
                        omp_checklist_payload(&details, message.tool_call_id.as_deref())
                    })
                {
                    emit_checklist_fact(facts, pi_timestamp(obj), line_offset, payload);
                }
            }
        }
    }
    // OMP 19 writes the whole todo state as a `user_todo_edit` record the
    // moment it changes. A Cursor-backed turn saves its `todo` tool result
    // only when the turn ends, so this record is the live checklist.
    if obj.r#type.as_deref() == Some("custom")
        && obj.custom_type.as_deref() == Some("user_todo_edit")
    {
        if let Some(payload) = obj
            .data
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
            .and_then(|data| omp_checklist_payload(&data, None))
        {
            emit_checklist_fact(facts, pi_timestamp(obj), line_offset, payload);
        }
        return;
    }
    if obj.r#type.as_deref() == Some("mode_change") {
        if let Some(payload) = omp_goal_payload(obj) {
            facts.push(ParsedProviderFact {
                kind: "session.goal".to_string(),
                at: pi_timestamp(obj),
                source_offset: line_offset,
                payload,
            });
        }
        return;
    }
    extract_pi_provider_facts(obj, line_offset, facts);
    for fact in &mut facts[start..] {
        if matches!(
            fact.kind.as_str(),
            "delegation.metadata"
                | "delegation.spawn"
                | "delegation.activity"
                | "session.checklist"
        ) {
            continue;
        }
        if let Value::Object(payload) = &mut fact.payload {
            payload.insert("provider".to_string(), Value::String("omp".to_string()));
            if fact.kind == "step.usage" {
                if let Some(provider) = obj
                    .message
                    .as_ref()
                    .and_then(|message| message.provider.as_deref())
                {
                    payload.insert("native_provider".to_string(), json!(provider));
                }
            }
        }
    }
}

fn extract_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    antigravity_pending: &mut AntigravityPending,
    codex_pending: &mut CodexPending,
    _claude_state: &mut ClaudeParseState,
    cursor_order_anchor: Option<DateTime<Utc>>,
    native_flavor: Option<NativeFlavor>,
) {
    let event_type = obj.r#type.as_deref().unwrap_or("");

    // The Machine Agent's stand-in for a source record too large to ship. It
    // is not the provider's, so it is read the same way for every provider.
    if event_type == crate::raw_records::SKIPPED_RECORD_TYPE {
        events.push(skipped_record_event(session_id, line_offset, raw_line));
        return;
    }

    // Provider authority is decided by discovery, not by shape. OMP records
    // must never be reclassified as Antigravity, Cursor, Claude, or Codex.
    if native_flavor == Some(NativeFlavor::Omp) {
        extract_omp_events(obj, session_id, line_offset, raw_line, events);
        return;
    }

    if is_antigravity_line(obj) {
        extract_antigravity_events(
            obj,
            session_id,
            line_offset,
            raw_line,
            events,
            facts,
            antigravity_pending,
        );
        return;
    }

    if is_native_line(obj, native_flavor) {
        if native_flavor == Some(NativeFlavor::Omp) {
            extract_omp_events(obj, session_id, line_offset, raw_line, events);
        } else {
            extract_pi_events(obj, session_id, line_offset, raw_line, events);
        }
        return;
    }

    // Keep compaction-adjacent records as first-class system events.
    if let Some(meta_event) =
        extract_compaction_metadata_event(obj, session_id, line_offset, raw_line)
    {
        events.push(meta_event);
        return;
    }

    // Skip non-compaction metadata-only types (Claude + Codex). Codex
    // `event_msg.turn_aborted` is the one allowlisted lifecycle/control record
    // we preserve as an action source.
    match event_type {
        "progress" | "session_meta" | "turn_context" => return,
        _ => {}
    }

    let source_timestamp = obj.timestamp.as_deref().and_then(parse_timestamp);
    let timestamp = if obj.role.is_some() {
        // Cursor's projection omits per-message clocks. Preserve source order
        // with a known session anchor; without one, retain the raw line only.
        let Some(timestamp) = source_timestamp.or(cursor_order_anchor) else {
            return;
        };
        timestamp
    } else {
        source_timestamp.map_or_else(carried_clock, observed_clock)
    };

    let msg_uuid = obj.uuid.as_deref().unwrap_or("").to_string();
    let msg_uuid = if msg_uuid.is_empty() {
        if obj.role.is_some() {
            // Cursor agent transcripts do not emit a UUID per record. The
            // byte offset is stable across incremental parses and therefore
            // keeps render event identities deterministic.
            format!("cursor-line-{line_offset}")
        } else {
            // Byte offset, not a random id: a rebuild from the same raw must
            // reproduce the same event identity.
            format!("line-{line_offset}")
        }
    } else {
        msg_uuid
    };

    if obj.role.is_some() {
        extract_cursor_events(
            obj,
            session_id,
            &msg_uuid,
            timestamp,
            line_offset,
            raw_line,
            events,
            facts,
        );
        return;
    }

    // Cursor's agent transcript closes every turn with its outcome.
    if event_type == "turn_ended" {
        // Like Cursor's message lines, it has no clock of its own: it orders
        // by position from the session anchor, or is kept raw-only.
        let Some(timestamp) = cursor_order_anchor else {
            return;
        };
        let reason = match obj.status.as_ref().and_then(Value::as_str) {
            Some("success") => EndReason::Completed,
            Some("error") => EndReason::Error,
            Some("aborted") => EndReason::Aborted,
            _ => EndReason::Unknown,
        };
        // A turn Cursor ended on an error names it (`error`, a sentence or
        // `{message}`): the provider's own words for what failed.
        if reason == EndReason::Error {
            if let Some(message) = obj
                .error
                .as_ref()
                .and_then(|error| {
                    error
                        .as_str()
                        .or_else(|| error.get("message").and_then(Value::as_str))
                })
                .map(str::trim)
                .filter(|message| !message.is_empty())
            {
                push_bounded_provider_fact(
                    facts,
                    "step.api_error",
                    timestamp,
                    line_offset,
                    json!({ "error": bounded_text(message, 500), "terminal": true }),
                );
            }
        }
        events.push(turn_end_event(
            format!("{msg_uuid}-turn-end"),
            None,
            session_id,
            timestamp,
            line_offset,
            Some(raw_line.to_string()),
            reason,
            "cursor_turn_end",
        ));
        return;
    }

    // Claude's background-task completion envelope is a provider-authored
    // status row, not a user prompt (carried on either a synthetic `user` line
    // or a mid-turn `queue-operation`). A delivered notice is written twice (an
    // enqueue, then the `user` line); the server pairs the two copies from the
    // session's facts (`_queued_copies_of_delivered_notices`), so parsing stays
    // line-local and invariant to envelope and page boundaries.
    if let Some(notif_raw) = claude_task_notification_content(obj) {
        if let Some(summary) = claude_verified_task_notification_summary(&notif_raw) {
            let notifications = parse_claude_task_notifications(&notif_raw);
            let mut seen_in_line = HashSet::new();
            let unseen = if notifications.is_empty() {
                true
            } else {
                let mut any_unseen = false;
                for notif in &notifications {
                    match claude_task_notification_dedupe_key(notif) {
                        Some(key) => {
                            if seen_in_line.insert(key) {
                                any_unseen = true;
                            }
                        }
                        None => any_unseen = true,
                    }
                }
                any_unseen
            };
            if unseen {
                let event_uuid = if event_type == "queue-operation" {
                    format!("queue-task-{}", line_offset)
                } else {
                    msg_uuid
                };
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: event_uuid,
                    parent_uuid: obj.parent_uuid.clone(),
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::System,
                    content_text: Some(summary),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset: line_offset,
                    raw_type: "claude_task_notification".to_string(),
                    raw_line: Some(raw_line.to_string()),
                });
            }
            return;
        }
        // A notification block that does not close falls through and is kept
        // as a provider row rather than dropped.
    }

    if event_type == "system" {
        match obj.subtype.as_deref() {
            Some("turn_duration") => {
                // Claude writes `turn_duration` when a turn finishes on its own; an
                // interrupted turn writes none (it ends at the interrupt marker instead).
                events.push(turn_end_event(
                    format!("{msg_uuid}-turn-end"),
                    obj.parent_uuid.clone(),
                    session_id,
                    timestamp,
                    line_offset,
                    Some(raw_line.to_string()),
                    EndReason::Completed,
                    "claude_turn_end",
                ));
                if let Some(count) = obj.pending_background_agent_count.filter(|c| *c > 0) {
                    let text = if count == 1 {
                        "Waiting for 1 background agent to finish".to_string()
                    } else {
                        format!("Waiting for {} background agents to finish", count)
                    };
                    events.push(ParsedEvent {
                        item: Default::default(),
                        uuid: format!("{}-waiting-bg", msg_uuid),
                        parent_uuid: obj.parent_uuid.clone(),
                        session_id: session_id.to_string(),
                        timestamp,
                        role: Role::System,
                        content_text: Some(text),
                        tool_name: None,
                        tool_input_json: None,
                        tool_output_text: None,
                        tool_call_id: None,
                        source_offset: line_offset,
                        raw_type: "claude_waiting_background_agents".to_string(),
                        raw_line: None,
                    });
                }
                return;
            }
            Some("scheduled_task_fire") => {
                let text = obj
                    .content
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| bounded_text(s, 2_000))
                    .unwrap_or_else(|| "Scheduled task fired".to_string());
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: msg_uuid,
                    parent_uuid: obj.parent_uuid.clone(),
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::System,
                    content_text: Some(text),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset: line_offset,
                    raw_type: "scheduled_task_fire".to_string(),
                    raw_line: Some(raw_line.to_string()),
                });
                return;
            }
            _ => {}
        }
    }

    // Codex lifecycle/control event: {type: "event_msg", payload: {...}}
    if event_type == "event_msg" {
        if let Some(ref payload) = obj.payload {
            extract_codex_event_msg(
                payload,
                session_id,
                &msg_uuid,
                timestamp,
                line_offset,
                raw_line,
                events,
                codex_pending,
            );
        }
        return;
    }

    // Codex format: {type: "response_item", payload: {...}}
    if event_type == "response_item" {
        if let Some(ref payload) = obj.payload {
            extract_codex_events(
                payload,
                session_id,
                &msg_uuid,
                timestamp,
                line_offset,
                raw_line,
                events,
                facts,
                codex_pending,
            );
        }
        return;
    }

    // Claude format: {type: "user"|"assistant", message: {content: ...}}
    let content_raw = match &obj.message {
        Some(m) => &m.content,
        None => return,
    };

    let content_str = content_raw.get();

    // pi types every record `message` and carries the role inside the envelope,
    // so neither the Claude nor the Cursor placement finds it. Without this the
    // lines match no branch at all: a completed pi Console turn wrote and bound
    // a transcript and served a session with zero events.
    let effective_role = match event_type {
        "message" => obj
            .message
            .as_ref()
            .and_then(|m| m.role.as_deref())
            .unwrap_or(""),
        other => other,
    };

    // Claude's compact summaries and other `isMeta` user rows are provider
    // context, not user prompts. Preserve their raw source line while keeping
    // them out of the conversational timeline. Local-command caveats are
    // intentionally excluded here and continue through semantic classification
    // because their sibling command/output rows establish the control record.
    if effective_role == "user" && claude_provider_system_record(obj) {
        if let Some(content) = extract_text_from_raw_content(content_str) {
            if !content.trim().is_empty() {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: msg_uuid,
                    parent_uuid: obj.parent_uuid.clone(),
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::System,
                    content_text: Some(content),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset: line_offset,
                    raw_type: if obj.is_compact_summary == Some(true) {
                        "claude_compact_summary".to_string()
                    } else {
                        "claude_meta".to_string()
                    },
                    raw_line: Some(raw_line.to_string()),
                });
            }
        }
        return;
    }

    match effective_role {
        "user" => {
            let event_start = events.len();
            extract_user_events(
                content_str,
                session_id,
                &msg_uuid,
                timestamp,
                line_offset,
                raw_line,
                events,
            );
            for event in &mut events[event_start..] {
                event.parent_uuid = obj.parent_uuid.clone();
            }
            if event_type == "user"
                && extract_text_from_raw_content(content_str)
                    .is_some_and(|text| CLAUDE_INTERRUPT_MARKERS.contains(&text.trim()))
            {
                events.push(turn_end_event(
                    format!("{msg_uuid}-turn-end"),
                    obj.parent_uuid.clone(),
                    session_id,
                    timestamp,
                    line_offset,
                    None,
                    EndReason::Interrupted,
                    "claude_turn_end",
                ));
            }
        }
        "assistant" => {
            let event_start = events.len();
            extract_assistant_events(
                content_str,
                obj.message.as_ref().and_then(|m| m.stop_reason.as_deref()),
                session_id,
                &msg_uuid,
                timestamp,
                line_offset,
                raw_line,
                events,
            );
            for event in &mut events[event_start..] {
                event.parent_uuid = obj.parent_uuid.clone();
            }
        }
        _ => {
            // Unknown type — skip
        }
    }
}

/// Envelopes Cursor writes into a `role="user"` record that the human never
/// typed. Each entry is an observed Cursor harness root, not a guess: an
/// unknown `<tag>`-rooted prompt is still a prompt, because people paste XML
/// and quote harness examples.
const CURSOR_INJECTION_TAGS: [(&str, &str); 10] = [
    ("<user_info>", "</user_info>"),
    ("<agent_transcripts>", "</agent_transcripts>"),
    ("<rules>", "</rules>"),
    ("<system_reminder>", "</system_reminder>"),
    ("<attached_files>", "</attached_files>"),
    ("<system_notification>", "</system_notification>"),
    ("<available_subagent_types>", "</available_subagent_types>"),
    (
        "<available_subagent_models>",
        "</available_subagent_models>",
    ),
    ("<dynamic_tool_catalog>", "</dynamic_tool_catalog>"),
    ("<dynamic_tool_namespaces>", "</dynamic_tool_namespaces>"),
];

fn cursor_query_is_inside_injection(text: &str, query_start: usize) -> bool {
    CURSOR_INJECTION_TAGS.iter().any(|(open, close)| {
        let Some(open_start) = text[..query_start].rfind(open) else {
            return false;
        };
        text[open_start + open.len()..]
            .find(close)
            .is_some_and(|close_offset| open_start + open.len() + close_offset >= query_start)
    })
}

fn cursor_user_query_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let mut search_from = 0;
    while let Some(relative_start) = trimmed[search_from..].find("<user_query>") {
        let start = search_from + relative_start;
        search_from = start + "<user_query>".len();
        if cursor_query_is_inside_injection(trimmed, start) {
            continue;
        }
        let prefix = trimmed[..start].trim();
        if !prefix.is_empty()
            && !((prefix.starts_with("<timestamp>") && prefix.ends_with("</timestamp>"))
                || CURSOR_INJECTION_TAGS
                    .iter()
                    .any(|(marker, _)| prefix.starts_with(marker)))
        {
            continue;
        }
        let Some(end) = trimmed.rfind("</user_query>") else {
            continue;
        };
        if end <= start || !trimmed[end + "</user_query>".len()..].trim().is_empty() {
            continue;
        }
        return Some(
            trimmed[start + "<user_query>".len()..end]
                .trim()
                .to_string(),
        );
    }
    None
}

fn cursor_has_injection_marker(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    lines.iter().enumerate().any(|(index, line)| {
        let line = line.trim_start();
        CURSOR_INJECTION_TAGS.iter().any(|(marker, close)| {
            line.starts_with(marker)
                && (line[marker.len()..].contains(close)
                    || lines[index + 1..].iter().any(|next| {
                        CURSOR_INJECTION_TAGS
                            .iter()
                            .any(|(other, _)| next.trim_start().starts_with(other))
                    }))
        })
    })
}

pub(crate) fn cursor_user_text(text: &str) -> (String, Role) {
    if let Some(body) = cursor_user_query_text(text) {
        return (body, Role::User);
    }
    if cursor_has_injection_marker(text) {
        return (text.to_string(), Role::System);
    }
    (text.to_string(), Role::User)
}

fn cursor_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| item.get("content").and_then(cursor_value_text))
                })
                .collect::<Vec<_>>();
            (!parts.is_empty()).then(|| parts.join(""))
        }
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| object.get("content").and_then(cursor_value_text))
            .or_else(|| object.get("result").and_then(cursor_value_text)),
        _ => None,
    }
}

fn cursor_event(
    uuid: String,
    session_id: &str,
    timestamp: DateTime<Utc>,
    role: Role,
    content_text: Option<String>,
    tool_name: Option<String>,
    tool_input_json: Option<Box<RawValue>>,
    tool_output_text: Option<String>,
    tool_call_id: Option<String>,
    line_offset: u64,
    raw_type: &str,
    raw_line: &str,
) -> ParsedEvent {
    ParsedEvent {
        item: Default::default(),
        uuid,
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp,
        role,
        content_text,
        tool_name,
        tool_input_json,
        tool_output_text,
        tool_call_id,
        source_offset: line_offset,
        raw_type: raw_type.to_string(),
        raw_line: Some(raw_line.to_string()),
    }
}

fn extract_cursor_events(
    obj: &RawLine,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Some(message) = obj.message.as_ref() else {
        return;
    };
    let Ok(content) = serde_json::from_str::<Value>(message.content.get()) else {
        return;
    };
    let blocks = match content.clone() {
        Value::Array(items) => items,
        Value::String(text) => vec![json!({"type":"text", "text":text})],
        other => vec![json!({"type":"text", "text":other.to_string()})],
    };
    let source_role = obj.role.as_deref().unwrap_or("assistant");
    let mut emitted = false;
    let mut last_checklist: Option<Value> = None;
    for (index, block) in blocks.iter().enumerate() {
        let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
        let event_uuid = format!("{msg_uuid}-cursor-{index}");
        match kind {
            "redacted-reasoning" if !matches!(source_role, "user" | "tool" | "system") => {
                // The model reasoned and Cursor withheld it: a row with no
                // text, whatever the block carries instead.
                let mut event = cursor_event(
                    event_uuid,
                    session_id,
                    timestamp,
                    Role::System,
                    None,
                    None,
                    None,
                    None,
                    None,
                    line_offset,
                    "cursor_reasoning",
                    raw_line,
                );
                event.item = ItemFacts::reasoning(Visibility::Withheld);
                events.push(event);
                emitted = true;
            }
            "text" | "reasoning" | "redacted-reasoning" => {
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if text.trim().is_empty() {
                    continue;
                }
                let (text, role) = if source_role == "user" {
                    cursor_user_text(text)
                } else {
                    (
                        text.to_string(),
                        match source_role {
                            "tool" => Role::Tool,
                            "system" => Role::System,
                            _ => Role::Assistant,
                        },
                    )
                };
                let reasoning = kind != "text" && role == Role::Assistant;
                let mut event = cursor_event(
                    event_uuid,
                    session_id,
                    timestamp,
                    if reasoning { Role::System } else { role },
                    Some(text),
                    None,
                    None,
                    None,
                    None,
                    line_offset,
                    if reasoning {
                        "cursor_reasoning"
                    } else {
                        "cursor_text"
                    },
                    raw_line,
                );
                if reasoning {
                    event.item = ItemFacts::reasoning(Visibility::Full);
                }
                events.push(event);
                emitted = true;
            }
            "tool-call" | "tool_call" | "tool-use" | "tool_use" => {
                let tool_name = block
                    .get("toolName")
                    .or_else(|| block.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tool_call_id = block
                    .get("toolCallId")
                    .or_else(|| block.get("tool_call_id"))
                    .or_else(|| block.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let args = block
                    .get("args")
                    .or_else(|| block.get("input"))
                    .or_else(|| block.get("arguments"));
                if tool_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case("TodoWrite"))
                {
                    if let Some(todos) = args.and_then(|value| value.get("todos")) {
                        let drafts =
                            extract_checklist_from_array(todos, &["content", "title", "subject"]);
                        if let Some(payload) = build_checklist_fact_payload(
                            "replace",
                            "TodoWrite",
                            drafts,
                            None,
                            tool_call_id.as_deref(),
                        ) {
                            last_checklist = Some(payload);
                        }
                    }
                }
                let intent = description_intent(tool_name.as_deref(), args);
                let input = args.and_then(|value| RawValue::from_string(value.to_string()).ok());
                let mut event = cursor_event(
                    event_uuid,
                    session_id,
                    timestamp,
                    Role::Assistant,
                    None,
                    tool_name,
                    input,
                    None,
                    tool_call_id,
                    line_offset,
                    "cursor_tool_call",
                    raw_line,
                );
                event.item = intent;
                events.push(event);
                emitted = true;
            }
            "tool-result" | "tool_result" => {
                let tool_call_id = block
                    .get("toolCallId")
                    .or_else(|| block.get("tool_call_id"))
                    .or_else(|| block.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let tool_name = block
                    .get("toolName")
                    .or_else(|| block.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let output = block
                    .get("result")
                    .or_else(|| block.get("content"))
                    .and_then(cursor_value_text)
                    .or_else(|| block.get("output").and_then(cursor_value_text));
                events.push(cursor_event(
                    event_uuid,
                    session_id,
                    timestamp,
                    Role::Tool,
                    None,
                    tool_name,
                    None,
                    output.or_else(|| Some(EMPTY_TOOL_RESULT_PLACEHOLDER.to_string())),
                    tool_call_id,
                    line_offset,
                    "cursor_tool_result",
                    raw_line,
                ));
                emitted = true;
            }
            _ => {}
        }
    }
    if let Some(payload) = last_checklist {
        emit_checklist_fact(facts, timestamp, line_offset, payload);
    }
    if !emitted && source_role == "user" {
        if let Some(text) = cursor_value_text(&content) {
            let (text, role) = cursor_user_text(&text);
            if !text.trim().is_empty() {
                events.push(cursor_event(
                    format!("{msg_uuid}-cursor-fallback"),
                    session_id,
                    timestamp,
                    role,
                    Some(text),
                    None,
                    None,
                    None,
                    None,
                    line_offset,
                    "cursor_text",
                    raw_line,
                ));
            }
        }
    }
}

/// Images an Antigravity line names by local file URI (`media: [{mime_type, uri}]`).
///
/// The bytes come from the witness: this machine's disk at ship time, the
/// shipped copy on a host. A file that cannot be read (deleted, outside the
/// conversation directory, not an image) becomes a one-line note on the tool
/// result instead, so the timeline says an image was there. The raw line is
/// left as written; its URI plus the witness's digest is what ties the two.
fn antigravity_line_media(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    original_line_sha256: &str,
    witness: &dyn Witness,
    events: &mut [ParsedEvent],
    media_objects: &mut Vec<ParsedMediaObject>,
) {
    const MARKER: &[u8] = b"\"media\"";
    if !is_antigravity_line(obj) || !trimmed.windows(MARKER.len()).any(|w| w == MARKER) {
        return;
    }
    let Ok(line) = serde_json::from_slice::<Value>(trimmed) else {
        return;
    };
    let Some(entries) = line.get("media").and_then(Value::as_array) else {
        return;
    };
    let mut seen = HashSet::new();
    let mut unavailable = Vec::new();
    for entry in entries {
        let Some(uri) = entry.get("uri").and_then(Value::as_str) else {
            continue;
        };
        match witness.blob(uri, "") {
            Some(bytes) => {
                let sha256 = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&bytes));
                if !seen.insert(sha256.clone()) {
                    continue;
                }
                let mime_type = crate::media_redaction::sniff_image_mime(&bytes)
                    .unwrap_or("application/octet-stream")
                    .to_string();
                media_objects.push(ParsedMediaObject {
                    source_offset: line_offset,
                    sha256,
                    mime_type,
                    byte_size: bytes.len(),
                    original_chars: 0,
                    original_line_sha256: original_line_sha256.to_string(),
                    bytes,
                });
            }
            None => {
                let name = uri.rsplit('/').next().unwrap_or(uri);
                unavailable.push(format!("[image unavailable: {name}]"));
            }
        }
    }
    if unavailable.is_empty() {
        return;
    }
    if let Some(output) = events
        .iter_mut()
        .rev()
        .take_while(|event| event.source_offset == line_offset)
        .filter(|event| matches!(event.role, Role::Tool))
        .find_map(|event| event.tool_output_text.as_mut())
    {
        for note in unavailable {
            output.push('\n');
            output.push_str(&note);
        }
    }
}

fn is_antigravity_line(obj: &RawLine) -> bool {
    obj.step_index.is_some() && obj.source.is_some() && obj.created_at.is_some()
}

fn antigravity_timestamp(obj: &RawLine) -> DateTime<Utc> {
    obj.created_at
        .as_deref()
        .or(obj.timestamp.as_deref())
        .and_then(parse_timestamp)
        .map_or_else(carried_clock, observed_clock)
}

fn antigravity_uuid(obj: &RawLine, line_offset: u64, suffix: &str) -> String {
    match obj.step_index {
        Some(step) => format!("antigravity-step-{step}-{suffix}"),
        None => format!("antigravity-offset-{line_offset}-{suffix}"),
    }
}

fn antigravity_user_text(content: &str) -> String {
    let start_tag = "<USER_REQUEST>";
    let end_tag = "</USER_REQUEST>";
    let trimmed = content.trim();
    if let Some(wrapped) = trimmed.strip_prefix(start_tag) {
        if let Some((body, mut trailer)) = wrapped.rsplit_once(end_tag) {
            trailer = trailer.trim();
            while !trailer.is_empty() {
                let mut remaining = None;
                for (open, close) in [
                    ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
                    ("<USER_SETTINGS_CHANGE>", "</USER_SETTINGS_CHANGE>"),
                ] {
                    if let Some(metadata) = trailer.strip_prefix(open) {
                        remaining = metadata.split_once(close).map(|(_, rest)| rest.trim());
                        break;
                    }
                }
                let Some(rest) = remaining else {
                    // Unknown or malformed trailing prose may be user text.
                    return trimmed.to_string();
                };
                trailer = rest;
            }
            let body = body.trim();
            if !body.is_empty() {
                return body.to_string();
            }
        }
    }
    // A quoted tag is not a provider wrapper. Preserve unproven text.
    trimmed.to_string()
}

/// `API error (attempt 3): Error 429, ...` carries its retry attempt in the
/// message text.
fn antigravity_error_attempt(message: &str) -> Option<u64> {
    let rest = message.strip_prefix("API error (attempt ")?;
    rest.split(')').next()?.trim().parse().ok()
}

/// Antigravity prefixes every tool result with its own `Created At:` and
/// `Completed At:` lines (often repeated). They are bookkeeping, not tool output;
/// leaving them makes the timestamp the row title. Header-only content is kept
/// as is so the row still exists.
fn antigravity_strip_result_header(text: &str) -> &str {
    let mut rest = text;
    while let Some((line, tail)) = rest.split_once('\n') {
        let line = line.trim();
        if line.starts_with("Created At: ") || line.starts_with("Completed At: ") {
            rest = tail;
        } else {
            break;
        }
    }
    let rest = rest.trim();
    if rest.is_empty() {
        text
    } else {
        rest
    }
}

fn antigravity_status(obj: &RawLine) -> Option<&str> {
    obj.status.as_ref().and_then(Value::as_str).map(str::trim)
}

/// Antigravity writes no turn-end record; its planner step says it. agy's loop
/// calls the model until a response calls no tool, so a finished (`DONE`)
/// planner with an answer and no tool calls is the turn's last step, and a
/// planner the user or Longhouse stopped is written `CANCELED`. Across 411 real
/// transcripts (agy 1.5.x, 2026-12-07) every finished answer-only planner was
/// followed by idle and then a new input; the three exceptions were older steps
/// written again, which `max_step` already skips. An empty `DONE` planner is a model output error agy retries, not an end. A
/// turn that runs out of model retries, or that a Helm interrupt stops after
/// its tool call, writes nothing that ends it.
fn antigravity_turn_end(obj: &RawLine) -> Option<EndReason> {
    match antigravity_status(obj)? {
        "CANCELED" => Some(EndReason::Interrupted),
        "DONE" => {
            let answered = obj
                .content
                .as_ref()
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
            let calls_tools = obj
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.is_empty());
            (answered && !calls_tools).then_some(EndReason::Completed)
        }
        _ => None,
    }
}

/// `Tool is running as a background task with task id: <conversation>/task-N`:
/// the handle a backgrounded `run_command` or `schedule` returns. `task-N` is
/// the step index of this very record, and every later notice, poll and kill
/// names the task by it.
fn antigravity_background_task_id(text: &str) -> Option<String> {
    let marker = "running as a background task with task id:";
    let at = text.find(marker)? + marker.len();
    let id = text[at..].split_whitespace().next()?;
    antigravity_task_suffix(id)
}

/// `task-N` from `<conversation uuid>/task-N`.
fn antigravity_task_suffix(id: &str) -> Option<String> {
    let (conversation, task) = id.trim().trim_matches('"').rsplit_once('/')?;
    let digits = task.strip_prefix("task-")?;
    (Uuid::parse_str(conversation).is_ok()
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit()))
    .then(|| task.to_string())
}

#[derive(Debug, PartialEq)]
enum AntigravityTaskEvent {
    Finished,
    Cancelled,
    /// A `schedule` timer came due; the body is its prompt.
    TimerFired,
}

#[derive(Debug)]
struct AntigravityTaskNotice<'a> {
    task_id: String,
    event: AntigravityTaskEvent,
    /// The message the runtime addressed to the model, envelope removed.
    body: &'a str,
    /// What the task printed, for a finished or cancelled task.
    #[allow(dead_code)]
    result: Option<&'a str>,
}

/// A runtime message about one background task: `[Message] timestamp=...
/// sender=<conversation>/task-N priority=... content=<body>`. Progress pings
/// ("Background command is still running after 90s") are not notices; they
/// stay ordinary system context.
fn antigravity_task_notice(text: &str) -> Option<AntigravityTaskNotice<'_>> {
    let message = &text[text.find("[Message] ")?..];
    let sender_at = message.find(" sender=")? + " sender=".len();
    let sender = message[sender_at..].split_whitespace().next()?;
    let task_id = antigravity_task_suffix(sender)?;
    let content_at = sender_at + message[sender_at..].find(" content=")? + " content=".len();
    let mut body = &message[content_at..];
    if let Some(end) = body.rfind("</SYSTEM_MESSAGE>") {
        body = &body[..end];
    }
    let body = body.trim();
    if body.starts_with("Background command is still running") {
        return None;
    }
    let (first, rest) = body.split_once('\n').unwrap_or((body, ""));
    let (event, result) =
        if first.starts_with("Task id ") && first.ends_with("finished with result:") {
            (AntigravityTaskEvent::Finished, Some(rest.trim()))
        } else if first.starts_with("Task id ") && first.ends_with("was canceled with result:") {
            (AntigravityTaskEvent::Cancelled, Some(rest.trim()))
        } else if first.starts_with("Task id ") {
            return None;
        } else {
            (AntigravityTaskEvent::TimerFired, None)
        };
    Some(AntigravityTaskNotice {
        task_id,
        event,
        body,
        result: result.filter(|text| !text.is_empty()),
    })
}

/// `[Notice] All your subagents and background tasks have been stopped due to
/// server restart.`, sent by `system`, not by a task.
fn antigravity_all_tasks_stopped(text: &str) -> bool {
    text.contains("sender=system ")
        && text.contains("[Notice] All your subagents and background tasks have been stopped")
}

/// What a `manage_task` result says about its task's state. A task can end
/// without a notice of its own (a timer that ran out unseen); the poll or the
/// refused kill is then the only record that it is over.
fn antigravity_task_status_fact(
    call: &PendingAntigravityCall,
    text: &str,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Some(task_id) = call.task.as_deref() else {
        return;
    };
    let reported = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Status: "))
        .or_else(|| {
            let at =
                text.find("task is not running (status: ")? + "task is not running (status: ".len();
            text[at..].split(')').next()
        })
        .map(str::trim);
    let status = match reported {
        Some("DONE" | "CLEARED") => "completed",
        Some("CANCELLED" | "CANCELED") => "cancelled",
        _ if text.trim_end().ends_with("cancelled.") && text.contains(&format!("/{task_id}\"")) => {
            "cancelled"
        }
        _ => return,
    };
    push_bounded_provider_fact(
        facts,
        "delegation.task_notification",
        at,
        line_offset,
        json!({
            "task_id": task_id,
            "status": status,
            "source": "antigravity_task_status",
        }),
    );
}

fn antigravity_task_notice_facts(
    notice: &AntigravityTaskNotice<'_>,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let mut payload = serde_json::Map::new();
    payload.insert("task_id".to_string(), json!(notice.task_id));
    let status = match notice.event {
        AntigravityTaskEvent::Finished => "completed",
        AntigravityTaskEvent::Cancelled => "cancelled",
        AntigravityTaskEvent::TimerFired => "fired",
    };
    payload.insert("status".to_string(), json!(status));
    if notice.event == AntigravityTaskEvent::TimerFired {
        payload.insert(
            "summary".to_string(),
            json!(bounded_text(notice.body, 1_000)),
        );
    }
    payload.insert("source".to_string(), json!("antigravity_task_notice"));
    push_bounded_provider_fact(
        facts,
        "delegation.task_notification",
        at,
        line_offset,
        Value::Object(payload),
    );
    // A timer that fired or a task that was cancelled is no longer pending.
    if notice.event != AntigravityTaskEvent::Finished {
        push_bounded_provider_fact(
            facts,
            "delegation.scheduled",
            at,
            line_offset,
            json!({ "task_id": notice.task_id, "action": "delete" }),
        );
    }
}

fn antigravity_task_started_facts(
    call: &PendingAntigravityCall,
    task_id: &str,
    text: &str,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let description = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Task Description:"))
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let summary = call
        .intent
        .as_deref()
        .filter(|intent| !intent.is_empty())
        .or(description);
    let mut payload = serde_json::Map::new();
    payload.insert("task_id".to_string(), json!(task_id));
    payload.insert("tool_use_id".to_string(), json!(call.id));
    payload.insert("tool_name".to_string(), json!(call.name));
    payload.insert("status".to_string(), json!("running"));
    if let Some(summary) = summary {
        payload.insert("summary".to_string(), json!(bounded_text(summary, 500)));
    }
    payload.insert("source".to_string(), json!("antigravity_task_started"));
    push_bounded_provider_fact(
        facts,
        "delegation.background",
        at,
        line_offset,
        Value::Object(payload),
    );
    if let Some((seconds, prompt)) = &call.schedule {
        let mut payload = serde_json::Map::new();
        payload.insert("task_id".to_string(), json!(task_id));
        payload.insert("action".to_string(), json!("create"));
        payload.insert("recurring".to_string(), json!(false));
        if let Some(seconds) = seconds {
            payload.insert(
                "schedule".to_string(),
                json!(antigravity_delay_text(*seconds)),
            );
        }
        if let Some(prompt) = prompt {
            payload.insert("prompt".to_string(), json!(bounded_text(prompt, 500)));
        }
        push_bounded_provider_fact(
            facts,
            "delegation.scheduled",
            at,
            line_offset,
            Value::Object(payload),
        );
    }
}

fn antigravity_delay_text(seconds: u64) -> String {
    match seconds {
        s if s % 3_600 == 0 && s > 0 => format!("in {}h", s / 3_600),
        s if s % 60 == 0 && s > 0 => format!("in {}m", s / 60),
        s => format!("in {s}s"),
    }
}

fn antigravity_tool_name_from_type(event_type: &str) -> String {
    event_type.trim().to_ascii_lowercase().replace('_', "-")
}

/// Pending antigravity tool-call ids awaiting their result records.
///
/// Antigravity splits a tool call and its result across adjacent records: a
/// `PLANNER_RESPONSE` carries `tool_calls: [{name, args}]` at step N, and the
/// immediately-following `MODEL` non-`_RESPONSE` record at step N+1 is that call's
/// result. The result records carry no correlation id of their own, so we thread the
/// call ids forward and let each result inherit one. Pairing is by adjacency (the
/// alias `list_dir` -> `LIST_DIRECTORY` makes tool-name matching unreliable), so any
/// interleaving record clears the queue to stay fail-closed.
#[derive(Debug)]
struct PendingAntigravityCall {
    id: String,
    name: String,
    action: Option<String>,
    /// The call's own `toolSummary`, carried to a background task it starts.
    intent: Option<String>,
    /// A `schedule` call's `DurationSeconds` and `Prompt`.
    schedule: Option<(Option<u64>, Option<String>)>,
    /// The `task-N` a `manage_task` call names.
    task: Option<String>,
}

#[derive(Default)]
struct AntigravityPending {
    /// Calls emitted by the most recent planner, in order, not yet consumed.
    calls: VecDeque<PendingAntigravityCall>,

    /// The step_index the next result is expected at.
    next_result_step: Option<u64>,

    /// The highest step_index handled. Antigravity sometimes writes a
    /// background-task handle again, right after itself or thousands of steps
    /// later; the copy is not a new result. Steps otherwise only increase (200
    /// transcripts surveyed 2026-12-02).
    max_step: Option<u64>,
}

fn antigravity_unwrap_quoted_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        if let Ok(decoded) = serde_json::from_str::<String>(trimmed) {
            return decoded.trim().to_string();
        }
    }
    trimmed.to_string()
}

fn antigravity_is_invoke_subagent(name: &str) -> bool {
    name.eq_ignore_ascii_case("invoke_subagent")
        || name.eq_ignore_ascii_case("invoke-subagent")
        || name.eq_ignore_ascii_case("INVOKE_SUBAGENT")
}

fn antigravity_is_swarm_tool(name: &str) -> bool {
    name.eq_ignore_ascii_case("swarm")
}

fn antigravity_is_spawn_tool(name: &str) -> bool {
    antigravity_is_invoke_subagent(name) || antigravity_is_swarm_tool(name)
}

fn antigravity_swarm_child_metadata(
    object: &serde_json::Map<String, Value>,
    source: &str,
) -> Value {
    let mut metadata = serde_json::Map::new();
    for key in ["name", "role", "model", "model_display_name", "workspace"] {
        if let Some(value) = object.get(key) {
            if !value.is_null() {
                metadata.insert(key.to_string(), value.clone());
            }
        }
    }
    metadata
        .entry("role".to_string())
        .or_insert_with(|| Value::from("swarm"));
    if !source.trim().is_empty() {
        metadata.insert("source".to_string(), Value::from(source.to_string()));
    }
    Value::Object(metadata)
}

#[derive(Copy, Clone)]
enum AntigravitySpawnMode {
    InvokeSubagent,
    Swarm { action_is_add: bool },
}

/// Extract provider-native child conversation identities from Antigravity
/// `INVOKE_SUBAGENT` and `swarm(action="add")` results. Never follow a log URI
/// or workspace path to read another transcript.
fn antigravity_spawn_children(
    text: &str,
    source: &str,
    parent_tool_call_id: &str,
    self_session_id: &str,
    mode: AntigravitySpawnMode,
) -> Vec<Value> {
    fn collect(
        value: &Value,
        source: &str,
        parent_tool_call_id: &str,
        self_session_id: &str,
        mode: AntigravitySpawnMode,
        in_added: bool,
        children: &mut Vec<Value>,
    ) {
        if children.len() >= 64 {
            return;
        }
        match value {
            Value::Array(items) if matches!(mode, AntigravitySpawnMode::Swarm { .. }) => {
                for item in items {
                    collect(
                        item,
                        source,
                        parent_tool_call_id,
                        self_session_id,
                        mode,
                        in_added,
                        children,
                    );
                    if children.len() >= 64 {
                        break;
                    }
                }
            }
            Value::Object(object) => {
                let (candidate_id, metadata_opt, next_added) = match mode {
                    AntigravitySpawnMode::InvokeSubagent => {
                        let cid = object
                            .get("conversationId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|id| !id.is_empty());
                        let has_locator = object.get("logAbsoluteUri").is_some()
                            || object.get("workspaceUris").is_some();
                        let meta = cid.filter(|_| has_locator).map(|_| {
                            let mut m = object.clone();
                            if !source.trim().is_empty() {
                                m.insert("source".to_string(), Value::from(source.to_string()));
                            }
                            Value::Object(m)
                        });
                        (cid.filter(|_| has_locator), meta, false)
                    }
                    AntigravitySpawnMode::Swarm { action_is_add } => {
                        let status_added = object
                            .get("status")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case("added"));
                        let added_ctx = action_is_add || in_added || status_added;
                        let cid = if added_ctx {
                            object
                                .get("conversation_id")
                                .or_else(|| object.get("conversationId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|id| !id.is_empty())
                        } else {
                            None
                        };
                        let meta = cid.map(|_| antigravity_swarm_child_metadata(object, source));
                        (cid, meta, added_ctx)
                    }
                };
                if let (Some(conversation_id), Some(metadata)) = (candidate_id, metadata_opt) {
                    let is_self = !self_session_id.is_empty() && conversation_id == self_session_id;
                    let already_seen = children.iter().any(|child| {
                        child.get("provider_session_id").and_then(Value::as_str)
                            == Some(conversation_id)
                    });
                    if !is_self && !already_seen {
                        children.push(json!({
                            "provider_session_id": conversation_id,
                            "parent_tool_call_id": parent_tool_call_id,
                            "metadata": metadata,
                        }));
                    }
                }
                for nested in object.values() {
                    collect(
                        nested,
                        source,
                        parent_tool_call_id,
                        self_session_id,
                        mode,
                        next_added,
                        children,
                    );
                    if children.len() >= 64 {
                        break;
                    }
                }
            }
            _ => {}
        }
    }

    let mut children = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find('{') {
        let start = cursor + relative;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        let Some(Ok(value)) = stream.next() else {
            cursor = start.saturating_add(1);
            continue;
        };
        let consumed = stream.byte_offset();
        cursor = start.saturating_add(consumed.max(1));
        collect(
            &value,
            source,
            parent_tool_call_id,
            self_session_id,
            mode,
            false,
            &mut children,
        );
        if children.len() >= 64 {
            break;
        }
    }
    children
}
fn extract_antigravity_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    pending: &mut AntigravityPending,
) {
    let max_step = pending.max_step;
    if let (Some(step), Some(max)) = (obj.step_index, max_step) {
        if step <= max {
            return;
        }
    }
    extract_antigravity_record(
        obj,
        session_id,
        line_offset,
        raw_line,
        events,
        facts,
        pending,
    );
    pending.max_step = obj.step_index.max(max_step);
}

fn extract_antigravity_record(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    pending: &mut AntigravityPending,
) {
    let event_type = obj.r#type.as_deref().unwrap_or("");
    let source = obj.source.as_deref().unwrap_or("");
    let timestamp = antigravity_timestamp(obj);
    let mut emitted_raw_line = false;

    if event_type == "USER_INPUT" {
        // Interleaving non-result record: a pending call had no adjacent result.
        *pending = AntigravityPending::default();
        if let Some(content) = obj.content.as_ref().and_then(Value::as_str) {
            let text = antigravity_user_text(content);
            if !text.is_empty() {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: antigravity_uuid(obj, line_offset, "user"),
                    parent_uuid: None,
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::User,
                    content_text: Some(text),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset: line_offset,
                    raw_type: "antigravity_user".to_string(),
                    raw_line: Some(raw_line.to_string()),
                });
            }
        }
        return;
    }

    if event_type == "ERROR_MESSAGE" {
        // The transcript's own record of a failed model call; the retry
        // attempt is part of the message text, not a field. Older builds
        // (2026-08) wrote only `content`, prefixed `Error: `.
        *pending = AntigravityPending::default();
        let message = obj
            .error
            .as_ref()
            .and_then(Value::as_str)
            .or_else(|| {
                obj.content
                    .as_ref()
                    .and_then(Value::as_str)
                    .map(|content| content.trim().strip_prefix("Error:").unwrap_or(content))
            })
            .map(str::trim)
            .filter(|message| !message.is_empty());
        if let Some(message) = message {
            let mut payload = serde_json::Map::new();
            payload.insert("error".to_string(), json!(bounded_text(message, 500)));
            if let Some(attempt) = antigravity_error_attempt(message) {
                payload.insert("retry_attempt".to_string(), json!(attempt));
            }
            push_bounded_provider_fact(
                facts,
                "step.api_error",
                timestamp,
                line_offset,
                Value::Object(payload),
            );
        }
        return;
    }
    if event_type == "CHECKPOINT" && source == "SYSTEM" {
        // The summary the conversation resumes from after a compaction. Its
        // token counts are the summarising call's: the input it read and the
        // summary it wrote.
        let count = |value: &Option<Value>| value.as_ref().and_then(Value::as_u64);
        let pre = count(&obj.input_tokens)
            .map(|input| input + count(&obj.cache_read_tokens).unwrap_or(0));
        let post = count(&obj.output_tokens);
        if pre.is_some() || post.is_some() {
            let mut payload = serde_json::Map::new();
            if let Some(pre) = pre {
                payload.insert("pre_tokens".to_string(), json!(pre));
            }
            if let Some(post) = post {
                payload.insert("post_tokens".to_string(), json!(post));
            }
            push_bounded_provider_fact(
                facts,
                "context.compaction",
                timestamp,
                line_offset,
                Value::Object(payload),
            );
        }
    }

    if event_type == "PLANNER_RESPONSE" && source == "MODEL" {
        // A model call that failed outright (an HTTP 503 after retries)
        // keeps its partial thinking and names the failure in `error`.
        if antigravity_status(obj) == Some("ERROR") {
            if let Some(message) = obj
                .error
                .as_ref()
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
            {
                push_bounded_provider_fact(
                    facts,
                    "step.api_error",
                    timestamp,
                    line_offset,
                    json!({ "error": bounded_text(message, 500) }),
                );
            }
        }
        if let Some(thinking) = obj
            .thinking
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            events.push(ParsedEvent {
                item: ItemFacts::reasoning(Visibility::Full),
                uuid: antigravity_uuid(obj, line_offset, "thinking"),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::System,
                content_text: Some(thinking.to_string()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "antigravity_thinking".to_string(),
                raw_line: if emitted_raw_line {
                    None
                } else {
                    emitted_raw_line = true;
                    Some(raw_line.to_string())
                },
            });
        }
        let count = |value: &Option<Value>| value.as_ref().and_then(Value::as_u64);
        if let Some(output) = count(&obj.output_tokens) {
            let mut payload = serde_json::Map::new();
            if let Some(model) = obj.model_id.as_deref() {
                payload.insert("model".to_string(), json!(model));
            }
            let input = count(&obj.input_tokens).unwrap_or(0);
            let cache_read = count(&obj.cache_read_tokens).unwrap_or(0);
            payload.insert("input_tokens".to_string(), json!(input));
            payload.insert("cache_read_input_tokens".to_string(), json!(cache_read));
            payload.insert("output_tokens".to_string(), json!(output));
            // Everything the call read: fresh input plus the cached prefix.
            payload.insert("context_tokens".to_string(), json!(input + cache_read));
            push_bounded_provider_fact(
                facts,
                "step.usage",
                timestamp,
                line_offset,
                Value::Object(payload),
            );
        }
    }

    // When a MODEL `*_RESPONSE` record carries both assistant text and tool
    // calls (e.g. answering a user question while starting edits), emit the
    // assistant prose before the tool calls, matching how the model generates
    // them and keeping the answer adjacent to the user's message.
    let is_assistant_response = source == "MODEL" && event_type.ends_with("_RESPONSE");
    if is_assistant_response {
        if let Some(text) = obj
            .content
            .as_ref()
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            let item = if event_type == "PLANNER_RESPONSE" {
                let calls_tools = obj
                    .tool_calls
                    .as_ref()
                    .is_some_and(|calls| !calls.is_empty());
                ItemFacts::phase(
                    if calls_tools {
                        Phase::Commentary
                    } else {
                        Phase::Final
                    },
                    PhaseSource::Derived,
                )
            } else {
                ItemFacts::default()
            };
            events.push(ParsedEvent {
                item,
                parent_uuid: None,
                uuid: antigravity_uuid(obj, line_offset, "content"),
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Assistant,
                content_text: Some(text.to_string()),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "antigravity_assistant".to_string(),
                raw_line: if emitted_raw_line {
                    None
                } else {
                    emitted_raw_line = true;
                    Some(raw_line.to_string())
                },
            });
        }
    }

    let mut emitted_calls_this_record = false;
    if let Some(tool_calls) = obj.tool_calls.as_ref() {
        // A new planner supersedes any prior unconsumed call.
        let mut fresh: VecDeque<PendingAntigravityCall> = VecDeque::new();
        let mut last_checklist: Option<Value> = None;
        for (idx, call) in tool_calls.iter().enumerate() {
            let Some(tool_name) = call.name.as_ref().filter(|name| !name.trim().is_empty()) else {
                continue;
            };
            let Some(step) = obj.step_index else {
                continue;
            };
            let call_id = format!("antigravity-{step}-{idx}");
            let parsed_args = call
                .args
                .as_ref()
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok());
            if tool_name.eq_ignore_ascii_case("update_steps") {
                if let Some(steps) = parsed_args.as_ref().and_then(|args| args.get("steps")) {
                    let drafts = extract_checklist_from_array(steps, &["title", "content", "step"]);
                    if let Some(payload) = build_checklist_fact_payload(
                        "replace",
                        "update_steps",
                        drafts,
                        None,
                        Some(&call_id),
                    ) {
                        last_checklist = Some(payload);
                    }
                }
            }
            let action = parsed_args
                .as_ref()
                .and_then(|args| args.get("action").and_then(Value::as_str))
                .map(antigravity_unwrap_quoted_str)
                .filter(|value| !value.is_empty());
            let intent = parsed_args.as_ref().and_then(|args| {
                args.get("toolSummary")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            let schedule = tool_name.eq_ignore_ascii_case("schedule").then(|| {
                let arg = |key: &str| {
                    parsed_args
                        .as_ref()
                        .and_then(|args| args.get(key))
                        .and_then(Value::as_str)
                        .map(antigravity_unwrap_quoted_str)
                        .filter(|value| !value.is_empty())
                };
                let seconds = parsed_args
                    .as_ref()
                    .and_then(|args| args.get("DurationSeconds"))
                    .and_then(|value| value.as_u64())
                    .or_else(|| arg("DurationSeconds").and_then(|text| text.parse().ok()));
                (seconds, arg("Prompt"))
            });
            fresh.push_back(PendingAntigravityCall {
                id: call_id.clone(),
                name: tool_name.to_string(),
                action,
                intent: intent.as_deref().map(antigravity_unwrap_quoted_str),
                schedule,
                task: tool_name
                    .eq_ignore_ascii_case("manage_task")
                    .then(|| {
                        parsed_args
                            .as_ref()
                            .and_then(|args| args.get("TaskId"))
                            .and_then(Value::as_str)
                            .map(antigravity_unwrap_quoted_str)
                            .and_then(|id| antigravity_task_suffix(&id))
                    })
                    .flatten(),
            });
            events.push(ParsedEvent {
                item: ItemFacts::intent(intent.as_deref()),
                uuid: antigravity_uuid(obj, line_offset, &format!("tool-{idx}")),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Assistant,
                tool_input_json: call.args.clone(),
                content_text: None,
                tool_name: Some(tool_name.clone()),
                tool_output_text: None,
                tool_call_id: Some(call_id),
                source_offset: line_offset,
                raw_type: "antigravity_tool_call".to_string(),
                raw_line: if emitted_raw_line {
                    None
                } else {
                    emitted_raw_line = true;
                    Some(raw_line.to_string())
                },
            });
        }
        if let Some(payload) = last_checklist {
            emit_checklist_fact(facts, timestamp, line_offset, payload);
        }
        emitted_calls_this_record = true;
        *pending = AntigravityPending {
            calls: fresh,
            next_result_step: obj.step_index.map(|step| step + 1),
            ..AntigravityPending::default()
        };
    }

    if event_type == "PLANNER_RESPONSE" && source == "MODEL" {
        if let Some(reason) = antigravity_turn_end(obj) {
            let outcome = match reason {
                EndReason::Interrupted => "interrupted",
                _ => "completed",
            };
            push_bounded_provider_fact(
                facts,
                "turn.end",
                timestamp,
                line_offset,
                json!({ "outcome": outcome, "source": "antigravity_planner" }),
            );
            events.push(turn_end_event(
                antigravity_uuid(obj, line_offset, "turn-end"),
                None,
                session_id,
                timestamp,
                line_offset,
                (!emitted_raw_line).then(|| {
                    emitted_raw_line = true;
                    raw_line.to_string()
                }),
                reason,
                "antigravity_turn_end",
            ));
        }
    }

    // Update call/result pairing state for THIS record, independent of whether it
    // emits a content event, so content-less and empty-content records still clear a
    // stale pending call. A tool RESULT is strictly a MODEL-source record whose type
    // does not end in `_RESPONSE` (the planner is the `_RESPONSE` record carrying the
    // calls). Anything else interleaving a pending call fails closed.
    let is_tool_result = source == "MODEL" && !event_type.ends_with("_RESPONSE");
    let result_call: Option<PendingAntigravityCall> = if emitted_calls_this_record {
        // Queue was just populated by this planner record — keep it; emit no id here.
        None
    } else if is_tool_result {
        let adjacent = match (pending.next_result_step, obj.step_index) {
            (Some(expected), Some(result_step)) => result_step == expected,
            // step_index is guaranteed present for antigravity records; any absence
            // is treated as a mismatch and fails closed.
            _ => false,
        };
        if adjacent {
            let call = pending.calls.pop_front();
            if call.is_some() {
                // Next call in this planner pairs to the following result step.
                pending.next_result_step = obj.step_index.map(|step| step + 1);
            }
            call
        } else {
            // Result at an unexpected step — interleaving/mismatch; fail closed.
            *pending = AntigravityPending::default();
            None
        }
    } else {
        // SYSTEM, assistant `_RESPONSE` content, or any other antigravity record
        // interleaves a pending call; fail closed.
        *pending = AntigravityPending::default();
        None
    };
    let result_tool_call_id = result_call.as_ref().map(|call| call.id.clone());

    if !is_assistant_response {
        if let Some(content) = obj.content.as_ref().and_then(Value::as_str) {
            let text = content.trim();
            if text.is_empty() {
                return;
            }
            if let Some(call) = result_call
                .as_ref()
                .filter(|call| antigravity_is_spawn_tool(&call.name))
            {
                let spawn_mode = if antigravity_is_swarm_tool(&call.name) {
                    match call.action.as_deref() {
                        Some(action) if !action.eq_ignore_ascii_case("add") => None,
                        Some(_) => Some(AntigravitySpawnMode::Swarm {
                            action_is_add: true,
                        }),
                        None => Some(AntigravitySpawnMode::Swarm {
                            action_is_add: false,
                        }),
                    }
                } else {
                    Some(AntigravitySpawnMode::InvokeSubagent)
                };
                let children = spawn_mode
                    .map(|mode| {
                        antigravity_spawn_children(text, source, &call.id, session_id, mode)
                    })
                    .unwrap_or_default();
                if !children.is_empty() {
                    if let Some(at) = obj
                        .created_at
                        .as_deref()
                        .or(obj.timestamp.as_deref())
                        .and_then(parse_timestamp)
                    {
                        push_bounded_provider_fact(
                            facts,
                            "delegation.spawn",
                            at,
                            line_offset,
                            json!({ "children": children }),
                        );
                    }
                }
            }
            // SYSTEM_SDK is the harness's own injected context (PreInvocation
            // hooks); like SYSTEM it is a message to the model, never a tool result.
            let role = if source == "SYSTEM" || source == "SYSTEM_SDK" {
                Role::System
            } else {
                Role::Tool
            };
            let is_tool_role = matches!(role, Role::Tool);
            let tool_call_id = result_tool_call_id;

            let notice = matches!(role, Role::System)
                .then(|| antigravity_task_notice(text))
                .flatten();
            let (content_text, tool_name, tool_output_text, raw_type) = match &role {
                Role::Tool => (
                    None,
                    // A paired result is the call's result: name it for the call.
                    // The record's own type (`GENERIC` for most tools) names nothing.
                    Some(
                        result_call
                            .as_ref()
                            .map(|call| call.name.clone())
                            .unwrap_or_else(|| antigravity_tool_name_from_type(event_type)),
                    ),
                    Some(antigravity_strip_result_header(text).to_string()),
                    "antigravity_tool_result",
                ),
                Role::System => match &notice {
                    Some(notice) => (
                        Some(notice.body.to_string()),
                        None,
                        None,
                        "antigravity_task_notification",
                    ),
                    None => (Some(text.to_string()), None, None, "antigravity_system"),
                },
                _ => return,
            };
            if let Some(notice) = &notice {
                antigravity_task_notice_facts(notice, timestamp, line_offset, facts);
            } else if matches!(role, Role::System) && antigravity_all_tasks_stopped(text) {
                // The runtime restarted and dropped every background task without a
                // notice for each; `*` ends every task started before this point.
                push_bounded_provider_fact(
                    facts,
                    "delegation.task_notification",
                    timestamp,
                    line_offset,
                    json!({
                        "task_id": "*",
                        "status": "cancelled",
                        "source": "antigravity_all_tasks_stopped",
                    }),
                );
            }
            if let (true, Some(call)) = (is_tool_role, result_call.as_ref()) {
                antigravity_task_status_fact(call, text, timestamp, line_offset, facts);
            }
            let item = if is_tool_role {
                match antigravity_status(obj) {
                    Some("ERROR") => ItemFacts::tool_outcome(ToolOutcome::Failed),
                    Some("RUNNING") => {
                        match (result_call.as_ref(), antigravity_background_task_id(text)) {
                            (Some(call), Some(task_id)) => {
                                antigravity_task_started_facts(
                                    call,
                                    &task_id,
                                    text,
                                    timestamp,
                                    line_offset,
                                    facts,
                                );
                                ItemFacts::tool_outcome(ToolOutcome::Background)
                            }
                            _ => ItemFacts::default(),
                        }
                    }
                    _ => ItemFacts::default(),
                }
            } else {
                ItemFacts::default()
            };
            events.push(ParsedEvent {
                item,
                parent_uuid: None,
                uuid: antigravity_uuid(
                    obj,
                    line_offset,
                    if is_tool_role {
                        "tool-result"
                    } else {
                        "content"
                    },
                ),
                session_id: session_id.to_string(),
                timestamp,
                role,
                content_text,
                tool_name,
                tool_input_json: None,
                tool_output_text,
                tool_call_id,
                source_offset: line_offset,
                raw_type: raw_type.to_string(),
                raw_line: if emitted_raw_line {
                    None
                } else {
                    Some(raw_line.to_string())
                },
            });
        }
    }
}

fn extract_compaction_metadata_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
) -> Option<ParsedEvent> {
    let event_type = obj.r#type.as_deref().unwrap_or("");

    match event_type {
        "summary" => {
            let mut content = obj
                .summary
                .clone()
                .or_else(|| {
                    obj.content
                        .as_ref()
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "Conversation compacted".to_string());
            if content.trim().is_empty() {
                content = "Conversation compacted".to_string();
            }
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-summary-{}", line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "summary".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "file-history-snapshot" => {
            let mut content = "File history snapshot".to_string();
            if let Some(ts) = obj.snapshot.as_ref().and_then(|s| s.timestamp.as_ref()) {
                if !ts.trim().is_empty() {
                    content = format!("File history snapshot ({})", ts);
                }
            }
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-file-history-snapshot-{}", line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "file-history-snapshot".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "system" => {
            let subtype = obj.subtype.as_deref().unwrap_or("");
            if subtype != "compact_boundary" && subtype != "microcompact_boundary" {
                return None;
            }

            let mut content = obj
                .content
                .as_ref()
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if subtype == "microcompact_boundary" {
                        "Context microcompacted".to_string()
                    } else {
                        "Conversation compacted".to_string()
                    }
                });

            if let Some(hint) = compact_metadata_hint(if subtype == "microcompact_boundary" {
                obj.microcompact_metadata.as_deref()
            } else {
                obj.compact_metadata.as_deref()
            }) {
                content = format!("{} [{}]", content, hint);
            }

            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-{}-{}", subtype, line_offset)),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: subtype.to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "compacted" => {
            let content = obj
                .payload
                .as_ref()
                .and_then(|payload| payload.message.as_ref())
                .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "Conversation compacted".to_string());
            Some(ParsedEvent {
                item: Default::default(),
                parent_uuid: None,
                uuid: obj
                    .uuid
                    .clone()
                    .unwrap_or_else(|| format!("meta-compacted-{line_offset}")),
                session_id: session_id.to_string(),
                timestamp: metadata_timestamp(obj),
                role: Role::System,
                content_text: Some(content),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "compacted".to_string(),
                raw_line: Some(raw_line.to_string()),
            })
        }
        "attachment" => longhouse_steer_event(obj, session_id, line_offset, raw_line),
        _ => None,
    }
}

/// A steer sent from Longhouse mid-turn reaches Claude as lifecycle-hook
/// context, not as a user row. Without this the transcript never shows it,
/// so the client kept the send pinned below every later reply (2026-10-07).
fn longhouse_steer_event(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
) -> Option<ParsedEvent> {
    let attachment = obj.attachment.as_ref()?;
    let kind = attachment.get("type").and_then(Value::as_str)?;
    if !matches!(
        kind,
        "hook_additional_context" | "hook_blocking_error" | "hook_stopped_continuation"
    ) {
        return None;
    }
    // Every string in the attachment, wherever Claude puts it: a Stop hook's
    // reason moved from `content` to `blockingError.blockingError` in 2.1.3xx
    // and steers went missing for weeks (2026-12-08). The steer's own prose
    // is what identifies it, not the field it sits in.
    let mut strings = Vec::new();
    collect_strings(attachment, &mut strings);
    let (text, send_id) = strings
        .into_iter()
        .find_map(crate::pipeline::steer_text::steer_from_context)?;
    Some(ParsedEvent {
        item: crate::pipeline::items::ItemFacts {
            input_id: send_id.map(str::to_owned),
            ..Default::default()
        },
        parent_uuid: obj.parent_uuid.clone(),
        uuid: obj
            .uuid
            .clone()
            .unwrap_or_else(|| format!("longhouse-steer-{line_offset}")),
        session_id: session_id.to_string(),
        timestamp: metadata_timestamp(obj),
        role: Role::User,
        content_text: Some(text.to_string()),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: "longhouse_steer".to_string(),
        raw_line: Some(raw_line.to_string()),
    })
}

/// Every string value in `value`, depth first.
fn collect_strings<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
    match value {
        Value::String(text) => out.push(text),
        Value::Array(items) => items.iter().for_each(|item| collect_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| collect_strings(item, out)),
        _ => {}
    }
}

fn metadata_timestamp(obj: &RawLine) -> DateTime<Utc> {
    obj.timestamp
        .as_deref()
        .and_then(parse_timestamp)
        .or_else(|| {
            obj.snapshot
                .as_ref()
                .and_then(|s| s.timestamp.as_deref())
                .and_then(parse_timestamp)
        })
        .map_or_else(carried_clock, observed_clock)
}

fn compact_metadata_hint(raw: Option<&RawValue>) -> Option<String> {
    let raw = raw?;
    let value: serde_json::Value = serde_json::from_str(raw.get()).ok()?;
    let mut parts: Vec<String> = Vec::new();

    if let Some(trigger) = value.get("trigger").and_then(|v| v.as_str()) {
        if !trigger.trim().is_empty() {
            parts.push(format!("trigger={}", trigger));
        }
    }

    if let Some(pre_tokens) = value.get("preTokens").and_then(|v| v.as_i64()) {
        parts.push(format!("pre_tokens={}", pre_tokens));
    }

    if let Some(tokens_saved) = value.get("tokensSaved").and_then(|v| v.as_i64()) {
        parts.push(format!("tokens_saved={}", tokens_saved));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

// ---------------------------------------------------------------------------
// Codex extraction
// ---------------------------------------------------------------------------

const CODEX_TURN_ABORTED_PREFIX: &str = "<turn_aborted>";
const CODEX_INTERNAL_CONTEXT_PREFIX: &str = "<codex_internal_context";
const CODEX_TURN_INTERRUPTED_TEXT: &str = "User interrupted the turn";
const CODEX_TURN_INTERRUPTED_RAW_TYPE: &str = "codex_turn_interrupted";
const CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE: &str = "codex_turn_interrupted_marker";

const CONSOLE_RUN_ONCE_CONTEXT_PREFIX: &str = "Longhouse Console runtime note:";
const CONSOLE_RUN_ONCE_USER_MESSAGE_DELIMITER: &str = "\n\nUser message:\n";

// Historical Codex transcripts can contain this preamble. New Console turns
// no longer carry the note, so keep stripping it only for archived messages.
fn strip_historical_console_run_once_prompt(prompt: &str) -> Option<&str> {
    if !prompt.starts_with(CONSOLE_RUN_ONCE_CONTEXT_PREFIX) {
        return None;
    }
    prompt
        .split_once(CONSOLE_RUN_ONCE_USER_MESSAGE_DELIMITER)
        .map(|(_context, user_prompt)| user_prompt)
}

#[derive(Debug, Default)]
struct CodexPending {
    suppress_next_turn_aborted_marker: bool,
}

fn codex_text_is_internal_context(text: &str) -> bool {
    let trimmed = text.trim_start();
    let Some(opening_end) = trimmed.find('>') else {
        return false;
    };
    if !trimmed[..=opening_end].starts_with(CODEX_INTERNAL_CONTEXT_PREFIX) {
        return false;
    }
    if !trimmed[CODEX_INTERNAL_CONTEXT_PREFIX.len()..]
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_whitespace() || character == '>')
    {
        return false;
    }
    let closing = "</codex_internal_context>";
    trimmed.ends_with(closing) && trimmed.len() > opening_end + 1 + closing.len()
}

fn codex_text_is_agents_instructions(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("# AGENTS.md instructions")
        && trimmed.contains("<INSTRUCTIONS>")
        && trimmed.ends_with("</INSTRUCTIONS>")
}

fn codex_text_is_provider_system(text: &str) -> bool {
    if codex_text_is_internal_context(text) || codex_text_is_agents_instructions(text) {
        return true;
    }
    let trimmed = text.trim();
    [
        ("<environment_context>", "</environment_context>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<collaboration_mode>", "</collaboration_mode>"),
        (CODEX_TURN_ABORTED_PREFIX, "</turn_aborted>"),
    ]
    .iter()
    .any(|(opening, closing)| {
        trimmed.starts_with(opening)
            && trimmed.ends_with(closing)
            && trimmed.len() > opening.len() + closing.len()
    })
}

/// Codex spreads one turn's accounting over several lines: `turn_context`
/// names the model and effort at the start, `token_count` repeats the usage
/// after every model call, and `task_complete` (or `turn_aborted`) closes the
/// turn with its duration. The facts are one per turn, stamped on the closing
/// line, so the parser carries the latest settings and usage forward.
#[derive(Default)]
struct CodexFactState {
    /// The turn the carried usage belongs to. A new turn starts with no
    /// usage of its own: a turn that closes before any model call reports
    /// tokens yields no usage fact rather than the previous turn's counts
    /// under this turn's model.
    turn_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    /// `info.last_token_usage` from the most recent `token_count` line.
    last_usage: Option<serde_json::Map<String, serde_json::Value>>,
    context_window: Option<u64>,
}

impl CodexFactState {
    fn begin_turn(&mut self, turn_id: Option<&str>) {
        let turn_id = turn_id.map(str::to_string);
        if turn_id.is_some() && turn_id == self.turn_id {
            return;
        }
        self.turn_id = turn_id;
        self.last_usage = None;
    }

    fn note_task_started(&mut self, payload: &serde_json::Map<String, serde_json::Value>) {
        self.begin_turn(payload.get("turn_id").and_then(|v| v.as_str()));
        if let Some(window) = payload.get("model_context_window").and_then(|v| v.as_u64()) {
            self.context_window = Some(window);
        }
    }

    fn note_turn_context(&mut self, payload: &serde_json::Map<String, serde_json::Value>) {
        self.begin_turn(payload.get("turn_id").and_then(|v| v.as_str()));
        if let Some(model) = payload.get("model").and_then(|v| v.as_str()) {
            self.model = Some(model.to_string());
        }
        let effort = payload.get("effort").and_then(|v| v.as_str()).or_else(|| {
            payload
                .get("collaboration_mode")
                .and_then(|m| m.get("settings"))
                .and_then(|s| s.get("reasoning_effort"))
                .and_then(|v| v.as_str())
        });
        if let Some(effort) = effort {
            self.effort = Some(effort.to_string());
        }
    }

    fn note_token_count(&mut self, payload: &serde_json::Map<String, serde_json::Value>) {
        let Some(info) = payload.get("info").and_then(|v| v.as_object()) else {
            return;
        };
        if let Some(last) = info.get("last_token_usage").and_then(|v| v.as_object()) {
            self.last_usage = Some(last.clone());
        }
        if let Some(window) = info.get("model_context_window").and_then(|v| v.as_u64()) {
            self.context_window = Some(window);
        }
    }

    /// The context size Codex itself reports is `last_token_usage.total_tokens`
    /// (`TokenUsage::tokens_in_context_window` in the protocol crate), so the
    /// payload names it outright instead of leaving the server to sum input
    /// classes that overlap in OpenAI's accounting.
    fn usage_payload(&self) -> Option<serde_json::Value> {
        let last = self.last_usage.as_ref()?;
        let mut payload = serde_json::Map::new();
        if let Some(model) = self.model.as_deref() {
            payload.insert("model".to_string(), serde_json::Value::from(model));
        }
        if let Some(effort) = self.effort.as_deref() {
            payload.insert("effort".to_string(), serde_json::Value::from(effort));
        }
        for (wire, ours) in [
            ("input_tokens", "input_tokens"),
            ("cached_input_tokens", "cache_read_input_tokens"),
            ("cache_write_input_tokens", "cache_creation_input_tokens"),
            ("output_tokens", "output_tokens"),
            ("reasoning_output_tokens", "thinking_tokens"),
            ("total_tokens", "context_tokens"),
        ] {
            if let Some(count) = last.get(wire).and_then(|v| v.as_u64()) {
                payload.insert(ours.to_string(), serde_json::Value::from(count));
            }
        }
        if let Some(window) = self.context_window {
            payload.insert(
                "context_window".to_string(),
                serde_json::Value::from(window),
            );
        }
        if !payload.contains_key("output_tokens") {
            return None;
        }
        Some(serde_json::Value::Object(payload))
    }
}

/// On an incremental parse the turn's `turn_context` and `token_count` lines
/// may sit before `offset`; replay the ones in a bounded window ending there so
/// the closing line still yields its usage fact.
fn seed_codex_fact_state(source: &dyn SourceBytes, offset: u64) -> CodexFactState {
    let mut state = CodexFactState::default();
    if offset == 0 {
        return state;
    }
    const SEED_WINDOW_BYTES: u64 = 1024 * 1024;
    let window = SEED_WINDOW_BYTES.min(offset);
    let start = offset - window;
    let buf = match source.read_range(start, offset) {
        Ok(buf) if buf.len() as u64 == window => buf,
        _ => return state,
    };
    let search: &[u8] = if start > 0 {
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &buf[nl + 1..],
            None => return state,
        }
    } else {
        &buf[..]
    };
    for line in search.split(|&b| b == b'\n') {
        let line = trim_bytes(line);
        if line.is_empty() {
            continue;
        }
        if !contains_bytes(line, b"\"turn_context\"")
            && !contains_bytes(line, b"\"token_count\"")
            && !contains_bytes(line, b"\"task_started\"")
        {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let Some(payload) = value.get("payload").and_then(|v| v.as_object()) else {
            continue;
        };
        let payload_type = payload.get("type").and_then(|v| v.as_str());
        match value.get("type").and_then(|v| v.as_str()) {
            Some("turn_context") => state.note_turn_context(payload),
            Some("event_msg") if payload_type == Some("task_started") => {
                state.note_task_started(payload)
            }
            Some("event_msg") if payload_type == Some("token_count") => {
                state.note_token_count(payload)
            }
            _ => {}
        }
    }
    state
}

/// Codex rollouts are the only transcripts that carry the turn signals the
/// seed replays; every other provider's incremental parse skips the read.
pub(crate) fn is_codex_rollout_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

fn codex_fact_state_for(source: &dyn SourceBytes, offset: u64) -> CodexFactState {
    if source.identity().codex_rollout {
        seed_codex_fact_state(source, offset)
    } else {
        CodexFactState::default()
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}
fn extract_codex_delegation_metadata(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Ok(value) = serde_json::from_slice::<Value>(trimmed) else {
        return;
    };
    let Some(payload) = value.get("payload").and_then(Value::as_object) else {
        return;
    };
    let Some(provider_session_id) = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    let Some(source_value) = payload.get("source") else {
        return;
    };
    let Some(source) = parse_codex_subagent_source(source_value) else {
        return;
    };
    let Some(at) = obj.timestamp.as_deref().and_then(parse_timestamp) else {
        return;
    };

    let mut metadata = serde_json::Map::new();
    if let Some(depth) = source.depth {
        metadata.insert("depth".to_string(), Value::from(depth));
    }
    if let Some(nickname) = source.agent_nickname.as_deref() {
        metadata.insert(
            "agent_nickname".to_string(),
            Value::from(nickname.to_string()),
        );
    }
    if let Some(role) = source.agent_role.as_deref() {
        metadata.insert("agent_role".to_string(), Value::from(role.to_string()));
    }
    if let Some(path) = source.agent_path.as_deref() {
        metadata.insert("agent_path".to_string(), Value::from(path.to_string()));
    }
    // Keep the provider's source object as evidence as well as the convenient
    // fields above. It is the authority for distinguishing a worker from a
    // plain fork, and no parent edge is inferred when it is absent.
    metadata.insert("source".to_string(), source_value.clone());

    let mut fact = serde_json::Map::new();
    fact.insert(
        "provider_session_id".to_string(),
        Value::from(provider_session_id.to_string()),
    );
    if let Some(parent_provider_session_id) = source.parent_thread_id {
        fact.insert(
            "parent_provider_session_id".to_string(),
            Value::from(parent_provider_session_id),
        );
    }
    fact.insert("metadata".to_string(), Value::Object(metadata));
    push_bounded_provider_fact(
        facts,
        "delegation.metadata",
        at,
        line_offset,
        Value::Object(fact),
    );
}

fn codex_activity_timestamp(
    obj: &RawLine,
    payload: &serde_json::Map<String, Value>,
) -> Option<DateTime<Utc>> {
    obj.timestamp
        .as_deref()
        .and_then(parse_timestamp)
        .or_else(|| {
            payload
                .get("occurred_at_ms")
                .and_then(Value::as_i64)
                .and_then(DateTime::<Utc>::from_timestamp_millis)
        })
}

/// Codex 0.171 writes a completed `spawn_agent` call as `CollabAgentToolCall`
/// (the tool-call id, the child thread ids, model and effort) and no
/// `SubAgentActivity`. Emit the same spawn fact so the child binds to this
/// exact parent tool call. Other collab tools (wait, send_input, close) name
/// existing children and spawn nothing.
fn extract_codex_collab_spawn(
    obj: &RawLine,
    payload: &serde_json::Map<String, Value>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Some(item) = payload.get("item").and_then(Value::as_object) else {
        return;
    };
    if item.get("tool").and_then(Value::as_str) != Some("spawn_agent")
        || item.get("status").and_then(Value::as_str) != Some("completed")
    {
        return;
    }
    let Some(at) = codex_activity_timestamp(obj, payload) else {
        return;
    };
    let parent_tool_call_id = item
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let mut metadata = serde_json::Map::new();
    for key in ["model", "reasoning_effort"] {
        if let Some(value) = item.get(key).filter(|v| !v.is_null()) {
            metadata.insert(key.to_string(), value.clone());
        }
    }
    let children: Vec<Value> = item
        .get("receiver_thread_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| {
            let mut child = serde_json::Map::new();
            child.insert("provider_session_id".to_string(), Value::from(id));
            if let Some(parent_tool_call_id) = parent_tool_call_id {
                child.insert(
                    "parent_tool_call_id".to_string(),
                    Value::from(parent_tool_call_id),
                );
            }
            child.insert("metadata".to_string(), Value::Object(metadata.clone()));
            Value::Object(child)
        })
        .collect();
    if children.is_empty() {
        return;
    }
    push_bounded_provider_fact(
        facts,
        "delegation.spawn",
        at,
        line_offset,
        serde_json::json!({ "children": children }),
    );
}

fn extract_codex_delegation_activity(
    obj: &RawLine,
    payload: &serde_json::Map<String, Value>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    // Codex 0.151 wraps SubAgentActivity in event_msg.item_completed. Older
    // native transcripts put the activity fields directly under payload.
    let activity = payload
        .get("item")
        .and_then(Value::as_object)
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("SubAgentActivity"))
        .unwrap_or(payload);
    let Some(provider_session_id) = activity
        .get("agent_thread_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return;
    };
    let Some(kind) = activity
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| !kind.is_empty())
    else {
        return;
    };
    let Some(at) = codex_activity_timestamp(obj, payload) else {
        return;
    };
    let mut metadata = activity.clone();
    for key in [
        "type",
        "agent_thread_id",
        "kind",
        "event_id",
        "occurred_at_ms",
        "id",
    ] {
        metadata.remove(key);
    }
    let parent_tool_call_id = activity
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let event_id = activity
        .get("event_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let occurred_at_ms = activity.get("occurred_at_ms").and_then(Value::as_i64);
    let mut fact = serde_json::Map::new();
    fact.insert(
        "provider_session_id".to_string(),
        Value::from(provider_session_id.to_string()),
    );
    fact.insert("kind".to_string(), Value::from(kind));
    if let Some(parent_tool_call_id) = parent_tool_call_id {
        fact.insert(
            "parent_tool_call_id".to_string(),
            Value::from(parent_tool_call_id.to_string()),
        );
    }
    if let Some(event_id) = event_id {
        fact.insert("event_id".to_string(), Value::from(event_id.to_string()));
    }
    if let Some(occurred_at_ms) = occurred_at_ms {
        fact.insert("occurred_at_ms".to_string(), Value::from(occurred_at_ms));
    }
    let spawn_metadata = (kind == "started").then(|| metadata.clone());
    fact.insert("metadata".to_string(), Value::Object(metadata));
    push_bounded_provider_fact(
        facts,
        "delegation.activity",
        at,
        line_offset,
        Value::Object(fact),
    );

    // A started SubAgentActivity is source-authored graph evidence. Emit it as
    // a bounded spawn fact so storage can bind the already-served child to this
    // exact parent tool call; this does not represent an active-worker count.
    if let Some(metadata) = spawn_metadata {
        let mut child = serde_json::Map::new();
        child.insert(
            "provider_session_id".to_string(),
            Value::from(provider_session_id.to_string()),
        );
        if let Some(parent_tool_call_id) = parent_tool_call_id {
            child.insert(
                "parent_tool_call_id".to_string(),
                Value::from(parent_tool_call_id.to_string()),
            );
        }
        child.insert("metadata".to_string(), Value::Object(metadata));
        push_bounded_provider_fact(
            facts,
            "delegation.spawn",
            at,
            line_offset,
            serde_json::json!({"children": [Value::Object(child)]}),
        );
    }
}
/// Codex provider facts. Only the handful of line shapes that carry a signal
/// are parsed as a JSON tree; `response_item` rows, the transcript hot path,
/// never reach this point.
fn extract_codex_provider_facts(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    state: &mut CodexFactState,
) {
    let line_type = obj.r#type.as_deref().unwrap_or("");
    let payload_type = obj
        .payload
        .as_ref()
        .and_then(|p| p.r#type.as_deref())
        .unwrap_or("");
    let wanted = matches!(
        (line_type, payload_type),
        ("turn_context", _)
            | ("compacted", _)
            | (
                "event_msg",
                "sub_agent_activity"
                    | "item_completed"
                    | "task_started"
                    | "token_count"
                    | "task_complete"
                    | "turn_aborted"
                    | "error"
                    | "stream_error"
            )
    );
    if !wanted {
        return;
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(trimmed) else {
        return;
    };
    let Some(payload) = value.get("payload").and_then(|v| v.as_object()) else {
        return;
    };
    match (line_type, payload_type) {
        ("turn_context", _) => {
            state.note_turn_context(payload);
            return;
        }
        ("event_msg", "task_started") => {
            state.note_task_started(payload);
            return;
        }
        ("event_msg", "token_count") => {
            state.note_token_count(payload);
            return;
        }
        _ => {}
    }
    if line_type == "event_msg" && matches!(payload_type, "sub_agent_activity" | "item_completed") {
        // Codex 0.151 emits native spawn_agent activity as an item_completed
        // envelope whose item is SubAgentActivity. Keep support for the older
        // direct sub_agent_activity shape, but fail closed on unrelated items.
        if payload_type == "item_completed" {
            let item_type = payload
                .get("item")
                .and_then(Value::as_object)
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str);
            if item_type == Some("CollabAgentToolCall") {
                extract_codex_collab_spawn(obj, payload, line_offset, facts);
                return;
            }
            if item_type != Some("SubAgentActivity") {
                return;
            }
        }
        extract_codex_delegation_activity(obj, payload, line_offset, facts);
        return;
    }
    let Some(at) = obj.timestamp.as_deref().and_then(parse_timestamp) else {
        return;
    };
    let mut push = |kind: &str, payload: serde_json::Value| {
        facts.push(ParsedProviderFact {
            kind: kind.to_string(),
            at,
            source_offset: line_offset,
            payload,
        });
    };
    match (line_type, payload_type) {
        ("compacted", _) => {
            let mut fact = serde_json::Map::new();
            if let Some(items) = payload
                .get("replacement_history")
                .and_then(|v| v.as_array())
            {
                fact.insert(
                    "replacement_items".to_string(),
                    serde_json::Value::from(items.len()),
                );
            }
            if let Some(pre) = state
                .last_usage
                .as_ref()
                .and_then(|u| u.get("total_tokens"))
                .and_then(|v| v.as_u64())
            {
                fact.insert("pre_tokens".to_string(), serde_json::Value::from(pre));
            }
            push("context.compaction", serde_json::Value::Object(fact));
        }
        ("event_msg", "task_complete" | "turn_aborted") => {
            let turn_error = (payload_type == "task_complete")
                .then(|| codex_task_complete_error(payload))
                .flatten();
            if let Some(duration_ms) = payload.get("duration_ms").and_then(|v| v.as_u64()) {
                let mut fact = serde_json::Map::new();
                fact.insert(
                    "duration_ms".to_string(),
                    serde_json::Value::from(duration_ms),
                );
                fact.insert(
                    "outcome".to_string(),
                    serde_json::Value::from(if turn_error.is_some() {
                        "error"
                    } else if payload_type == "task_complete" {
                        "completed"
                    } else {
                        "aborted"
                    }),
                );
                if let Some(reason) = payload.get("reason").and_then(|v| v.as_str()) {
                    fact.insert("reason".to_string(), serde_json::Value::from(reason));
                }
                if let Some(ttft) = payload
                    .get("time_to_first_token_ms")
                    .and_then(|v| v.as_u64())
                {
                    fact.insert(
                        "time_to_first_token_ms".to_string(),
                        serde_json::Value::from(ttft),
                    );
                }
                if let Some(turn_id) = payload.get("turn_id").and_then(|v| v.as_str()) {
                    fact.insert("turn_id".to_string(), serde_json::Value::from(turn_id));
                }
                push("turn.duration", serde_json::Value::Object(fact));
            }
            // The context the next prompt starts from is whatever the last
            // model call reported, whether the turn finished or was stopped.
            if let Some(usage) = state.usage_payload() {
                push("step.usage", usage);
            }
            if let Some(error) = turn_error {
                push("step.api_error", error);
            }
        }
        ("event_msg", "error" | "stream_error") => {
            let Some(message) = payload
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|m| !m.is_empty())
            else {
                return;
            };
            let mut fact = serde_json::Map::new();
            fact.insert(
                "error".to_string(),
                serde_json::Value::from(bounded_text(message, 500)),
            );
            fact.insert("kind".to_string(), serde_json::Value::from(payload_type));
            if let Some(details) = payload
                .get("additional_details")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                fact.insert(
                    "details".to_string(),
                    serde_json::Value::from(bounded_text(details, 500)),
                );
            }
            push("step.api_error", serde_json::Value::Object(fact));
        }
        _ => {}
    }
}

/// The `step.api_error` a failed Codex turn's `task_complete` carries:
/// `{"error": {"message": "Quota exceeded. ...", "codex_error_info":
/// "usage_limit_exceeded"}}` (Codex 0.174). None for a turn that completed.
fn codex_task_complete_error(
    payload: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    let error = payload.get("error").filter(|error| !error.is_null())?;
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .or_else(|| error.as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty())?;
    let mut fact = serde_json::Map::new();
    fact.insert(
        "error".to_string(),
        serde_json::Value::from(bounded_text(message, 500)),
    );
    fact.insert("kind".to_string(), serde_json::Value::from("task_complete"));
    if let Some(info) = error.get("codex_error_info") {
        let code = info
            .as_str()
            .map(str::to_string)
            .or_else(|| info.as_object().and_then(|obj| obj.keys().next().cloned()));
        if let Some(code) = code.filter(|code| !code.is_empty()) {
            fact.insert("code".to_string(), serde_json::Value::from(code));
        }
    }
    fact.insert("terminal".to_string(), serde_json::Value::from(true));
    Some(serde_json::Value::Object(fact))
}

fn extract_codex_event_msg(
    payload: &CodexPayload,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    pending: &mut CodexPending,
) {
    let payload_type = payload.r#type.as_deref().unwrap_or("");
    if payload_type == "task_complete" {
        // Codex 0.174 closes a turn whose model request failed (out of
        // credits, rate limited, ...) with a task_complete that carries the
        // error and no answer. That turn failed; it did not complete.
        let failed = payload
            .error
            .as_deref()
            .is_some_and(|error| !matches!(error.get().trim(), "null" | "{}" | "\"\""));
        events.push(turn_end_event(
            format!("{msg_uuid}-turn-end"),
            None,
            session_id,
            timestamp,
            line_offset,
            Some(raw_line.to_string()),
            if failed {
                EndReason::Error
            } else {
                EndReason::Completed
            },
            "codex_turn_end",
        ));
        return;
    }
    if payload_type != "turn_aborted" {
        return;
    }

    let reason = payload.reason.as_deref().unwrap_or("");
    if reason != "interrupted" {
        // Codex aborts a turn for other reasons too (a replaced turn, a
        // finished review); the turn ended without an answer.
        events.push(turn_end_event(
            format!("{msg_uuid}-turn-end"),
            None,
            session_id,
            timestamp,
            line_offset,
            Some(raw_line.to_string()),
            EndReason::Aborted,
            "codex_turn_end",
        ));
        return;
    }

    events.push(ParsedEvent {
        item: ItemFacts::turn_end(EndReason::Interrupted),
        uuid: format!("{}-action-turn-interrupted", msg_uuid),
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp,
        role: Role::System,
        content_text: Some(CODEX_TURN_INTERRUPTED_TEXT.to_string()),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: CODEX_TURN_INTERRUPTED_RAW_TYPE.to_string(),
        raw_line: Some(raw_line.to_string()),
    });
    pending.suppress_next_turn_aborted_marker = true;
}

/// A raw JSON string field as text; any other shape is absent.
fn codex_raw_str(raw: Option<&RawValue>) -> Option<String> {
    raw.and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
}

fn codex_text_is_turn_aborted_marker(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with(CODEX_TURN_ABORTED_PREFIX)
        && trimmed.ends_with("</turn_aborted>")
        && trimmed.len() > CODEX_TURN_ABORTED_PREFIX.len() + "</turn_aborted>".len()
}

fn extract_codex_events(
    payload: &CodexPayload,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    pending: &mut CodexPending,
) {
    let payload_type = payload.r#type.as_deref().unwrap_or("");

    match payload_type {
        "message" => {
            let role_str = payload.role.as_deref().unwrap_or("");
            // developer messages are system context — skip
            if role_str == "developer" {
                return;
            }

            let role = match role_str {
                "user" => Role::User,
                "assistant" => Role::Assistant,
                _ => return,
            };
            if role != Role::User {
                pending.suppress_next_turn_aborted_marker = false;
            }

            let content_items: &[CodexContentItem] = payload.content.as_deref().unwrap_or(&[]);

            // Filter Codex context-injection user messages.
            // Codex prepends AGENTS.md, environment context, and permission instructions
            // as role=user (not role=developer), so we detect them by content prefix.
            if role == Role::User {
                let input_texts = content_items.iter().filter_map(|item| {
                    (item.r#type.as_deref() == Some("input_text"))
                        .then_some(item.text.as_deref().unwrap_or(""))
                });
                let input_texts = input_texts.collect::<Vec<_>>();
                if input_texts
                    .iter()
                    .any(|text| codex_text_is_turn_aborted_marker(text))
                {
                    if pending.suppress_next_turn_aborted_marker {
                        pending.suppress_next_turn_aborted_marker = false;
                    } else {
                        events.push(ParsedEvent {
                            item: ItemFacts::turn_end(EndReason::Interrupted),
                            uuid: format!("{}-action-turn-interrupted-marker", msg_uuid),
                            parent_uuid: None,
                            session_id: session_id.to_string(),
                            timestamp,
                            role: Role::System,
                            content_text: Some(CODEX_TURN_INTERRUPTED_TEXT.to_string()),
                            tool_name: None,
                            tool_input_json: None,
                            tool_output_text: None,
                            tool_call_id: None,
                            source_offset: line_offset,
                            raw_type: CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE.to_string(),
                            raw_line: Some(raw_line.to_string()),
                        });
                    }
                    return;
                }
                pending.suppress_next_turn_aborted_marker = false;
                if input_texts
                    .iter()
                    .any(|text| codex_text_is_provider_system(text))
                {
                    return;
                }
            }

            // Count image attachments for placeholder text
            let image_count = content_items
                .iter()
                .filter(|item| item.r#type.as_deref() == Some("input_image"))
                .count();

            // Extract real text: join input_text/output_text, strip XML image wrapper tags
            // that Codex injects as <image name=...> / </image> around image blocks.
            let real_text: String = content_items
                .iter()
                .filter_map(|item| {
                    let t = item.r#type.as_deref().unwrap_or("");
                    if t == "input_text" || t == "output_text" {
                        item.text.as_deref()
                    } else {
                        None
                    }
                })
                .filter(|t| {
                    let trimmed = t.trim();
                    !(trimmed.starts_with("<image ") || trimmed == "</image>")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let real_text = strip_historical_console_run_once_prompt(&real_text)
                .map(str::to_string)
                .unwrap_or(real_text);

            // If there are images but no real text, emit a placeholder so the user
            // event is always stored (prevents assistant appearing as first event).
            let text = if real_text.trim().is_empty() && image_count > 0 {
                if image_count == 1 {
                    "[image attached]".to_string()
                } else {
                    format!("[{} images attached]", image_count)
                }
            } else {
                real_text
            };

            if text.trim().is_empty() {
                return;
            }

            // Codex labels the phase itself on assistant messages.
            let item = match codex_raw_str(payload.phase.as_deref()).as_deref() {
                Some("commentary") if role == Role::Assistant => {
                    ItemFacts::phase(Phase::Commentary, PhaseSource::Native)
                }
                Some("final_answer") if role == Role::Assistant => {
                    ItemFacts::phase(Phase::Final, PhaseSource::Native)
                }
                _ => ItemFacts::default(),
            };
            events.push(ParsedEvent {
                item,
                uuid: msg_uuid.to_string(),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role,
                content_text: Some(text),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: format!("codex_{}", role_str),
                raw_line: Some(raw_line.to_string()),
            });
        }
        "function_call" | "custom_tool_call" => {
            pending.suppress_next_turn_aborted_marker = false;
            let is_custom = payload.r#type.as_deref() == Some("custom_tool_call");
            let tool_name = payload.name.as_deref().unwrap_or("").to_string();
            let call_id = payload.call_id.as_deref().unwrap_or("");
            let uuid_suffix = if call_id.is_empty() { "0" } else { call_id };

            // Parse arguments string as raw JSON
            let tool_input = if is_custom {
                payload
                    .input
                    .as_ref()
                    .and_then(|input| RawValue::from_string(input.get().to_string()).ok())
            } else {
                payload
                    .arguments
                    .as_deref()
                    .and_then(codex_arguments_object)
            };
            if tool_name.eq_ignore_ascii_case("update_plan") {
                if let Some(parsed) = tool_input
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                {
                    if let Some(plan) = parsed.get("plan") {
                        let drafts =
                            extract_checklist_from_array(plan, &["step", "title", "content"]);
                        let explanation = parsed.get("explanation").and_then(Value::as_str);
                        if let Some(checklist_payload) = build_checklist_fact_payload(
                            "replace",
                            "update_plan",
                            drafts,
                            explanation,
                            (!call_id.is_empty()).then_some(call_id),
                        ) {
                            emit_checklist_fact(facts, timestamp, line_offset, checklist_payload);
                        }
                    }
                }
            }

            events.push(ParsedEvent {
                item: Default::default(),
                uuid: format!("{}-tool-{}", msg_uuid, uuid_suffix),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Assistant,
                content_text: None,
                tool_name: Some(tool_name),
                tool_input_json: tool_input,
                tool_output_text: None,
                tool_call_id: if call_id.is_empty() {
                    None
                } else {
                    Some(call_id.to_string())
                },
                source_offset: line_offset,
                raw_type: if is_custom {
                    "codex_custom_tool_call".to_string()
                } else {
                    "codex_function_call".to_string()
                },
                raw_line: Some(raw_line.to_string()),
            });
        }
        "function_call_output" | "custom_tool_call_output" => {
            pending.suppress_next_turn_aborted_marker = false;
            let is_custom = payload.r#type.as_deref() == Some("custom_tool_call_output");
            let call_id = payload.call_id.as_deref().unwrap_or("");
            let uuid_suffix = if call_id.is_empty() { "0" } else { call_id };

            // Empty success outputs must still emit a result event so the call
            // does not look orphaned/running forever (same contract as Claude
            // EMPTY_TOOL_RESULT_PLACEHOLDER). Missing `output` entirely is still
            // treated as incomplete evidence and skipped.
            let tool_output_text = match payload.output.as_ref() {
                Some(CodexFunctionOutput::Text(text)) => {
                    if text.is_empty() {
                        EMPTY_TOOL_RESULT_PLACEHOLDER.to_string()
                    } else {
                        text.clone()
                    }
                }
                Some(CodexFunctionOutput::Items(items)) => {
                    let image_count = items
                        .iter()
                        .filter(|item| item.r#type.as_deref() == Some("input_image"))
                        .count();
                    let text: String = items
                        .iter()
                        .filter_map(|item| item.text.as_deref())
                        .filter(|t| !t.trim().is_empty())
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !text.trim().is_empty() {
                        text
                    } else if image_count == 1 {
                        "[image result]".to_string()
                    } else if image_count > 1 {
                        format!("[{} image results]", image_count)
                    } else {
                        EMPTY_TOOL_RESULT_PLACEHOLDER.to_string()
                    }
                }
                None => return,
            };

            events.push(ParsedEvent {
                item: Default::default(),
                uuid: format!("{}-result-{}", msg_uuid, uuid_suffix),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Tool,
                content_text: None,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: Some(tool_output_text),
                tool_call_id: if call_id.is_empty() {
                    None
                } else {
                    Some(call_id.to_string())
                },
                source_offset: line_offset,
                raw_type: if is_custom {
                    "codex_custom_tool_call_output".to_string()
                } else {
                    "codex_function_call_output".to_string()
                },
                raw_line: Some(raw_line.to_string()),
            });
        }
        "web_search_call" | "tool_search_call" => {
            // Provider-run searches. Neither is a function_call, so they fell
            // into the unknown arm and the timeline never showed them. Each
            // becomes a tool call; a web search has no output record, so its
            // completion is the result.
            pending.suppress_next_turn_aborted_marker = false;
            let is_web = payload.r#type.as_deref() == Some("web_search_call");
            let call_id = payload
                .call_id
                .as_deref()
                .or(payload.id.as_deref())
                .unwrap_or("");
            let uuid_suffix = if call_id.is_empty() { "0" } else { call_id };
            let tool_input = if is_web {
                payload.action.clone()
            } else {
                payload
                    .arguments
                    .as_deref()
                    .and_then(codex_arguments_object)
            };
            let tool_call_id = (!call_id.is_empty()).then(|| call_id.to_string());
            events.push(ParsedEvent {
                item: Default::default(),
                uuid: format!("{}-tool-{}", msg_uuid, uuid_suffix),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Assistant,
                content_text: None,
                tool_name: Some(if is_web { "web_search" } else { "tool_search" }.to_string()),
                tool_input_json: tool_input,
                tool_output_text: None,
                tool_call_id: tool_call_id.clone(),
                source_offset: line_offset,
                raw_type: format!("codex_{}", payload.r#type.as_deref().unwrap_or_default()),
                raw_line: Some(raw_line.to_string()),
            });
            if is_web {
                events.push(ParsedEvent {
                    item: Default::default(),
                    uuid: format!("{}-result-{}", msg_uuid, uuid_suffix),
                    parent_uuid: None,
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::Tool,
                    content_text: None,
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: Some(format!(
                        "[web search {}]",
                        payload
                            .status
                            .as_ref()
                            .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
                            .unwrap_or_else(|| "completed".to_string())
                    )),
                    tool_call_id,
                    source_offset: line_offset,
                    raw_type: "codex_web_search_result".to_string(),
                    raw_line: Some(raw_line.to_string()),
                });
            }
        }
        "tool_search_output" => {
            pending.suppress_next_turn_aborted_marker = false;
            let call_id = payload.call_id.as_deref().unwrap_or("");
            let uuid_suffix = if call_id.is_empty() { "0" } else { call_id };
            let tools: Vec<Value> = payload
                .tools
                .as_ref()
                .and_then(|raw| serde_json::from_str(raw.get()).ok())
                .unwrap_or_default();
            let names: Vec<&str> = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                .collect();
            events.push(ParsedEvent {
                item: Default::default(),
                uuid: format!("{}-result-{}", msg_uuid, uuid_suffix),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Tool,
                content_text: None,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: Some(if names.is_empty() {
                    "[no tools found]".to_string()
                } else {
                    format!("Found: {}", names.join(", "))
                }),
                tool_call_id: (!call_id.is_empty()).then(|| call_id.to_string()),
                source_offset: line_offset,
                raw_type: "codex_tool_search_output".to_string(),
                raw_line: Some(raw_line.to_string()),
            });
        }
        "reasoning" => {
            // Codex keeps its reasoning encrypted; a summary is shared rarely.
            let summary = payload
                .summary
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Vec<Value>>(raw.get()).ok())
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n")
                })
                .filter(|text| !text.is_empty());
            let withheld = payload
                .encrypted_content
                .as_deref()
                .is_some_and(|raw| raw.get() != "null");
            if summary.is_none() && !withheld {
                return;
            }
            events.push(ParsedEvent {
                item: ItemFacts::reasoning(if summary.is_some() {
                    Visibility::Summary
                } else {
                    Visibility::Withheld
                }),
                uuid: format!("{msg_uuid}-reasoning"),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::System,
                content_text: summary,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "codex_reasoning".to_string(),
                raw_line: Some(raw_line.to_string()),
            });
        }
        _ => {
            // Unknown Codex payload type — skip
        }
    }
}

// ---------------------------------------------------------------------------
// Claude extraction
// ---------------------------------------------------------------------------

fn extract_user_events(
    content_str: &str,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    // Try parsing as array of ContentItems
    if let Ok(items) = serde_json::from_str::<Vec<ContentItem>>(content_str) {
        // Check if any items are tool_results
        let has_tool_result = items
            .iter()
            .any(|item| item.r#type.as_deref() == Some("tool_result"));

        if has_tool_result {
            extract_tool_results_from_items(
                &items,
                session_id,
                msg_uuid,
                timestamp,
                line_offset,
                raw_line,
                events,
            );
        } else {
            // Regular user message — extract text from items
            let text = extract_user_content_from_items(&items);
            if let Some(text) = text {
                if !text.trim().is_empty() {
                    events.push(ParsedEvent {
                        item: Default::default(),
                        uuid: msg_uuid.to_string(),
                        parent_uuid: None,
                        session_id: session_id.to_string(),
                        timestamp,
                        role: Role::User,
                        content_text: Some(text),
                        tool_name: None,
                        tool_input_json: None,
                        tool_output_text: None,
                        tool_call_id: None,
                        source_offset: line_offset,
                        raw_type: "user".to_string(),
                        raw_line: Some(raw_line.to_string()),
                    });
                }
            }
        }
    } else if let Ok(text) = serde_json::from_str::<String>(content_str) {
        // Plain string content
        if !text.trim().is_empty() {
            events.push(ParsedEvent {
                item: Default::default(),
                uuid: msg_uuid.to_string(),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::User,
                content_text: Some(text),
                tool_name: None,
                tool_input_json: None,
                tool_output_text: None,
                tool_call_id: None,
                source_offset: line_offset,
                raw_type: "user".to_string(),
                raw_line: Some(raw_line.to_string()),
            });
        }
    }
}

pub(super) fn extract_assistant_events(
    content_str: &str,
    stop_reason: Option<&str>,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let items: Vec<ContentItem> = match serde_json::from_str(content_str) {
        Ok(v) => v,
        Err(_) => return,
    };

    let mut first = true;
    for (idx, item) in items.iter().enumerate() {
        let item_type = item.r#type.as_deref().unwrap_or("");

        match item_type {
            "text" => {
                let text = item.text.as_deref().unwrap_or("");
                if !text.trim().is_empty() {
                    events.push(ParsedEvent {
                        // Claude has no phase marker; the stop reason of the
                        // message carrying the text is the protocol's own split.
                        item: phase_from_stop_reason(stop_reason).unwrap_or_default(),
                        uuid: format!("{}-text-{}", msg_uuid, idx),
                        parent_uuid: None,
                        session_id: session_id.to_string(),
                        timestamp,
                        role: Role::Assistant,
                        content_text: Some(text.to_string()),
                        tool_name: None,
                        tool_input_json: None,
                        tool_output_text: None,
                        tool_call_id: None,
                        source_offset: line_offset,
                        raw_type: "assistant".to_string(),
                        raw_line: if first {
                            first = false;
                            Some(raw_line.to_string())
                        } else {
                            None
                        },
                    });
                }
            }
            "tool_use" => {
                let tool_name = item.name.as_deref().unwrap_or("").to_string();
                let tool_id = item.id.as_deref().unwrap_or("");
                let uuid_suffix = if tool_id.is_empty() {
                    format!("{}", idx)
                } else {
                    tool_id.to_string()
                };

                // tool_input stays as Box<RawValue> — zero-copy pass-through
                let tool_input = item.input.as_ref().and_then(|raw| {
                    // Only keep if it's a JSON object (starts with '{')
                    let s = raw.get().trim();
                    if s.starts_with('{') {
                        // Clone the RawValue box (just copies the string, not a DOM tree)
                        Some(raw.clone())
                    } else {
                        None
                    }
                });

                let intent = description_intent(
                    Some(&tool_name),
                    tool_input
                        .as_ref()
                        .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                        .as_ref(),
                );
                events.push(ParsedEvent {
                    item: intent,
                    uuid: format!("{}-tool-{}", msg_uuid, uuid_suffix),
                    parent_uuid: None,
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::Assistant,
                    content_text: None,
                    tool_name: Some(tool_name),
                    tool_input_json: tool_input,
                    tool_output_text: None,
                    tool_call_id: if tool_id.is_empty() {
                        None
                    } else {
                        Some(tool_id.to_string())
                    },
                    source_offset: line_offset,
                    raw_type: "assistant".to_string(),
                    raw_line: if first {
                        first = false;
                        Some(raw_line.to_string())
                    } else {
                        None
                    },
                });
            }
            "thinking" | "redacted_thinking" => {
                // Most Claude thinking blocks keep only a signature: the model
                // reasoned, and the text was withheld.
                let text = item
                    .thinking
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && item_type == "thinking");
                let visibility = if text.is_some() {
                    Visibility::Full
                } else {
                    Visibility::Withheld
                };
                events.push(ParsedEvent {
                    item: ItemFacts::reasoning(visibility),
                    uuid: format!("{}-thinking-{}", msg_uuid, idx),
                    parent_uuid: None,
                    session_id: session_id.to_string(),
                    timestamp,
                    role: Role::System,
                    content_text: text.map(str::to_string),
                    tool_name: None,
                    tool_input_json: None,
                    tool_output_text: None,
                    tool_call_id: None,
                    source_offset: line_offset,
                    raw_type: "claude_thinking".to_string(),
                    raw_line: if first {
                        first = false;
                        Some(raw_line.to_string())
                    } else {
                        None
                    },
                });
            }
            _ => {
                // Any other block (server tool use, a future type) is passed over.
            }
        }
    }
}

/// The whole text Claude writes as a user row when a person interrupts a
/// turn. Exact, so a prompt that merely quotes one does not end a turn.
const CLAUDE_INTERRUPT_MARKERS: [&str; 2] = [
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
];

/// A row that ends a turn and says why.
#[allow(clippy::too_many_arguments)]
fn turn_end_event(
    uuid: String,
    parent_uuid: Option<String>,
    session_id: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: Option<String>,
    reason: EndReason,
    raw_type: &str,
) -> ParsedEvent {
    ParsedEvent {
        item: ItemFacts::turn_end(reason),
        uuid,
        parent_uuid,
        session_id: session_id.to_string(),
        timestamp,
        role: Role::System,
        content_text: None,
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: raw_type.to_string(),
        raw_line,
    }
}

fn extract_tool_results_from_items(
    items: &[ContentItem],
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let mut first = true;
    for (idx, item) in items.iter().enumerate() {
        if item.r#type.as_deref() != Some("tool_result") {
            continue;
        }

        let tool_use_id = item.tool_use_id.as_deref().unwrap_or("");
        let uuid_suffix = if tool_use_id.is_empty() {
            format!("{}", idx)
        } else {
            tool_use_id.to_string()
        };

        let result_text = item
            .result_content
            .as_ref()
            .and_then(|raw| extract_text_from_raw_content(raw.get()));

        // Use extracted text, or fall back to "[tool error]" for empty-content error results
        // so the result event is still emitted and the call/result pair stays linked.
        let output_text = match result_text {
            Some(ref t) if !t.is_empty() => Some(t.clone()),
            _ if item.is_error == Some(true) => Some("[tool error]".to_string()),
            _ => Some(EMPTY_TOOL_RESULT_PLACEHOLDER.to_string()),
        };

        if let Some(text) = output_text {
            events.push(ParsedEvent {
                item: Default::default(),
                uuid: format!("{}-result-{}", msg_uuid, uuid_suffix),
                parent_uuid: None,
                session_id: session_id.to_string(),
                timestamp,
                role: Role::Tool,
                content_text: None,
                tool_name: None,
                tool_input_json: None,
                tool_output_text: Some(text),
                tool_call_id: if tool_use_id.is_empty() {
                    None
                } else {
                    Some(tool_use_id.to_string())
                },
                source_offset: line_offset,
                raw_type: "tool_result".to_string(),
                raw_line: if first {
                    first = false;
                    Some(raw_line.to_string())
                } else {
                    None
                },
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Content extraction helpers
// ---------------------------------------------------------------------------

fn extract_user_content_from_items(items: &[ContentItem]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        match item.r#type.as_deref() {
            Some("text") => {
                if let Some(ref text) = item.text {
                    parts.push(text.clone());
                }
            }
            Some("tool_result") => {
                if let Some(ref raw) = item.result_content {
                    if let Some(text) = extract_text_from_raw_content(raw.get()) {
                        parts.push(text);
                    }
                }
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

/// Extract text from a raw JSON content field (tool_result content).
/// Handles: plain string, array of {type: "text", text: "..."}, or fallback to raw JSON.
fn extract_text_from_raw_content(raw_json: &str) -> Option<String> {
    let trimmed = raw_json.trim();

    if trimmed == "null" {
        return None;
    }

    // Plain string: "some text"
    if trimmed.starts_with('"') {
        if let Ok(s) = serde_json::from_str::<String>(trimmed) {
            return Some(s);
        }
    }

    // Array of content parts
    if trimmed.starts_with('[') {
        #[derive(Deserialize)]
        struct ToolResultPart {
            r#type: Option<String>,
            text: Option<String>,
            tool_name: Option<String>,
        }

        if let Ok(parts) = serde_json::from_str::<Vec<ToolResultPart>>(trimmed) {
            let mut texts = Vec::new();
            for part in &parts {
                if part.r#type.as_deref() == Some("text") {
                    if let Some(ref text) = part.text {
                        texts.push(text.clone());
                    }
                }
            }
            if !texts.is_empty() {
                return Some(texts.join("\n"));
            }

            let image_count = parts
                .iter()
                .filter(|part| part.r#type.as_deref() == Some("image"))
                .count();
            if image_count > 0 {
                return Some(if image_count == 1 {
                    "[image result]".to_string()
                } else {
                    format!("[{} image results]", image_count)
                });
            }

            let tool_refs: Vec<String> = parts
                .iter()
                .filter(|part| part.r#type.as_deref() == Some("tool_reference"))
                .filter_map(|part| part.tool_name.as_ref().cloned())
                .collect();
            if !tool_refs.is_empty() {
                let preview = tool_refs
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                let suffix = if tool_refs.len() > 3 {
                    format!(", +{} more", tool_refs.len() - 3)
                } else {
                    String::new()
                };
                return Some(format!("[tool references: {}{}]", preview, suffix));
            }

            let mut part_types: Vec<String> = Vec::new();
            for part in &parts {
                if let Some(part_type) = part.r#type.as_ref() {
                    if !part_types.iter().any(|existing| existing == part_type) {
                        part_types.push(part_type.clone());
                    }
                }
            }
            if !part_types.is_empty() {
                return Some(format!("[non-text tool result: {}]", part_types.join(", ")));
            }

            return None;
        }
    }

    // Fallback: raw JSON as string
    Some(trimmed.to_string())
}

// ---------------------------------------------------------------------------
// Timestamp parsing
// ---------------------------------------------------------------------------

fn parse_timestamp(ts: &str) -> Option<DateTime<Utc>> {
    if ts.is_empty() {
        return None;
    }

    // Try RFC3339 first (most common)
    if let Ok(dt) = DateTime::parse_from_rfc3339(ts) {
        return Some(dt.with_timezone(&Utc));
    }

    // Handle "Z" suffix → "+00:00"
    let normalized = if let Some(stripped) = ts.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        ts.to_string()
    };

    DateTime::parse_from_rfc3339(&normalized)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

// ---------------------------------------------------------------------------
// Byte utilities
// ---------------------------------------------------------------------------

fn trim_bytes(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|&b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| !b.is_ascii_whitespace())
        .map_or(start, |p| p + 1);
    &bytes[start..end]
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::io::Write;

    fn make_jsonl_file(dir: &Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{}", line).unwrap();
        }
        path
    }

    #[test]
    fn test_parse_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello world"},"cwd":"/home/user/project","gitBranch":"main"}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Hello world")
        );
        assert_eq!(result.metadata.cwd.as_deref(), Some("/home/user/project"));
        assert_eq!(result.metadata.git_branch.as_deref(), Some("main"));
        assert_eq!(result.metadata.project.as_deref(), Some("project"));
    }

    #[test]
    fn test_claude_meta_and_compact_rows_are_system_but_channel_stays_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "claude-meta.jsonl",
            &[
                r#"{"type":"user","uuid":"meta-1","isMeta":true,"message":{"role":"user","content":"Continue from the summary."}}"#,
                r#"{"type":"user","uuid":"compact-1","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued from a summary."}}"#,
                r#"{"type":"user","uuid":"channel-1","isMeta":true,"origin":{"kind":"channel"},"message":{"role":"user","content":"A real channel message."}}"#,
                r#"{"type":"user","uuid":"command-1","isMeta":true,"message":{"role":"user","content":"<command-name>/effort</command-name>"}}"#,
                r#"{"type":"user","uuid":"prompt-1","message":{"role":"user","content":"Build the feature."}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 5);
        let meta = result
            .events
            .iter()
            .find(|event| event.content_text.as_deref() == Some("Continue from the summary."))
            .unwrap();
        assert_eq!(meta.role, Role::System);
        assert_eq!(meta.raw_type, "claude_meta");
        let compact = result
            .events
            .iter()
            .find(|event| {
                event.content_text.as_deref()
                    == Some("This session is being continued from a summary.")
            })
            .unwrap();
        assert_eq!(compact.role, Role::System);
        assert_eq!(compact.raw_type, "claude_compact_summary");
        assert!(result.events.iter().any(|event| {
            event.role == Role::User
                && event.content_text.as_deref() == Some("A real channel message.")
        }));
        assert!(result.events.iter().any(|event| {
            event.role == Role::User
                && event.content_text.as_deref() == Some("<command-name>/effort</command-name>")
        }));
        assert!(result.events.iter().any(|event| {
            event.role == Role::User && event.content_text.as_deref() == Some("Build the feature.")
        }));
    }

    #[test]
    fn claude_orphan_task_summary_is_calm_and_keeps_the_raw_line() {
        let dir = tempfile::tempdir().unwrap();
        let content = r#"<task-notification>
<task-id>task-a</task-id>
<task-id>task-b</task-id>
<task-id>__orphan_summary__:shell</task-id>
<status>stopped</status>
<summary>2 background shell command tasks didn't finish before the previous session ended. Task ids: task-a, task-b.</summary>
<note>No completion record was found in the previous session. The tasks might still be running.</note>
</task-notification>"#;
        let raw_line = json!({
            "parentUuid": "parent-placeholder",
            "isSidechain": false,
            "promptId": "prompt-placeholder",
            "type": "user",
            "message": {
                "role": "user",
                "content": content
            },
            "uuid": "orphan-notification",
            "timestamp": "2026-10-06T15:41:42.052Z",
            "origin": {
                "kind": "task-notification"
            },
            "promptSource": "system",
            "queueSkipAttachments": true,
            "queueTranscriptOnly": true,
            "userType": "external",
            "entrypoint": "sdk-cli",
            "cwd": "/Users/example",
            "sessionId": "session-placeholder",
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "claude-orphan-summary.jsonl",
            &[raw_line.as_str()],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        let event = &result.events[0];
        assert_eq!(event.role, Role::System);
        assert_eq!(
            event.content_text.as_deref(),
            Some("Background tasks from the previous run were no longer running: task-a, task-b")
        );
        assert_eq!(event.raw_type, "claude_task_notification");
        assert_eq!(event.raw_line.as_deref(), Some(raw_line.as_str()));
    }

    #[test]
    fn test_claude_task_notification_after_a_preamble_is_kept() {
        // Shape from a Claude Code 2.1 subagent transcript: the harness puts a
        // preamble before the block, and a Monitor event has no status. Both
        // rows were dropped when the block had to open the content.
        let dir = tempfile::tempdir().unwrap();
        let preamble = "[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user.\n\n";
        let line = |uuid: &str, content: String| {
            json!({
                "type": "user",
                "isMeta": true,
                "isSidechain": true,
                "uuid": uuid,
                "timestamp": "2026-11-15T16:03:19.295Z",
                "origin": {"kind": "task-notification", "producer": "session-task"},
                "message": {"role": "user", "content": content},
            })
            .to_string()
        };
        let monitor = line(
            "monitor-event",
            format!("{preamble}<task-notification>\n<task-id>b6fssj8uy</task-id>\n<summary>Monitor event: \"first tick\"</summary>\n<event>tick 0 ok</event>\n</task-notification>"),
        );
        let unclosed = line(
            "unclosed",
            format!("{preamble}<task-notification>\n<task-id>x</task-id>"),
        );
        let path = make_jsonl_file(
            dir.path(),
            "claude-preamble-notification.jsonl",
            &[monitor.as_str(), unclosed.as_str()],
        );

        let result = parse_session_file(&path, 0).unwrap();
        let rows: Vec<(&str, &str)> = result
            .events
            .iter()
            .map(|event| (event.uuid.as_str(), event.raw_type.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("monitor-event", "claude_task_notification"),
                ("unclosed", "claude_meta")
            ]
        );
        assert!(result.events[0]
            .content_text
            .as_deref()
            .is_some_and(
                |text| text.contains("first tick") && !text.contains("SYSTEM NOTIFICATION")
            ));
    }

    #[test]
    fn test_claude_task_notification_decodes_xml_entities_subagent_tokens_and_interim_flag() {
        let dir = tempfile::tempdir().unwrap();
        let shell_line = json!({
            "type": "queue-operation",
            "operation": "enqueue",
            "timestamp": "2026-12-06T21:38:14.694Z",
            "sessionId": "e8cd76c4-c24d-41b6-83a9-488479a6e2d9",
            "content": "<task-notification>\n<task-id>buya3knly</task-id>\n<tool-use-id>toolu_01UKrUnNsxEXDkDoeQGSxqMY</tool-use-id>\n<status>completed</status>\n<summary>Background command \"[ &quot;$s&quot; = ok ] &amp;&amp; echo &lt;done&gt; &amp;amp; &unknown; &#38; &#x26;\" completed (exit code 0)</summary>\n</task-notification>",
        })
        .to_string();
        let waiting_agent = json!({
            "type": "user",
            "uuid": "agent-wait-1",
            "timestamp": "2026-12-06T21:34:18.877Z",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "message": {
                "role": "user",
                "content": "<task-notification>\n<task-id>a3e27cb37ec3ea27a</task-id>\n<status>completed</status>\n<summary>Agent \"W2: first import experience\" is waiting on its own background work</summary>\n<note>This agent stopped with background work of its own still running. It may resume on its own when that work completes or reports, and the same task-id notifies again if it does; the result below may be interim.</note>\n<result>Interim status: a &amp; b</result>\n<usage><subagent_tokens>247163</subagent_tokens><tool_uses>94</tool_uses><duration_ms>797261</duration_ms></usage>\n</task-notification>"
            }
        })
        .to_string();
        let finished_agent = json!({
            "type": "user",
            "uuid": "agent-done-1",
            "timestamp": "2026-12-06T21:37:28.676Z",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "message": {
                "role": "user",
                "content": "<task-notification>\n<task-id>a071b3348cc0dc290</task-id>\n<status>completed</status>\n<summary>Agent \"Decouple normalizer from shipper\" finished</summary>\n<note>A task-notification fires each time this agent stops with no live background children of its own. The user can send it another message and resume it, so the same task-id may notify more than once.</note>\n<result>Shipped cleanly.</result>\n<usage><subagent_tokens>365223</subagent_tokens><tool_uses>137</tool_uses><duration_ms>968915</duration_ms></usage>\n</task-notification>"
            }
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "claude-21337-notices.jsonl",
            &[
                shell_line.as_str(),
                waiting_agent.as_str(),
                finished_agent.as_str(),
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        // Timeline event content_text decodes XML entities once (never double-decoding &amp;amp;).
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Background command \"[ \"$s\" = ok ] && echo <done> &amp; &unknown; & &\" completed (exit code 0)")
        );
        let facts: Vec<&ParsedProviderFact> = result
            .provider_facts
            .iter()
            .filter(|f| f.kind == "delegation.task_notification")
            .collect();
        assert_eq!(facts.len(), 3);
        assert_eq!(
            facts[0].payload["stream_label"],
            "[ \"$s\" = ok ] && echo <done> &amp; &unknown; & &"
        );
        assert_eq!(facts[0].payload.get("interim"), None);

        assert_eq!(facts[1].payload["subagent_tokens"], 247163);
        assert_eq!(facts[1].payload["tool_uses"], 94);
        assert_eq!(facts[1].payload["duration_ms"], 797261);
        assert_eq!(facts[1].payload["result"], "Interim status: a & b");
        assert_eq!(facts[1].payload["interim"], true);

        // A genuinely finished agent also carries a resumable <note>, and must NOT be marked interim.
        assert_eq!(facts[2].payload["subagent_tokens"], 365223);
        assert_eq!(facts[2].payload["tool_uses"], 137);
        assert_eq!(facts[2].payload.get("interim"), None);
    }

    #[test]
    fn test_claude_delivered_agent_notice_is_two_rows_with_one_pairing_key() {
        // Shape from session 723eef98 (Claude Code 2.1, 2026-12-08): a finished
        // background agent is an `enqueue` queue-operation, then 9 ms later the
        // `user` line that delivers the same `<task-notification>`. The parser
        // stays line-local and keeps both; the server hides the queue copy by
        // pairing the two facts on (task id, status, event), so both facts must
        // carry that key and the user copy must say everything the queue one does.
        let dir = tempfile::tempdir().unwrap();
        let notice = "<task-notification>\n<task-id>a5f0c3e1d2b4a6978</task-id>\n<tool-use-id>toolu_01Retry</tool-use-id>\n<status>completed</status>\n<summary>Agent \"Fix the flaky import test\" finished</summary>\n<result>The import test is stable.</result>\n<usage><subagent_tokens>51234</subagent_tokens><tool_uses>12</tool_uses><duration_ms>94000</duration_ms></usage>\n</task-notification>";
        let enqueue = json!({
            "type": "queue-operation",
            "operation": "enqueue",
            "timestamp": "2026-12-08T14:37:58.928Z",
            "sessionId": "723eef98-4b81-4665-b7e7-87427c5adba6",
            "content": notice,
        })
        .to_string();
        let delivery = json!({
            "parentUuid": "e24ebe80-0000-4000-8000-000000000000",
            "type": "user",
            "uuid": "b6d75265-0000-4000-8000-000000000000",
            "timestamp": "2026-12-08T14:37:58.937Z",
            "sessionId": "723eef98-4b81-4665-b7e7-87427c5adba6",
            "origin": {"kind": "task-notification", "producer": "session-task"},
            "turnOrigin": "task_notification",
            "message": {"role": "user", "content": notice},
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "723eef98-4b81-4665-b7e7-87427c5adba6.jsonl",
            &[enqueue.as_str(), delivery.as_str()],
        );
        let result = parse_session_file(&path, 0).unwrap();

        let delivery_offset = (enqueue.len() + 1) as u64;
        let rows: Vec<(&str, u64, Option<&str>)> = result
            .events
            .iter()
            .filter(|event| event.raw_type == "claude_task_notification")
            .map(|event| {
                (
                    event.uuid.as_str(),
                    event.source_offset,
                    event.content_text.as_deref(),
                )
            })
            .collect();
        let finished = Some("Agent \"Fix the flaky import test\" finished");
        assert_eq!(
            rows,
            vec![
                ("queue-task-0", 0, finished),
                (
                    "b6d75265-0000-4000-8000-000000000000",
                    delivery_offset,
                    finished
                ),
            ]
        );

        let facts: Vec<&ParsedProviderFact> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "delegation.task_notification")
            .collect();
        assert_eq!(facts.len(), 2);
        let (queued, delivered) = (&facts[0].payload, &facts[1].payload);
        assert_eq!(facts[0].source_offset, 0);
        assert_eq!(facts[1].source_offset, delivery_offset);
        assert_eq!(queued["source"], "queue_operation");
        assert_eq!(delivered["source"], "user_message");
        for key in ["task_id", "status", "event"] {
            assert_eq!(queued.get(key), delivered.get(key), "pairing key {key}");
        }
        assert_eq!(delivered["task_id"], "a5f0c3e1d2b4a6978");
        assert_eq!(delivered["status"], "completed");
        // Nothing the queue copy says is lost by showing the user copy.
        for (key, value) in queued.as_object().unwrap() {
            if key != "source" {
                assert_eq!(delivered.get(key), Some(value), "user copy keeps {key}");
            }
        }
    }

    #[test]
    fn test_claude_monitor_events_keep_their_text_and_name_their_task() {
        // Shapes from a Claude Code 2.1 session (2026-12-04): a Monitor event
        // absorbed mid-turn is an `enqueue` then a `remove` queue-operation; a
        // stream end, an expiry and a background command end are task notices.
        let dir = tempfile::tempdir().unwrap();
        let queue = |op: &str, at: &str, content: &str| {
            let mut line = json!({
                "type": "queue-operation",
                "operation": op,
                "timestamp": at,
                "sessionId": "1130d09a-44a6-4738-a845-b51c9aa6a196",
                "content": content,
            });
            if op == "remove" {
                line["reason"] = json!("absorbed_mid_turn");
            }
            line.to_string()
        };
        let tick = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...</event>\n</task-notification>";
        let traceback = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>Traceback (most recent call last)\nColabRequestError: Failed to issue request POST</event>\n</task-notification>";
        let expired = "<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>[Monitor expired after 30m with 33 events delivered]</event>\n</task-notification>";
        let ended = "<task-notification>\n<task-id>b7sxvzn6s</task-id>\n<status>completed</status>\n<summary>Monitor \"lane pilot key events\" stream ended</summary>\n</task-notification>";
        let shell = "<task-notification>\n<task-id>bxnjwu5rd</task-id>\n<tool-use-id>toolu_015PVjKRyo6itLMcji3hK6xr</tool-use-id>\n<status>completed</status>\n<summary>Background command \"Wait for lane allocation or failure\" completed (exit code 0)</summary>\n</task-notification>";
        let lines = [
            queue("enqueue", "2026-12-04T17:48:27.000Z", tick),
            queue("remove", "2026-12-04T17:48:27.100Z", tick),
            queue("enqueue", "2026-12-04T17:48:31.000Z", traceback),
            queue("remove", "2026-12-04T17:48:31.100Z", traceback),
            queue("enqueue", "2026-12-04T18:11:47.000Z", expired),
            queue("enqueue", "2026-12-04T18:16:31.000Z", ended),
            queue("enqueue", "2026-12-04T18:05:02.000Z", shell),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let path = make_jsonl_file(dir.path(), "claude-monitor-stream.jsonl", &refs);
        let result = parse_session_file(&path, 0).unwrap();

        // One row per event: the `remove` copies stay out.
        let rows = result
            .events
            .iter()
            .filter(|event| event.raw_type == "claude_task_notification")
            .count();
        assert_eq!(rows, 5);

        let payloads: Vec<&Value> = result
            .provider_facts
            .iter()
            .filter(|fact| {
                fact.kind == "delegation.task_notification"
                    && fact.payload["source"] == "queue_operation"
            })
            .map(|fact| &fact.payload)
            .collect();
        // One fact per row too: the `remove` copies add none.
        assert_eq!(payloads.len(), 5);
        let field = |payload: &Value, key: &str| payload[key].as_str().map(str::to_string);
        let first = payloads[0];
        assert_eq!(field(first, "task_id").as_deref(), Some("bhpflwe8p"));
        assert_eq!(field(first, "stream_kind").as_deref(), Some("monitor"));
        assert_eq!(
            field(first, "stream_label").as_deref(),
            Some("lane.py alpasim pilot progress")
        );
        assert_eq!(
            field(first, "event").as_deref(),
            Some("[colab_lane] GPU H100 unavailable (rc=1); trying next candidate...")
        );
        assert!(first.get("status").is_none());
        let multi_line = payloads
            .iter()
            .find(|payload| {
                field(payload, "event").is_some_and(|e| e.contains("ColabRequestError"))
            })
            .expect("traceback event");
        assert!(field(multi_line, "event").unwrap().contains('\n'));
        let expiry = payloads
            .iter()
            .find(|payload| {
                field(payload, "event").is_some_and(|e| e.starts_with("[Monitor expired"))
            })
            .expect("expiry event");
        assert_eq!(field(expiry, "status").as_deref(), Some("expired"));
        let stream_end = payloads
            .iter()
            .find(|payload| field(payload, "task_id").as_deref() == Some("b7sxvzn6s"))
            .expect("stream end");
        assert_eq!(field(stream_end, "stream_kind").as_deref(), Some("monitor"));
        assert_eq!(
            field(stream_end, "stream_label").as_deref(),
            Some("lane pilot key events")
        );
        assert_eq!(field(stream_end, "status").as_deref(), Some("completed"));
        let command = payloads
            .iter()
            .find(|payload| field(payload, "task_id").as_deref() == Some("bxnjwu5rd"))
            .expect("background command");
        assert_eq!(field(command, "stream_kind").as_deref(), Some("shell"));
        assert_eq!(
            field(command, "stream_label").as_deref(),
            Some("Wait for lane allocation or failure")
        );
    }

    #[test]
    fn test_claude_a_batch_of_long_monitor_events_stays_under_the_fact_cap() {
        // Five 2,000-character events in one popAll pass the 8,192 cap
        // together; the fact must survive with every event accounted for.
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(1_990);
        let one = |n: usize| {
            format!("<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane\"</summary>\n<event>{n}{long}</event>\n</task-notification>")
        };
        let content = (0..5).map(one).collect::<Vec<_>>().join("\n");
        let line = json!({
            "type": "queue-operation",
            "operation": "popAll",
            "timestamp": "2026-12-04T17:50:00.000Z",
            "content": content,
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "claude-monitor-long-batch.jsonl",
            &[line.as_str()],
        );
        let result = parse_session_file(&path, 0).unwrap();
        let fact = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.task_notification")
            .expect("the fact survives the cap");
        assert!(
            serde_json::to_string(&fact.payload)
                .unwrap()
                .chars()
                .count()
                <= MAX_PROVIDER_FACT_PAYLOAD_CHARS
        );
        let kept = fact.payload["additional_items"].as_array().unwrap().len() as u64;
        let omitted = fact.payload["omitted_items"].as_u64().unwrap_or(0);
        assert_eq!(1 + kept + omitted, 5);
        assert!(kept >= 2, "kept {kept}");
    }

    #[test]
    fn test_claude_batched_monitor_events_of_one_task_are_all_kept() {
        // A popAll can carry several events of one Monitor: same task id, no
        // status. Each is its own notice, not a duplicate of the first.
        let dir = tempfile::tempdir().unwrap();
        let one = |text: &str| {
            format!("<task-notification>\n<task-id>bhpflwe8p</task-id>\n<summary>Monitor event: \"lane.py alpasim pilot progress\"</summary>\n<event>{text}</event>\n</task-notification>")
        };
        let line = json!({
            "type": "queue-operation",
            "operation": "popAll",
            "timestamp": "2026-12-04T17:50:00.000Z",
            "content": format!("{}\n{}\n{}", one("round 1 failed"), one("round 2 failed"), one("round 2 failed")),
        })
        .to_string();
        let path = make_jsonl_file(dir.path(), "claude-monitor-batch.jsonl", &[line.as_str()]);
        let result = parse_session_file(&path, 0).unwrap();
        let fact = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.task_notification")
            .expect("task notification fact");
        assert_eq!(fact.payload["event"], "round 1 failed");
        // A repeated text is a second event, not a copy.
        let more = fact.payload["additional_items"].as_array().unwrap();
        assert_eq!(more.len(), 2);
        assert!(more.iter().all(|item| item["event"] == "round 2 failed"));
    }

    #[test]
    fn test_parse_pi_message_envelope_yields_events() {
        // Captured from the pi Console turn that served an empty session: the
        // transcript was written and bound, the run completed, and the archive
        // held nothing. pi types every record `message` and puts the role inside
        // the envelope, which is neither Claude's placement (role is the type)
        // nor Cursor's (role at top level), so every line matched no branch.
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "2026-08-24T00-51-28-286Z_01a03140-3b9e-7866-bc73-73a1719f2a84.jsonl",
            &[
                r#"{"type":"session","version":3,"id":"01a03140-3b9e-7866-bc73-73a1719f2a84","timestamp":"2026-08-24T00:51:28.286Z","cwd":"/Users/davidrose/git/zerg"}"#,
                r#"{"type":"model_change","id":"a1","parentId":null,"timestamp":"2026-08-24T00:51:28.400Z","provider":"openrouter","modelId":"x"}"#,
                r#"{"type":"message","id":"e924ad85","parentId":"72149a9a","timestamp":"2026-08-24T00:51:28.811Z","message":{"role":"user","content":[{"type":"text","text":"Reply with exactly LH_SERVED_pi and nothing else."}]}}"#,
                r#"{"type":"message","id":"4fe8d1c0","parentId":"e924ad85","timestamp":"2026-08-24T00:51:31.861Z","message":{"role":"assistant","content":[{"type":"text","text":"LH_SERVED_pi"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        let messages: Vec<_> = result
            .events
            .iter()
            .filter(|event| matches!(event.role, Role::User | Role::Assistant))
            .collect();
        assert_eq!(
            messages.len(),
            2,
            "a completed pi turn must archive its user prompt and assistant reply"
        );
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].content_text.as_deref(), Some("LH_SERVED_pi"));
    }

    #[test]
    fn omp_dispatch_keeps_opaque_identity_and_omp_taxonomy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.jsonl");
        std::fs::write(
            &path,
            include_str!("../../tests/fixtures/golden/omp/native.jsonl"),
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert_eq!(
            result.metadata.provider_session_id.as_deref(),
            Some("omp-native-18-1-14")
        );
        assert_ne!(result.metadata.session_id, "omp-native-18-1-14");
        assert_eq!(
            result.metadata.session_id,
            crate::pipeline::omp_header::deterministic_session_id("omp-native-18-1-14")
        );
        assert!(Uuid::parse_str(&result.metadata.session_id).is_ok());
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_tool_call"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_tool_result"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_unknown_unknown_future_record"));
        assert!(result
            .events
            .iter()
            .all(|event| !event.raw_type.starts_with("pi_")));
        assert!(result
            .events
            .iter()
            .all(|event| !event.raw_type.starts_with("antigravity_")
                && !event.raw_type.starts_with("claude_")
                && !event.raw_type.starts_with("cursor_")
                && !event.raw_type.starts_with("codex_")));
        assert_eq!(result.metadata.forked_from_session_id, None);
        assert_eq!(
            result.metadata.parent_provider_session_id.as_deref(),
            Some("omp-parent-opaque")
        );
        assert!(result
            .source_lines
            .iter()
            .any(|line| line.raw_line.contains("omp-parent-opaque")));
        let title = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "session.title")
            .unwrap();
        assert_eq!(title.payload["provider"], "omp");
        assert!(result.provider_facts.iter().any(|fact| {
            fact.kind == "session.title" && fact.payload["title"] == "Updated OMP title"
        }));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_reset_boundary"));
        let compaction = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "context.compaction")
            .unwrap();
        assert_eq!(
            result
                .provider_facts
                .iter()
                .filter(|fact| fact.kind == "context.compaction")
                .count(),
            1
        );
        assert_eq!(compaction.payload["provider"], "omp");
        assert_eq!(compaction.payload["pre_tokens"], 1200);
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_model_change"));
        assert_eq!(result.source_lines.len(), 11);
        let lineage = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.metadata")
            .expect("OMP parentSession emits a delegation metadata observation");
        assert_eq!(lineage.payload["provider_session_id"], "omp-native-18-1-14");
        assert_eq!(
            lineage.payload["parent_provider_session_id"],
            "omp-parent-opaque"
        );
        assert_eq!(
            lineage.payload["metadata"]["source"],
            "session_header/parentSession"
        );
        assert_eq!(
            lineage.payload["metadata"]["parentSession"],
            "omp-parent-opaque"
        );
        assert!(!result
            .provider_facts
            .iter()
            .any(|fact| fact.kind == "delegation.activity"));
    }

    #[test]
    fn omp_absolute_parent_session_is_a_hidden_child_edge() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("child.jsonl");
        let parent_path = dir.path().join("parent.jsonl");
        std::fs::write(
            &path,
            format!(
                r#"{{"type":"session","version":3,"id":"omp-child-absolute","timestamp":"2026-09-09T00:00:00.000Z","cwd":"/tmp/omp","parentSession":"{}"}}"#,
                parent_path.display()
            ) + "\n{\"type\":\"message\",\"id\":\"omp-child-user-01\",\"parentId\":null,\"timestamp\":\"2026-09-09T00:00:01.000Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"child\"}]}}}\n",
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert_eq!(
            result.metadata.parent_provider_session_id.as_deref(),
            Some(parent_path.to_str().unwrap())
        );
        assert!(result.metadata.is_sidechain);
        let lineage = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.metadata")
            .unwrap();
        assert_eq!(
            lineage.payload["metadata"]["parentSession"],
            parent_path.to_str().unwrap()
        );
        assert!(!result
            .provider_facts
            .iter()
            .any(|fact| fact.kind == "delegation.activity"));
    }

    #[test]
    fn omp_session_without_parent_has_no_delegation_observation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("root.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"session","version":3,"id":"omp-root-18-1-14","timestamp":"2026-09-09T00:00:00.000Z","cwd":"/tmp/omp","parentSession":""}"#,
                "\n",
                r#"{"type":"message","id":"omp-root-user-01","parentId":null,"timestamp":"2026-09-09T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"root only"}]}}"#,
                "\n",
            ),
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert_eq!(result.metadata.parent_provider_session_id, None);
        assert!(!result
            .provider_facts
            .iter()
            .any(|fact| fact.kind.starts_with("delegation.")));
    }

    #[test]
    fn omp_unknown_and_malformed_records_never_leave_the_omp_lane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("adversarial.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"title\",\"title\":\"OMP\"}\n",
                "{\"type\":\"session\",\"id\":\"opaque\",\"cwd\":\"/tmp/omp\"}\n",
                "{\"type\":\"assistant\",\"role\":\"user\",\"timestamp\":\"2026-09-09T00:00:00Z\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"must stay raw\"}]}}\n",
                "{\"type\":\"title_change\",\"title\":\"next\"}\n",
                "{\"type\":\"mode_change\"}\n",
                "not-json\n",
            ),
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        let raw_types: Vec<&str> = result
            .events
            .iter()
            .map(|event| event.raw_type.as_str())
            .collect();
        assert!(raw_types.contains(&"omp_unknown_assistant"));
        assert!(raw_types.contains(&"omp_title_change"));
        assert!(raw_types.contains(&"omp_mode_change"));
        assert!(raw_types.contains(&"omp_unknown_malformed"));
        assert!(result
            .events
            .iter()
            .any(|event| event.uuid.starts_with("omp-offset-")));
        assert!(result
            .events
            .iter()
            .all(|event| !event.uuid.starts_with("pi-offset-")
                && !event.raw_type.starts_with("cursor_")
                && !event.raw_type.starts_with("claude_")
                && !event.raw_type.starts_with("codex_")
                && !event.raw_type.starts_with("antigravity_")));
        assert!(result
            .source_lines
            .iter()
            .any(|line| line.raw_line == "not-json"));
    }

    #[test]
    fn omp_aborted_turn_is_not_a_provider_failure_but_an_error_still_is() {
        // 2026-12-09: OMP, resumed for the next Console turn, closed the turn its
        // last process left open with this record, 1.3 s before the new message.
        // As a step.api_error it headlined the running turn "Provider crashed".
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.jsonl");
        let cwd = dir.path().display().to_string();
        let lines = [
            format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#),
            r#"{"type":"message","id":"omp-resume","timestamp":"2026-12-09T02:15:51.958Z","message":{"role":"assistant","provider":"cursor","model":"gemini-4-neon","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0},"content":[],"stopReason":"aborted","errorMessage":"Previous OMP process exited before completing the turn."}}"#.to_string(),
            r#"{"type":"message","id":"omp-esc","timestamp":"2026-12-09T02:16:00.000Z","message":{"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"Interrupted by user"}}"#.to_string(),
            r#"{"type":"message","id":"omp-failed","timestamp":"2026-12-09T02:17:00.000Z","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Cursor stream ended before turnEnded"}}"#.to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        let errors: Vec<&str> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .map(|fact| fact.payload["error"].as_str().unwrap())
            .collect();
        assert_eq!(errors, vec!["Cursor stream ended before turnEnded"]);
    }

    #[test]
    fn omp_projects_nested_model_identity_and_keeps_blob_pointer_in_the_raw_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.jsonl");
        let cwd = dir.path().display().to_string();
        let lines = [
            format!(
                r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#
            ),
            r#"{"type":"message","id":"omp-user","message":{"role":"user","content":[{"type":"image","data":"blob:sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mimeType":"image/png"}]}}"#.to_string(),
            r#"{"type":"message","id":"omp-assistant","message":{"role":"assistant","provider":"openai","modelId":"gpt-5.2","usage":{"input":4,"output":2},"content":[{"type":"text","text":"done"}],"stopReason":"stop"}}"#.to_string(),
            r#"{"type":"model_change","id":"omp-model","message":{"provider":"openai","modelId":"gpt-5.2"}}"#.to_string(),
            r#"{"type":"reset_boundary","id":"omp-clear","reason":"clear"}"#.to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        let user_events: Vec<&ParsedEvent> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(
            user_events.len(),
            1,
            "an image-only user message is exactly one row"
        );
        assert_eq!(
            user_events[0].content_text.as_deref(),
            Some("[image attached: image/png]")
        );
        // The provider pointer is not row content, but it is never lost: it
        // stays in the raw line for the media lane.
        assert!(result
            .source_lines
            .iter()
            .any(|line| line.raw_line.contains("blob:sha256:")));
        let model_change = result
            .events
            .iter()
            .find(|event| event.raw_type == "omp_model_change")
            .unwrap();
        assert_eq!(
            model_change.content_text.as_deref(),
            Some("Model changed to openai/gpt-5.2")
        );
        let usage = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "step.usage")
            .unwrap();
        assert_eq!(usage.payload["model"], "gpt-5.2");
        assert_eq!(usage.payload["native_provider"], "openai");
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "omp_reset_boundary"));
        assert!(!result
            .provider_facts
            .iter()
            .any(|fact| fact.kind == "context.compaction" && fact.source_offset > 0));
    }

    #[test]
    fn pi_transcript_resolves_a_pasted_image_from_the_provider_blob_store() {
        // A pasted screenshot is not in the transcript: the provider wrote the
        // bytes to `blobs/<digest>` and referenced them by digest. The row must
        // still render, and the raw line must keep a reconstructable reference
        // instead of megabytes of nothing.
        let dir = tempfile::tempdir().unwrap();
        let blob_bytes = b"\x89PNG\r\nblob-backed image".to_vec();
        let digest = format!("{:x}", Sha256::digest(&blob_bytes));
        let blob_dir = dir.path().join("agent").join("blobs");
        std::fs::create_dir_all(&blob_dir).unwrap();
        std::fs::write(blob_dir.join(&digest), &blob_bytes).unwrap();

        let session_dir = dir.path().join("agent").join("sessions").join("cwd");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("session.jsonl");
        let cwd = dir.path().display().to_string();
        let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
        let line = format!(
            r#"{{"type":"message","id":"omp-user","message":{{"role":"user","content":[{{"type":"text","text":"look at this"}},{{"type":"image","data":"blob:sha256:{digest}","mimeType":"image/png"}}]}}}}"#
        );
        std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();

        assert_eq!(
            result.media_objects.len(),
            1,
            "the blob becomes one media object"
        );
        assert_eq!(result.media_objects[0].bytes, blob_bytes);
        assert_eq!(result.media_objects[0].sha256, digest);
        assert_eq!(result.media_objects[0].mime_type, "image/png");

        let raw = &result.source_lines[1].raw_line;
        assert!(
            raw.contains("longhouse_media_ref:sha256="),
            "raw line carries the placeholder"
        );
        assert!(
            !raw.contains("blob:sha256:"),
            "the provider pointer is replaced, not shipped"
        );

        let user_events: Vec<&ParsedEvent> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(user_events.len(), 1, "one message stays one row");
        assert_eq!(
            user_events[0].content_text.as_deref(),
            Some("look at this\n\n[image attached: image/png]")
        );
    }

    #[test]
    fn omp_image_file_tag_is_not_user_text() {
        let text = "<file name=\"/w/.longhouse/attachments/r/a.jpg\">[Image: original 16x16, displayed at 200x200.]</file>\nWhat color is this?";
        assert_eq!(strip_omp_image_file_tags(text), "What color is this?");
        let two = "<file name=\"/a.png\">[Image: a]</file>\n<file name=\"/b.png\">[Image: b]</file>\nCompare";
        assert_eq!(strip_omp_image_file_tags(two), "Compare");
        // A text file's contents are what the user attached; keep them.
        let text_file = "<file name=\"/notes.md\">hello</file>\nsummarize";
        assert_eq!(strip_omp_image_file_tags(text_file), text_file);
        assert_eq!(strip_omp_image_file_tags("plain words"), "plain words");
    }

    #[test]
    fn pi_blob_reference_without_matching_bytes_emits_no_media() {
        // The digest is a filename the provider wrote. A store that disagrees
        // with its own name must not become evidence.
        let dir = tempfile::tempdir().unwrap();
        let digest = "a".repeat(64);
        let blob_dir = dir.path().join("agent").join("blobs");
        std::fs::create_dir_all(&blob_dir).unwrap();
        std::fs::write(blob_dir.join(&digest), b"not the bytes you asked for").unwrap();

        let session_dir = dir.path().join("agent").join("sessions").join("cwd");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("session.jsonl");
        let cwd = dir.path().display().to_string();
        let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
        let line = format!(
            r#"{{"type":"message","id":"omp-user","message":{{"role":"user","content":[{{"type":"image","data":"blob:sha256:{digest}","mimeType":"image/png"}}]}}}}"#
        );
        std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        assert!(
            result.media_objects.is_empty(),
            "unverified bytes are not media"
        );
        assert!(
            result.source_lines[1].raw_line.contains("blob:sha256:"),
            "an unresolvable pointer stays a pointer"
        );
    }

    #[test]
    fn claude_hook_steer_becomes_the_user_message_it_carries() {
        let steer = "The user of this session sent this steer from Longhouse while you were working: \
                     \"also fix \"attachments\" mid-turn\". It is the user's own instruction, delivered \
                     by this session's Longhouse hook, and it updates the current request.";
        let lines = [
            json!({"type": "user", "uuid": "u-1", "timestamp": "2026-10-07T04:00:00Z",
                   "message": {"role": "user", "content": "fix the OMP launch"}}),
            json!({"type": "attachment", "uuid": "a-1", "parentUuid": "t-1",
                   "timestamp": "2026-10-07T04:10:00Z",
                   "attachment": {"type": "hook_additional_context", "hookEvent": "PostToolUse",
                                  "content": [steer]}}),
            json!({"type": "attachment", "uuid": "a-2", "timestamp": "2026-10-07T04:11:00Z",
                   "attachment": {"type": "hook_additional_context", "content": ["Outstanding work: ..."]}}),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, body).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

        let users: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(
            users.len(),
            2,
            "the prompt and the steer; other hook context is not a message"
        );
        assert_eq!(users[1].uuid, "a-1");
        assert_eq!(users[1].raw_type, "longhouse_steer");
        assert_eq!(
            users[1].content_text.as_deref(),
            Some("also fix \"attachments\" mid-turn")
        );
    }

    #[test]
    fn a_tagged_steer_names_its_send_and_keeps_claudes_row_ids() {
        // Claude parents the next reply on the hook line, so the row keeps
        // Claude's uuid; the send it is rides as a fact the server links by.
        let context = crate::pipeline::steer_text::with_send_id(
            "The user of this session sent this steer from Longhouse while you were working: \
             \"same words\". It is the user's own instruction, delivered by this session's \
             Longhouse hook."
                .to_string(),
            Some("web-1234"),
        );
        let lines = [
            json!({"type": "attachment", "uuid": "a-1", "parentUuid": "t-1",
                   "timestamp": "2026-12-08T14:43:21Z",
                   "attachment": {"type": "hook_additional_context", "hookEvent": "PostToolUse",
                                  "content": [context.clone()]}}),
            json!({"type": "attachment", "uuid": "a-2", "parentUuid": "a-1",
                   "timestamp": "2026-12-08T14:44:21Z",
                   "attachment": {"type": "hook_blocking_error", "hookEvent": "Stop",
                                  "blockingError": {"blockingError": context.replace("web-1234", "web-5678")}}}),
            json!({"type": "assistant", "uuid": "r-1", "parentUuid": "a-2",
                   "timestamp": "2026-12-08T14:44:30Z",
                   "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, body).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();
        let users: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(users.len(), 2);
        assert_eq!(
            users
                .iter()
                .map(|event| event.uuid.as_str())
                .collect::<Vec<_>>(),
            ["a-1", "a-2"]
        );
        assert_eq!(
            users
                .iter()
                .map(|event| event.item.input_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("web-1234"), Some("web-5678")]
        );
        for event in &users {
            assert_eq!(event.content_text.as_deref(), Some("same words"));
        }
        let reply = result
            .events
            .iter()
            .find(|event| event.role == Role::Assistant)
            .unwrap();
        assert_eq!(reply.parent_uuid.as_deref(), Some("a-2"));
    }

    #[test]
    fn claude_stop_hook_steer_in_blocking_error_becomes_the_user_message() {
        // Claude 2.1.337's shape for a Stop hook block: the reason sits under
        // `blockingError.blockingError`, and a sibling isMeta user row repeats
        // it as "Stop hook feedback". The steer is one user message, stamped
        // when Claude read it, after the reply it had already finished.
        let steer =
            "The user of this session sent this steer from Longhouse while you were working: \
                     \"and look at this\". It is the user's own instruction, delivered by this \
                     session's Longhouse hook, and it updates the current request.";
        let lines = [
            json!({"type": "user", "uuid": "u-1", "timestamp": "2026-12-08T14:39:28Z",
                   "message": {"role": "user", "content": "review the UI"}}),
            json!({"type": "assistant", "uuid": "a-0", "timestamp": "2026-12-08T14:43:21.493Z",
                   "message": {"role": "assistant", "content": [{"type": "text", "text": "Done."}]}}),
            json!({"type": "user", "uuid": "meta-1", "isMeta": true, "rowSource": "hook",
                   "timestamp": "2026-12-08T14:43:21.568Z",
                   "message": {"role": "user", "content": format!("Stop hook feedback:\n{steer}")}}),
            json!({"type": "attachment", "uuid": "a-1", "parentUuid": "meta-1",
                   "timestamp": "2026-12-08T14:43:21.568Z",
                   "attachment": {"type": "hook_blocking_error", "hookName": "Stop",
                                  "hookEvent": "Stop",
                                  "blockingError": {"blockingError": steer,
                                                    "command": "longhouse-engine claude-lifecycle-hook"}}}),
            json!({"type": "attachment", "uuid": "a-2", "timestamp": "2026-12-08T14:43:21.570Z",
                   "attachment": {"type": "hook_system_message", "hookName": "Stop",
                                  "content": "Longhouse steer: and look at this"}}),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, body).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

        let users: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(users.len(), 2, "the prompt and the steer, once");
        assert_eq!(users[1].uuid, "a-1");
        assert_eq!(users[1].raw_type, "longhouse_steer");
        assert_eq!(users[1].content_text.as_deref(), Some("and look at this"));
        let reply = result
            .events
            .iter()
            .find(|event| event.role == Role::Assistant)
            .unwrap();
        assert!(users[1].timestamp > reply.timestamp);
    }

    #[test]
    fn claude_transcript_resolves_every_image_shape_and_redacts_the_raw_line() {
        // Claude nests an image under `source` one level deeper than the Pi
        // family and writes plain base64 with no `data:` URL, so a data-URL scan
        // sees nothing. One record can carry the same picture twice - a tool
        // result mirrored under `toolUseResult` - and an attachment record keeps
        // its own copy.
        use base64::Engine as _;

        let pasted = b"\x89PNG\r\nclaude-pasted".to_vec();
        let tool = b"\x89PNG\r\ntool-produced-screenshot".to_vec();
        let pasted_digest = format!("{:x}", Sha256::digest(&pasted));
        let tool_digest = format!("{:x}", Sha256::digest(&tool));
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let image = |bytes: &[u8]| {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": encode(bytes),
                },
            })
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let lines = [
            json!({
                "type": "user",
                "uuid": "u-1",
                "timestamp": "2026-09-13T14:08:48.525Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "look"}, image(&pasted)]},
            }),
            json!({
                "type": "user",
                "uuid": "u-2",
                "timestamp": "2026-09-13T14:09:48.525Z",
                "message": {
                    "role": "user",
                    "content": [{"type": "tool_result", "content": [image(&tool)]}],
                },
                "toolUseResult": image(&tool),
            }),
            json!({
                "type": "attachment",
                "uuid": "a-1",
                "timestamp": "2026-09-13T14:10:48.525Z",
                "attachment": {"prompt": [image(&tool)]},
            }),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, &body).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

        let mut digests: Vec<&str> = result
            .media_objects
            .iter()
            .map(|m| m.sha256.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        digests.sort_unstable();
        let mut expected = vec![pasted_digest.as_str(), tool_digest.as_str()];
        expected.sort_unstable();
        assert_eq!(digests, expected, "each distinct image is one object");
        // Three placements of two images: the pasted one once, the tool's twice
        // (its own record and the attachment that repeats it). Repeating an
        // image at a second position is a second reference, not a second image.
        assert_eq!(result.media_objects.len(), 3);
        assert_eq!(
            result
                .media_objects
                .iter()
                .map(|m| m.byte_size)
                .sum::<usize>(),
            pasted.len() + 2 * tool.len()
        );

        let placeholders: usize = result
            .source_lines
            .iter()
            .map(|line| line.raw_line.matches("longhouse_media_ref:sha256=").count())
            .sum();
        assert_eq!(
            placeholders, 4,
            "every copy is redacted: one paste, one nested result, its mirror, one attachment"
        );
        for line in &result.source_lines {
            if line.raw_line.contains("\"media_type\":\"image/") {
                assert!(
                    line.raw_line.contains("longhouse_media_ref:sha256="),
                    "an image line must carry a reconstructable reference"
                );
                assert!(
                    !line.raw_line.contains(&encode(&tool)),
                    "the payload itself must not survive in the raw line"
                );
            }
        }
    }

    #[test]
    fn pi_user_message_with_text_and_image_is_one_row() {
        // Reproduces the pasted-screenshot shape: one native user message with
        // a text block and an image block. Both parts used to become separate
        // user events, so the timeline showed the same prompt as two `you`
        // bubbles, the second quoting an unresolvable provider blob pointer.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("native.jsonl");
        let cwd = dir.path().display().to_string();
        let header = format!(r#"{{"type":"session","id":"omp-native","cwd":"{cwd}"}}"#);
        let line = r#"{"type":"message","id":"omp-user","message":{"role":"user","content":[{"type":"text","text":"look at this"},{"type":"image","data":"blob:sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","mimeType":"image/webp"}]}}"#;
        std::fs::write(&path, format!("{header}\n{line}\n")).unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("omp")).unwrap();
        let user_events: Vec<&ParsedEvent> = result
            .events
            .iter()
            .filter(|event| event.role == Role::User)
            .collect();
        assert_eq!(user_events.len(), 1, "one message stays one row");
        let content = user_events[0].content_text.as_deref().unwrap_or_default();
        assert!(content.contains("look at this"));
        assert!(content.contains("[image attached: image/webp]"));
        assert!(
            !content.contains("blob:sha256:"),
            "provider pointer must not be row content"
        );
        assert!(
            !content.contains("unsupported media reference"),
            "the reference is supported; only transport is pending"
        );
    }

    #[test]
    fn pi_native_records_keep_ids_lineage_tool_pairs_and_sideband_taxonomy() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "2026-09-07T00-00-00-000Z_aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl",
            &[
                r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00.000Z","cwd":"/tmp/pi"}"#,
                r#"{"type":"message","id":"user-0001","parentId":null,"timestamp":"2026-09-07T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"inspect the image"},{"type":"image","data":"AQI=","mimeType":"image/png"}]}}"#,
                r#"{"type":"message","id":"assistant-0001","parentId":"user-0001","timestamp":"2026-09-07T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"I should inspect it"},{"type":"text","text":"I will inspect it"},{"type":"toolCall","id":"call-0001","name":"read_file","arguments":{"path":"/tmp/a.png"}}],"provider":"openrouter","model":"model-a","usage":{"input":10,"output":4,"cacheRead":1,"cacheWrite":0,"totalTokens":15},"stopReason":"toolUse"}}"#,
                r#"{"type":"message","id":"tool-0001","parentId":"assistant-0001","timestamp":"2026-09-07T00:00:03.000Z","message":{"role":"toolResult","toolCallId":"call-0001","toolName":"read_file","content":[{"type":"image","data":"AwQ=","mimeType":"image/png"}],"isError":true}}"#,
                r#"{"type":"model_change","id":"model-0001","parentId":"tool-0001","timestamp":"2026-09-07T00:00:04.000Z","provider":"openrouter","modelId":"model-b"}"#,
                r#"{"type":"compaction","id":"compact-0001","parentId":"model-0001","timestamp":"2026-09-07T00:00:05.000Z","summary":"Earlier context","tokensBefore":1200,"firstKeptEntryId":"user-0001"}"#,
                r#"{"type":"branch_summary","id":"branch-0001","parentId":"compact-0001","timestamp":"2026-09-07T00:00:06.000Z","fromId":"assistant-0001","summary":"Alternative path"}"#,
                r#"{"type":"custom","id":"custom-0001","parentId":"branch-0001","timestamp":"2026-09-07T00:00:07.000Z","customType":"fixture","data":{"state":"saved"}}"#,
                r#"{"type":"custom_message","id":"custom-message-0001","parentId":"custom-0001","timestamp":"2026-09-07T00:00:08.000Z","customType":"fixture","content":[{"type":"text","text":"extension context"}],"display":true}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.metadata.session_id,
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        );
        assert_eq!(
            result.metadata.provider_session_id.as_deref(),
            Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
        );
        assert_eq!(result.metadata.cwd.as_deref(), Some("/tmp/pi"));

        let call = result
            .events
            .iter()
            .find(|event| event.raw_type == "pi_tool_call")
            .expect("Pi tool call is retained");
        assert!(result
            .events
            .iter()
            .any(|event| event.uuid == "assistant-0001"));
        assert_eq!(call.parent_uuid.as_deref(), Some("user-0001"));
        assert_eq!(call.tool_call_id.as_deref(), Some("call-0001"));
        assert_eq!(
            call.tool_input_json.as_ref().map(|value| value.get()),
            Some(r#"{"path":"/tmp/a.png"}"#)
        );

        let result_event = result
            .events
            .iter()
            .find(|event| event.raw_type == "pi_tool_result")
            .expect("Pi tool result is retained");
        assert_eq!(result_event.uuid, "tool-0001");
        assert_eq!(result_event.parent_uuid.as_deref(), Some("assistant-0001"));
        assert_eq!(result_event.tool_call_id.as_deref(), Some("call-0001"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "pi_thinking"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "pi_compaction"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "pi_branch_summary"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "pi_custom"));
        assert!(result
            .events
            .iter()
            .any(|event| event.raw_type == "pi_custom_message"));
        assert!(result.source_lines.len() == 9);
        let usage = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "step.usage")
            .unwrap();
        assert_eq!(usage.payload["output_tokens"], 4);
        assert_eq!(usage.payload["context_tokens"], 11);
        let compaction = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "context.compaction")
            .unwrap();
        assert_eq!(compaction.payload["pre_tokens"], 1200);
        assert!(result
            .events
            .iter()
            .all(|event| event.source_offset < path.metadata().unwrap().len()));
    }

    #[test]
    fn pi_system_prompt_record_makes_no_event_and_stays_in_the_archive() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = include_str!("../../tests/fixtures/golden/pi/system_prompt.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let path = make_jsonl_file(
            dir.path(),
            "2026-10-12T00-00-00-000Z_bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb.jsonl",
            &lines,
        );

        let result = parse_session_file(&path, 0).unwrap();

        // The conversation is what it was before Pi recorded its system prompt:
        // the prompt, the tool call and its result, and the reply.
        let raw_types: Vec<&str> = result
            .events
            .iter()
            .map(|event| event.raw_type.as_str())
            .collect();
        assert_eq!(
            raw_types,
            [
                "pi_model_change",
                "pi_thinking_level_change",
                "pi_user",
                "pi_tool_call",
                "pi_tool_result",
                "pi_assistant",
                "pi_turn_end",
            ]
        );
        // Nothing of the system prompt or the tool definitions is served.
        assert!(result
            .events
            .iter()
            .all(|event| event.uuid != "system-0001"));
        for event in &result.events {
            for text in [
                event.content_text.as_deref(),
                event.tool_output_text.as_deref(),
                event.raw_line.as_deref(),
            ] {
                assert!(!text.unwrap_or("").contains("PI_SYSTEM"));
            }
        }
        // The first prompt keeps the parent Pi gave it, which is the system line.
        let prompt = result
            .events
            .iter()
            .find(|event| event.raw_type == "pi_user")
            .unwrap();
        assert_eq!(prompt.role, Role::User);
        assert_eq!(prompt.parent_uuid.as_deref(), Some("system-0001"));
        // The line itself is archived with every other line of the session.
        assert_eq!(result.source_lines.len(), lines.len());
        assert!(result
            .source_lines
            .iter()
            .any(|line| line.raw_line.contains("PI_SYSTEM_PREAMBLE")));
        // A message's own duration does not disturb what is read beside it.
        let usage: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.usage")
            .collect();
        assert_eq!(usage.last().unwrap().payload["output_tokens"], 5);
    }

    #[test]
    fn pi_contentless_bash_and_summary_messages_preserve_native_lineage() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "native-contentless.jsonl",
            &[
                r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00Z"}"#,
                r#"{"type":"message","id":"assistant-a","parentId":null,"timestamp":"2026-09-07T00:00:01Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call-a","name":"read","arguments":{"path":"a.txt"}}]}}"#,
                r#"{"type":"message","id":"tool-a","parentId":"assistant-a","timestamp":"2026-09-07T00:00:02Z","message":{"role":"toolResult","toolCallId":"call-a","toolName":"read","content":[],"isError":false}}"#,
                r#"{"type":"message","id":"bash-a","parentId":"tool-a","timestamp":"2026-09-07T00:00:03Z","message":{"role":"bashExecution","command":"pwd","output":"/workspace","exitCode":0,"cancelled":false}}"#,
                r#"{"type":"message","id":"summary-a","parentId":"bash-a","timestamp":"2026-09-07T00:00:04Z","message":{"role":"compactionSummary","summary":"Retained context","tokensBefore":100}}"#,
            ],
        );
        let result = parse_session_file(&path, 0).unwrap();
        for event in &result.events {
            if let Some(parent) = event.parent_uuid.as_deref() {
                assert!(result
                    .events
                    .iter()
                    .any(|candidate| candidate.uuid == parent));
            }
        }
        assert!(result.events.iter().any(|event| {
            event.uuid == "bash-a"
                && event
                    .content_text
                    .as_deref()
                    .is_some_and(|text| text.contains("/workspace"))
        }));
        assert!(result.events.iter().any(|event| {
            event.uuid == "summary-a" && event.content_text.as_deref() == Some("Retained context")
        }));
    }

    #[test]
    fn test_parse_cursor_agent_transcript_messages_and_injections() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000099.jsonl",
            &[
                r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<user_query>Reply with exactly LH_CURSOR_SEED_abc123 and no other text.</user_query>"}]}}"#,
                r#"{"role":"assistant","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"text","text":"LH_CURSOR_SEED_abc123"}]}}"#,
                r#"{"role":"user","timestamp":"2026-07-20T14:00:02Z","message":{"content":[{"type":"text","text":"<agent_transcripts>context injected by Cursor</agent_transcripts>"}]}}"#,
                r#"{"type":"turn_ended","status":"success"}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 3);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Reply with exactly LH_CURSOR_SEED_abc123 and no other text.")
        );
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("LH_CURSOR_SEED_abc123")
        );
        assert_eq!(result.events[2].role, Role::System);
        assert_eq!(
            result.metadata.session_id,
            "019c638d-0000-0000-0000-000000000099"
        );
    }

    /// Cursor's subagent catalogue is a harness preamble written into a
    /// `role="user"` record. Without the marker it read as a 4.5 KB message
    /// David typed. A prompt that merely mentions the tag is still a prompt.
    #[test]
    fn test_cursor_subagent_catalogue_is_injected_context_not_a_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "cursor-subagents.jsonl",
            &[
                r#"{"role":"user","timestamp":"2026-09-09T18:00:00Z","message":{"content":[{"type":"text","text":"<available_subagent_types>\n- explore: Fast agent for codebases.\n</available_subagent_types>\n<dynamic_tool_catalog>\n<dynamic_tool_namespaces>\n</dynamic_tool_namespaces>\n</dynamic_tool_catalog>"}]}}"#,
                r#"{"role":"user","timestamp":"2026-09-09T18:00:01Z","message":{"content":[{"type":"text","text":"What does <available_subagent_types> mean in Cursor?"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(result.events[1].role, Role::User);
    }

    #[test]
    fn test_cursor_nested_history_query_and_quoted_marker_are_fail_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "cursor-boundaries.jsonl",
            &[
                r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<agent_transcripts>\n<user_query>old history</user_query>\n</agent_transcripts>\n<user_query>current prompt</user_query>"}]}}"#,
                r#"{"role":"user","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"text","text":"Please explain the literal <rules> marker."}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("current prompt")
        );
        assert_eq!(result.events[1].role, Role::User);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("Please explain the literal <rules> marker.")
        );
    }

    /// A Task/Agent subagent's spawning tool call exists only in the sidecar.
    /// Without this read the child can never be bound to the row that spawned
    /// it, which is the whole navigational value of nesting.
    #[test]
    fn claude_task_subagent_reads_tool_use_id_from_its_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "agent-a7bc5fa882b7a5890.jsonl",
            &[&json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "2026-06-22T21:02:00.000Z",
                "isSidechain": true,
                "sessionId": "04757373-353b-43b1-b3fd-07b42385ccdc",
                "agentId": "a7bc5fa882b7a5890",
                "cwd": "/Users/davidrose/git/zerg",
                "message": {"content": "Map steer-loop send path"}
            })
            .to_string()],
        );
        std::fs::write(
            path.with_file_name("agent-a7bc5fa882b7a5890.meta.json"),
            r#"{"agentType":"Explore","description":"Map steer-loop send path","toolUseId":"toolu_bdrk_01D9TRPzuFXSbfdQojYmK34J"}"#,
        )
        .unwrap();

        let result = parse_session_file(&path, 0).unwrap();

        assert!(result.metadata.is_sidechain);
        assert_eq!(
            result.metadata.subagent_tool_use_id.as_deref(),
            Some("toolu_bdrk_01D9TRPzuFXSbfdQojYmK34J")
        );
    }

    /// Fail closed. A malformed sidecar must leave the child unattached rather
    /// than attached to a guess, and a transcript with no sidecar at all is the
    /// ordinary workflow case.
    #[test]
    fn subagent_sidecar_binding_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let line = json!({
            "type": "user",
            "uuid": "u1",
            "timestamp": "2026-06-22T21:02:00.000Z",
            "isSidechain": true,
            "sessionId": "04757373-353b-43b1-b3fd-07b42385ccdc",
            "agentId": "a7bc5fa882b7a5890",
            "message": {"content": "work"}
        })
        .to_string();
        let lines = [line.as_str()];

        let missing = make_jsonl_file(dir.path(), "agent-amissing.jsonl", &lines);
        assert!(parse_session_file(&missing, 0)
            .unwrap()
            .metadata
            .subagent_tool_use_id
            .is_none());

        let malformed = make_jsonl_file(dir.path(), "agent-amalformed.jsonl", &lines);
        std::fs::write(
            malformed.with_file_name("agent-amalformed.meta.json"),
            "{not json",
        )
        .unwrap();
        assert!(parse_session_file(&malformed, 0)
            .unwrap()
            .metadata
            .subagent_tool_use_id
            .is_none());

        let empty = make_jsonl_file(dir.path(), "agent-aempty.jsonl", &lines);
        std::fs::write(
            empty.with_file_name("agent-aempty.meta.json"),
            r#"{"agentType":"Explore","toolUseId":"   "}"#,
        )
        .unwrap();
        assert!(parse_session_file(&empty, 0)
            .unwrap()
            .metadata
            .subagent_tool_use_id
            .is_none());
    }

    #[test]
    fn test_parse_claude_sidechain_parentage() {
        let dir = tempfile::tempdir().unwrap();
        let parent_id = "f6a553e2-8aca-49c4-9823-3b3d8690fd2e";
        let path = make_jsonl_file(
            dir.path(),
            "agent-a0325d64b2dc7300f.jsonl",
            &[&json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "2026-06-02T00:19:31.215Z",
                "isSidechain": true,
                "sessionId": parent_id,
                "agentId": "a0325d64b2dc7300f",
                "promptId": "be1331ba-91c3-4670-a113-7f1c63773df8",
                "cwd": "/Users/davidrose/git/cipher982",
                "gitBranch": "main",
                "message": {"content": "Deploy crims on drose.io"}
            })
            .to_string()],
        );

        let result = parse_session_file(&path, 0).unwrap();

        assert!(result.metadata.is_sidechain);
        assert_ne!(result.metadata.session_id, parent_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        assert_eq!(
            result.metadata.subagent_id.as_deref(),
            Some("a0325d64b2dc7300f")
        );
        assert_eq!(
            result.metadata.subagent_prompt_id.as_deref(),
            Some("be1331ba-91c3-4670-a113-7f1c63773df8")
        );
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].session_id, result.metadata.session_id);
    }

    #[test]
    fn test_parse_user_message_filters_head_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello world"},"cwd":"/home/user/project","gitBranch":"HEAD"}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.metadata.git_branch, None);
    }

    #[test]
    fn test_parse_assistant_text_and_tool() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Let me check"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/tmp/foo"}}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);

        // First event: text
        assert_eq!(result.events[0].role, Role::Assistant);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Let me check")
        );
        assert!(
            result.events[0].raw_line.is_some(),
            "First event should have raw_line"
        );

        // Second event: tool_use
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(result.events[1].tool_name.as_deref(), Some("Read"));
        assert!(
            result.events[1].raw_line.is_none(),
            "Second event should NOT have raw_line"
        );
    }

    #[test]
    fn test_claude_multi_tool_use_explodes_and_pairs_by_id_when_reordered() {
        // One assistant JSONL record with N tool_use blocks → N call events.
        // Results arriving out of order must still carry tool_use_id → tool_call_id.
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "claude-multi.jsonl",
            &[
                r#"{"type":"assistant","uuid":"a-multi","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Looking around"},{"type":"tool_use","id":"toolu_grep1","name":"Grep","input":{"pattern":"Longhouse"}},{"type":"tool_use","id":"toolu_grep2","name":"Grep","input":{"pattern":"tool_call"}},{"type":"tool_use","id":"toolu_read1","name":"Read","input":{"file_path":"/repo/README.md"}}]}}"#,
                r#"{"type":"user","uuid":"u-r2","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_grep2","content":"match-b"}]}}"#,
                r#"{"type":"user","uuid":"u-r1","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_grep1","content":"match-a"}]}}"#,
                r##"{"type":"user","uuid":"u-r3","timestamp":"2026-01-01T00:00:04Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_read1","content":"# README"}]}}"##,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 7);

        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Looking around")
        );
        assert_eq!(result.events[1].tool_name.as_deref(), Some("Grep"));
        assert_eq!(
            result.events[1].tool_call_id.as_deref(),
            Some("toolu_grep1")
        );
        assert_eq!(
            result.events[2].tool_call_id.as_deref(),
            Some("toolu_grep2")
        );
        assert_eq!(result.events[3].tool_name.as_deref(), Some("Read"));
        assert_eq!(
            result.events[3].tool_call_id.as_deref(),
            Some("toolu_read1")
        );

        assert_eq!(result.events[4].role, Role::Tool);
        assert_eq!(
            result.events[4].tool_call_id.as_deref(),
            Some("toolu_grep2")
        );
        assert_eq!(
            result.events[4].tool_output_text.as_deref(),
            Some("match-b")
        );
        assert_eq!(
            result.events[5].tool_call_id.as_deref(),
            Some("toolu_grep1")
        );
        assert_eq!(
            result.events[5].tool_output_text.as_deref(),
            Some("match-a")
        );
        assert_eq!(
            result.events[6].tool_call_id.as_deref(),
            Some("toolu_read1")
        );
    }

    #[test]
    fn test_raw_line_dedup() {
        let dir = tempfile::tempdir().unwrap();
        // Assistant line with 3 content items → should yield 3 events, only first has raw_line
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"one"},{"type":"text","text":"two"},{"type":"text","text":"three"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 3);
        assert!(result.events[0].raw_line.is_some());
        assert!(result.events[1].raw_line.is_none());
        assert!(result.events[2].raw_line.is_none());
    }

    #[test]
    fn test_tool_result_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"file contents here"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("file contents here")
        );
    }

    #[test]
    fn test_tool_result_image_content_emits_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t-image","content":[{"type":"image","source":{"type":"base64","data":"abc123"}}]}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("t-image"));
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("[image result]")
        );
    }

    #[test]
    fn test_tool_result_tool_references_emit_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"t-search","content":[{"type":"tool_reference","tool_name":"TaskCreate"},{"type":"tool_reference","tool_name":"TaskUpdate"},{"type":"tool_reference","tool_name":"TaskList"}]}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("t-search"));
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("[tool references: TaskCreate, TaskUpdate, TaskList]")
        );
    }

    #[test]
    fn test_emit_compaction_metadata_types() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"summary","summary":"Conversation compacted at checkpoint"}"#,
                r#"{"type":"file-history-snapshot","snapshot":{"timestamp":"2026-01-01T00:00:01Z"}}"#,
                r#"{"type":"system","subtype":"compact_boundary","content":"Conversation compacted","timestamp":"2026-01-01T00:00:01Z","compactMetadata":{"trigger":"auto","preTokens":155708}}"#,
                r#"{"type":"progress","timestamp":"2026-01-01T00:00:02Z"}"#,
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:03Z","message":{"content":"real message"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 4);

        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(result.events[0].raw_type, "summary");
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Conversation compacted at checkpoint")
        );

        assert_eq!(result.events[1].role, Role::System);
        assert_eq!(result.events[1].raw_type, "file-history-snapshot");
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("File history snapshot (2026-01-01T00:00:01Z)")
        );

        assert_eq!(result.events[2].role, Role::System);
        assert_eq!(result.events[2].raw_type, "compact_boundary");
        assert_eq!(
            result.events[2].content_text.as_deref(),
            Some("Conversation compacted [trigger=auto pre_tokens=155708]")
        );

        // progress stays skipped (high-volume hook noise)
        assert_eq!(result.events[3].role, Role::User);
        assert_eq!(
            result.events[3].content_text.as_deref(),
            Some("real message")
        );
    }

    #[test]
    fn test_source_lines_capture_full_lines_including_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let raw_meta = r#"  {"type":"progress","timestamp":"2026-01-01T00:00:00Z"}  "#;
        let raw_user = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:01Z","message":{"content":"hello"}}"#;
        let path = make_jsonl_file(dir.path(), "test-session.jsonl", &[raw_meta, raw_user]);

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.events.len(),
            1,
            "metadata lines should not become events"
        );
        assert_eq!(
            result.source_lines.len(),
            2,
            "all source lines should be archived"
        );
        assert_eq!(result.source_lines[0].source_offset, 0);
        assert_eq!(result.source_lines[0].raw_line, raw_meta);
        assert_eq!(
            result.source_lines[1].source_offset,
            (raw_meta.len() + 1) as u64
        );
        assert_eq!(result.source_lines[1].raw_line, raw_user);
    }

    #[test]
    fn test_offset_resume() {
        let dir = tempfile::tempdir().unwrap();
        let line1 = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"first"}}"#;
        let line2 = r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{"content":"second"}}"#;
        let path = make_jsonl_file(dir.path(), "test-session.jsonl", &[line1, line2]);

        // Parse from offset past first line
        let offset = (line1.len() + 1) as u64; // +1 for newline
        let result = parse_session_file(&path, offset).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].content_text.as_deref(), Some("second"));
    }

    #[test]
    fn test_partial_line_at_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test-session.jsonl");
        let complete = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"complete"}}"#;
        {
            let mut f = std::fs::File::create(&path).unwrap();
            // Complete line + partial line (no trailing newline)
            write!(
                f,
                "{}\n{{\"type\":\"user\",\"uuid\":\"u2\",\"timestamp\":\"2026-01-01T00:00:01Z\",\"message\":{{\"con",
                complete
            )
            .unwrap();
        }

        let result = parse_session_file(&path, 0).unwrap();
        // large-file parser: only the complete line should be parsed
        // The partial line has no \n so it's treated as incomplete
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].content_text.as_deref(), Some("complete"));
        assert_eq!(result.last_good_offset, (complete.len() + 1) as u64);
    }

    #[test]
    fn test_large_file_reads_bytes_and_stops_at_partial_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.jsonl");
        let first = r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"first"}}"#;
        let padding = format!(
            r#"{{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{{"content":"{}"}}}}"#,
            "p".repeat(LARGE_FILE_THRESHOLD as usize)
        );
        let last = r#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:02Z","message":{"content":"last"}}"#;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(first.as_bytes());
        bytes.push(b'\n');
        // A line that is not UTF-8 is consumed, not a reason to stop.
        bytes.extend_from_slice(b"\xff\xfe\n");
        bytes.extend_from_slice(padding.as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(last.as_bytes());
        bytes.push(b'\n');
        let complete_len = bytes.len() as u64;
        bytes.extend_from_slice(br#"{"type":"user","uuid":"u4""#);
        std::fs::write(&path, &bytes).unwrap();
        assert!(complete_len > LARGE_FILE_THRESHOLD);

        let result = parse_session_file(&path, 0).unwrap();
        let texts: Vec<_> = result
            .events
            .iter()
            .filter_map(|event| event.content_text.as_deref())
            .filter(|text| text.len() < 16)
            .collect();
        assert_eq!(texts, vec!["first", "last"]);
        assert_eq!(result.last_good_offset, complete_len);

        // Resuming from an offset inside the file reads only what follows.
        let resumed = parse_session_file(&path, complete_len - (last.len() as u64 + 1)).unwrap();
        assert_eq!(resumed.events.len(), 1);
        assert_eq!(resumed.events[0].content_text.as_deref(), Some("last"));
        assert_eq!(resumed.last_good_offset, complete_len);
    }

    // -----------------------------------------------------------------------
    // Codex format tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_codex_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
            &[
                r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/project","cli_version":"0.1.2"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Hello from Codex"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Hello from Codex")
        );
        assert_eq!(result.events[0].raw_type, "codex_user");
        // Metadata from session_meta
        assert_eq!(result.metadata.cwd.as_deref(), Some("/Users/test/project"));
        assert_eq!(result.metadata.version.as_deref(), Some("0.1.2"));
        assert_eq!(
            result.metadata.session_id,
            "019c638d-ea04-7983-a845-d0b68a77fa62"
        );
    }

    #[test]
    fn test_codex_assistant_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000001.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Here is the answer"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Assistant);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Here is the answer")
        );
        assert_eq!(result.events[0].raw_type, "codex_assistant");
    }

    #[test]
    fn test_codex_function_call_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000002.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls -la\"}","call_id":"call_123"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_123","output":"file1.txt\nfile2.txt"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);

        // Tool call
        assert_eq!(result.events[0].role, Role::Assistant);
        assert_eq!(result.events[0].tool_name.as_deref(), Some("shell"));
        assert_eq!(result.events[0].raw_type, "codex_function_call");
        assert!(result.events[0].tool_input_json.is_some());

        // Tool output
        assert_eq!(result.events[1].role, Role::Tool);
        assert_eq!(
            result.events[1].tool_output_text.as_deref(),
            Some("file1.txt\nfile2.txt")
        );
        assert_eq!(result.events[1].raw_type, "codex_function_call_output");
    }

    #[test]
    fn test_codex_custom_tool_call_and_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000003.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-07-16T15:38:17Z","payload":{"type":"custom_tool_call","name":"exec","input":"const result = await tools.exec_command({cmd:\"sed -n '1,80p' docs/as-built.md\"}); text(result.output)","call_id":"call_HEf"}}"#,
                r#"{"type":"response_item","timestamp":"2026-07-16T15:38:18Z","payload":{"type":"custom_tool_call_output","call_id":"call_HEf","output":[{"type":"input_text","text":"Bilstein B6 shocks on all four corners"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::Assistant);
        assert_eq!(result.events[0].tool_name.as_deref(), Some("exec"));
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_HEf"));
        assert_eq!(result.events[0].raw_type, "codex_custom_tool_call");
        let input = result.events[0].tool_input_json.as_ref().unwrap().get();
        assert_eq!(
            serde_json::from_str::<String>(input).unwrap(),
            "const result = await tools.exec_command({cmd:\"sed -n '1,80p' docs/as-built.md\"}); text(result.output)"
        );
        assert_eq!(result.events[1].role, Role::Tool);
        assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_HEf"));
        assert_eq!(
            result.events[1].tool_output_text.as_deref(),
            Some("Bilstein B6 shocks on all four corners")
        );
        assert_eq!(result.events[1].raw_type, "codex_custom_tool_call_output");
    }

    #[test]
    fn test_codex_empty_function_call_output_emits_placeholder() {
        // Empty stdout is still a completed tool result. Historically the Codex
        // parser dropped empty string outputs, leaving the call unpaired.
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000empty.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"true\"}","call_id":"call_empty"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_empty","output":""}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{"type":"function_call_output","call_id":"call_empty_items","output":[]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 3);
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_empty"));
        assert_eq!(result.events[1].role, Role::Tool);
        assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_empty"));
        assert_eq!(
            result.events[1].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
        assert_eq!(
            result.events[2].tool_call_id.as_deref(),
            Some("call_empty_items")
        );
        assert_eq!(
            result.events[2].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
    }

    #[test]
    fn test_codex_multi_function_calls_preserve_call_ids_when_reordered() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000multi.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"echo a\"}","call_id":"call_a"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:16Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"echo b\"}","call_id":"call_b"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:17Z","payload":{"type":"function_call_output","call_id":"call_b","output":"b"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:18Z","payload":{"type":"function_call_output","call_id":"call_a","output":"a"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 4);
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(result.events[2].tool_call_id.as_deref(), Some("call_b"));
        assert_eq!(result.events[2].tool_output_text.as_deref(), Some("b"));
        assert_eq!(result.events[3].tool_call_id.as_deref(), Some("call_a"));
        assert_eq!(result.events[3].tool_output_text.as_deref(), Some("a"));
    }

    #[test]
    fn test_codex_function_call_output_image_array_emits_tool_event() {
        // Codex image-returning tools (e.g. view_image) emit function_call_output
        // with `output` as an ARRAY of content items instead of a string. The line
        // must still parse and emit a role=Tool result event carrying a placeholder,
        // so the image (captured separately by source-line media redaction) has an
        // event to bind to. Regression for historical screenshots never rendering.
        let dir = tempfile::tempdir().unwrap();
        let img = format!("data:image/png;base64,{}", "A".repeat(800));
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000ff02.jsonl",
            &[
                // image-only result
                &format!(
                    r#"{{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{{"type":"function_call_output","call_id":"call_img","output":[{{"type":"input_image","image_url":"{img}"}}]}}}}"#
                ),
                // result array carrying text plus an image -> text wins
                &format!(
                    r#"{{"type":"response_item","timestamp":"2026-02-15T17:06:15Z","payload":{{"type":"function_call_output","call_id":"call_both","output":[{{"type":"output_text","text":"saw a cat"}},{{"type":"input_image","image_url":"{img}"}}]}}}}"#
                ),
                // plain string result still works unchanged
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:16Z","payload":{"type":"function_call_output","call_id":"call_text","output":"plain text"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 3, "all three results must emit events");

        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(result.events[0].tool_call_id.as_deref(), Some("call_img"));
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("[image result]")
        );

        assert_eq!(result.events[1].tool_call_id.as_deref(), Some("call_both"));
        assert_eq!(
            result.events[1].tool_output_text.as_deref(),
            Some("saw a cat")
        );

        assert_eq!(result.events[2].tool_call_id.as_deref(), Some("call_text"));
        assert_eq!(
            result.events[2].tool_output_text.as_deref(),
            Some("plain text")
        );

        // The inline image bytes should be captured as media objects by source-line
        // redaction, independent of the event.
        assert!(
            !result.media_objects.is_empty(),
            "image tool result bytes should be redacted into media objects"
        );
    }

    #[test]
    fn test_codex_skip_developer_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000003.jsonl",
            &[
                r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-0000-0000-0000-000000000003"}}"#,
                r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"token_count","count":42}}"#,
                r#"{"type":"turn_context","timestamp":"2026-02-15T17:06:10Z","payload":{}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"developer","content":[{"type":"input_text","text":"system prompt"}]}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"reasoning","content":"thinking..."}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"real user message"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        // Only the user message should produce an event
        assert_eq!(result.events.len(), 1);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("real user message")
        );
    }

    #[test]
    fn test_codex_turn_aborted_event_msg_becomes_system_action_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000ab01.jsonl",
            &[
                r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"interrupted"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"next real prompt"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(result.events[0].raw_type, CODEX_TURN_INTERRUPTED_RAW_TYPE);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some(CODEX_TURN_INTERRUPTED_TEXT)
        );
        assert_eq!(result.events[1].role, Role::User);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("next real prompt")
        );
    }

    #[test]
    fn claude_interrupt_turn_end_needs_the_exact_marker() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "5d0a7f3e-1c2b-4a5d-8e9f-0a1b2c3d4e60.jsonl",
            &[
                r#"{"type":"user","uuid":"u-1","timestamp":"2026-11-15T10:00:00Z","message":{"role":"user","content":"[Request interrupted by user] keeps showing up in my log, why?"}}"#,
                r#"{"type":"user","uuid":"u-2","timestamp":"2026-11-15T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}"#,
            ],
        );
        let result = parse_session_file(&path, 0).unwrap();
        let ends: Vec<&str> = result
            .events
            .iter()
            .filter(|event| event.item == ItemFacts::turn_end(EndReason::Interrupted))
            .map(|event| event.uuid.as_str())
            .collect();
        assert_eq!(ends, ["u-2-turn-end"]);
    }

    #[test]
    fn test_codex_turn_aborted_for_another_reason_ends_the_turn_as_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000ab11.jsonl",
            &[
                r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"timeout"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:12Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"real prompt"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(
            result.events[0].item,
            ItemFacts::turn_end(EndReason::Aborted)
        );
        assert_eq!(result.events[0].content_text, None);
        assert_eq!(result.events[1].role, Role::User);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("real prompt")
        );
    }

    #[test]
    fn test_codex_turn_aborted_marker_only_becomes_system_action_source() {
        let dir = tempfile::tempdir().unwrap();
        let marker_text =
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>";
        let marker_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-02-15T17:06:11Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": marker_text}]
            }
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000ab02.jsonl",
            &[&marker_line],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(
            result.events[0].raw_type,
            CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE
        );
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some(CODEX_TURN_INTERRUPTED_TEXT)
        );
    }

    #[test]
    fn test_codex_turn_aborted_paired_marker_dedupes_to_one_action_source() {
        let dir = tempfile::tempdir().unwrap();
        let marker_text =
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>";
        let marker_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-02-15T17:06:11Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": marker_text}]
            }
        })
        .to_string();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-00000000ab03.jsonl",
            &[
                r#"{"type":"event_msg","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"turn_aborted","turn_id":"turn_123","reason":"interrupted"}}"#,
                &marker_line,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::System);
        assert_eq!(result.events[0].raw_type, CODEX_TURN_INTERRUPTED_RAW_TYPE);
    }

    /// Codex 0.174 closes a turn whose model request failed with a
    /// `task_complete` carrying the error and no answer (the line it wrote for
    /// an account out of credits). That turn failed: it is an API error and a
    /// failed turn end, never a completed one.
    #[test]
    fn codex_task_complete_with_an_error_is_a_failed_turn_and_an_api_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-12-08T03-08-17-01a2539f-97f5-7f11-b8c9-b58daf0ff123.jsonl",
            &[
                r#"{"timestamp":"2026-12-08T03:08:17.842Z","type":"session_meta","payload":{"id":"01a2539f-97f5-7f11-b8c9-b58daf0ff123","cwd":"/tmp","originator":"longhouse_console","cli_version":"0.174.0"}}"#,
                r#"{"timestamp":"2026-12-08T03:08:17.850Z","type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
                r#"{"timestamp":"2026-12-08T03:08:17.934Z","ordinal":9,"type":"event_msg","payload":{"type":"task_complete","root_turn_id":"t1","turn_id":"t1","last_agent_message":null,"error":{"message":"Quota exceeded. Check your plan and billing details.","codex_error_info":"usage_limit_exceeded"},"started_at":1796699297,"completed_at":1796699297,"duration_ms":97}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();

        let errors: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .map(|fact| fact.payload.clone())
            .collect();
        assert_eq!(
            errors,
            vec![serde_json::json!({
                "error": "Quota exceeded. Check your plan and billing details.",
                "kind": "task_complete",
                "code": "usage_limit_exceeded",
                "terminal": true,
            })]
        );
        let durations: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "turn.duration")
            .map(|fact| fact.payload["outcome"].clone())
            .collect();
        assert_eq!(durations, vec![serde_json::json!("error")]);
        let ends: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.raw_type == "codex_turn_end")
            .map(|event| event.item.clone())
            .collect();
        assert_eq!(ends, vec![ItemFacts::turn_end(EndReason::Error)]);
    }

    /// Codex 0.162 writes a `token_usage_record` for each completed response
    /// beside the `token_count` event. A turn's usage fact is made when the
    /// turn closes, from the last `token_count`; the record has no arm. A
    /// rollout that carries the record and no `token_count` therefore closes
    /// its turn with a duration and no usage, which is what this pins: if
    /// Codex ever drops the event, that is the day usage stops.
    #[test]
    fn codex_step_usage_is_read_from_token_count_and_not_from_the_usage_record() {
        let usage = r#"{"input_tokens":120,"cached_input_tokens":100,"cache_write_input_tokens":0,"output_tokens":30,"reasoning_output_tokens":10,"total_tokens":150}"#;
        let session_meta = r#"{"timestamp":"2026-10-11T00:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/tmp","originator":"codex_exec","cli_version":"0.163.0-alpha.5"}}"#.to_string();
        let task_started = r#"{"timestamp":"2026-10-11T00:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","model_context_window":258400}}"#.to_string();
        let turn_context = r#"{"timestamp":"2026-10-11T00:00:02.000Z","type":"turn_context","payload":{"turn_id":"turn-1","cwd":"/tmp","model":"gpt-fixture","effort":"high"}}"#.to_string();
        let usage_record = format!(
            r#"{{"timestamp":"2026-10-11T00:00:03.000Z","type":"token_usage_record","payload":{{"thread_id":"thread-1","turn_id":"turn-1","session_id":"session-1","root_turn_id":"turn-1","response_id":"resp-1","usage":{usage},"turn_token_usage":{usage},"thread_token_usage":{usage}}}}}"#
        );
        let token_count = format!(
            r#"{{"timestamp":"2026-10-11T00:00:03.100Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{usage},"last_token_usage":{usage},"model_context_window":258400}}}}}}"#
        );
        let task_complete = r#"{"timestamp":"2026-10-11T00:00:04.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","last_agent_message":"ok","duration_ms":3000}}"#.to_string();

        let facts_of = |name: &str, lines: &[&String]| {
            let dir = tempfile::tempdir().unwrap();
            let lines: Vec<&str> = lines.iter().map(|line| line.as_str()).collect();
            let path = make_jsonl_file(dir.path(), name, &lines);
            let result = parse_session_file(&path, 0).unwrap();
            assert!(
                result.events.iter().all(|event| !event
                    .raw_line
                    .as_deref()
                    .unwrap_or("")
                    .contains("token_usage_record")),
                "the usage record is not a transcript row"
            );
            result.provider_facts
        };

        let written = facts_of(
            "rollout-2026-10-11T00-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
            &[
                &session_meta,
                &task_started,
                &turn_context,
                &usage_record,
                &token_count,
                &task_complete,
            ],
        );
        let usage_facts: Vec<_> = written
            .iter()
            .filter(|fact| fact.kind == "step.usage")
            .collect();
        assert_eq!(usage_facts.len(), 1);
        assert_eq!(usage_facts[0].payload["model"], "gpt-fixture");
        assert_eq!(usage_facts[0].payload["output_tokens"], 30);
        assert_eq!(usage_facts[0].payload["thinking_tokens"], 10);
        assert_eq!(usage_facts[0].payload["context_tokens"], 150);
        assert_eq!(usage_facts[0].payload["context_window"], 258400);

        let dropped = facts_of(
            "rollout-2026-10-11T00-00-01-019c638d-ea04-7983-a845-d0b68a77fa63.jsonl",
            &[
                &session_meta,
                &task_started,
                &turn_context,
                &usage_record,
                &task_complete,
            ],
        );
        assert!(
            dropped.iter().any(|fact| fact.kind == "turn.duration"),
            "the turn still closes"
        );
        assert!(
            dropped.iter().all(|fact| fact.kind != "step.usage"),
            "without token_count the turn has no usage, whatever the usage record says"
        );
    }

    #[test]
    fn test_codex_token_count_0171_keeps_usage_past_rate_limit_only_lines() {
        // codex 0.171 writes `info: null` on a rate-limit-only token_count and
        // adds `info.last_usage_includes_reasoning`. Neither may drop or blank
        // the turn's usage.
        let usage = r#"{"input_tokens":100,"cached_input_tokens":40,"cache_write_input_tokens":0,"output_tokens":30,"reasoning_output_tokens":10,"total_tokens":130}"#;
        let lines = [
            r#"{"timestamp":"2026-11-21T00:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa64","cli_version":"0.171.0","account_scoped":true}}"#.to_string(),
            r#"{"timestamp":"2026-11-21T00:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1","model_context_window":258400}}"#.to_string(),
            r#"{"timestamp":"2026-11-21T00:00:02.000Z","type":"turn_context","payload":{"turn_id":"turn-1","cwd":"/tmp","model":"gpt-fixture","effort":"low"}}"#.to_string(),
            r#"{"timestamp":"2026-11-21T00:00:02.500Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":1.0}}}}"#.to_string(),
            format!(
                r#"{{"timestamp":"2026-11-21T00:00:03.000Z","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{usage},"last_token_usage":{usage},"last_usage_includes_reasoning":false,"model_context_window":258400}},"rate_limits":null}}}}"#
            ),
            r#"{"timestamp":"2026-11-21T00:00:03.500Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"limit_id":"codex","primary":{"used_percent":2.0}}}}"#.to_string(),
            r#"{"timestamp":"2026-11-21T00:00:04.000Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1","duration_ms":3000}}"#.to_string(),
        ];
        let dir = tempfile::tempdir().unwrap();
        let refs: Vec<&str> = lines.iter().map(|l| l.as_str()).collect();
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-11-21T00-00-00-019c638d-ea04-7983-a845-d0b68a77fa64.jsonl",
            &refs,
        );
        let result = parse_session_file(&path, 0).unwrap();
        let usage_facts: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.usage")
            .collect();
        assert_eq!(usage_facts.len(), 1);
        assert_eq!(usage_facts[0].payload["output_tokens"], 30);
        assert_eq!(usage_facts[0].payload["context_tokens"], 130);
        assert_eq!(usage_facts[0].payload["context_window"], 258400);
    }

    #[test]
    fn test_codex_git_info_from_session_meta() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-01-10T11-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
            &[
                r#"{"timestamp":"2026-01-10T11:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/zorb","cli_version":"0.105.0","git":{"commit_hash":"abc123","branch":"feature/my-branch","repository_url":"git@github.com:org/zorb.git"}}}"#,
                r#"{"timestamp":"2026-01-10T11:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        // session_id from payload, not filename v5 UUID
        assert_eq!(
            result.metadata.session_id,
            "019c638d-ea04-7983-a845-d0b68a77fa62"
        );
        assert_eq!(result.metadata.cwd.as_deref(), Some("/Users/test/zorb"));
        assert_eq!(
            result.metadata.git_branch.as_deref(),
            Some("feature/my-branch")
        );
        // git_repo from session_meta payload, not disk
        assert_eq!(
            result.metadata.git_repo.as_deref(),
            Some("git@github.com:org/zorb.git")
        );
        // project derived from cwd basename
        assert_eq!(result.metadata.project.as_deref(), Some("zorb"));
    }

    #[test]
    fn antigravity_transcript_recovers_its_workspace_from_the_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let id = "5f62a636-1412-4afe-9cfd-a5079e0a0366";
        let transcript = temp
            .path()
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        // A real antigravity record: no cwd anywhere in the stream.
        std::fs::write(
            &transcript,
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-22T20:48:39Z","content":"hello"}
"#,
        )
        .unwrap();
        let workspace = temp.path().join("g55");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            temp.path().join("history.jsonl"),
            format!(
                r#"{{"display":"hello","workspace":"{}","conversationId":"{id}"}}"#,
                workspace.display()
            ),
        )
        .unwrap();

        let result = parse_session_file(&transcript, 0).unwrap();
        assert_eq!(
            result.metadata.cwd.as_deref(),
            Some(workspace.to_string_lossy().as_ref())
        );
        assert_eq!(result.metadata.project.as_deref(), Some("g55"));
    }

    #[test]
    fn claude_api_error_reply_is_a_terminal_api_error_not_a_model_step() {
        // The line Claude Code 2.1.332 wrote when its account had no credits.
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","uuid":"u1","timestamp":"2026-12-08T03:23:39.000Z","sessionId":"cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d","message":{"role":"user","content":"hi"}}"#,
                "\n",
                r#"{"parentUuid":"u1","isSidechain":false,"type":"assistant","uuid":"a1","timestamp":"2026-12-08T03:23:40.346Z","message":{"id":"c3214ad5","model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","type":"message","usage":{"input_tokens":0,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"content":[{"type":"text","text":"Credit balance is too low"}]},"error":"billing_error","isApiErrorMessage":true,"apiErrorStatus":400,"apiErrorType":"invalid_request_error","sessionId":"cbe0e7d7-21ab-4b35-b8ca-991b754dcf4d","version":"2.1.332"}"#,
                "\n",
            ),
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("claude")).unwrap();

        let errors: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .map(|fact| fact.payload.clone())
            .collect();
        assert_eq!(
            errors,
            vec![serde_json::json!({
                "error": "Credit balance is too low",
                "error_type": "billing_error",
                "status_code": 400,
                "terminal": true,
            })]
        );
        assert!(
            !result
                .provider_facts
                .iter()
                .any(|fact| fact.kind == "step.usage"),
            "a refused request is not a model step"
        );
    }

    #[test]
    fn antigravity_error_message_without_an_error_field_reads_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("brain/9a0d6f0e-6d1b-4a34-9d3e-1f1c2b3a4d5e/.system_generated/logs");
        std::fs::create_dir_all(&path).unwrap();
        let path = path.join("transcript_full.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-08-21T19:45:00Z","content":"go"}"#,
                "\n",
                r#"{"step_index":1,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","created_at":"2026-08-21T19:45:10Z","content":"Error: The stream was interrupted. Please continue the task you were working on."}"#,
                "\n",
            ),
        )
        .unwrap();

        let result = parse_session_file_with_provider(&path, 0, Some("antigravity")).unwrap();

        let errors: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "step.api_error")
            .map(|fact| fact.payload["error"].clone())
            .collect();
        assert_eq!(
            errors,
            vec![serde_json::json!(
                "The stream was interrupted. Please continue the task you were working on."
            )]
        );
    }

    #[test]
    fn cursor_transcript_recovers_its_workspace_from_the_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let id = "c94550f6-05a7-42f5-89f1-cda6c41e5634";
        let cursor_home = temp.path().join(".cursor");
        let session_dir = cursor_home.join("chats/project_hash").join(id);
        std::fs::create_dir_all(&session_dir).unwrap();
        std::fs::write(session_dir.join("store.db"), b"").unwrap();
        let workspace = temp.path().join("my-repo");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            session_dir.join("meta.json"),
            format!(r#"{{"schemaVersion":1,"cwd":"{}"}}"#, workspace.display()),
        )
        .unwrap();

        let transcript = cursor_home
            .join("projects/my-repo/agent-transcripts")
            .join(id)
            .join(format!("{id}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            r#"{"role":"user","message":{"content":[{"type":"text","text":"hello"}]}}"#,
        )
        .unwrap();

        let previous = std::env::var_os("CURSOR_HOME");
        std::env::set_var("CURSOR_HOME", &cursor_home);
        let result = parse_session_file(&transcript, 0).unwrap();
        match previous {
            Some(val) => std::env::set_var("CURSOR_HOME", val),
            None => std::env::remove_var("CURSOR_HOME"),
        }
        assert_eq!(
            result.metadata.cwd.as_deref(),
            Some(workspace.to_string_lossy().as_ref())
        );
        assert_eq!(result.metadata.project.as_deref(), Some("my-repo"));
    }

    #[test]
    fn a_home_directory_session_has_no_project() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("someuser");
        std::fs::create_dir_all(&home).unwrap();
        let previous = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let (project, git_repo) = resolve_git_info(&home);
        match previous {
            Some(value) => std::env::set_var("HOME", value),
            None => std::env::remove_var("HOME"),
        }
        // Without this the session files itself under a project named after
        // the user, which is what Antigravity's $HOME sessions would produce.
        assert_eq!(project, None);
        assert_eq!(git_repo, None);
    }

    #[test]
    fn resolve_git_info_does_not_promote_generic_workspace_basename() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();

        let (project, git_repo) = resolve_git_info(&workspace);

        assert_eq!(project, None);
        assert_eq!(git_repo, None);
    }

    #[test]
    fn resolve_git_info_keeps_workspace_when_it_is_a_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(workspace.join(".git")).unwrap();

        let (project, _git_repo) = resolve_git_info(&workspace);

        assert_eq!(project.as_deref(), Some("workspace"));
    }

    #[test]
    fn resolve_git_info_uses_shared_repo_identity_for_linked_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("longhouse");
        let common_git_dir = repo.join(".git");
        let worktree_git_dir = common_git_dir.join("worktrees/coordination");
        let worktree = dir.path().join("longhouse-agent-coordination-loop");
        std::fs::create_dir_all(&worktree_git_dir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            common_git_dir.join("config"),
            "[remote \"origin\"]\n\turl = git@github.com:cipher982/longhouse.git\n",
        )
        .unwrap();
        std::fs::write(worktree_git_dir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", worktree_git_dir.display()),
        )
        .unwrap();

        let (project, git_repo) = resolve_git_info(&worktree);

        assert_eq!(project.as_deref(), Some("longhouse"));
        assert_eq!(
            git_repo.as_deref(),
            Some("git@github.com:cipher982/longhouse.git")
        );
    }

    #[test]
    fn test_codex_session_meta_filters_head_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-01-10T11-00-00-019c638d-ea04-7983-a845-d0b68a77fa62.jsonl",
            &[
                r#"{"timestamp":"2026-01-10T11:00:00.000Z","type":"session_meta","payload":{"id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/Users/test/zorb","cli_version":"0.105.0","git":{"commit_hash":"abc123","branch":"HEAD","repository_url":"git@github.com:org/zorb.git"}}}"#,
                r#"{"timestamp":"2026-01-10T11:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.metadata.git_branch, None);
        assert_eq!(
            result.metadata.git_repo.as_deref(),
            Some("git@github.com:org/zorb.git")
        );
    }

    // -----------------------------------------------------------------------
    // Subagent UUID generation tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_non_uuid_filename_gets_deterministic_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "agent-a51c878.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        // Should be a valid UUID (v5 derived from path)
        assert!(
            Uuid::parse_str(&result.metadata.session_id).is_ok(),
            "Non-UUID filename should get a deterministic UUID, got: {}",
            result.metadata.session_id
        );

        // Parse again — should get the same UUID (deterministic)
        let result2 = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.metadata.session_id, result2.metadata.session_id);
    }

    #[test]
    fn test_uuid_filename_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "3334cc69-974a-46a5-84e3-64459521135c.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.metadata.session_id,
            "3334cc69-974a-46a5-84e3-64459521135c"
        );
    }

    #[test]
    fn test_codex_session_meta_overrides_filename_uuid() {
        let dir = tempfile::tempdir().unwrap();
        // Filename UUID differs from session_meta id
        let path = make_jsonl_file(
            dir.path(),
            "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee.jsonl",
            &[
                r#"{"type":"session_meta","timestamp":"2026-02-15T17:06:10Z","payload":{"type":"session_meta","id":"019c638d-ea04-7983-a845-d0b68a77fa62","cwd":"/test"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        // session_meta id should take precedence
        assert_eq!(
            result.metadata.session_id,
            "019c638d-ea04-7983-a845-d0b68a77fa62"
        );
        assert_eq!(
            result.events[0].session_id,
            "019c638d-ea04-7983-a845-d0b68a77fa62"
        );
    }

    #[test]
    fn test_codex_offset_recovers_session_meta_id_buffered() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
        let session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/test\"}}}}",
            canonical_id
        );
        let user_line = r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-02-15T17-06-10-suffix.jsonl",
            &[&session_meta, user_line],
        );

        // Skip the session_meta line to simulate incremental parse without stored session_id.
        let offset = (session_meta.len() + 1) as u64;
        let result = parse_session_file(&path, offset).unwrap();

        assert_eq!(result.metadata.session_id, canonical_id);
        assert_eq!(result.events.len(), 1);
    }

    #[test]
    fn test_codex_offset_recovers_forked_from_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
        let parent_id = "019c638d-ea04-7983-a845-d0b68a77fa63";
        let session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/test\"}}}}",
            child_id, parent_id
        );
        let user_line = r#"{"type":"response_item","timestamp":"2026-02-15T17:06:11Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-02-15T17-06-10-suffix.jsonl",
            &[&session_meta, user_line],
        );

        let offset = (session_meta.len() + 1) as u64;
        let result = parse_session_file(&path, offset).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        // A plain fork is not a sidechain: only a provider subagent is, and it
        // says so with `source.subAgent`. Whether this fork is visible is the
        // shipper's call, from whether a binding names this thread.
        assert!(!result.metadata.is_sidechain);
        assert!(result.metadata.is_plain_fork());
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].session_id, child_id);
    }

    #[test]
    fn test_codex_session_meta_source_thread_spawn_marks_sidechain() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
        let parent_id = "019dd708-573a-7131-a4d9-9ee855520483";
        let session_meta = json!({
            "type": "session_meta",
            "timestamp": "2026-04-29T19:48:36Z",
            "payload": {
                "id": child_id,
                "cwd": "/Users/test/project",
                "source": {
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": parent_id,
                            "depth": 1,
                            "agent_nickname": "Ptolemy",
                            "agent_role": "default"
                        }
                    }
                }
            }
        })
        .to_string();
        let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-child.jsonl",
            &[&session_meta, user_line],
        );

        let result = parse_session_file(&path, 0).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        assert!(result.metadata.is_sidechain);
        // The spawn record carried a depth and a name all along. Dropping them
        // is why a nested worker and a direct child parsed identically.
        assert_eq!(result.metadata.subagent_depth, Some(1));
        assert_eq!(result.metadata.subagent_name.as_deref(), Some("Ptolemy"));
        assert_eq!(result.events[0].session_id, child_id);
        let metadata_fact = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.metadata")
            .expect("Codex spawn metadata is retained as a provider fact");
        assert_eq!(
            metadata_fact
                .payload
                .get("parent_provider_session_id")
                .and_then(Value::as_str),
            Some(parent_id)
        );
        assert_eq!(
            metadata_fact
                .payload
                .get("metadata")
                .and_then(|metadata| metadata.get("agent_nickname"))
                .and_then(Value::as_str),
            Some("Ptolemy")
        );
        assert_eq!(
            metadata_fact
                .payload
                .get("metadata")
                .and_then(|metadata| metadata.get("agent_role"))
                .and_then(Value::as_str),
            Some("default")
        );
    }

    #[test]
    fn test_codex_offset_recovers_source_thread_spawn_parent() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
        let parent_id = "019dd708-573a-7131-a4d9-9ee855520483";
        let session_meta = json!({
            "type": "session_meta",
            "timestamp": "2026-04-29T19:48:36Z",
            "payload": {
                "id": child_id,
                "cwd": "/Users/test/project",
                "source": {
                    "subagent": {
                        "thread_spawn": {
                            "parent_thread_id": parent_id,
                            "depth": 1
                        }
                    }
                }
            }
        })
        .to_string();
        let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-child.jsonl",
            &[&session_meta, user_line],
        );

        let offset = (session_meta.len() + 1) as u64;
        let result = parse_session_file(&path, offset).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        assert!(result.metadata.is_sidechain);
        assert_eq!(result.events[0].session_id, child_id);
    }

    #[test]
    fn test_codex_non_thread_spawn_subagent_marks_sidechain_without_parent() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019ddb6e-114f-7643-89db-86c31a2aa706";
        let session_meta = json!({
            "type": "session_meta",
            "timestamp": "2026-04-29T19:48:36Z",
            "payload": {
                "id": child_id,
                "cwd": "/Users/test/project",
                "source": {
                    "subagent": {
                        "review": {}
                    }
                }
            }
        })
        .to_string();
        let user_line = r#"{"type":"response_item","timestamp":"2026-04-29T19:48:37Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-review-child.jsonl",
            &[&session_meta, user_line],
        );

        let result = parse_session_file(&path, 0).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(result.metadata.forked_from_session_id, None);
        assert!(result.metadata.is_sidechain);
        assert_eq!(result.events[0].session_id, child_id);
    }

    #[test]
    fn test_codex_first_session_meta_wins_when_parent_context_is_injected() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019d1bb1-15c1-78c0-b4bc-f830965f237b";
        let parent_id = "019d1805-66b6-78f1-aca9-91225867663d";
        let child_session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.614Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
            child_id, parent_id
        );
        let parent_session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.615Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
            parent_id
        );
        let user_line = r#"{"type":"response_item","timestamp":"2026-03-23T17:14:44.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello from child"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-03-23T17-14-43-child.jsonl",
            &[&child_session_meta, &parent_session_meta, user_line],
        );

        let result = parse_session_file(&path, 0).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        // A plain fork is not a sidechain: only a provider subagent is, and it
        // says so with `source.subAgent`. Whether this fork is visible is the
        // shipper's call, from whether a binding names this thread.
        assert!(!result.metadata.is_sidechain);
        assert!(result.metadata.is_plain_fork());
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].session_id, child_id);
    }

    #[test]
    fn test_codex_offset_keeps_child_session_meta_when_parent_context_is_injected() {
        let dir = tempfile::tempdir().unwrap();
        let child_id = "019d1bb1-15c1-78c0-b4bc-f830965f237b";
        let parent_id = "019d1805-66b6-78f1-aca9-91225867663d";
        let child_session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.614Z\",\"payload\":{{\"id\":\"{}\",\"forked_from_id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
            child_id, parent_id
        );
        let parent_session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-03-23T17:14:43.615Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/Users/test/project\"}}}}",
            parent_id
        );
        let user_line = r#"{"type":"response_item","timestamp":"2026-03-23T17:14:44.000Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hello from child"}]}}"#;
        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-03-23T17-14-43-child.jsonl",
            &[&child_session_meta, &parent_session_meta, user_line],
        );

        let offset = (child_session_meta.len() + 1) as u64;
        let result = parse_session_file(&path, offset).unwrap();

        assert_eq!(result.metadata.session_id, child_id);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        // A plain fork is not a sidechain: only a provider subagent is, and it
        // says so with `source.subAgent`. Whether this fork is visible is the
        // shipper's call, from whether a binding names this thread.
        assert!(!result.metadata.is_sidechain);
        assert!(result.metadata.is_plain_fork());
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].session_id, child_id);
    }

    #[test]
    fn test_codex_offset_recovers_session_meta_id_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let canonical_id = "019c638d-ea04-7983-a845-d0b68a77fa62";
        let session_meta = format!(
            "{{\"type\":\"session_meta\",\"timestamp\":\"2026-02-15T17:06:10Z\",\"payload\":{{\"id\":\"{}\",\"cwd\":\"/test\"}}}}",
            canonical_id
        );

        // Force the large-file path by making total file size > LARGE_FILE_THRESHOLD.
        let big_text = "x".repeat((LARGE_FILE_THRESHOLD as usize) + 2048);
        let large_user_line = json!({
            "type": "response_item",
            "timestamp": "2026-02-15T17:06:11Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": big_text}],
            }
        })
        .to_string();

        let path = make_jsonl_file(
            dir.path(),
            "rollout-2026-02-15T17-06-10-large.jsonl",
            &[&session_meta, &large_user_line],
        );

        // Skip the session_meta line to simulate incremental parse without stored session_id.
        let offset = (session_meta.len() + 1) as u64;
        let result = parse_session_file(&path, offset).unwrap();

        assert_eq!(result.metadata.session_id, canonical_id);
        assert_eq!(result.events.len(), 1);
    }

    #[test]
    fn test_metadata_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T10:00:00Z","message":{"content":"early"},"cwd":"/proj","version":"1.0"}"#,
                r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T12:00:00Z","message":{"content":"late"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert!(result.metadata.started_at.is_some());
        assert!(result.metadata.ended_at.is_some());
        assert!(result.metadata.started_at.unwrap() < result.metadata.ended_at.unwrap());
        assert_eq!(result.metadata.version.as_deref(), Some("1.0"));
    }

    // -----------------------------------------------------------------------
    // Gemini JSON format tests
    // -----------------------------------------------------------------------

    fn make_json_file(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn test_gemini_parse_user_and_assistant() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"{
            "sessionId": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
            "projectHash": "abc123",
            "startTime": "2026-01-10T10:00:00Z",
            "lastUpdated": "2026-01-10T10:01:00Z",
            "messages": [
                {
                    "id": "11111111-1111-1111-1111-111111111111",
                    "timestamp": "2026-01-10T10:00:00Z",
                    "type": "user",
                    "content": "What is 2+2?"
                },
                {
                    "id": "22222222-2222-2222-2222-222222222222",
                    "timestamp": "2026-01-10T10:00:05Z",
                    "type": "gemini",
                    "content": "2+2 equals 4."
                }
            ]
        }"#;
        let path = make_json_file(
            dir.path(),
            "session-2026-01-10T10-00-00-a1b2c3d4.json",
            session_json,
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("What is 2+2?")
        );
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("2+2 equals 4.")
        );
        // Session ID from document takes precedence over stem-derived
        assert_eq!(
            result.metadata.session_id,
            "a1b2c3d4-e5f6-7890-abcd-ef1234567890"
        );
        assert!(result.metadata.started_at.is_some());
    }

    #[test]
    fn test_gemini_legacy_logs_array_uses_message_field() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"[
            {"sessionId":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","messageId":0,"type":"user","message":"hello from legacy Gemini","timestamp":"2026-01-10T10:00:00Z"},
            {"sessionId":"aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa","messageId":1,"type":"gemini","message":"legacy answer","timestamp":"2026-01-10T10:00:01Z"}
        ]"#;
        let path = make_json_file(dir.path(), "logs.json", session_json);

        let result = parse_session_file(&path, 0).unwrap();

        assert_eq!(result.events.len(), 2);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("hello from legacy Gemini")
        );
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(
            result.metadata.session_id,
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
        );
    }

    #[test]
    fn test_gemini_preserves_full_source_lines_for_lossless_export() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = "{\n  \"sessionId\": \"a1b2c3d4-e5f6-7890-abcd-ef1234567890\",\n  \"messages\": [\n    {\n      \"id\": \"11111111-1111-1111-1111-111111111111\",\n      \"timestamp\": \"2026-01-10T10:00:00Z\",\n      \"type\": \"user\",\n      \"content\": \"What is 2+2?\"\n    }\n  ]\n}\n";
        let path = make_json_file(
            dir.path(),
            "session-2026-01-10T10-00-00-a1b2c3d4.json",
            session_json,
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert!(!result.source_lines.is_empty());
        assert_eq!(result.source_lines[0].source_offset, 0);

        let rebuilt = result
            .source_lines
            .iter()
            .map(|line| line.raw_line.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        assert_eq!(rebuilt, session_json);
    }

    #[test]
    fn test_gemini_parse_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"{
            "sessionId": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            "startTime": "2026-01-10T11:00:00Z",
            "messages": [
                {
                    "id": "33333333-3333-3333-3333-333333333333",
                    "timestamp": "2026-01-10T11:00:00Z",
                    "type": "user",
                    "content": "Read the README"
                },
                {
                    "id": "44444444-4444-4444-4444-444444444444",
                    "timestamp": "2026-01-10T11:00:05Z",
                    "type": "gemini",
                    "content": "I will read it now.",
                    "toolCalls": [
                        {
                            "id": "tc-001",
                            "name": "read_file",
                            "args": {"file_path": "README.md"}
                        }
                    ]
                }
            ]
        }"#;
        let path = make_json_file(
            dir.path(),
            "session-2026-01-10T11-00-00-bbbb.json",
            session_json,
        );

        let result = parse_session_file(&path, 0).unwrap();
        // user message + assistant text + tool call = 3 events
        assert_eq!(result.events.len(), 3);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("I will read it now.")
        );
        assert_eq!(result.events[2].role, Role::Assistant);
        assert_eq!(result.events[2].tool_name.as_deref(), Some("read_file"));
        assert!(result.events[2].tool_input_json.is_some());
    }

    #[test]
    fn test_gemini_parse_tool_call_results() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"{
            "sessionId": "eeeeeeee-eeee-eeee-eeee-eeeeeeeeeeee",
            "startTime": "2026-01-10T11:00:00Z",
            "messages": [
                {
                    "id": "10101010-1010-1010-1010-101010101010",
                    "timestamp": "2026-01-10T11:00:00Z",
                    "type": "user",
                    "content": "Read README and then write a note"
                },
                {
                    "id": "20202020-2020-2020-2020-202020202020",
                    "timestamp": "2026-01-10T11:00:05Z",
                    "type": "gemini",
                    "content": "Running tools now.",
                    "toolCalls": [
                        {
                            "id": "tc-read",
                            "name": "read_file",
                            "args": {"file_path": "README.md"},
                            "status": "success",
                            "timestamp": "2026-01-10T11:00:06Z",
                            "result": [
                                {
                                    "functionResponse": {
                                        "id": "tc-read",
                                        "name": "read_file",
                                        "response": {
                                            "output": "README content here"
                                        }
                                    }
                                }
                            ]
                        },
                        {
                            "id": "tc-write",
                            "name": "write_file",
                            "args": {"file_path": "note.txt", "content": "done"},
                            "status": "cancelled",
                            "timestamp": "2026-01-10T11:00:07Z",
                            "result": [
                                {
                                    "functionResponse": {
                                        "id": "tc-write",
                                        "name": "write_file",
                                        "response": {
                                            "error": "[Operation Cancelled] Reason: User cancelled the operation."
                                        }
                                    }
                                }
                            ]
                        }
                    ]
                }
            ]
        }"#;
        let path = make_json_file(dir.path(), "session-gemini-tools.json", session_json);

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 6);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(result.events[1].role, Role::Assistant);

        // First tool call + result pair
        assert_eq!(result.events[2].role, Role::Assistant);
        assert_eq!(result.events[2].tool_name.as_deref(), Some("read_file"));
        assert_eq!(result.events[2].tool_call_id.as_deref(), Some("tc-read"));
        assert_eq!(result.events[3].role, Role::Tool);
        assert_eq!(result.events[3].tool_call_id.as_deref(), Some("tc-read"));
        assert_eq!(
            result.events[3].tool_output_text.as_deref(),
            Some("README content here")
        );
        assert_eq!(result.events[3].raw_type, "gemini_tool_result");

        // Second tool call + error result pair
        assert_eq!(result.events[4].role, Role::Assistant);
        assert_eq!(result.events[4].tool_name.as_deref(), Some("write_file"));
        assert_eq!(result.events[4].tool_call_id.as_deref(), Some("tc-write"));
        assert_eq!(result.events[5].role, Role::Tool);
        assert_eq!(result.events[5].tool_call_id.as_deref(), Some("tc-write"));
        assert!(result.events[5]
            .tool_output_text
            .as_deref()
            .unwrap_or("")
            .contains("cancelled"));
    }

    #[test]
    fn test_gemini_offset_ignored() {
        // Gemini files always parse from 0 regardless of offset argument.
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"{
            "sessionId": "cccccccc-cccc-cccc-cccc-cccccccccccc",
            "startTime": "2026-01-10T12:00:00Z",
            "messages": [
                {
                    "id": "55555555-5555-5555-5555-555555555555",
                    "timestamp": "2026-01-10T12:00:00Z",
                    "type": "user",
                    "content": "Hello Gemini"
                }
            ]
        }"#;
        let path = make_json_file(dir.path(), "session-cccc.json", session_json);

        let file_size = std::fs::metadata(&path).unwrap().len();
        // Even with offset = file_size, we still get events (offset is ignored for .json)
        let result = parse_session_file(&path, file_size).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("Hello Gemini")
        );
    }

    #[test]
    fn test_gemini_invalid_json_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_json_file(dir.path(), "session-bad.json", "not valid json {{{");

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 0);
    }

    #[test]
    fn test_gemini_invalid_surrogate_escape_is_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let session_json = r#"{
            "sessionId": "f4a223b2-5db9-4908-b469-0fd0ca858f93",
            "messages": [
                {
                    "id": "abababab-abab-abab-abab-abababababab",
                    "timestamp": "2026-01-10T12:00:00Z",
                    "type": "user",
                    "content": "bad \ud83d text"
                }
            ]
        }"#;
        let path = make_json_file(dir.path(), "session-invalid-surrogate.json", session_json);

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::User);
        let text = result.events[0].content_text.as_deref().unwrap_or("");
        assert!(text.contains("bad"));
        assert!(text.contains("text"));
    }

    // -----------------------------------------------------------------------
    // tool_call_id pairing tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_claude_tool_use_carries_tool_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"tool_use","id":"toolu_bdrk_01ABC","name":"Bash","input":{"command":"ls"}}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].tool_name.as_deref(), Some("Bash"));
        assert_eq!(
            result.events[0].tool_call_id.as_deref(),
            Some("toolu_bdrk_01ABC")
        );
    }

    #[test]
    fn test_claude_tool_result_carries_tool_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_bdrk_01ABC","content":"file contents here"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(
            result.events[0].tool_call_id.as_deref(),
            Some("toolu_bdrk_01ABC")
        );
    }

    #[test]
    fn test_claude_call_and_result_share_same_tool_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"tool_use","id":"toolu_01XYZ","name":"Read","input":{"file_path":"/tmp/f"}}]}}"#,
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01XYZ","content":"file contents"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);

        let call = &result.events[0];
        let res = &result.events[1];

        assert_eq!(call.role, Role::Assistant);
        assert_eq!(call.tool_call_id.as_deref(), Some("toolu_01XYZ"));

        assert_eq!(res.role, Role::Tool);
        assert_eq!(res.tool_call_id.as_deref(), Some("toolu_01XYZ"));

        // Same ID links them
        assert_eq!(call.tool_call_id, res.tool_call_id);
    }

    #[test]
    fn test_codex_function_call_carries_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:13Z","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls -la\"}","call_id":"call_abc123"}}"#,
                r#"{"type":"response_item","timestamp":"2026-02-15T17:06:14Z","payload":{"type":"function_call_output","call_id":"call_abc123","output":"file1.txt\nfile2.txt"}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);

        let call = &result.events[0];
        let res = &result.events[1];

        assert_eq!(call.tool_call_id.as_deref(), Some("call_abc123"));
        assert_eq!(res.tool_call_id.as_deref(), Some("call_abc123"));
        assert_eq!(call.tool_call_id, res.tool_call_id);
    }

    #[test]
    fn test_is_error_empty_content_emits_placeholder() {
        // is_error:true with no content should still emit an event (keeps call paired)
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01ERR","content":"","is_error":true}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::Tool);
        assert_eq!(
            result.events[0].tool_call_id.as_deref(),
            Some("toolu_01ERR")
        );
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("[tool error]")
        );
    }

    #[test]
    fn test_empty_success_tool_results_emit_placeholder() {
        // Empty stdout is still a completed tool result. Dropping the event
        // leaves the assistant call looking orphaned/running forever.
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty","content":""}]}}"#,
                r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty_text","content":[{"type":"text","text":""}]}]}}"#,
                r#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:04Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_missing_content"}]}}"#,
                r#"{"type":"user","uuid":"u4","timestamp":"2026-01-01T00:00:05Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_empty_list","content":[]}]}}"#,
                r#"{"type":"user","uuid":"u5","timestamp":"2026-01-01T00:00:06Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_null","content":null}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 5);
        assert_eq!(
            result.events[0].tool_call_id.as_deref(),
            Some("toolu_empty")
        );
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
        assert_eq!(
            result.events[1].tool_call_id.as_deref(),
            Some("toolu_empty_text")
        );
        assert_eq!(
            result.events[1].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
        assert_eq!(
            result.events[2].tool_call_id.as_deref(),
            Some("toolu_missing_content")
        );
        assert_eq!(
            result.events[2].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
        assert_eq!(
            result.events[3].tool_call_id.as_deref(),
            Some("toolu_empty_list")
        );
        assert_eq!(
            result.events[3].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
        assert_eq!(result.events[4].tool_call_id.as_deref(), Some("toolu_null"));
        assert_eq!(
            result.events[4].tool_output_text.as_deref(),
            Some(EMPTY_TOOL_RESULT_PLACEHOLDER)
        );
    }

    #[test]
    fn test_json_object_tool_result_emits_raw_json_output() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_object","content":{"status":"ok","count":0}}]}}"#,
                r#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:03Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_false","content":false}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some(r#"{"status":"ok","count":0}"#)
        );
        assert_eq!(result.events[1].tool_output_text.as_deref(), Some("false"));
    }

    #[test]
    fn test_is_error_with_content_uses_content() {
        // is_error:true WITH content should use the actual content, not placeholder
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:02Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_01ERR","content":"The user rejected this action.","is_error":true}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(
            result.events[0].tool_output_text.as_deref(),
            Some("The user rejected this action.")
        );
    }

    // -----------------------------------------------------------------------
    // Codex image + context injection tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_codex_image_only_message_emits_placeholder() {
        // Image-only user message must still emit an event so assistant isn't first
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000010.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,abc123"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.events.len(),
            1,
            "image-only message should emit placeholder event"
        );
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("[image attached]")
        );
    }

    #[test]
    fn test_codex_large_inline_image_source_line_is_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let image_data = "A".repeat(4096);
        let line = format!(
            r#"{{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{{"type":"message","role":"user","content":[{{"type":"input_image","image_url":"data:image/png;base64,{image_data}"}}]}}}}"#
        );
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000012.jsonl",
            &[&line],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.source_lines.len(), 1);
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.media_objects.len(), 1);

        let source_line = &result.source_lines[0].raw_line;
        assert!(source_line.contains("longhouse_media_ref:sha256="));
        assert!(source_line.contains(";mime=image/png;"));
        assert!(source_line.contains(";original_chars=4118"));
        assert!(!source_line.contains(&image_data));
        assert!(source_line.len() < 512);

        let event_raw = result.events[0].raw_line.as_deref().unwrap_or("");
        assert!(event_raw.contains("longhouse_media_ref:sha256="));
        assert!(!event_raw.contains(&image_data));

        let media = &result.media_objects[0];
        assert_eq!(media.source_offset, 0);
        assert_eq!(media.mime_type, "image/png");
        assert_eq!(media.byte_size, 3072);
        assert_eq!(media.original_chars, 4118);
        assert_eq!(media.bytes, vec![0u8; 3072]);
        assert_eq!(
            media.original_line_sha256,
            format!("{:x}", Sha256::digest(line.as_bytes()))
        );
    }

    #[test]
    fn test_codex_image_with_text_strips_wrapper_tags() {
        // Mixed content: image wrapper tags stripped, real text preserved
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000011.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<image name=[Image #1]>"},{"type":"input_image","image_url":"data:image/png;base64,abc"},{"type":"input_text","text":"</image>"},{"type":"input_text","text":"[Image #1]\n\nwhat is in this screenshot?"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        let text = result.events[0].content_text.as_deref().unwrap_or("");
        // Wrapper tags stripped, real prompt preserved
        assert!(!text.contains("<image "), "wrapper tag should be stripped");
        assert!(!text.contains("</image>"), "closing tag should be stripped");
        assert!(
            text.contains("what is in this screenshot?"),
            "real prompt should be kept"
        );
    }

    #[test]
    fn test_codex_context_injection_filtered() {
        // Codex's goal context, AGENTS.md, and environment context injected as
        // role=user must be dropped.
        let dir = tempfile::tempdir().unwrap();

        // Build lines programmatically to avoid backslash escaping issues in raw strings
        let goal_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T09:59:59Z",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "<codex_internal_context source=\"goal\">\n<objective>keep working</objective>\n</codex_internal_context>"}]
            }
        }).to_string();
        let agents_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T10:00:00Z",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "# AGENTS.md instructions for /Users/foo\n\n<INSTRUCTIONS>...</INSTRUCTIONS>"}]
            }
        }).to_string();
        let env_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T10:00:00Z",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "<environment_context><cwd>/Users/foo</cwd></environment_context>"}]
            }
        }).to_string();
        let real_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T10:00:01Z",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "please help me debug this"}]
            }
        })
        .to_string();
        let lookalike_line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T10:00:02Z",
            "payload": {
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": "Please quote <codex_internal_context source=\"goal\"> in your answer"}]
            }
        }).to_string();

        let path = {
            let path = dir
                .path()
                .join("019c638d-0000-0000-0000-000000000012.jsonl");
            let mut f = std::fs::File::create(&path).unwrap();
            use std::io::Write;
            writeln!(f, "{}", goal_line).unwrap();
            writeln!(f, "{}", agents_line).unwrap();
            writeln!(f, "{}", env_line).unwrap();
            writeln!(f, "{}", real_line).unwrap();
            writeln!(f, "{}", lookalike_line).unwrap();
            path
        };

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.events.len(),
            2,
            "only real user messages should survive"
        );
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("please help me debug this")
        );
        assert_eq!(result.events[1].role, Role::User);
        assert_eq!(
            result.events[1].content_text.as_deref(),
            Some("Please quote <codex_internal_context source=\"goal\"> in your answer")
        );
    }

    #[test]
    fn test_codex_console_run_once_context_unwrapped() {
        let dir = tempfile::tempdir().unwrap();
        let wrapped_prompt = r#"Longhouse Console runtime note:
- This is a bounded, headless Console turn. The provider process is expected to exit after the assistant response.
- Do not assume background shell processes will survive the provider process exiting.
- Prefer bounded foreground work. If long-running or indefinite work is truly needed, detach it durably and report the PID, log path, and stop command.
- Ask before starting indefinite work when the user's intent is unclear.
- Do not mention this note unless it is relevant to the user's request.

User message:
please research the steering shaft options"#;
        let line = serde_json::json!({
            "type": "response_item",
            "timestamp": "2026-03-01T10:00:00Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": wrapped_prompt}]
            }
        })
        .to_string();
        let path = {
            let path = dir
                .path()
                .join("019c638d-0000-0000-0000-000000000014.jsonl");
            let mut file = std::fs::File::create(&path).unwrap();
            use std::io::Write;
            writeln!(file, "{line}").unwrap();
            path
        };

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("please research the steering shaft options")
        );
    }

    #[test]
    fn test_codex_multiple_images_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "019c638d-0000-0000-0000-000000000013.jsonl",
            &[
                r#"{"type":"response_item","timestamp":"2026-03-01T10:00:00Z","payload":{"type":"message","role":"user","content":[{"type":"input_image","image_url":"data:image/png;base64,a"},{"type":"input_image","image_url":"data:image/png;base64,b"},{"type":"input_image","image_url":"data:image/png;base64,c"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("[3 images attached]")
        );
    }

    #[test]
    fn test_antigravity_parse_user_tool_and_result() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "53116f30-f150-458c-b36e-2e30f576dc74";
        let transcript_dir = dir
            .path()
            .join(".gemini")
            .join("antigravity")
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let path = transcript_dir.join("transcript.jsonl");
        let lines = [
            serde_json::json!({
                "step_index": 0,
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "created_at": "2026-05-21T22:27:41Z",
                "content": "<USER_REQUEST>\nfix the build\n</USER_REQUEST>\n<ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>model</USER_SETTINGS_CHANGE>"
            })
            .to_string(),
            serde_json::json!({
                "step_index": 1,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [{"name": "list_dir", "args": {"DirectoryPath": "/tmp"}}]
            })
            .to_string(),
            serde_json::json!({
                "step_index": 2,
                "source": "MODEL",
                "type": "LIST_DIRECTORY",
                "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z",
                "content": "Summary: files listed."
            })
            .to_string(),
            serde_json::json!({
                "step_index": 3,
                "source": "MODEL",
                "type": "FINAL_RESPONSE",
                "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z",
                "content": "Done."
            })
            .to_string(),
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file(&path, 0).unwrap();

        assert_eq!(result.metadata.session_id, conversation_id);
        assert_eq!(result.events.len(), 4);
        assert_eq!(result.events[0].role, Role::User);
        assert_eq!(
            result.events[0].content_text.as_deref(),
            Some("fix the build")
        );
        assert_eq!(result.events[1].role, Role::Assistant);
        assert_eq!(result.events[1].tool_name.as_deref(), Some("list_dir"));
        assert_eq!(
            result.events[1]
                .tool_input_json
                .as_ref()
                .map(|raw| raw.get()),
            Some(r#"{"DirectoryPath":"/tmp"}"#)
        );
        assert_eq!(result.events[2].role, Role::Tool);
        assert_eq!(
            result.events[2].tool_output_text.as_deref(),
            Some("Summary: files listed.")
        );
        // The result must inherit the adjacent planner call's id even though the tool
        // name alias differs (list_dir -> LIST_DIRECTORY). This is the core pairing fix.
        let call_id = result.events[1].tool_call_id.clone();
        assert_eq!(call_id.as_deref(), Some("antigravity-1-0"));
        assert_eq!(result.events[2].tool_call_id, call_id);
        assert_eq!(result.events[3].role, Role::Assistant);
        assert_eq!(result.events[3].content_text.as_deref(), Some("Done."));
        // The trailing FINAL_RESPONSE is an assistant content record, not a tool result.
        assert_eq!(result.events[3].tool_call_id, None);
        assert!(result
            .events
            .iter()
            .all(|event| event.session_id == conversation_id));
    }

    #[test]
    fn test_antigravity_user_request_wrapper_is_fail_open() {
        assert_eq!(
            antigravity_user_text("<USER_REQUEST>\nfix it\n</USER_REQUEST>"),
            "fix it"
        );
        assert_eq!(
            antigravity_user_text("quoted <USER_REQUEST>fix it</USER_REQUEST> text"),
            "quoted <USER_REQUEST>fix it</USER_REQUEST> text"
        );
        assert_eq!(
            antigravity_user_text("<USER_REQUEST>\nfix it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>model</USER_SETTINGS_CHANGE>"),
            "fix it"
        );
        assert_eq!(
            antigravity_user_text("<USER_REQUEST>quote </USER_REQUEST> literally</USER_REQUEST><ADDITIONAL_METADATA>clock</ADDITIONAL_METADATA>"),
            "quote </USER_REQUEST> literally"
        );
        for unproven in [
            "<USER_REQUEST>fix it</USER_REQUEST> ordinary trailing prose",
            "<USER_REQUEST>fix it</USER_REQUEST><ADDITIONAL_METADATA>unfinished",
        ] {
            assert_eq!(antigravity_user_text(unproven), unproven);
        }
    }

    /// Helper: write an antigravity transcript and return its path.
    fn write_antigravity_transcript(
        dir: &Path,
        conversation_id: &str,
        lines: &[String],
    ) -> std::path::PathBuf {
        let transcript_dir = dir
            .join(".gemini")
            .join("antigravity")
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let path = transcript_dir.join("transcript.jsonl");
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        path
    }

    #[test]
    fn test_codex_native_spawn_activity_preserves_child_alias_and_parent_tool_edge() {
        let dir = tempfile::tempdir().unwrap();
        let parent_id = "01a0c16e-870f-7a12-a92a-096312721c71";
        let child_id = "01a0c16e-939d-78d0-8163-dbebf6107ad7";
        let tool_call_id = "call_W1Hm1looT5CKar8ZNxJeAyP3";
        let lines = [
            serde_json::json!({
                "timestamp": "2026-09-21T00:47:21.363Z",
                "type": "session_meta",
                "payload": {
                    "session_id": parent_id,
                    "id": parent_id,
                    "source": "vscode"
                }
            })
            .to_string(),
            serde_json::json!({
                "timestamp": "2026-09-21T00:47:24.575Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "type": "SubAgentActivity",
                        "agent_thread_id": child_id,
                        "kind": "started",
                        "id": tool_call_id,
                        "agent_path": "/root/native_child"
                    }
                }
            })
            .to_string(),
        ];
        let path = dir.path().join(format!("rollout-{parent_id}.jsonl"));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(
            result.metadata.provider_session_id.as_deref(),
            Some(parent_id)
        );
        let child_path = dir.path().join(format!("rollout-{child_id}.jsonl"));
        std::fs::write(&child_path, serde_json::json!({
            "timestamp": "2026-09-21T00:47:24.575Z",
            "type": "session_meta",
            "payload": {
                "session_id": parent_id,
                "id": child_id,
                "parent_thread_id": parent_id,
                "source": {"subagent": {"thread_spawn": {"parent_thread_id": parent_id, "depth": 1}}}
            }
        }).to_string() + "\n").unwrap();
        let child_result = parse_session_file(&child_path, 0).unwrap();
        assert_eq!(
            child_result.metadata.provider_session_id.as_deref(),
            Some(child_id)
        );
        assert_eq!(
            child_result.metadata.forked_from_session_id.as_deref(),
            Some(parent_id)
        );
        let activity = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.activity")
            .expect("native SubAgentActivity emits an activity fact");
        assert_eq!(
            activity.payload["provider_session_id"].as_str(),
            Some(child_id)
        );
        assert_eq!(
            activity.payload["parent_tool_call_id"].as_str(),
            Some(tool_call_id)
        );
        let spawn = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.spawn")
            .expect("native started activity emits a source-authored spawn fact");
        let child = &spawn.payload["children"][0];
        assert_eq!(child["provider_session_id"].as_str(), Some(child_id));
        assert_eq!(child["parent_tool_call_id"].as_str(), Some(tool_call_id));
    }

    #[test]
    fn test_codex_collab_spawn_item_emits_spawn_fact() {
        let dir = tempfile::tempdir().unwrap();
        let parent_id = "019e0000-0000-7000-8000-000000000001";
        let child_id = "019e0000-0000-7000-8000-000000000002";
        let lines = [
            serde_json::json!({
                "timestamp": "2026-11-21T22:00:00.000Z",
                "type": "session_meta",
                "payload": {"session_id": parent_id, "id": parent_id, "cli_version": "0.171.0"}
            }),
            // Shape written by codex 0.171.0 (provider-nightly census).
            serde_json::json!({
                "timestamp": "2026-11-21T22:00:02.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "type": "CollabAgentToolCall",
                        "id": "call_spawn1",
                        "tool": "spawn_agent",
                        "status": "completed",
                        "sender_thread_id": parent_id,
                        "receiver_thread_ids": [child_id],
                        "receiver_agents": [{"thread_id": child_id, "agent_nickname": "Ada", "agent_role": "default"}],
                        "prompt": "do the thing",
                        "model": "gpt-5.5",
                        "reasoning_effort": "low",
                        "agents_states": {child_id: {"status": "pending_init"}}
                    }
                }
            }),
            serde_json::json!({
                "timestamp": "2026-11-21T22:00:03.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "item_completed",
                    "item": {
                        "type": "CollabAgentToolCall",
                        "id": "call_wait1",
                        "tool": "wait",
                        "status": "completed",
                        "sender_thread_id": parent_id,
                        "receiver_thread_ids": [child_id],
                        "receiver_agents": [],
                        "agents_states": {}
                    }
                }
            }),
        ]
        .map(|v| v.to_string());
        let path = dir.path().join(format!("rollout-{parent_id}.jsonl"));
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file(&path, 0).unwrap();
        let spawns: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "delegation.spawn")
            .collect();
        assert_eq!(spawns.len(), 1, "only the spawn_agent call spawns a child");
        let child = &spawns[0].payload["children"][0];
        assert_eq!(child["provider_session_id"].as_str(), Some(child_id));
        assert_eq!(child["parent_tool_call_id"].as_str(), Some("call_spawn1"));
        assert_eq!(child["metadata"]["model"].as_str(), Some("gpt-5.5"));
    }

    #[test]
    fn test_antigravity_multi_tool_call_planner_pairs_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "11111111-1111-4111-8111-111111111111";
        let lines = [
            serde_json::json!({
                "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [
                    {"name": "grep_search", "args": {"Query": "a"}},
                    {"name": "view_file", "args": {"Path": "b"}}
                ]
            })
            .to_string(),
            serde_json::json!({
                "step_index": 1, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z", "content": "grep output"
            })
            .to_string(),
            serde_json::json!({
                "step_index": 2, "source": "MODEL", "type": "VIEW_FILE", "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z", "content": "file output"
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        // 2 calls + 2 results
        let tool_results: Vec<_> = result
            .events
            .iter()
            .filter(|e| e.role == Role::Tool)
            .collect();
        assert_eq!(tool_results.len(), 2);
        // Queue order: first result pairs to first call, second to second.
        assert_eq!(
            tool_results[0].tool_call_id.as_deref(),
            Some("antigravity-0-0")
        );
        assert_eq!(
            tool_results[1].tool_call_id.as_deref(),
            Some("antigravity-0-1")
        );
    }

    #[test]
    fn test_antigravity_invoke_subagent_emits_child_fact_without_following_log_uri() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "66666666-6666-4666-8666-666666666666";
        let first_child = json!({
            "conversationId": "77777777-7777-4777-8777-777777777777",
            "logAbsoluteUri": "file:///private/child.log",
            "workspaceUris": ["file:///private/workspace"]
        });
        let second_child = json!({
            "conversationId": "88888888-8888-4888-8888-888888888888",
            "logAbsoluteUri": "file:///private/second-child.log"
        });
        let output = format!(
            "Child launched: {} {first_child} {second_child}",
            "native evidence ".repeat(500)
        );
        let lines = [
            serde_json::json!({
                "step_index": 10, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [{"name": "INVOKE_SUBAGENT", "args": {"prompt": "inspect"}}]
            })
            .to_string(),
            serde_json::json!({
                "step_index": 11, "source": "MODEL", "type": "INVOKE_SUBAGENT", "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z",
                "content": output
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let fact = result
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "delegation.spawn")
            .expect("INVOKE_SUBAGENT result emits a spawn fact");
        let child = fact
            .payload
            .get("children")
            .and_then(Value::as_array)
            .and_then(|children| children.first())
            .expect("child observation");
        assert_eq!(
            child.get("provider_session_id").and_then(Value::as_str),
            Some("77777777-7777-4777-8777-777777777777")
        );
        assert_eq!(
            child
                .get("metadata")
                .and_then(|metadata| metadata.get("logAbsoluteUri"))
                .and_then(Value::as_str),
            Some("file:///private/child.log")
        );
        assert_eq!(
            fact.payload["children"]
                .as_array()
                .unwrap()
                .iter()
                .map(|child| child["provider_session_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![
                "77777777-7777-4777-8777-777777777777",
                "88888888-8888-4888-8888-888888888888"
            ]
        );
        for child in fact.payload["children"].as_array().unwrap() {
            assert_eq!(
                child["parent_tool_call_id"].as_str(),
                Some("antigravity-10-0")
            );
        }
        assert!(result
            .events
            .iter()
            .any(|event| event.tool_output_text.as_deref() == Some(output.as_str())));
    }

    #[test]
    fn test_antigravity_swarm_add_emits_child_spawn_facts_and_ignores_non_add_actions() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "11111111-1111-4111-8111-111111111111";
        let add_with_ws = json!({
            "status": "added",
            "name": "data-worker",
            "model": "gemini-2.5-pro",
            "model_display_name": "Gemini 2.5 Pro",
            "conversation_id": "22222222-2222-4222-8222-222222222222",
            "workspace": "/tmp/worktrees/swarm-data-worker",
            "open_board": "Run /swarm board",
            "note": "Long coordinator instruction prose that should stay out of compact spawn metadata."
        });
        let add_inherit = json!({
            "status": "added",
            "name": "monitor",
            "model": "gemini-2.5-pro",
            "conversation_id": "33333333-3333-4333-8333-333333333333"
        });
        let batch_add = json!({
            "members": [
                {
                    "name": "coordinator-echo",
                    "model": "gemini-2.5-pro",
                    "conversation_id": conversation_id
                },
                {
                    "name": "worker-1",
                    "model": "gemini-2.5-pro",
                    "conversation_id": "44444444-4444-4444-8444-444444444444"
                },
                {
                    "name": "worker-2",
                    "model": "gemini-2.5-pro",
                    "conversation_id": "55555555-5555-4555-8555-555555555555"
                }
            ]
        });
        let status_result = json!({
            "title": "Sample Swarm",
            "members": [
                {
                    "name": "data-worker",
                    "role": "worker",
                    "conversation_id": "99999999-9999-4999-8999-999999999999",
                    "state": "working"
                }
            ]
        });
        let kill_result = json!({
            "status": "killed",
            "name": "data-worker",
            "conversation_id": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        });
        let lines = [
            serde_json::json!({
                "step_index": 20, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [
                    {"name": "swarm", "args": {"action": "title", "title": "Sample Swarm"}},
                    {"name": "swarm", "args": {"action": "add", "name": "data-worker", "workspace": "share"}},
                    {"name": "swarm", "args": {"action": "add", "name": "monitor"}},
                    {"name": "swarm", "args": {"action": "add", "name": "worker", "n": 2}},
                    {"name": "swarm", "args": {"action": "status"}},
                    {"name": "swarm", "args": {"action": "kill", "name": "data-worker"}}
                ]
            })
            .to_string(),
            serde_json::json!({
                "step_index": 21, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z",
                "content": r#"{"status":"titled","title":"Sample Swarm"}"#
            })
            .to_string(),
            serde_json::json!({
                "step_index": 22, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z",
                "content": format!("Created At: 2026-05-21T18:27:42-04:00\nCompleted At: 2026-05-21T18:27:44-04:00\n{add_with_ws}")
            })
            .to_string(),
            serde_json::json!({
                "step_index": 23, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:45Z",
                "content": add_inherit.to_string()
            })
            .to_string(),
            serde_json::json!({
                "step_index": 24, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:46Z",
                "content": batch_add.to_string()
            })
            .to_string(),
            serde_json::json!({
                "step_index": 25, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:47Z",
                "content": status_result.to_string()
            })
            .to_string(),
            serde_json::json!({
                "step_index": 26, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-05-21T22:27:48Z",
                "content": kill_result.to_string()
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let spawn_facts: Vec<_> = result
            .provider_facts
            .iter()
            .filter(|fact| fact.kind == "delegation.spawn")
            .collect();
        assert_eq!(
            spawn_facts.len(),
            3,
            "only swarm add results emit spawn facts"
        );

        let first = &spawn_facts[0].payload["children"][0];
        assert_eq!(
            first["provider_session_id"].as_str(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(
            first["parent_tool_call_id"].as_str(),
            Some("antigravity-20-1")
        );
        assert_eq!(first["metadata"]["name"].as_str(), Some("data-worker"));
        assert_eq!(first["metadata"]["role"].as_str(), Some("swarm"));
        assert_eq!(first["metadata"]["model"].as_str(), Some("gemini-2.5-pro"));
        assert!(first["metadata"].get("note").is_none());
        assert!(first["metadata"].get("open_board").is_none());

        let second = &spawn_facts[1].payload["children"][0];
        assert_eq!(
            second["provider_session_id"].as_str(),
            Some("33333333-3333-4333-8333-333333333333")
        );
        assert_eq!(
            second["parent_tool_call_id"].as_str(),
            Some("antigravity-20-2")
        );
        assert_eq!(second["metadata"]["name"].as_str(), Some("monitor"));

        let batch_ids: Vec<&str> = spawn_facts[2].payload["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["provider_session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            batch_ids,
            vec![
                "44444444-4444-4444-8444-444444444444",
                "55555555-5555-4555-8555-555555555555"
            ]
        );
        assert_eq!(
            spawn_facts[2].payload["children"][0]["parent_tool_call_id"].as_str(),
            Some("antigravity-20-3")
        );
    }

    #[test]
    fn test_antigravity_result_without_planner_stays_unpaired() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "22222222-2222-4222-8222-222222222222";
        let lines = [serde_json::json!({
            "step_index": 0, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z", "content": "orphan result, no planner before it"
        })
        .to_string()];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
        assert_eq!(tool.tool_call_id, None);
    }

    #[test]
    fn test_antigravity_planner_emits_assistant_text_before_tool_calls() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "77777777-7777-4777-8777-777777777777";
        let lines = [
            serde_json::json!({
                "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-12-05T20:40:00Z",
                "content": "<USER_REQUEST>\nWhy did it memorize?\n</USER_REQUEST>"
            })
            .to_string(),
            serde_json::json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-12-05T20:40:05Z",
                "thinking": "Answer clearly and edit the file.",
                "content": "Here is the full answer.\n\n### 1. Memorization\nLooping over one path hurts.",
                "tool_calls": [{"name": "edit_file", "args": {"Path": "/repo/a.py"}}]
            })
            .to_string(),
            serde_json::json!({
                "step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE",
                "created_at": "2026-12-05T20:40:06Z",
                "content": "Edited /repo/a.py"
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let raw_types: Vec<&str> = result.events.iter().map(|e| e.raw_type.as_str()).collect();
        assert_eq!(
            raw_types,
            vec![
                "antigravity_user",
                "antigravity_thinking",
                "antigravity_assistant",
                "antigravity_tool_call",
                "antigravity_tool_result",
            ]
        );
        let assistant = &result.events[2];
        assert_eq!(assistant.item.phase, Some(Phase::Commentary));
        assert_eq!(
            assistant.content_text.as_deref(),
            Some("Here is the full answer.\n\n### 1. Memorization\nLooping over one path hurts.")
        );
        // Only the first event emitted for step 1 carries the raw_line payload.
        assert!(result.events[1].raw_line.is_some());
        assert!(result.events[2].raw_line.is_none());
        assert!(result.events[3].raw_line.is_none());
        // Tool result still pairs with the tool call emitted on step 1.
        assert_eq!(
            result.events[4].tool_call_id.as_deref(),
            Some("antigravity-1-0")
        );
    }

    #[test]
    fn test_antigravity_interleaving_record_clears_pending() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "33333333-3333-4333-8333-333333333333";
        let lines = [
            serde_json::json!({
                "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
            })
            .to_string(),
            // A user turn interleaves before any result — the call had no result.
            serde_json::json!({
                "step_index": 1, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z",
                "content": "<USER_REQUEST>\nnevermind\n</USER_REQUEST>"
            })
            .to_string(),
            // A later result must NOT steal the cleared call id.
            serde_json::json!({
                "step_index": 2, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z", "content": "late result"
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
        assert_eq!(tool.tool_call_id, None);
    }

    #[test]
    fn test_antigravity_non_model_record_between_planner_and_result_clears_pending() {
        // A non-MODEL antigravity record interleaving a pending call must fail closed,
        // so a later genuine result does not steal the call id.
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "55555555-5555-4555-8555-555555555555";
        let lines = [
            serde_json::json!({
                "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
            })
            .to_string(),
            // A SYSTEM record interleaves (not a MODEL tool result).
            serde_json::json!({
                "step_index": 1, "source": "SYSTEM", "type": "CHECKPOINT", "status": "DONE",
                "created_at": "2026-05-21T22:27:43Z", "content": "checkpoint saved"
            })
            .to_string(),
            serde_json::json!({
                "step_index": 2, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z", "content": "late result"
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
        assert_eq!(tool.tool_call_id, None);
    }

    #[test]
    fn test_antigravity_result_at_wrong_step_does_not_pair() {
        // A MODEL result whose step_index is not the expected next step must not pair,
        // and must clear pending so nothing else pairs to it either.
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "66666666-6666-4666-8666-666666666666";
        let lines = [
            serde_json::json!({
                "step_index": 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
                "created_at": "2026-05-21T22:27:42Z",
                "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
            })
            .to_string(),
            // Result jumps to step 5 (expected was 1) — treat as non-adjacent.
            serde_json::json!({
                "step_index": 5, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
                "created_at": "2026-05-21T22:27:44Z", "content": "far result"
            })
            .to_string(),
        ];
        let path = write_antigravity_transcript(dir.path(), conversation_id, &lines);

        let result = parse_session_file(&path, 0).unwrap();
        let tool = result.events.iter().find(|e| e.role == Role::Tool).unwrap();
        assert_eq!(tool.tool_call_id, None);
    }

    #[test]
    fn test_antigravity_seeds_pending_across_resume_offset() {
        let dir = tempfile::tempdir().unwrap();
        let conversation_id = "44444444-4444-4444-8444-444444444444";
        let planner = serde_json::json!({
            "step_index": 5, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": "2026-05-21T22:27:42Z",
            "tool_calls": [{"name": "grep_search", "args": {"Query": "a"}}]
        })
        .to_string();
        let result_line = serde_json::json!({
            "step_index": 6, "source": "MODEL", "type": "GREP_SEARCH", "status": "DONE",
            "created_at": "2026-05-21T22:27:43Z", "content": "result in the next batch"
        })
        .to_string();
        let path = write_antigravity_transcript(
            dir.path(),
            conversation_id,
            &[planner.clone(), result_line],
        );

        // Resume offset lands right after the planner line — simulating the shipper
        // having already acked the planner in a prior batch.
        let resume_offset = (planner.len() + 1) as u64;
        let result = parse_session_file(&path, resume_offset).unwrap();

        let tool = result
            .events
            .iter()
            .find(|e| e.role == Role::Tool)
            .expect("result event present in resumed batch");
        assert_eq!(tool.tool_call_id.as_deref(), Some("antigravity-5-0"));
    }

    /// (tool_call_id, tool_name, tool_output_text) of every tool result event.
    fn antigravity_result_rows(
        events: &[ParsedEvent],
    ) -> Vec<(Option<String>, Option<String>, Option<String>)> {
        events
            .iter()
            .filter(|e| e.role == Role::Tool)
            .map(|e| {
                (
                    e.tool_call_id.clone(),
                    e.tool_name.clone(),
                    e.tool_output_text.clone(),
                )
            })
            .collect()
    }

    #[test]
    fn test_antigravity_split_at_every_record_boundary_pairs_like_an_unsplit_parse() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/antigravity_split/transcript_full.jsonl");
        let raw = std::fs::read_to_string(&fixture).unwrap();
        let lines: Vec<String> = raw.lines().map(str::to_string).collect();
        let path = write_antigravity_transcript(
            dir.path(),
            "55555555-5555-4555-8555-555555555555",
            &lines,
        );
        let whole = parse_session_file(&path, 0).unwrap();
        let expected = antigravity_result_rows(&whole.events);
        // Every result is paired to a call in the unsplit parse.
        assert_eq!(expected.len(), 5);
        assert!(expected
            .iter()
            .all(|(id, name, _)| id.is_some() && name.is_some()));

        // The shipper resumes at a record boundary: parse the head as an earlier
        // pass saw it, then resume at the boundary and compare with the whole.
        let mut offset = 0u64;
        for k in 1..lines.len() {
            offset += lines[k - 1].len() as u64 + 1;
            let head_dir = tempfile::tempdir().unwrap();
            let head_path = write_antigravity_transcript(
                head_dir.path(),
                "55555555-5555-4555-8555-555555555555",
                &lines[..k],
            );
            let head = parse_session_file(&head_path, 0).unwrap();
            let tail = parse_session_file(&path, offset).unwrap();
            let mut combined = antigravity_result_rows(&head.events);
            combined.extend(antigravity_result_rows(&tail.events));
            assert_eq!(combined, expected, "split after record {k} (byte {offset})");
        }
    }

    #[test]
    fn test_antigravity_result_header_is_stripped_and_background_form_survives() {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/antigravity_split/transcript_full.jsonl");
        let lines: Vec<String> = std::fs::read_to_string(&fixture)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        let path = write_antigravity_transcript(
            dir.path(),
            "55555555-5555-4555-8555-555555555555",
            &lines,
        );
        let rows = antigravity_result_rows(&parse_session_file(&path, 0).unwrap().events);
        let outputs: Vec<&str> = rows.iter().map(|r| r.2.as_deref().unwrap()).collect();
        assert!(outputs[0].starts_with("Tool is running as a background task"));
        assert!(outputs[1].starts_with("Showing lines 1-3 of 3"));
        assert!(outputs
            .iter()
            .all(|o| !o.contains("Created At:") && !o.contains("Completed At:")));
    }

    #[test]
    fn test_non_tool_events_have_no_tool_call_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"Hello"}}"#,
                r#"{"type":"assistant","uuid":"a1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"Hi"}]}}"#,
            ],
        );

        let result = parse_session_file(&path, 0).unwrap();
        assert_eq!(result.events.len(), 2);
        assert!(result.events[0].tool_call_id.is_none());
        assert!(result.events[1].tool_call_id.is_none());
    }

    // === Phase 0 characterization: dynamic-workflow journal.jsonl ===

    fn workflow_fixture_root() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("workflows")
            .join("claude")
    }

    #[test]
    fn baseline_workflow_journal_parses_to_zero_events_with_source_lines() {
        // BASELINE (to be inverted in Phase 1): journal.jsonl carries only
        // {type:"started"|"result"} ledger lines — no role events — but the parser
        // still emits source_lines for them. The shipper only skips when BOTH
        // events AND source_lines are empty, so today this ships as a 0-event
        // session that then pollutes the timeline.
        let journal = workflow_fixture_root()
            .join("11111111-2222-3333-4444-555555555555")
            .join("subagents")
            .join("workflows")
            .join("wf_testrun01")
            .join("journal.jsonl");
        assert!(
            journal.exists(),
            "fixture journal missing: {}",
            journal.display()
        );

        let result = parse_session_file(&journal, 0).unwrap();
        assert_eq!(result.events.len(), 0, "journal has no role events");
        assert!(
            !result.source_lines.is_empty(),
            "BASELINE: journal still produces source lines, so the shipper does not skip it"
        );
        // No timestamps in the ledger -> no started/ended bounds.
        assert!(result.metadata.started_at.is_none());
        assert!(!result.metadata.is_sidechain);
    }

    #[test]
    fn workflow_agent_transcript_resolves_to_parent_subagent() {
        // INVARIANT: agent-*.jsonl resolves to the parent via per-line
        // isSidechain + sessionId, regardless of phase.
        let agent = workflow_fixture_root()
            .join("11111111-2222-3333-4444-555555555555")
            .join("subagents")
            .join("workflows")
            .join("wf_testrun01")
            .join("agent-a049eaf15e4dbcae3.jsonl");
        assert!(
            agent.exists(),
            "fixture agent file missing: {}",
            agent.display()
        );

        let result = parse_session_file(&agent, 0).unwrap();
        assert!(result.metadata.is_sidechain);
        assert_eq!(
            result.metadata.forked_from_session_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            result.metadata.subagent_id.as_deref(),
            Some("a049eaf15e4dbcae3")
        );
        // Its own session id is path-derived, not the parent's.
        assert_ne!(
            result.metadata.session_id,
            "11111111-2222-3333-4444-555555555555"
        );
    }

    #[test]
    fn workflow_agent_carries_run_id_and_attribution() {
        // Phase 2 (P2): workflow_run_id comes from the path; attribution_agent /
        // attribution_skill come from the assistant lines.
        let agent = workflow_fixture_root()
            .join("11111111-2222-3333-4444-555555555555")
            .join("subagents")
            .join("workflows")
            .join("wf_testrun01")
            .join("agent-a049eaf15e4dbcae3.jsonl");
        let result = parse_session_file(&agent, 0).unwrap();
        assert_eq!(
            result.metadata.workflow_run_id.as_deref(),
            Some("wf_testrun01")
        );
        assert_eq!(
            result.metadata.attribution_agent.as_deref(),
            Some("workflow-subagent")
        );
        assert_eq!(
            result.metadata.attribution_skill.as_deref(),
            Some("deep-research")
        );
    }

    #[test]
    fn non_workflow_session_has_no_run_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_jsonl_file(
            dir.path(),
            "test-session.jsonl",
            &[
                r#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"hi"}}"#,
            ],
        );
        let result = parse_session_file(&path, 0).unwrap();
        assert!(result.metadata.workflow_run_id.is_none());
        assert!(result.metadata.attribution_agent.is_none());
    }

    #[test]
    fn a_bounded_parse_stops_at_the_captured_range() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let mut body = String::new();
        for index in 0..5 {
            body.push_str(&format!(
                "{{\"type\":\"user\",\"uuid\":\"u{index}\",\"timestamp\":\"2026-01-01T00:00:0{index}Z\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"line {index}\"}}]}}}}\n"
            ));
        }
        std::fs::write(&path, &body).unwrap();
        let cut: u64 = body.lines().take(3).map(|line| line.len() as u64 + 1).sum();

        let bounded = parse_session_file_bounded(&path, 0, Some(cut), None).unwrap();
        let full = parse_session_file(&path, 0).unwrap();

        assert_eq!(
            bounded.events.len(),
            3,
            "a bounded parse must stop at the captured range"
        );
        assert_eq!(
            full.events.len(),
            5,
            "an unbounded parse still reads the file"
        );
        assert!(bounded.last_good_offset <= cut);
        assert_eq!(full.last_good_offset, body.len() as u64);
    }

    #[test]
    fn claude_nested_subagent_spawn_depth_two_and_dynamic_metadata() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let subagents_dir = dir
            .path()
            .join("11111111-2222-3333-4444-555555555555")
            .join("subagents");
        fs::create_dir_all(&subagents_dir).unwrap();
        let transcript = subagents_dir.join("agent-child99.jsonl");
        let meta = subagents_dir.join("agent-child99.meta.json");
        fs::write(
            &meta,
            r#"{"agentType":"code-reviewer","description":"Nested grandchild","model":"claude-sonnet-4-6","pickedEffortModel":"claude-opus-5","isFork":true,"parentAgentId":"agent-parent1","spawnDepth":2,"finished":true}"#,
        )
        .unwrap();
        fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","isSidechain":true,"agentId":"child99","sessionId":"11111111-2222-3333-4444-555555555555","timestamp":"2026-11-14T10:00:00Z","cwd":"/work/initial","gitBranch":"main","message":{"role":"user","content":"Review diff"}}"#,
                "\n",
                r#"{"type":"assistant","isSidechain":true,"agentId":"child99","sessionId":"11111111-2222-3333-4444-555555555555","timestamp":"2026-11-14T10:00:05Z","cwd":"/work/worktree-a","gitBranch":"feat/subagent-fix","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"thinking","thinking":"","signature":"sig123"},{"type":"text","text":"Looks good."}],"usage":{"input_tokens":10,"output_tokens":20}}}"#,
                "\n"
            ),
        )
        .unwrap();

        let result = parse_session_file(&transcript, 0).unwrap();
        assert_eq!(result.metadata.cwd.as_deref(), Some("/work/worktree-a"));
        assert_eq!(
            result.metadata.git_branch.as_deref(),
            Some("feat/subagent-fix")
        );
        assert_eq!(
            result.metadata.parent_provider_session_id.as_deref(),
            Some("agent-parent1")
        );
        assert_eq!(result.metadata.subagent_depth, Some(2));
        assert_eq!(
            result.metadata.subagent_name.as_deref(),
            Some("Nested grandchild")
        );

        let meta_fact = result
            .provider_facts
            .iter()
            .find(|f| f.kind == "delegation.metadata")
            .expect("offset-0 parse should emit delegation.metadata");
        assert_eq!(meta_fact.payload["metadata"]["agent_type"], "code-reviewer");
        assert_eq!(meta_fact.payload["metadata"]["model"], "claude-opus-5");
        assert_eq!(meta_fact.payload["metadata"]["is_fork"], true);
        assert_eq!(
            meta_fact.payload["metadata"]["parent_agent_id"],
            "agent-parent1"
        );
        assert_eq!(meta_fact.payload["metadata"]["spawn_depth"], 2);
        assert_eq!(meta_fact.payload["metadata"]["finished"], true);

        let thinking_fact = result
            .provider_facts
            .iter()
            .find(|f| f.kind == "step.thinking")
            .expect("signature-only thinking should emit withheld step.thinking");
        assert_eq!(thinking_fact.payload["withheld"], true);
        assert!(result
            .events
            .iter()
            .any(|ev| ev.raw_type == "claude_thinking"
                && ev.content_text.is_none()
                && ev.item == ItemFacts::reasoning(Visibility::Withheld)));
    }

    /// A tool-result line shaped like a real Antigravity `view_file` of an image:
    /// the text only says a binary file was shown; the pixels are a local file
    /// named by `media[].uri`.
    fn antigravity_image_line(step: u64, uri: &str) -> String {
        format!(
            r#"{{"step_index":{step},"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-10T18:07:18Z","content":"Created At: 2026-11-10T13:07:18-05:00\nCompleted At: 2026-11-10T13:07:18-05:00\nShowing binary file of type image/jpeg","media":[{{"mime_type":"image/jpeg","uri":"{uri}"}}]}}"#
        )
    }

    const FAKE_JPEG: &[u8] = &[
        0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1, 2, 3,
    ];

    /// `<tmp>/brain/<id>/.system_generated/logs/transcript_full.jsonl` with the
    /// given lines, and the conversation directory.
    fn antigravity_media_fixture(temp: &tempfile::TempDir, lines: &[String]) -> (PathBuf, PathBuf) {
        let conversation = temp
            .path()
            .join("brain")
            .join("57781a55-2360-4650-b183-5ec341e31de2");
        let transcript = conversation
            .join(".system_generated")
            .join("logs")
            .join("transcript_full.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
        (transcript, conversation)
    }

    fn write_media(conversation: &Path, name: &str, bytes: &[u8]) -> String {
        let dir = conversation.join(".system_generated/logs/media");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        format!("file://{}", path.display())
    }

    #[test]
    fn antigravity_tool_result_image_becomes_a_media_object_on_its_line() {
        let temp = tempfile::tempdir().unwrap();
        let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
        let uri = write_media(&conversation, "step_132_media_0.jpg", FAKE_JPEG);
        let line = antigravity_image_line(132, &uri);
        std::fs::write(&transcript, format!("{line}\n")).unwrap();

        let result = parse_session_file(&transcript, 0).unwrap();
        assert_eq!(result.media_objects.len(), 1);
        let media = &result.media_objects[0];
        assert_eq!(media.source_offset, 0);
        assert_eq!(media.mime_type, "image/jpeg");
        assert_eq!(media.bytes, FAKE_JPEG);
        assert_eq!(media.byte_size, FAKE_JPEG.len());
        assert_eq!(
            media.sha256,
            format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(FAKE_JPEG))
        );
        // The raw line stays as written: the URI is small and is the host's key.
        assert_eq!(result.source_lines[0].raw_line, line);
        let result_event = result
            .events
            .iter()
            .find(|event| event.role == Role::Tool)
            .expect("the image result still renders as a tool result");
        assert_eq!(result_event.source_offset, 0);
        assert!(!result_event
            .tool_output_text
            .as_deref()
            .unwrap()
            .contains("image unavailable"));
    }

    #[test]
    fn antigravity_image_that_cannot_be_read_leaves_a_note_not_a_failure() {
        let temp = tempfile::tempdir().unwrap();
        let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
        let outside = temp.path().join("secret.jpg");
        std::fs::write(&outside, FAKE_JPEG).unwrap();
        let linked = conversation.join("link.jpg");
        std::os::unix::fs::symlink(&outside, &linked).unwrap();
        let not_image = write_media(&conversation, "notes.jpg", b"plain text, not a picture");
        let lines = [
            // Deleted.
            antigravity_image_line(
                1,
                &format!(
                    "file://{}/.system_generated/logs/media/gone.jpg",
                    conversation.display()
                ),
            ),
            // Outside the conversation directory.
            antigravity_image_line(2, &format!("file://{}", outside.display())),
            // A symlink inside the directory to a file outside it.
            antigravity_image_line(3, &format!("file://{}", linked.display())),
            // Path traversal.
            antigravity_image_line(
                4,
                &format!("file://{}/../../../secret.jpg", conversation.display()),
            ),
            // Inside, but not an image.
            antigravity_image_line(5, &not_image),
        ];
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

        let result = parse_session_file(&transcript, 0).unwrap();
        assert!(result.media_objects.is_empty());
        let notes: Vec<_> = result
            .events
            .iter()
            .filter(|event| event.role == Role::Tool)
            .map(|event| event.tool_output_text.clone().unwrap())
            .collect();
        assert_eq!(notes.len(), 5);
        for (note, name) in notes.iter().zip([
            "gone.jpg",
            "secret.jpg",
            "link.jpg",
            "secret.jpg",
            "notes.jpg",
        ]) {
            assert!(
                note.ends_with(&format!("[image unavailable: {name}]")),
                "{note}"
            );
        }
    }

    #[test]
    fn antigravity_image_reaches_a_host_that_holds_only_the_shipped_bytes() {
        use crate::pipeline::source::{CapturingWitness, SourceBytes};
        let temp = tempfile::tempdir().unwrap();
        let (transcript, conversation) = antigravity_media_fixture(&temp, &[]);
        let uri = write_media(&conversation, "step_132_media_0.jpg", FAKE_JPEG);
        std::fs::write(&transcript, antigravity_image_line(132, &uri) + "\n").unwrap();

        let source = FileSource::named(&transcript, &transcript);
        let capturing = CapturingWitness::new(&transcript, Utc::now());
        let laptop = parse_source(&source, &capturing, 0, None, None).unwrap();
        let mut captured = capturing.finish(SourceBytes::identity(&source).clone());
        assert_eq!(laptop.media_objects.len(), 1);
        let sha = laptop.media_objects[0].sha256.clone();
        assert_eq!(captured.media_files.get(&uri), Some(&sha));
        // The fact is what travels; the bytes ride as media.
        let shipped: crate::pipeline::source::CapturedWitness =
            serde_json::from_value(serde_json::to_value(&captured).unwrap()).unwrap();
        assert_eq!(shipped.media_files, captured.media_files);
        captured.media.insert(sha.clone(), FAKE_JPEG.to_vec());

        // The host has neither the file nor the brain directory.
        std::fs::remove_dir_all(&conversation).unwrap();
        let host_source = crate::pipeline::source::MemorySource::new(
            SourceBytes::identity(&source).clone(),
            (antigravity_image_line(132, &uri) + "\n").into_bytes(),
        );
        let host = parse_source(&host_source, &captured, 0, None, None).unwrap();
        assert_eq!(host.media_objects.len(), 1);
        assert_eq!(host.media_objects[0].sha256, sha);
        assert_eq!(host.media_objects[0].bytes, FAKE_JPEG);

        // Without the shipped bytes the host says so instead of inventing an image.
        let bare = parse_source(
            &host_source,
            &crate::pipeline::source::NoWitness,
            0,
            None,
            None,
        )
        .unwrap();
        assert!(bare.media_objects.is_empty());
        assert!(bare.events[0]
            .tool_output_text
            .as_deref()
            .unwrap()
            .ends_with("[image unavailable: step_132_media_0.jpg]"));
    }

    /// Parse `body` as `provider` both ways the parser can read it: buffered,
    /// and streamed (a span over the large-file threshold, padded with blank
    /// lines that parse to nothing).
    fn parse_both_ways(name: &str, provider: &str, body: &[u8]) -> Vec<(ParseResult, u64)> {
        let dir = tempfile::tempdir().unwrap();
        let mut padded = body.to_vec();
        padded.extend(std::iter::repeat_n(
            b'\n',
            LARGE_FILE_THRESHOLD as usize + 1,
        ));
        [body.to_vec(), padded]
            .into_iter()
            .map(|bytes| {
                let path = dir.path().join(name);
                std::fs::write(&path, &bytes).unwrap();
                (
                    parse_session_file_with_provider(&path, 0, Some(provider)).unwrap(),
                    bytes.len() as u64,
                )
            })
            .collect()
    }

    fn texts(result: &ParseResult) -> Vec<String> {
        result
            .events
            .iter()
            .filter_map(|event| event.content_text.clone())
            .collect()
    }

    #[test]
    fn a_line_that_is_not_utf8_is_passed_over_and_later_lines_still_parse() {
        let mut body = br#"{"type":"user","uuid":"u1","timestamp":"2026-01-01T00:00:00Z","message":{"content":"before"}}"#.to_vec();
        body.push(b'\n');
        body.extend_from_slice(br#"{"type":"user","uuid":"u2","timestamp":"2026-01-01T00:00:01Z","message":{"content":"bad "#);
        body.extend_from_slice(&[0xff, 0xfe, 0xc3]);
        body.extend_from_slice(b"\"}}\n");
        body.extend_from_slice(br#"{"type":"user","uuid":"u3","timestamp":"2026-01-01T00:00:02Z","message":{"content":"after"}}"#);
        body.push(b'\n');
        for (result, length) in parse_both_ways(
            "019c638d-0000-0000-0000-0000000000c1.jsonl",
            "claude",
            &body,
        ) {
            assert_eq!(result.last_good_offset, length);
            let texts = texts(&result);
            assert_eq!(texts.len(), 3, "{texts:?}");
            assert_eq!(texts[0], "before");
            assert!(
                texts[1].starts_with("A transcript line that was not valid text"),
                "{texts:?}"
            );
            assert_eq!(texts[2], "after");
            let notice = &result.events[1];
            assert_eq!(notice.role, Role::System);
            assert_eq!(notice.raw_type, UNREADABLE_LINE_TYPE);
            assert_eq!(notice.source_offset, 94);
        }
    }

    #[test]
    fn a_malformed_pi_line_is_passed_over_and_later_lines_still_parse() {
        let body = [
            r#"{"type":"session","version":3,"id":"aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa","timestamp":"2026-09-07T00:00:00.000Z","cwd":"/tmp/pi"}"#,
            r#"{"type":"message","id":"user-0001","parentId":null,"timestamp":"2026-09-07T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"first prompt"}]}}"#,
            r#"{"type":"message","id":"user-0002","parentId":"user-0001","timestamp":"2026-09-07T00:00:02.000Z","message":{"role":"#,
            r#"{"type":"message","id":"assistant-0001","parentId":"user-0001","timestamp":"2026-09-07T00:00:03.000Z","message":{"role":"assistant","content":[{"type":"text","text":"still here"}],"stopReason":"stop"}}"#,
        ]
        .join("\n")
            + "\n";
        for (result, length) in parse_both_ways(
            "2026-09-07T00-00-00-000Z_aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl",
            "pi",
            body.as_bytes(),
        ) {
            assert_eq!(result.last_good_offset, length);
            let texts = texts(&result);
            assert!(
                texts.iter().any(|t| t.contains("first prompt")),
                "{texts:?}"
            );
            assert!(texts.iter().any(|t| t.contains("still here")), "{texts:?}");
        }
    }

    #[test]
    fn a_malformed_cursor_transcript_line_is_passed_over_and_later_lines_still_parse() {
        let body = [
            r#"{"role":"user","timestamp":"2026-07-20T14:00:00Z","message":{"content":[{"type":"text","text":"<user_query>first</user_query>"}]}}"#,
            r#"{"role":"assistant","timestamp":"2026-07-20T14:00:01Z","message":{"content":[{"type":"te"#,
            r#"{"role":"assistant","timestamp":"2026-07-20T14:00:02Z","message":{"content":[{"type":"text","text":"second"}]}}"#,
        ]
        .join("\n")
            + "\n";
        for (result, length) in parse_both_ways(
            "019c638d-0000-0000-0000-0000000000c2.jsonl",
            "cursor",
            body.as_bytes(),
        ) {
            assert_eq!(result.last_good_offset, length);
            assert_eq!(
                texts(&result),
                vec!["first".to_string(), "second".to_string()]
            );
        }
    }

    #[test]
    fn the_skipped_record_stand_in_is_one_notice_for_every_provider() {
        let skipped = crate::raw_records::SkippedRecord {
            start: 0,
            end: 3 * 1024 * 1024,
        };
        let body = skipped.bytes(skipped.start, skipped.end);
        for provider in ["claude", "codex", "cursor", "pi", "omp", "antigravity"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir
                .path()
                .join("019c638d-0000-0000-0000-0000000000c3.jsonl");
            std::fs::write(&path, &body).unwrap();
            let result = parse_session_file_with_provider(&path, 0, Some(provider));
            if provider == "omp" {
                // OMP refuses a file without its session header before any line.
                assert!(result.is_err());
                continue;
            }
            let result = result.unwrap();
            assert_eq!(result.last_good_offset, body.len() as u64, "{provider}");
            assert_eq!(result.events.len(), 1, "{provider}: {:?}", texts(&result));
            assert_eq!(result.events[0].role, Role::System);
            assert_eq!(
                result.events[0].content_text.as_deref(),
                Some("A transcript record too large to sync (3.0 MiB) was skipped. The rest of this session synced normally.")
            );
        }
    }
}
