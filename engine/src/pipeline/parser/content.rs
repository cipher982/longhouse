//! Shared content extraction, checklist fact builders, timestamp parsing, and text helpers.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::raw::ContentItem;
use super::{ParsedEvent, ParsedProviderFact, Role};
use crate::pipeline::items::{EndReason, ItemFacts};

pub(super) const EMPTY_TOOL_RESULT_PLACEHOLDER: &str = "[empty tool result]";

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

pub(super) fn sanitize_invalid_surrogate_escapes(input: &str) -> Option<String> {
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

pub(super) fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

pub(super) const MAX_PROVIDER_FACT_PAYLOAD_CHARS: usize = 8_192;

/// Add one source fact without allowing a replay or a provider record that
/// repeats a discriminator to mint duplicate `(source_position, kind)` rows.
/// Provider facts are evidence, so oversized optional prose is omitted by the
/// caller rather than silently changing native identifiers.
pub(super) fn json_chars(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|encoded| encoded.chars().count())
        .unwrap_or(usize::MAX / 2)
}

pub(super) fn push_bounded_provider_fact(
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
pub(super) const MAX_GOAL_OBJECTIVE_CHARS: usize = 4000;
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

pub(super) fn json_string_or_number(value: &Value) -> Option<String> {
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

pub(super) fn emit_checklist_fact(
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

/// A row that ends a turn and says why.
#[allow(clippy::too_many_arguments)]
pub(super) fn turn_end_event(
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

// ---------------------------------------------------------------------------
// Content extraction helpers
// ---------------------------------------------------------------------------

pub(super) fn extract_user_content_from_items(items: &[ContentItem]) -> Option<String> {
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
pub(super) fn extract_text_from_raw_content(raw_json: &str) -> Option<String> {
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

pub(super) fn parse_timestamp(ts: &str) -> Option<DateTime<Utc>> {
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
