//! Cursor agent-transcript JSONL event and injection parser.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use uuid::Uuid;

use super::content::{
    build_checklist_fact_payload, emit_checklist_fact, extract_checklist_from_array,
    EMPTY_TOOL_RESULT_PLACEHOLDER,
};
use super::raw::RawLine;
use super::{ParsedEvent, ParsedProviderFact, Role};
use crate::pipeline::items::{description_intent, ItemFacts, Visibility};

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

/// Envelopes Cursor writes into a `role="user"` record that the human never
/// typed. Each entry is an observed Cursor harness root, not a guess: an
/// unknown `<tag>`-rooted prompt is still a prompt, because people paste XML
/// and quote harness examples.
const CURSOR_INJECTION_TAGS: [(&str, &str); 13] = [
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
    ("<dynamic_tools>", "</dynamic_tools>"),
    ("<mcp_meta_tools>", "</mcp_meta_tools>"),
    ("<image_files>", "</image_files>"),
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
        // Only harness may stand in front of the query: a timestamp, Cursor
        // context blocks, or both (`<timestamp>` then `<system_notification>`
        // when a background task finishes).
        let prefix = trimmed[..start].trim();
        if !prefix.is_empty() && !cursor_is_timestamp(prefix) && !cursor_is_injected_context(prefix)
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

fn cursor_is_timestamp(text: &str) -> bool {
    cursor_leading_element(text)
        .is_some_and(|(name, after)| name == "timestamp" && after.trim().is_empty())
}

/// The element `text` opens with: its tag name and the text after its
/// matching close tag. `text` must start with `<name>` or `<name attr="...">`;
/// the close is the first `</name>` after it.
fn cursor_leading_element(text: &str) -> Option<(&str, &str)> {
    let after_lt = text.strip_prefix('<')?;
    let name_len = after_lt
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .unwrap_or(after_lt.len());
    let name = &after_lt[..name_len];
    if name.is_empty() || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let open_rest = &after_lt[name_len..];
    let open_end = open_rest.find('>')?;
    // `<name>` or `<name attr=...>`; anything else is not an element open.
    if open_end > 0 && !open_rest.starts_with(|c: char| c.is_ascii_whitespace()) {
        return None;
    }
    let body = &open_rest[open_end + 1..];
    let close = format!("</{name}>");
    let close_at = body.find(&close)?;
    Some((name, &body[close_at + close.len()..]))
}

/// Whether `text` is nothing but harness: a run of closed `<tag>...</tag>`
/// elements with only whitespace between them, at least one of them a
/// `CURSOR_INJECTION_TAGS` root. Elements may span any number of lines;
/// Cursor writes `<system_reminder>` with its tags on their own lines, and
/// its context preamble carries roots this list does not name (`git_status`,
/// `agent_skills`, `mcp_server_catalog`) beside ones it does. Text before,
/// between or after the elements, or an element that never closes, makes it
/// a prompt.
fn cursor_is_injected_context(text: &str) -> bool {
    let mut rest = text.trim();
    let mut harness = false;
    while !rest.is_empty() {
        let Some((name, after)) = cursor_leading_element(rest) else {
            return false;
        };
        harness |= CURSOR_INJECTION_TAGS
            .iter()
            .any(|(open, _)| open.len() == name.len() + 2 && &open[1..open.len() - 1] == name);
        rest = after.trim_start();
    }
    harness
}

pub(crate) fn cursor_user_text(text: &str) -> (String, Role) {
    if let Some(body) = cursor_user_query_text(text) {
        return (body, Role::User);
    }
    if cursor_is_injected_context(text) {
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

pub(super) fn extract_cursor_events(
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
