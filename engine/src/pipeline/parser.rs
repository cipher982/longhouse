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

mod antigravity;
mod claude;
mod codex;
mod compaction;
mod content;
mod cursor;
mod gemini;
mod io;
mod metadata;
mod pi_omp;
mod raw;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::pipeline::items::EndReason;
pub use crate::pipeline::items::ItemFacts;

pub use metadata::{is_generic_workspace_label, resolve_git_info};

pub(crate) use antigravity::{
    antigravity_open_tasks, antigravity_session_id_from_path, antigravity_step_end, StepEnd,
};
pub(crate) use claude::{
    sanitize_subagent_meta_witness, subagent_tool_use_id_from_meta, workflow_run_id_from_path,
};
pub(crate) use codex::is_codex_rollout_path;
pub(crate) use content::{
    bounded_text, build_checklist_fact_payload, extract_checklist_from_array,
};
pub(crate) use cursor::{cursor_session_id_from_path, cursor_user_text};
pub(crate) use io::UNREADABLE_LINE_TYPE;

pub(super) use claude::extract_assistant_events;
#[cfg(test)]
pub(super) use io::parse_buffered_and_large_for_test;

use antigravity::{
    apply_antigravity_child, extract_antigravity_events, is_antigravity_line, AntigravityPending,
};
use claude::{
    build_claude_delegation_metadata_fact, claude_provider_system_record,
    claude_subagent_id_from_label, claude_task_notification_content,
    claude_task_notification_dedupe_key, claude_verified_task_notification_summary,
    extract_claude_provider_facts, extract_user_events, parse_claude_task_notifications,
    ClaudeParseState, CLAUDE_INTERRUPT_MARKERS,
};
use codex::{
    extract_codex_delegation_metadata, extract_codex_event_msg, extract_codex_events,
    extract_codex_provider_facts, scan_codex_session_meta, CodexFactState, CodexPending,
};
use content::{
    extract_text_from_raw_content, parse_timestamp, push_bounded_provider_fact, turn_end_event,
};
use cursor::extract_cursor_events;
use gemini::parse_gemini_json;
use io::{parse_buffered, parse_large_file, skipped_record_event, LARGE_FILE_THRESHOLD};
use metadata::extract_compaction_metadata_event;
use pi_omp::{
    extract_omp_events, extract_omp_provider_facts, extract_pi_events, extract_pi_provider_facts,
    is_native_line, is_omp_line, scan_omp_session_header, scan_pi_session_header,
};
use raw::{NativeFlavor, RawLine};

use super::source::{FileSource, FileWitness, SourceBytes, SourceFormat, Witness};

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

/// Unwraps a continuation first turn back to what the user typed.
///
/// The server-authored brief or relocation note travels in a
/// `<longhouse_continuation_context>` block ahead of `<longhouse_user_message>`
/// in the prompt only. The archive, live timeline, titles and search must show
/// just the user's text, for every provider, so the receipt stores the typed
/// text alone and the wrapper is stripped on parse.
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

/// Strip the legacy `Longhouse Console continuation context:` wrapper that
/// older `cursor_print` builds prepended to resumed Console prompts. Cursor
/// echoes the wrapped prompt verbatim into `store.db`; unwrapping it here keeps
/// historical transcripts showing only what the user actually typed.
pub(crate) fn strip_cursor_console_continuation_wrapper(text: &str) -> Option<&str> {
    const PREFIX: &str = "Longhouse Console continuation context:";
    const OPEN: &str = "</conversation_history>\n<current_user_message>\n";
    const CLOSE: &str = "</current_user_message>";

    if !text.trim_start().starts_with(PREFIX) {
        return None;
    }
    let at = text.rfind(OPEN)?;
    let rest = text[at + OPEN.len()..].trim_end();
    let body = rest
        .strip_suffix(CLOSE)
        .map_or(rest, |prompt| prompt.strip_suffix('\n').unwrap_or(prompt));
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
    let is_gemini = identity.format == SourceFormat::JsonDocument;
    let mut session_id = identity.location_session_id.clone();

    // Incremental parses can start after the initial session_meta line.
    // Recover canonical Codex session ID (and fork lineage) from the header
    // so replays do not fall back to filename-derived UUIDs.
    let scanned_session_meta = if offset > 0 {
        scan_codex_session_meta(source)
    } else {
        None
    };
    let scanned_pi_header = match native_flavor {
        // An incomplete OMP file must never acquire a filename-derived id.
        Some(NativeFlavor::Omp) => Some(scan_omp_session_header(source)?),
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
    compaction::annotate_compactions(&mut result, native_flavor);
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
        if native_flavor == Some(NativeFlavor::Omp) {
            pi_omp::apply_omp_task_init(&mut result, scanned);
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
    // A Claude transcript can arrive before its sidecar, or without one.
    // Keep its own agent id for exact spawn matching. Never invent a call id.
    let meta_raw = witness.subagent_meta();
    let claude_child = result.metadata.is_sidechain
        && result.metadata.subagent_id.is_some()
        && provider.is_none_or(|name| name.eq_ignore_ascii_case("claude"));
    if meta_raw.is_some() || claude_child {
        let emit_offset = (offset == 0)
            .then(|| result.source_lines.first().map(|line| line.source_offset))
            .flatten();
        if let Some(mut fact) = build_claude_delegation_metadata_fact(
            meta_raw.as_deref(),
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

/// Provider facts live on lines the transcript surface never renders. Match
/// on the cheap discriminators first; only a matched line is re-parsed as a
/// JSON tree, so the hot path pays nothing for ordinary user/assistant rows.
fn extract_provider_facts(
    obj: &RawLine,
    trimmed: &[u8],
    line_offset: u64,
    facts: &mut Vec<ParsedProviderFact>,
    codex: &mut std::cell::LazyCell<CodexFactState, impl FnOnce() -> CodexFactState>,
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

fn extract_events(
    obj: &RawLine,
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
    events: &mut Vec<ParsedEvent>,
    facts: &mut Vec<ParsedProviderFact>,
    antigravity_pending: &mut std::cell::LazyCell<
        AntigravityPending,
        impl FnOnce() -> AntigravityPending,
    >,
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
        // Prefer the record's own timestamp when present (`cursor_acp` stamps
        // real UTC clocks); fall back to the session anchor for Cursor's
        // clockless projection.
        let Some(timestamp) = source_timestamp.or(cursor_order_anchor) else {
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
                // `claude --print` uses the `sdk-cli` entrypoint, which never writes this
                // record (0 of 134 print-mode files against 301 of 322 interactive, measured
                // 2026-11), so Console sessions have no Claude turn timing and a proof of
                // this signal must use Helm or Shadow.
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
