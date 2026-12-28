//! Claude Code JSONL parser, subagent sidecar metadata, task notifications, and provider facts.

use std::collections::HashSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::content::{
    bounded_text, build_checklist_fact_payload, emit_checklist_fact, extract_checklist_from_array,
    extract_text_from_raw_content, extract_user_content_from_items, json_chars,
    json_string_or_number, non_empty_trimmed, parse_timestamp, ChecklistItemDraft,
    EMPTY_TOOL_RESULT_PLACEHOLDER, MAX_PROVIDER_FACT_PAYLOAD_CHARS,
};
use super::raw::{ContentItem, RawLine, RawMessage, RawOrigin};
use super::{carried_clock, ParsedEvent, ParsedProviderFact, Role, SessionMetadata};
use crate::pipeline::items::{description_intent, phase_from_stop_reason, ItemFacts, Visibility};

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
pub(super) struct ClaudeParseState {}

#[derive(Debug, Clone, Default)]
pub(super) struct ParsedTaskNotification {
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
    /// Further tasks the same notice is about: Claude's resume notice lists
    /// every task it marked stopped, one `<task-id>` each.
    also_task_ids: Vec<String>,
}

pub(super) fn claude_subagent_id_from_label(label: &str) -> Option<String> {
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

pub(super) fn build_claude_delegation_metadata_fact(
    meta_raw: Option<&str>,
    metadata: &mut SessionMetadata,
    label: &str,
    emit_offset: Option<u64>,
) -> Option<ParsedProviderFact> {
    let sidecar = meta_raw
        .and_then(|raw| serde_json::from_str::<SubagentSidecarMeta>(raw).ok())
        .unwrap_or_default();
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

pub(super) fn claude_verified_task_notification_summary(content: &str) -> Option<String> {
    let trimmed = content.trim();
    let body_and_tail = trimmed.strip_prefix("<task-notification>")?;
    let close = body_and_tail.find("</task-notification>")?;
    Some(claude_task_notification_summary_from_body(
        body_and_tail[..close].trim(),
    ))
}

/// Every `<task-id>` in a notice body, without Claude's internal
/// `__orphan_summary__` scan markers.
fn claude_task_ids(body: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = body;
    while let Some((_, after_open)) = rest.split_once("<task-id>") {
        let Some(end) = after_open.find("</task-id>") else {
            break;
        };
        let id = after_open[..end].trim();
        if !id.is_empty() && !id.starts_with("__orphan_summary") {
            ids.push(bounded_text(id, 255));
        }
        rest = &after_open[end + "</task-id>".len()..];
    }
    ids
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

pub(super) fn parse_claude_task_notifications(content: &str) -> Vec<ParsedTaskNotification> {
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
        let mut task_ids = claude_task_ids(body).into_iter();
        out.push(ParsedTaskNotification {
            task_id: task_ids.next(),
            also_task_ids: task_ids.collect(),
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
pub(super) fn claude_task_notification_dedupe_key(
    notif: &ParsedTaskNotification,
) -> Option<(String, String)> {
    if notif.event.is_some() {
        return None;
    }
    let task_id = non_empty_trimmed(notif.task_id.as_deref())?;
    Some((
        task_id.to_string(),
        notif.status.as_deref().unwrap_or("").trim().to_string(),
    ))
}

pub(super) fn claude_task_notification_content(obj: &RawLine) -> Option<String> {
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

pub(super) fn claude_provider_system_record(obj: &RawLine) -> bool {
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

/// The Longhouse mod's interrupt marker. `$.turn.abort` leaves no row of its
/// own, so the mod appends the one Esc leaves; Claude Code (seen in 2.1.358)
/// records that as a plugin note, not a user row. A note is written when it is
/// made (`heldContent`) and again, under the next prompt, when the model gets
/// it (`content`): only the first is where the turn ended.
pub(super) fn claude_plugin_note_interrupts(attachment: Option<&Value>) -> bool {
    attachment.is_some_and(|note| {
        note.get("type").and_then(Value::as_str) == Some("plugin_note")
            && note.get("plugin").and_then(Value::as_str) == Some("longhouse")
            && note
                .get("heldContent")
                .and_then(Value::as_array)
                .is_some_and(|held| {
                    held.iter()
                        .filter_map(Value::as_str)
                        .any(|text| CLAUDE_INTERRUPT_MARKERS.contains(&text.trim()))
                })
    })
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

/// Bedrock and Vertex mark the ids of the responses they serve; Anthropic's own
/// start `msg_0`. A gateway may mint any other id, which says nothing.
fn claude_response_route(id: &str) -> Option<&'static str> {
    if id.starts_with("msg_bdrk_") {
        Some("bedrock")
    } else if id.starts_with("msg_vrtx_") {
        Some("vertex")
    } else if id.starts_with("msg_0") {
        Some("anthropic")
    } else {
        None
    }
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
        if let Some(route) = message
            .id
            .as_ref()
            .and_then(Value::as_str)
            .and_then(claude_response_route)
        {
            payload.insert("native_provider".to_string(), Value::from(route));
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
    let notifications = parse_claude_task_notifications(notif_raw)
        .into_iter()
        .flat_map(|notif| {
            // One item per task, so each task's end is its own entry.
            let also: Vec<ParsedTaskNotification> = notif
                .also_task_ids
                .iter()
                .map(|task_id| ParsedTaskNotification {
                    task_id: Some(task_id.clone()),
                    status: notif.status.clone(),
                    ..ParsedTaskNotification::default()
                })
                .collect();
            std::iter::once(notif).chain(also)
        });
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

/// Background work a Claude tool result started or stopped, as task facts.
///
/// A Bash command sent to the background (`run_in_background`, a timeout, or
/// the user backgrounding it) returns `backgroundTaskId`, and an async Agent
/// returns `agentId` with `isAsync`. Each is a `delegation.background` start;
/// its `<task-notification>` is the end. `TaskStop` ends a task without a
/// notice, so its result is the end. A turn end's sealed count of the work it
/// left running is folded from these (`background_tasks.pending_at_turn_ends`).
fn emit_claude_background_task_facts(
    result: &Value,
    tool_use_id: Option<&str>,
    at: DateTime<Utc>,
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
) {
    let text = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let start = if let Some(task_id) = text("backgroundTaskId") {
        Some((task_id, "Bash", None))
    } else if result.get("isAsync").and_then(Value::as_bool) == Some(true) {
        text("agentId").map(|agent_id| (agent_id, "Agent", text("description")))
    } else {
        None
    };
    if let Some((task_id, tool_name, summary)) = start {
        let mut payload = serde_json::Map::new();
        payload.insert(
            "task_id".to_string(),
            Value::from(bounded_text(task_id, 255)),
        );
        payload.insert("tool_name".to_string(), Value::from(tool_name));
        if let Some(call_id) = tool_use_id {
            payload.insert(
                "tool_use_id".to_string(),
                Value::from(bounded_text(call_id, 255)),
            );
        }
        if let Some(summary) = summary {
            payload.insert(
                "summary".to_string(),
                Value::from(bounded_text(summary, 255)),
            );
        }
        push_claude_fact(
            facts,
            "delegation.background",
            at,
            line_offset,
            Value::Object(payload),
        );
        return;
    }
    if let (Some(task_id), Some(_)) = (text("task_id"), text("task_type")) {
        push_claude_fact(
            facts,
            "delegation.task_notification",
            at,
            line_offset,
            serde_json::json!({
                "task_id": bounded_text(task_id, 255),
                "status": "stopped",
                "source": "claude_task_stop",
            }),
        );
    }
}

pub(super) fn extract_claude_provider_facts(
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
        ("attachment", _) => claude_plugin_note_interrupts(obj.attachment.as_ref()),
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
        ("attachment", _) => push_claude_fact(
            facts,
            "turn.end",
            at,
            line_offset,
            serde_json::json!({
                "outcome": "interrupted",
                "source": "user_interrupt",
            }),
        ),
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
            if let Some(raw_err) = value.get("error") {
                let err_text = raw_err
                    .as_str()
                    .map(str::to_string)
                    .or_else(|| {
                        raw_err
                            .get("error")
                            .and_then(|inner| inner.get("message"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        raw_err
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .or_else(|| {
                        raw_err
                            .is_object()
                            .then(|| serde_json::to_string(raw_err).ok())
                            .flatten()
                    });
                if let Some(error) = err_text.filter(|s| !s.trim().is_empty()) {
                    payload.insert("error".to_string(), Value::from(bounded_text(&error, 500)));
                }
                if let Some(status) = raw_err
                    .get("status")
                    .or_else(|| raw_err.get("statusCode"))
                    .and_then(Value::as_u64)
                {
                    payload.insert("status_code".to_string(), Value::from(status));
                }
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
                    emit_claude_background_task_facts(
                        &result_val,
                        parent_tool_call_id.as_deref(),
                        at,
                        line_offset,
                        facts,
                    );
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

// ---------------------------------------------------------------------------
// Claude extraction
// ---------------------------------------------------------------------------

pub(super) fn extract_user_events(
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

pub(crate) fn extract_assistant_events(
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
pub(super) const CLAUDE_INTERRUPT_MARKERS: [&str; 2] = [
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
];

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
