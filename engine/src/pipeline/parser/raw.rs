//! Minimal raw deserialization types shared across transcript provider parsers.

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Raw deserialization types (minimal — only fields we need)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct RawOrigin {
    pub(super) kind: Option<String>,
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
pub(super) struct RawLine {
    pub(super) r#type: Option<String>,
    /// Cursor's current agent-transcript JSONL format uses a top-level role
    /// alongside the same `{message:{content:...}}` envelope as Claude.
    pub(super) role: Option<String>,
    /// Antigravity transcript format.
    pub(super) step_index: Option<u64>,
    pub(super) source: Option<String>,
    pub(super) created_at: Option<String>,
    pub(super) timestamp: Option<String>,
    pub(super) uuid: Option<String>,
    pub(super) id: Option<String>,
    #[serde(rename = "parentSession")]
    pub(super) parent_session: Option<String>,
    /// OMP/Pi `custom` and `custom_message` records: the extension-defined kind
    /// (`tool_execution_start`, `user_todo_edit`, `goal-mode-context`, ...).
    #[serde(rename = "customType")]
    pub(super) custom_type: Option<String>,
    /// OMP/Pi `custom` and `mode_change` payloads. Raw so another provider's
    /// same-named field of a different shape never fails the line.
    pub(super) data: Option<Box<RawValue>>,
    /// OMP `mode_change`: the session mode entered (`goal`, `plan`, `none`).
    pub(super) mode: Option<Box<RawValue>>,
    #[serde(rename = "parentUuid")]
    pub(super) parent_uuid: Option<String>,
    #[serde(rename = "parentId")]
    pub(super) parent_id: Option<String>,
    /// Claude task notifications identify themselves outside the message body.
    // Keep this raw so an unrelated provider shape under `origin` cannot make
    // the whole line unparsable. The notification helper decodes only the
    // object form it owns.
    pub(super) origin: Option<Box<RawValue>>,
    #[serde(rename = "sessionId")]
    pub(super) session_id: Option<String>,
    #[serde(rename = "agentId")]
    pub(super) agent_id: Option<String>,
    #[serde(rename = "promptId")]
    pub(super) prompt_id: Option<String>,
    pub(super) cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    pub(super) git_branch: Option<String>,
    #[serde(default, deserialize_with = "deserialize_release_version")]
    pub(super) version: Option<String>,
    pub(super) provider: Option<String>,
    #[serde(rename = "modelId", alias = "model")]
    pub(super) model_id: Option<String>,
    #[serde(rename = "thinkingLevel")]
    pub(super) thinking_level: Option<String>,
    pub(super) label: Option<String>,
    pub(super) name: Option<String>,
    pub(super) title: Option<String>,
    pub(super) reason: Option<String>,
    #[serde(rename = "tokensBefore")]
    pub(super) tokens_before: Option<u64>,
    #[serde(rename = "isSidechain")]
    pub(super) is_sidechain: Option<bool>,
    /// Claude user rows carry these flags for provider-authored metadata such
    /// as compaction summaries and local-command caveats.
    #[serde(rename = "isMeta")]
    pub(super) is_meta: Option<bool>,
    #[serde(rename = "isCompactSummary")]
    pub(super) is_compact_summary: Option<bool>,
    /// Workflow subagent attribution (assistant lines): agent kind + skill.
    #[serde(rename = "attributionAgent")]
    pub(super) attribution_agent: Option<String>,
    #[serde(rename = "attributionSkill")]
    pub(super) attribution_skill: Option<String>,
    /// Claude assistant lines: the effort the request ran at.
    pub(super) effort: Option<String>,
    /// Claude summary title/body line written during/after compaction.
    pub(super) summary: Option<String>,
    /// Claude system-message subtype (e.g. compact_boundary).
    pub(super) subtype: Option<String>,
    /// System-message content field.
    pub(super) content: Option<Value>,
    /// Claude `queue-operation` action (`enqueue`, `popAll`, etc.).
    pub(super) operation: Option<String>,
    /// Claude `system/turn_duration` count of active background subagents still running.
    #[serde(rename = "pendingBackgroundAgentCount")]
    pub(super) pending_background_agent_count: Option<u64>,
    /// Claude `user` tool result structured metadata (contains agentId, status, etc.).
    #[serde(rename = "toolUseResult")]
    pub(super) tool_use_result: Option<Box<RawValue>>,
    /// File-history snapshot payload.
    pub(super) snapshot: Option<FileHistorySnapshot>,
    /// Claude attachment rows (hook output, queued commands, images).
    pub(super) attachment: Option<Value>,
    /// Claude format: `{message: {content: ...}}`
    pub(super) message: Option<RawMessage>,
    /// Codex format: `{payload: {type: ..., role: ..., content: [...]}}`
    pub(super) payload: Option<CodexPayload>,
    /// Antigravity format: model response records can carry proposed tool calls.
    pub(super) tool_calls: Option<Vec<AntigravityToolCall>>,
    /// Antigravity `PLANNER_RESPONSE`: the model's reasoning text, the model
    /// that answered and that call's token counts. Held as raw values: other
    /// providers' lines may carry a same-named field of another shape, and one
    /// of them must never fail the whole line.
    pub(super) thinking: Option<Value>,
    pub(super) input_tokens: Option<Value>,
    pub(super) cache_read_tokens: Option<Value>,
    pub(super) output_tokens: Option<Value>,
    /// Cursor transcript `turn_ended`: `success`, `error` or `aborted`.
    /// Raw, because Antigravity uses the same name for its step status.
    pub(super) status: Option<Value>,
    /// Antigravity `SYSTEM/ERROR_MESSAGE`: `API error (attempt N): ...`.
    pub(super) error: Option<Value>,
    /// Claude: the assistant line Claude Code writes in place of a reply when
    /// the API refused the request for good (credits, auth, model, ...). Its
    /// text is Claude's own sentence; `error` names the class (`billing_error`)
    /// and `apiErrorStatus` the HTTP status.
    #[serde(rename = "isApiErrorMessage")]
    pub(super) is_api_error_message: Option<bool>,
    #[serde(rename = "apiErrorStatus")]
    pub(super) api_error_status: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct RawMessage {
    /// Claude's response id; its prefix names the route that served it. Other
    /// providers put other types here.
    pub(super) id: Option<Value>,
    /// Kept as raw JSON — avoids building a full serde_json::Value DOM tree.
    /// Parsed on-demand in extraction functions via ContentItem.
    #[serde(default)]
    pub(super) content: Box<RawValue>,
    /// pi carries the role inside the envelope: `{type:"message",
    /// message:{role, content}}`. Claude encodes it as the line type and Cursor
    /// puts it at the top level, so this is the third of three placements.
    pub(super) role: Option<String>,
    pub(super) provider: Option<String>,
    #[serde(rename = "modelId", alias = "model")]
    pub(super) model_id: Option<String>,
    #[serde(rename = "thinkingLevel")]
    pub(super) thinking_level: Option<String>,
    #[serde(rename = "stopReason", alias = "stop_reason")]
    pub(super) stop_reason: Option<String>,
    #[serde(rename = "errorMessage")]
    pub(super) error_message: Option<String>,
    #[serde(rename = "errorStatus")]
    pub(super) error_status: Option<i64>,
    #[serde(rename = "errorId")]
    pub(super) error_id: Option<i64>,
    pub(super) timestamp: Option<Value>,
    pub(super) summary: Option<String>,
    pub(super) command: Option<String>,
    pub(super) output: Option<String>,
    #[serde(rename = "toolCallId")]
    pub(super) tool_call_id: Option<String>,
    #[serde(rename = "toolName")]
    pub(super) tool_name: Option<String>,
    #[serde(rename = "isError")]
    pub(super) is_error: Option<bool>,
    /// OMP toolResult structured details (e.g. `todo` phases snapshot).
    pub(super) details: Option<Box<RawValue>>,
    /// Claude assistant lines: the provider's own model/usage accounting.
    /// Kept raw; each model response line with usage becomes one `step.usage` fact.
    pub(super) usage: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
pub(super) struct FileHistorySnapshot {
    pub(super) timestamp: Option<String>,
}

// ---------------------------------------------------------------------------
// Codex-specific types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct CodexGitInfo {
    pub(super) branch: Option<String>,
    pub(super) repository_url: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CodexPayload {
    pub(super) r#type: Option<String>,
    pub(super) role: Option<String>,
    /// For message types: array of content items
    pub(super) content: Option<Vec<CodexContentItem>>,
    /// session_meta: session UUID
    pub(super) id: Option<String>,
    /// session_meta: parent provider session UUID for forked subagents
    pub(super) forked_from_id: Option<String>,
    /// session_meta: Codex source object, including current subagent lineage.
    pub(super) source: Option<Box<RawValue>>,
    /// session_meta: working directory
    pub(super) cwd: Option<String>,
    /// session_meta: git info (branch + remote URL)
    pub(super) git: Option<CodexGitInfo>,
    /// session_meta: CLI version
    pub(super) cli_version: Option<String>,
    /// function_call: tool name
    pub(super) name: Option<String>,
    /// function_call: JSON-encoded arguments (a string); tool_search_call: an
    /// object. A string-only field made every tool_search_call line fail to
    /// parse.
    /// Raw, not an untagged enum: serde cannot buffer a `RawValue` inside one.
    pub(super) arguments: Option<Box<RawValue>>,
    /// web_search_call: provider-reported status. Kept raw, like `action` and
    /// `tools`: other payload types may carry same-named fields of another
    /// shape, and a typed field that fails to match drops the whole line.
    pub(super) status: Option<Box<RawValue>>,
    /// web_search_call: what was searched (`{type, query, queries}`).
    pub(super) action: Option<Box<RawValue>>,
    /// tool_search_output: the tools the search returned.
    pub(super) tools: Option<Box<RawValue>>,
    /// custom_tool_call: arbitrary JSON input (often a plain command string).
    pub(super) input: Option<Box<RawValue>>,
    /// function_call / function_call_output: call correlation ID
    pub(super) call_id: Option<String>,
    /// event_msg: provider reason for lifecycle/control artifacts.
    pub(super) reason: Option<String>,
    /// task_complete: the failure that ended the turn (`{message,
    /// codex_error_info}`), present when the model request failed for good.
    /// Raw: only its presence decides the turn end here.
    pub(super) error: Option<Box<RawValue>>,
    /// event_msg/item_completed: raw item payload (`AgentMessage`, etc.).
    pub(super) item: Option<Box<RawValue>>,
    /// compacted / event_msg: optional compaction notice string (kept raw so
    /// non-string payload.message fields on other event types never fail).
    pub(super) message: Option<Box<RawValue>>,
    /// message (assistant): `commentary` or `final_answer`. Raw, like the other
    /// shared names, so another payload type's field never fails the line.
    pub(super) phase: Option<Box<RawValue>>,
    /// reasoning: `[{type: summary_text, text}]` when the model shared a summary.
    pub(super) summary: Option<Box<RawValue>>,
    /// reasoning: the withheld reasoning, encrypted.
    pub(super) encrypted_content: Option<Box<RawValue>>,
    /// function_call_output: result. Codex emits a plain string for text tool
    /// results, but an array of content items for image-bearing results (e.g.
    /// `view_image` -> [{type: input_image, image_url: data:...}]). Accept both
    /// so image-only results do not fail the whole line's deserialization.
    pub(super) output: Option<CodexFunctionOutput>,
}

/// Codex `function_call_output.output`: either opaque result text or an array of
/// content items. Image content (`image_url`) is intentionally ignored here --
/// inline image bytes are captured by source-line media redaction, not by this
/// struct, so we never pull megabyte base64 into the parse DOM.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum CodexFunctionOutput {
    Text(String),
    Items(Vec<CodexContentItem>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NativeFlavor {
    Pi,
    Omp,
}

#[derive(Deserialize)]
pub(super) struct CodexContentItem {
    pub(super) r#type: Option<String>,
    pub(super) text: Option<String>,
}

// ---------------------------------------------------------------------------
// Antigravity-specific types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub(super) struct AntigravityToolCall {
    pub(super) name: Option<String>,
    pub(super) args: Option<Box<RawValue>>,
}

/// Targeted deserialization of a single content array item.
/// Only the fields we actually use are extracted; everything else is skipped.
#[derive(Deserialize)]
pub(super) struct ContentItem {
    pub(super) r#type: Option<String>,
    /// Text content (for "text" items)
    pub(super) text: Option<String>,
    /// Thinking block text (Claude extended thinking)
    pub(super) thinking: Option<String>,
    /// Cryptographic thinking signature (present even when thinking text is withheld)
    pub(super) signature: Option<String>,
    /// Tool name (for "tool_use" items)
    pub(super) name: Option<String>,
    /// Tool call ID (for "tool_use" items)
    pub(super) id: Option<String>,
    /// Tool input — kept as raw JSON, never parsed into a Value tree.
    pub(super) input: Option<Box<RawValue>>,
    /// Tool use ID (for "tool_result" items)
    pub(super) tool_use_id: Option<String>,
    /// Tool result content — kept as raw JSON, parsed lazily for text extraction.
    #[serde(rename = "content")]
    pub(super) result_content: Option<Box<RawValue>>,
    /// Error flag on tool_result items (true = tool call failed/rejected)
    pub(super) is_error: Option<bool>,
}
