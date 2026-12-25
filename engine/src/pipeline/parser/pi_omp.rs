//! Pi and OMP native JSONL transcript parser and provider fact extractors.

use std::io::{BufRead, BufReader};

use chrono::{DateTime, Utc};
use serde_json::value::RawValue;
use serde_json::{json, Value};

use super::content::{
    bounded_text, build_checklist_fact_payload, emit_checklist_fact, json_string_or_number,
    parse_timestamp, push_bounded_provider_fact, turn_end_event, ChecklistItemDraft,
    EMPTY_TOOL_RESULT_PLACEHOLDER, MAX_GOAL_OBJECTIVE_CHARS,
};
use super::raw::{NativeFlavor, RawLine, RawMessage};
use super::{carried_clock, observed_clock, ParsedEvent, ParsedProviderFact, Role};
use crate::pipeline::items::{phase_from_stop_reason, EndReason, ItemFacts, Visibility};
use crate::pipeline::source::SourceBytes;

#[derive(Debug, Clone)]
pub(super) struct ScannedPiSessionHeader {
    pub(super) session_id: String,
    pub(super) cwd: Option<String>,
    pub(super) timestamp: Option<String>,
    pub(super) parent_session: Option<String>,
    pub(super) task_child: bool,
}

/// Recover Pi's canonical session identity and header metadata when an
/// incremental batch starts after the header. The header is authoritative;
/// filenames are only a fallback for malformed or non-Pi JSONL.
pub(super) fn scan_pi_session_header(source: &dyn SourceBytes) -> Option<ScannedPiSessionHeader> {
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
            task_child: false,
        });
    }
    None
}

pub(super) fn scan_omp_session_header(
    source: &dyn SourceBytes,
) -> anyhow::Result<ScannedPiSessionHeader> {
    let header = source.omp_header()?;
    Ok(ScannedPiSessionHeader {
        session_id: header.native_id,
        cwd: Some(header.cwd),
        timestamp: header.timestamp,
        parent_session: header.parent_session,
        task_child: header.task_child,
    })
}

/// OMP 19.8.6 writes the exact parent call id in the child's session_init.
/// The header is also scanned on incremental reads, so this works across an
/// envelope boundary. A job handle or a fork alone never names a task call.
pub(super) fn apply_omp_task_init(
    result: &mut super::ParseResult,
    header: &ScannedPiSessionHeader,
) {
    let Some(parent) = header.parent_session.as_ref().filter(|_| header.task_child) else {
        return;
    };
    let Some(init) = result
        .events
        .iter()
        .find(|e| e.raw_type == "omp_session_init")
    else {
        return;
    };
    let Some(row) = init
        .raw_line
        .as_deref()
        .and_then(|line| serde_json::from_str::<Value>(line).ok())
    else {
        return;
    };
    let field = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let Some(call_id) = field("parentToolCallId").filter(|id| id.len() <= 256) else {
        return;
    };
    result.metadata.subagent_tool_use_id = Some(call_id.to_string());
    let mut metadata =
        json!({"source":"session_init/parentToolCallId","parent_tool_call_id":call_id});
    for (source, target, max) in [
        ("task", "description", 255),
        ("agent", "agent_type", 64),
        ("resolvedModel", "model", 128),
    ] {
        if let Some(value) = field(source) {
            metadata[target] = Value::from(bounded_text(value, max));
        }
    }
    push_bounded_provider_fact(
        &mut result.provider_facts,
        "delegation.metadata",
        init.timestamp,
        init.source_offset,
        json!({"provider_session_id": header.session_id, "parent_provider_session_id":parent, "metadata":metadata}),
    );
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

pub(super) fn is_omp_line(obj: &RawLine) -> bool {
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

pub(super) fn is_native_line(obj: &RawLine, native_flavor: Option<NativeFlavor>) -> bool {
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
pub(super) fn strip_omp_image_file_tags(text: &str) -> String {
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

pub(super) fn extract_pi_events(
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

fn pi_end_reason(stop_reason: Option<&str>) -> Option<EndReason> {
    match stop_reason? {
        "stop" => Some(EndReason::Completed),
        "aborted" => Some(EndReason::Aborted),
        "error" => Some(EndReason::Error),
        "length" => Some(EndReason::Length),
        _ => None,
    }
}

/// The `aborted` message OMP writes when it starts again, also after turns that
/// finished fine: it says how the last process went, not how a turn ended.
const OMP_RESTART_NOTE: &str = "Previous OMP process exited";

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
    let Some(reason) = pi_end_reason(stop_reason) else {
        return;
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

pub(super) fn extract_omp_events(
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

pub(super) fn push_omp_malformed_event(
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

pub(super) fn extract_pi_provider_facts(
    obj: &RawLine,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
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
                ] {
                    if let Some(count) = usage.get(native).and_then(Value::as_u64) {
                        payload.insert(canonical.to_string(), json!(count));
                    }
                }
                if let Some(thinking) = usage
                    .get("reasoning")
                    .or_else(|| usage.get("reasoningTokens"))
                    .and_then(Value::as_u64)
                {
                    payload.insert("thinking_tokens".to_string(), json!(thinking));
                }
                let summed_context: u64 = ["input", "cacheRead", "cacheWrite"]
                    .iter()
                    .filter_map(|key| usage.get(*key).and_then(Value::as_u64))
                    .sum();
                let context_tokens = if summed_context > 0 {
                    summed_context
                } else {
                    usage
                        .get("contextTokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0)
                };
                payload.insert("context_tokens".to_string(), json!(context_tokens));
                if let Some(model) = message.model_id.as_deref() {
                    payload.insert("model".to_string(), json!(model));
                }
                if let Some(provider) = message
                    .provider
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    payload.insert("native_provider".to_string(), json!(provider));
                }
                if let Some(effort) = message
                    .thinking_level
                    .as_deref()
                    .or(obj.thinking_level.as_deref())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    payload.insert("effort".to_string(), json!(effort));
                }
                if message.stop_reason.as_deref() == Some("error") {
                    payload.insert("is_error".to_string(), json!(true));
                }
                push("step.usage", Value::Object(payload));
            }
            let restart_note = message
                .error_message
                .as_deref()
                .is_some_and(|text| text.starts_with(OMP_RESTART_NOTE));
            if message.role.as_deref() == Some("assistant") && !restart_note {
                if let Some(payload) = pi_end_reason(message.stop_reason.as_deref())
                    .and_then(|reason| reason.turn_end_payload("pi_stop_reason"))
                {
                    push("turn.end", payload);
                }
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
                let mut err_payload = serde_json::Map::new();
                err_payload.insert(
                    "error".to_string(),
                    json!(bounded_text(
                        message
                            .error_message
                            .as_deref()
                            .unwrap_or("Provider request failed"),
                        500
                    )),
                );
                err_payload.insert("stop_reason".to_string(), json!(message.stop_reason));
                err_payload.insert("terminal".to_string(), json!(true));
                if let Some(status) = message.error_status {
                    err_payload.insert("status_code".to_string(), json!(status));
                }
                if let Some(err_id) = message.error_id {
                    err_payload.insert("error_id".to_string(), json!(err_id));
                    // OMP's Cursor adapter tags account usage-limit refusals
                    // with errorId 659456 (`O.UsageLimit`) even when the raw
                    // gRPC message only says `Cursor RESOURCE_EXHAUSTED`.
                    if err_id == 659_456 {
                        err_payload.insert("failure_class".to_string(), json!("quota"));
                    }
                }
                push("step.api_error", Value::Object(err_payload));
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

pub(super) fn extract_omp_provider_facts(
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

#[cfg(test)]
mod failure_truth_tests {
    use super::super::parse_session_file_with_provider;
    use std::io::Write;

    #[test]
    fn omp_cursor_usage_limit_extracts_context_tokens_error_status_and_quota_class() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"type":"session","id":"omp-sess-1","cwd":"/tmp/project","timestamp":"2026-12-17T18:53:38.491Z"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"message","id":"m1","timestamp":"2026-12-17T22:18:34.233Z","message":{{"role":"assistant","provider":"cursor","model":"gemini-4-neon","stopReason":"error","errorStatus":429,"errorId":659456,"errorMessage":"Cursor RESOURCE_EXHAUSTED: Unable to reach the model provider","usage":{{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"contextTokens":105538}},"content":[{{"type":"thinking","thinking":"Investigating"}},{{"type":"toolCall","id":"c1","name":"read","arguments":{{"path":"a.txt"}}}}]}}}}"#
        )
        .unwrap();
        let parsed = parse_session_file_with_provider(f.path(), 0, Some("omp")).unwrap();
        let api_err = parsed
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "step.api_error")
            .expect("step.api_error fact");
        assert_eq!(api_err.payload["status_code"], 429);
        assert_eq!(api_err.payload["error_id"], 659456);
        assert_eq!(api_err.payload["failure_class"], "quota");
        assert_eq!(api_err.payload["terminal"], true);
        assert_eq!(api_err.payload["provider"], "omp");

        let usage = parsed
            .provider_facts
            .iter()
            .find(|fact| fact.kind == "step.usage")
            .expect("step.usage fact");
        assert_eq!(usage.payload["context_tokens"], 105538);
        assert_eq!(usage.payload["is_error"], true);
    }
}
