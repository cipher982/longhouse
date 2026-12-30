//! Antigravity JSONL transcript parser, pending-call seeder, media and swarm facts.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use super::content::{
    bounded_text, build_checklist_fact_payload, emit_checklist_fact, extract_checklist_from_array,
    parse_timestamp, push_bounded_provider_fact, turn_end_event, MAX_GOAL_OBJECTIVE_CHARS,
};
use super::io::trim_bytes;
use super::raw::RawLine;
use super::{
    carried_clock, observed_clock, ParseResult, ParsedEvent, ParsedMediaObject, ParsedProviderFact,
    Role,
};
use crate::pipeline::items::{
    CommandFacts, EndReason, GoalEnd, ItemFacts, Phase, PhaseSource, ToolOutcome, Visibility,
};
use crate::pipeline::source::{SourceBytes, Witness};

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
pub(super) fn apply_antigravity_child(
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

/// Seed the antigravity pending-call queue at an incremental resume `offset`.
///
/// Antigravity tool results inherit their call id from the planner that proposed
/// them, and a planner's results land one record at a time while the session is
/// live, so a flush boundary can fall after any of them. Walk back from `offset`
/// to the last `PLANNER_RESPONSE` that carried tool calls and replay the records
/// from there to `offset` through the same extractor the forward parse uses. The
/// queue then holds exactly the calls whose results have not appeared, and
/// `next_result_step` sits after the last result seen. The records before that
/// planner give the highest step, the step clock and the records already
/// handled (`AntigravityPending::seen`), so a step written twice is recognised
/// as the forward parse recognises it. Scan windows double from
/// 256 KiB up to `SEED_MAX_WINDOW_BYTES` (results can be tens of KiB each); a
/// planner beyond that, or any read or parse failure, yields an empty queue
/// (fail closed). Non-antigravity files cost one 256 KiB read at most.
pub(super) fn seed_antigravity_pending(
    source: &dyn SourceBytes,
    offset: u64,
) -> AntigravityPending {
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
        // Each record with the byte offset of its line, which a reused
        // step's ids carry.
        let mut records: Vec<RawLine> = Vec::new();
        let mut offsets: Vec<u64> = Vec::new();
        let mut line_offset = offset - complete.len() as u64;
        for raw in complete.split(|&b| b == b'\n') {
            let at = line_offset;
            line_offset += raw.len() as u64 + 1;
            let line = trim_bytes(raw);
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<RawLine>(line) {
                Ok(obj) => {
                    records.push(obj);
                    offsets.push(at);
                }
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
            // The step clock, the highest step and the records handled only
            // have to reach back past the steps near `offset`; the window
            // covers them many times over.
            let mut pending = antigravity_window_state(&records[..planner]);
            let (mut events, mut facts) = (Vec::new(), Vec::new());
            for (obj, &at) in records[planner..].iter().zip(&offsets[planner..]) {
                if !is_antigravity_line(obj) {
                    return AntigravityPending::default();
                }
                extract_antigravity_events(obj, "", at, "", &mut events, &mut facts, &mut pending);
                events.clear();
                facts.clear();
            }
            return pending;
        }
        if start == 0 || window_size >= SEED_MAX_WINDOW_BYTES {
            return antigravity_window_state(&records);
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

/// Images an Antigravity line names by local file URI (`media: [{mime_type, uri}]`).
///
/// The bytes come from the witness: this machine's disk at ship time, the
/// shipped copy on a host. A file that cannot be read (deleted, outside the
/// conversation directory, not an image) becomes a one-line note on the tool
/// result instead, so the timeline says an image was there. The raw line is
/// left as written; its URI plus the witness's digest is what ties the two.
pub(super) fn antigravity_line_media(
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

/// The placeholder for a user record that holds images and no words, one line
/// an image, spelled as Pi and OMP rows spell it: receipt matching and every
/// client already read it as "no words".
fn antigravity_image_placeholders(raw_line: &str) -> Option<String> {
    let line = serde_json::from_str::<Value>(raw_line).ok()?;
    let placeholders: Vec<String> = line
        .get("media")?
        .as_array()?
        .iter()
        .map(|entry| {
            let mime = entry
                .get("mime_type")
                .and_then(Value::as_str)
                .filter(|mime| !mime.trim().is_empty())
                .unwrap_or("image");
            format!("[image attached: {mime}]")
        })
        .collect();
    (!placeholders.is_empty()).then(|| placeholders.join("\n"))
}

pub(super) fn is_antigravity_line(obj: &RawLine) -> bool {
    obj.step_index.is_some() && obj.source.is_some() && obj.created_at.is_some()
}

fn antigravity_timestamp(obj: &RawLine) -> DateTime<Utc> {
    obj.created_at
        .as_deref()
        .or(obj.timestamp.as_deref())
        .and_then(parse_timestamp)
        .map_or_else(carried_clock, observed_clock)
}

/// A row's id: the record's step index, or, for a step whose index the
/// provider already used for another record of this file, the step index and
/// the record's byte offset (`AntigravityStep::Reused`).
fn antigravity_uuid(
    obj: &RawLine,
    line_offset: u64,
    step: AntigravityStep,
    suffix: &str,
) -> String {
    match (obj.step_index, step) {
        (Some(index), AntigravityStep::New) => format!("antigravity-step-{index}-{suffix}"),
        (Some(index), AntigravityStep::Reused) => {
            format!("antigravity-step-{index}-at-{line_offset}-{suffix}")
        }
        (None, _) => format!("antigravity-offset-{line_offset}-{suffix}"),
    }
}

/// The slash command Antigravity says it ran for a user row, if any.
///
/// When agy recognizes a prompt-carrying command it lists it beside the text,
/// in `<ADDITIONAL_METADATA>`: `/goal is a [Slash Command]:` followed by its
/// description. Built-in commands like `/compact` appear in `<USER_REQUEST>`
/// without that block, so a missing block proves nothing and returns `None`.
pub(super) fn antigravity_user_command(content: &str, text: &str) -> Option<CommandFacts> {
    let end_request = content.rfind("</USER_REQUEST>")?;
    let trailer = &content[end_request..];
    let meta_open = trailer.find("<ADDITIONAL_METADATA>")? + "<ADDITIONAL_METADATA>".len();
    let metadata = &trailer[meta_open..];
    let metadata = &metadata[..metadata.find("</ADDITIONAL_METADATA>")?];
    let preferred = longhouse_core::slash_input::command(text).map(|parsed| parsed.name);
    let mut lines = metadata.lines().map(str::trim);
    let mut matched_name: Option<String> = None;
    for line in lines.by_ref() {
        let Some(rest) = line.strip_prefix('/') else {
            continue;
        };
        let Some(name) = rest.strip_suffix(" is a [Slash Command]:") else {
            continue;
        };
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == ':')
        {
            continue;
        }
        if preferred.as_deref().is_none_or(|wanted| wanted == name) {
            matched_name = Some(name.to_string());
            break;
        }
    }
    let typed = matched_name?;
    let mut description = Vec::new();
    for line in lines {
        if line.is_empty() || line.contains(" is a [") {
            break;
        }
        description.push(line);
    }
    let description = strip_angle_tags(&description.join(" "));
    let description = description.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(CommandFacts {
        name: typed,
        description: (!description.is_empty()).then(|| bounded_text(&description, 500)),
        recognized: true,
    })
}

fn antigravity_goal_objective<'a>(text: &'a str, command_name: &str) -> &'a str {
    let mut body = text.trim();
    if let (Some(open), Some(close)) = (
        body.find("<longhouse_user_message>"),
        body.rfind("</longhouse_user_message>"),
    ) {
        let inner_start = open + "<longhouse_user_message>".len();
        if inner_start <= close {
            body = body[inner_start..close].trim();
        }
    }
    let token = format!("/{command_name}");
    if let Some(rest) = body.strip_prefix(&token) {
        if rest.is_empty() || rest.starts_with(char::is_whitespace) {
            body = rest.trim();
        }
    }
    if let Some(rest) = body.strip_suffix(&token) {
        body = rest.trim();
    }
    body
}

/// `<SKILL>text</SKILL>` -> `text`: agy wraps some descriptions in a tag.
fn strip_angle_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        let tag = &rest[open + 1..open + close];
        out.push_str(&rest[..open]);
        if !tag
            .trim_start_matches('/')
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
            || tag.is_empty()
        {
            out.push_str(&rest[open..=open + close]);
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out
}

/// A reply that ends an Antigravity `/goal`: the model writes
/// `<!-- GOAL_COMPLETE -->` (or `<!-- GOAL_CANCELLED -->`) on a line of its
/// own. The marker quoted inside other text (a plan that explains it) is not
/// an end.
pub(super) fn antigravity_goal_end(text: &str) -> Option<GoalEnd> {
    text.lines().find_map(|line| match line.trim() {
        "<!-- GOAL_COMPLETE -->" => Some(GoalEnd::Complete),
        "<!-- GOAL_CANCELLED -->" => Some(GoalEnd::Cancelled),
        _ => None,
    })
}

/// The user's words. Empty when the provider's wrapper holds none, as for a
/// send of images alone.
pub(super) fn antigravity_user_text(content: &str) -> String {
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
            return body.trim().to_string();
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

/// Antigravity writes no turn-end record; its planner step says where the
/// main loop stopped. agy calls the model until a response calls no tool, so a
/// finished (`DONE`) planner with an answer and no tool calls is where the
/// loop stopped, and a planner the user or Longhouse stopped is written
/// `CANCELED`. An empty `DONE` planner is a model output error agy retries,
/// not an end.
///
/// A stopped loop is not a finished session. While a command it backgrounded
/// (`task-N`) or a worker is still running, agy keeps the turn open and a
/// message (the task's notice, a timer, a worker) wakes the model again, as
/// Claude's background agents do. Across 465 real transcripts
/// (2026-12-10) about 2,800 of 3,950 answer-only planners were followed by
/// such a wake, not by new input. So this marks the loop stopping; what kept
/// running is a separate fact the server reads from the task starts and
/// notices at the same position (`turn_ends_by_event`), and the footer says
/// it ("2 commands kept running"). A turn that runs out of model retries, or
/// that a Helm interrupt stops after its tool call, writes nothing that ends
/// it, and the notices of tasks a cancel stopped are written only when the
/// next input arrives.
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

/// "server restart" / "user force cancellation" from the all-tasks-stopped notice.
fn antigravity_all_tasks_stopped_reason(text: &str) -> Option<&str> {
    let marker = "have been stopped due to ";
    let at = text.find(marker)? + marker.len();
    let rest = &text[at..];
    let end = rest.find('.').unwrap_or(rest.len());
    let reason = rest[..end].trim();
    (!reason.is_empty()).then_some(reason)
}

/// Where one record leaves the model's loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StepEnd {
    /// A tool runs or its result is in: the model is next.
    Goes,
    /// The model answered, or says what it waits for.
    Stopped,
    /// An error or an empty step. More follows: agy goes on, or a task's notice
    /// wakes it (all 17 in 1,390 real transcripts).
    Failed,
    Cancelled,
}

/// `None` when the line is not a whole record.
pub(crate) fn antigravity_step_end(line: &[u8]) -> Option<StepEnd> {
    let record: RawLine = serde_json::from_slice(line).ok()?;
    let is_planner = record.r#type.as_deref() == Some("PLANNER_RESPONSE");
    if !is_planner
        || record
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        return Some(StepEnd::Goes);
    }
    Some(match antigravity_turn_end(&record) {
        Some(EndReason::Interrupted) => StepEnd::Cancelled,
        Some(_) => StepEnd::Stopped,
        None => StepEnd::Failed,
    })
}

/// The background tasks a transcript started and has not recorded the end of.
///
/// Reads the same records the task facts come from, without building events: a
/// live worker's transcript is re-read every few seconds. A line that names no
/// task is skipped before it is parsed.
pub(crate) fn antigravity_open_tasks(transcript: &[u8]) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for line in transcript.split(|byte| *byte == b'\n') {
        let line = String::from_utf8_lossy(line);
        if !line.contains("/task-") && !line.contains("background tasks have been stopped") {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let field = |name: &str| record.get(name).and_then(Value::as_str).unwrap_or("");
        let (kind, text) = (field("type"), field("content").trim());
        // The model's own words about a task are not the runtime's.
        if kind == "PLANNER_RESPONSE" {
            continue;
        }
        if field("source").starts_with("SYSTEM") {
            if antigravity_all_tasks_stopped(text) {
                open.clear();
            } else if let Some(notice) = antigravity_task_notice(text) {
                open.retain(|task| *task != notice.task_id);
            }
        } else if field("status") == "RUNNING" {
            if let Some(task) = antigravity_background_task_id(text) {
                open.retain(|other| *other != task);
                open.push(task);
            }
        } else {
            // A poll or a refused kill can be the only record that one ended.
            open.retain(|task| {
                !antigravity_names_task(text, task)
                    || antigravity_reported_task_status(text, task).is_none()
            });
        }
    }
    open
}

/// The provider's own timestamp inside a `[Message] timestamp=...` envelope.
fn antigravity_notice_timestamp(text: &str) -> Option<&str> {
    let marker = "timestamp=";
    let at = text.find(marker)? + marker.len();
    let token = text[at..].split_whitespace().next()?;
    (!token.is_empty()).then_some(token)
}

/// Whether `text` names this task's handle, and not one its number starts.
fn antigravity_names_task(text: &str, task_id: &str) -> bool {
    let handle = format!("/{task_id}");
    text.match_indices(&handle)
        .any(|(at, _)| !text[at + handle.len()..].starts_with(|next: char| next.is_ascii_digit()))
}

/// How a `manage_task` result about `task_id` says it ended, or `None` while it
/// still runs.
fn antigravity_reported_task_status(text: &str, task_id: &str) -> Option<&'static str> {
    let reported = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Status: "))
        .or_else(|| {
            let marker = "task is not running (status: ";
            let at = text.find(marker)? + marker.len();
            text[at..].split(')').next()
        })
        .map(str::trim);
    match reported {
        Some("DONE" | "CLEARED") => Some("completed"),
        Some("CANCELLED" | "CANCELED") => Some("cancelled"),
        _ if text.trim_end().ends_with("cancelled.") && text.contains(&format!("/{task_id}\"")) => {
            Some("cancelled")
        }
        _ => None,
    }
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
    let Some(status) = antigravity_reported_task_status(text, task_id) else {
        return;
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
pub(super) struct AntigravityPending {
    /// Calls emitted by the most recent planner, in order, not yet consumed.
    calls: VecDeque<PendingAntigravityCall>,

    /// The step_index the next result is expected at.
    next_result_step: Option<u64>,

    /// The highest step_index handled. A record at or below it reuses an
    /// index; see `extract_antigravity_events`.
    max_step: Option<u64>,

    /// The time given to the newest record handled; see
    /// `extract_antigravity_events`.
    step_clock: Option<DateTime<Utc>>,

    /// Fingerprints (`antigravity_fingerprint`) of the records handled, so a
    /// record written twice is read once.
    seen: HashSet<u64>,
}

/// Whether a record took a fresh step index or one the provider already gave
/// another record of the same file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum AntigravityStep {
    New,
    Reused,
}

/// What identifies one Antigravity record: a copy the provider writes again
/// repeats every field, while two records under one reused step index differ
/// at least in their time or content.
fn antigravity_fingerprint(obj: &RawLine) -> u64 {
    let mut hasher = DefaultHasher::new();
    obj.step_index.hash(&mut hasher);
    obj.r#type.hash(&mut hasher);
    obj.source.hash(&mut hasher);
    obj.created_at.hash(&mut hasher);
    for value in [&obj.status, &obj.content, &obj.thinking, &obj.error] {
        value.as_ref().map(Value::to_string).hash(&mut hasher);
    }
    for call in obj.tool_calls.iter().flatten() {
        call.name.hash(&mut hasher);
        call.args.as_ref().map(|args| args.get()).hash(&mut hasher);
    }
    hasher.finish()
}

/// The state a forward parse holds after `records`, short of the call queue:
/// the highest step, the step clock and the records handled.
fn antigravity_window_state(records: &[RawLine]) -> AntigravityPending {
    let mut pending = AntigravityPending::default();
    for obj in records.iter().filter(|obj| is_antigravity_line(obj)) {
        pending.max_step = pending.max_step.max(obj.step_index);
        let at = obj
            .created_at
            .as_deref()
            .or(obj.timestamp.as_deref())
            .and_then(parse_timestamp);
        pending.step_clock = pending.step_clock.max(at);
        pending.seen.insert(antigravity_fingerprint(obj));
    }
    pending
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
pub(super) fn extract_antigravity_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    pending: &mut AntigravityPending,
) {
    let (max_step, step_clock) = (pending.max_step, pending.step_clock);
    // Antigravity gives most records a fresh step index, and three kinds of
    // record repeat one (every transcript on two machines surveyed 2026-12-11,
    // 827 files):
    //
    // - A copy: a background-task handle written again, right after itself or
    //   thousands of steps later, every field the same. It is the same record
    //   and is read once when this parse has seen the first writing. A parse
    //   resumed past the first writing (only the far copies) cannot tell it
    //   from a real record and serves it under its offset id: a repeated row,
    //   never a lost one. Its stamp does not tell them apart either: a second
    //   run's handle can be stamped before the record written ahead of it
    //   (c59e6d3d step 8921).
    // - A step from a second run of the conversation. After an Antigravity
    //   server restart one conversation ran twice at once, each run numbering
    //   its steps from where the conversation stood, and both appended to the
    //   one transcript (c59e6d3d and its worker 8d2ac4b8, 2026-12-07: 117
    //   records, every one a different command, result or reply). Both are
    //   real rows. The later in the file takes an id from its byte offset,
    //   which no page or resume point changes.
    // - A step at an index below the highest that nothing used before: read as
    //   the second kind, harmlessly, since an offset id is unique too.
    let print = antigravity_fingerprint(obj);
    let reused = matches!(
        (obj.step_index, max_step),
        (Some(step), Some(max)) if step <= max
    );
    if reused && pending.seen.contains(&print) {
        return;
    }
    let mut seen = std::mem::take(&mut pending.seen);
    seen.insert(print);
    let step = if reused {
        AntigravityStep::Reused
    } else {
        AntigravityStep::New
    };
    // The timeline orders rows by time, and step_index is the provider's own
    // order. The two disagree for a message the user sends mid-turn:
    // Antigravity stamps it when it is sent but appends it at the next step,
    // after the steps that were still running, which carry later times. So a
    // step takes the newest time of the steps before it when its own is
    // earlier, and rows sort in step order. No step's time moves earlier.
    let own_time = antigravity_timestamp(obj);
    let timestamp = step_clock.map_or(own_time, |clock| own_time.max(clock));
    let first_new = events.len();
    extract_antigravity_record(
        obj,
        session_id,
        line_offset,
        step,
        raw_line,
        timestamp,
        events,
        facts,
        pending,
    );
    // The row shows the time the provider stamped on it, never a carried one.
    let stamped = obj
        .created_at
        .as_deref()
        .or(obj.timestamp.as_deref())
        .and_then(parse_timestamp);
    if let Some(stamped) = stamped.filter(|stamped| *stamped < timestamp) {
        let shown = stamped.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        for event in &mut events[first_new..] {
            event.item.provider_time = Some(shown.clone());
        }
    }
    pending.max_step = obj.step_index.max(max_step);
    pending.step_clock = Some(timestamp);
    pending.seen = seen;
}

#[allow(clippy::too_many_arguments)]
fn extract_antigravity_record(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    step: AntigravityStep,
    raw_line: &str,
    timestamp: DateTime<Utc>,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    pending: &mut AntigravityPending,
) {
    let event_type = obj.r#type.as_deref().unwrap_or("");
    let source = obj.source.as_deref().unwrap_or("");
    let mut emitted_raw_line = false;

    if event_type == "USER_INPUT" {
        // Interleaving non-result record: a pending call had no adjacent result.
        *pending = AntigravityPending::default();
        if let Some(content) = obj.content.as_ref().and_then(Value::as_str) {
            let mut text = antigravity_user_text(content);
            if text.is_empty() {
                // Never the raw wrapper beside an image: it shows the provider's
                // metadata as the user's words, and it matches no Longhouse
                // receipt, so the send would stay on screen a second time.
                text = antigravity_image_placeholders(raw_line)
                    .unwrap_or_else(|| content.trim().to_string());
            }
            if !text.is_empty() {
                let command = antigravity_user_command(content, &text);
                if let Some(command) = command
                    .as_ref()
                    .filter(|command| command.recognized && command.name == "goal")
                {
                    let objective = antigravity_goal_objective(&text, &command.name);
                    if !objective.is_empty() {
                        push_bounded_provider_fact(
                            facts,
                            "session.goal",
                            timestamp,
                            line_offset,
                            json!({
                                "provider": "antigravity",
                                "objective": bounded_text(objective, MAX_GOAL_OBJECTIVE_CHARS),
                                "status": "active",
                            }),
                        );
                    }
                }
                events.push(ParsedEvent {
                    item: ItemFacts {
                        command,
                        ..Default::default()
                    },
                    uuid: antigravity_uuid(obj, line_offset, step, "user"),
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
    // A checkpoint not marked DONE is no compaction, as `compaction.rs` reads
    // it (none has been seen: every one on david010 was DONE, 2026-12-11).
    if event_type == "CHECKPOINT"
        && source == "SYSTEM"
        && !antigravity_status(obj).is_some_and(|status| status != "DONE")
    {
        // The summary the conversation resumes from after a compaction. Its
        // token counts are the summarising call's: the input it read and the
        // summary it wrote. So `pre_tokens` is the true size of the conversation
        // only if the summariser read all of it.
        let count = |value: &Option<Value>| value.as_ref().and_then(Value::as_u64);
        let pre = count(&obj.input_tokens)
            .map(|input| input + count(&obj.cache_read_tokens).unwrap_or(0));
        let summary = count(&obj.output_tokens);
        if pre.is_some() {
            let mut payload = serde_json::Map::new();
            if let Some(pre) = pre {
                payload.insert("pre_tokens".to_string(), json!(pre));
            }
            if let Some(summary) = summary {
                payload.insert("summary_tokens".to_string(), json!(summary));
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
                uuid: antigravity_uuid(obj, line_offset, step, "thinking"),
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
            let mut item = if event_type == "PLANNER_RESPONSE" {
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
            if event_type == "PLANNER_RESPONSE" {
                if let Some(end) = antigravity_goal_end(text) {
                    item.goal_end = Some(end);
                    push_bounded_provider_fact(
                        facts,
                        "session.goal",
                        timestamp,
                        line_offset,
                        json!({
                            "provider": "antigravity",
                            "status": match end {
                                GoalEnd::Complete => "complete",
                                GoalEnd::Cancelled => "cancelled",
                            },
                        }),
                    );
                }
            }
            events.push(ParsedEvent {
                item,
                parent_uuid: None,
                uuid: antigravity_uuid(obj, line_offset, step, "content"),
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
            let Some(index) = obj.step_index else {
                continue;
            };
            let call_id = match step {
                AntigravityStep::New => format!("antigravity-{index}-{idx}"),
                AntigravityStep::Reused => format!("antigravity-{index}-at-{line_offset}-{idx}"),
            };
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
                uuid: antigravity_uuid(obj, line_offset, step, &format!("tool-{idx}")),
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
                antigravity_uuid(obj, line_offset, step, "turn-end"),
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
                let mut payload = serde_json::Map::new();
                payload.insert("task_id".to_string(), json!("*"));
                payload.insert("status".to_string(), json!("cancelled"));
                payload.insert("source".to_string(), json!("antigravity_all_tasks_stopped"));
                if let Some(reason) = antigravity_all_tasks_stopped_reason(text) {
                    payload.insert("reason".to_string(), json!(reason));
                }
                if let Some(noticed_at) = antigravity_notice_timestamp(text) {
                    payload.insert("noticed_at".to_string(), json!(noticed_at));
                }
                push_bounded_provider_fact(
                    facts,
                    "delegation.task_notification",
                    timestamp,
                    line_offset,
                    Value::Object(payload),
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
                    step,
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
