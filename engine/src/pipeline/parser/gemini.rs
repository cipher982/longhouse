//! Gemini and legacy Antigravity full-document JSON session parser.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::value::RawValue;
use uuid::Uuid;

use super::content::{parse_timestamp, sanitize_invalid_surrogate_escapes};
use super::io::{capture_text_source_lines, skipped_record_event};
use super::{carried_clock, observed_clock, ParseResult, ParsedEvent, Role, SessionMetadata};
use crate::pipeline::source::SourceBytes;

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

// ---------------------------------------------------------------------------
// Gemini JSON parser
// ---------------------------------------------------------------------------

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

/// Parse a Gemini session file (full JSON document, not JSONL).
///
/// Gemini stores one session per `.json` file inside
/// `~/.gemini/tmp/<projectHash>/chats/session-<timestamp>-<id>.json`.
/// The file is a single JSON object with a `messages` array — it is
/// rewritten in its entirety on every update (not appended).  We
/// therefore always parse from offset 0 and return `file_size` as
/// `last_good_offset`.  The ingest backend deduplicates events by hash,
/// so re-shipping an unchanged session is harmless.
pub(super) fn parse_gemini_json(source: &dyn SourceBytes, session_id: &str) -> Result<ParseResult> {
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
            // A legacy `logs.json` holds every CLI session of one project, each
            // numbering its messages from 0, so a message is named by its own
            // session. The document's first session keeps the ids it always had.
            let message_session = msg
                .session_id
                .as_deref()
                .filter(|id| Uuid::parse_str(id).is_ok())
                .unwrap_or(&canonical_session_id);
            Uuid::new_v5(
                &Uuid::NAMESPACE_URL,
                format!("gemini:{}:{}", message_session, key).as_bytes(),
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
