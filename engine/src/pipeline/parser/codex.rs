//! Codex rollout JSONL parser, parentage scanner, delegation and provider facts.

use std::io::{BufRead, BufReader};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::value::RawValue;
use serde_json::Value;
use uuid::Uuid;

use super::content::{
    bounded_text, build_checklist_fact_payload, emit_checklist_fact, extract_checklist_from_array,
    parse_timestamp, push_bounded_provider_fact, turn_end_event, EMPTY_TOOL_RESULT_PLACEHOLDER,
    MAX_GOAL_OBJECTIVE_CHARS,
};
use super::io::trim_bytes;
use super::raw::{CodexContentItem, CodexFunctionOutput, CodexPayload, RawLine};
use super::{ParsedEvent, ParsedProviderFact, Role};
use crate::codex_source::{parse_codex_subagent_source, parse_codex_subagent_source_str};
use crate::pipeline::items::{EndReason, ItemFacts, Phase, PhaseSource, Visibility};
use crate::pipeline::source::SourceBytes;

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

#[derive(Debug, Clone)]
pub(super) struct ScannedCodexSessionMeta {
    pub(super) session_id: String,
    pub(super) forked_from_session_id: Option<String>,
    pub(super) is_sidechain: bool,
}

#[derive(Debug, Default)]
#[allow(dead_code)]
pub(super) struct CodexPayloadParentage {
    pub(super) forked_from_session_id: Option<String>,
    pub(super) is_sidechain: bool,
    /// Native spawn metadata stays separate. The session metadata projection
    /// intentionally has only one display-name slot, while the provider fact
    /// carries every field Codex supplied.
    pub(super) subagent_depth: Option<u32>,
    pub(super) subagent_name: Option<String>,
    pub(super) agent_nickname: Option<String>,
    pub(super) agent_role: Option<String>,
    pub(super) agent_path: Option<String>,
}

/// Scan the start of a JSONL file for Codex `session_meta` identity fields.
///
/// This is intentionally bounded to avoid large-file overhead on every parse.
pub(super) fn scan_codex_session_meta(source: &dyn SourceBytes) -> Option<ScannedCodexSessionMeta> {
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

pub(super) fn codex_payload_parentage(payload: &CodexPayload) -> CodexPayloadParentage {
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
// Codex extraction
// ---------------------------------------------------------------------------

/// Codex records one user interrupt twice: a typed `event_msg` with
/// `payload.type = "turn_aborted"` and a model-visible synthetic user message
/// `<turn_aborted>...</turn_aborted>`. Ingested naively the marker would render
/// as if the person typed it. A lifecycle or control artifact is an action
/// (`turn_interrupted`), never a chat message: the marker right after a typed
/// `turn_aborted` is its synthetic twin and is suppressed; a marker with no typed
/// row (sessions ingested before the allowlist) still becomes the action. Only
/// the engine and host parse the marker, clients never do. Never infer an
/// interrupt from assistant prose or generic errors: OpenCode maps
/// `MessageAbortedError`, Claude interrupts count only at the Longhouse control
/// layer, and Antigravity has no structured evidence yet. Actions are projected
/// from existing rows, with no durable actions table.
const CODEX_TURN_ABORTED_PREFIX: &str = "<turn_aborted>";
const CODEX_INTERNAL_CONTEXT_PREFIX: &str = "<codex_internal_context";
pub(super) const CODEX_TURN_INTERRUPTED_TEXT: &str = "User interrupted the turn";
pub(super) const CODEX_TURN_INTERRUPTED_RAW_TYPE: &str = "codex_turn_interrupted";
pub(super) const CODEX_TURN_INTERRUPTED_MARKER_RAW_TYPE: &str = "codex_turn_interrupted_marker";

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
pub(super) struct CodexPending {
    suppress_next_turn_aborted_marker: bool,
}

fn codex_text_is_internal_context(text: &str) -> bool {
    let trimmed = text.trim();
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
    if codex_text_is_agents_instructions(text) {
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
pub(super) struct CodexFactState {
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

pub(super) fn codex_fact_state_for(source: &dyn SourceBytes, offset: u64) -> CodexFactState {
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
pub(super) fn extract_codex_delegation_metadata(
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
    // The descriptor list can be sparse. Match by native thread, never
    // position, and keep the receiver list authoritative for membership.
    let descriptors: std::collections::HashMap<_, _> = item
        .get("receiver_agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|agent| Some((agent.get("thread_id")?.as_str()?, agent)))
        .collect();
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
            let mut labels = metadata.clone();
            if let Some(agent) = descriptors.get(id) {
                for key in ["agent_nickname", "agent_role"] {
                    if let Some(value) = agent
                        .get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        labels.insert(key.to_string(), Value::from(bounded_text(value, 128)));
                    }
                }
            }
            child.insert("metadata".to_string(), Value::Object(labels));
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
/// Command text kept per record. The host shows at most this much of a call's
/// target (`TARGET_CHARS`), and a whole page's records travel in one read.
const MAX_EXECUTED_COMMAND_CHARS: usize = 2_000;

/// Codex's own record of a command it ran, as a `tool.executed` fact. The
/// model's request is JavaScript, often a helper it saved earlier, so the
/// command cannot be read from it; this record holds the exact shell text. It
/// names no tool call: the host joins it to the script that was running when
/// the command started. Written when the command ends.
fn extract_codex_executed_command(
    obj: &RawLine,
    payload: &serde_json::Map<String, Value>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let Some(at) = obj.timestamp.as_deref().and_then(parse_timestamp) else {
        return;
    };
    let Some(item) = payload.get("item").and_then(Value::as_object) else {
        return;
    };
    let Some(started_at_ms) = payload.get("started_at_ms").and_then(Value::as_i64) else {
        return;
    };
    let argv: Vec<&str> = item
        .get("command")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // `[shell, "-lc", text]` ran `text`; any other argv is shown as it is.
    let command = match argv.as_slice() {
        [_, "-lc" | "-c", text] => text.to_string(),
        other => other.join(" "),
    };
    let command = command.trim();
    if command.is_empty() {
        return;
    }
    let mut fact = serde_json::Map::new();
    fact.insert(
        "command".to_string(),
        Value::from(bounded_text(command, MAX_EXECUTED_COMMAND_CHARS)),
    );
    if command.chars().count() > MAX_EXECUTED_COMMAND_CHARS {
        fact.insert("command_truncated".to_string(), Value::from(true));
    }
    fact.insert("started_at_ms".to_string(), Value::from(started_at_ms));
    if let Some(ended) = payload.get("completed_at_ms").and_then(Value::as_i64) {
        fact.insert("completed_at_ms".to_string(), Value::from(ended));
    }
    if let Some(cwd) = item.get("cwd").and_then(Value::as_str) {
        let cwd = cwd.strip_prefix("file://").unwrap_or(cwd);
        fact.insert("cwd".to_string(), Value::from(bounded_text(cwd, 500)));
    }
    for key in ["process_id", "status", "exit_code"] {
        if let Some(value) = item.get(key).filter(|value| !value.is_null()) {
            fact.insert(key.to_string(), value.clone());
        }
    }
    facts.push(ParsedProviderFact {
        kind: "tool.executed".to_string(),
        at,
        source_offset: line_offset,
        payload: Value::Object(fact),
    });
}

/// Codex provider facts. Only the handful of line shapes that carry a signal
/// are parsed as a JSON tree; `response_item` rows, the transcript hot path,
/// never reach this point.
pub(super) fn extract_codex_provider_facts(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    state: &mut std::cell::LazyCell<CodexFactState, impl FnOnce() -> CodexFactState>,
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
                    | "thread_goal_updated"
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
            if item_type == Some("CommandExecution") {
                extract_codex_executed_command(obj, payload, line_offset, facts);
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
        ("event_msg", "thread_goal_updated") => {
            if let Some(goal) = codex_goal_payload(payload) {
                push("session.goal", goal);
            }
        }
        _ => {}
    }
}

/// A Codex `thread_goal_updated` (`/goal`) as a `session.goal` fact. Codex
/// rewrites the whole goal on every change: objective, status (`active`,
/// `paused`, `blocked`, `usageLimited`, `budgetLimited`, `complete`), spend
/// and optional budget. Codex records no event when a goal is cleared.
fn codex_goal_payload(payload: &serde_json::Map<String, serde_json::Value>) -> Option<Value> {
    let goal = payload.get("goal")?.as_object()?;
    let objective = goal
        .get("objective")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    let status = goal
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("active");
    // `usageLimited` -> `usage_limited`, the spelling the other providers use.
    let mut snake = String::with_capacity(status.len() + 4);
    for character in status.chars() {
        if character.is_ascii_uppercase() {
            snake.push('_');
        }
        snake.push(character.to_ascii_lowercase());
    }
    let mut fact = serde_json::Map::new();
    fact.insert("provider".to_string(), Value::from("codex"));
    fact.insert(
        "objective".to_string(),
        Value::from(bounded_text(objective, MAX_GOAL_OBJECTIVE_CHARS)),
    );
    fact.insert("status".to_string(), Value::from(bounded_text(&snake, 32)));
    for (native, canonical) in [
        ("tokensUsed", "tokens_used"),
        ("tokenBudget", "token_budget"),
        ("timeUsedSeconds", "time_used_seconds"),
    ] {
        if let Some(value) = goal.get(native).and_then(Value::as_u64) {
            fact.insert(canonical.to_string(), Value::from(value));
        }
    }
    Some(Value::Object(fact))
}

/// The `step.api_error` a failed Codex turn's `task_complete` carries:
/// `{"error": {"message": "Quota exceeded. ...", "codex_error_info":
/// "usage_limit_exceeded"}}` (Codex 0.174). None for a turn that completed.
fn codex_task_complete_error(
    payload: &serde_json::Map<String, serde_json::Value>,
) -> Option<serde_json::Value> {
    let error = payload.get("error").filter(|error| !error.is_null())?;
    let info_code = error.get("codex_error_info").and_then(|info| {
        info.as_str()
            .map(str::to_string)
            .or_else(|| info.as_object().and_then(|obj| obj.keys().next().cloned()))
    });
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .or_else(|| error.as_str())
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
        .or_else(|| info_code.clone().filter(|c| !c.is_empty()))
        .unwrap_or_else(|| "Codex turn failed".to_string());
    let mut fact = serde_json::Map::new();
    fact.insert(
        "error".to_string(),
        serde_json::Value::from(bounded_text(&message, 500)),
    );
    fact.insert("kind".to_string(), serde_json::Value::from("task_complete"));
    if let Some(code) = info_code.filter(|code| !code.is_empty()) {
        fact.insert("code".to_string(), serde_json::Value::from(code));
    }
    fact.insert("terminal".to_string(), serde_json::Value::from(true));
    Some(serde_json::Value::Object(fact))
}

pub(super) fn extract_codex_event_msg(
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
    if payload_type == "item_completed" {
        if let Some(raw_item) = payload.item.as_deref() {
            let raw = raw_item.get();
            // Async Codex messages (`request_user_input_async`,
            // `send_message_to_user_async`) write only this item_completed
            // AgentMessage and no response_item/message; regular AgentMessage
            // rows already come from response_item.
            if raw.contains("AgentMessage") && raw.contains("async") {
                extract_codex_async_agent_message(
                    raw,
                    session_id,
                    msg_uuid,
                    timestamp,
                    line_offset,
                    raw_line,
                    events,
                );
            }
        }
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

fn extract_codex_async_agent_message(
    raw_item: &str,
    session_id: &str,
    msg_uuid: &str,
    timestamp: DateTime<Utc>,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
) {
    let Ok(item) = serde_json::from_str::<Value>(raw_item) else {
        return;
    };
    if item.get("type").and_then(Value::as_str) != Some("AgentMessage")
        || item.get("delivery").and_then(Value::as_str) != Some("async")
    {
        return;
    }
    let text = item
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| {
                    let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                    if kind == "Text" || kind == "text" {
                        part.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .filter(|s| !s.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if text.trim().is_empty() {
        return;
    }
    let item_facts = match item.get("phase").and_then(Value::as_str) {
        Some("commentary") => ItemFacts::phase(Phase::Commentary, PhaseSource::Native),
        Some("final_answer") => ItemFacts::phase(Phase::Final, PhaseSource::Native),
        _ => ItemFacts::default(),
    };
    events.push(ParsedEvent {
        item: item_facts,
        uuid: format!("{msg_uuid}-async-agent-msg"),
        parent_uuid: None,
        session_id: session_id.to_string(),
        timestamp,
        role: Role::Assistant,
        content_text: Some(text),
        tool_name: None,
        tool_input_json: None,
        tool_output_text: None,
        tool_call_id: None,
        source_offset: line_offset,
        raw_type: "codex_assistant_async".to_string(),
        raw_line: Some(raw_line.to_string()),
    });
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

pub(super) fn extract_codex_events(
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

            let mut role = match role_str {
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
                // Codex's internal context (`<codex_internal_context
                // source="goal">`, the goal continuation it sends before each
                // goal turn) is hidden in Codex's own TUI but is the only
                // record of what that turn was asked to do, so it stays as a
                // system row; the goal itself is the `session.goal` fact.
                if input_texts
                    .iter()
                    .any(|text| codex_text_is_internal_context(text))
                {
                    role = Role::System;
                } else if input_texts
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
            // (Codex `agent_message` is deliberately not rendered: its payload is
            // encrypted and delegation already arrives as `sub_agent_activity`
            // facts.)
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
