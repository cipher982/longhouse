//! Streaming and buffered JSONL readers, source-line capture, and unreadable/skipped notices.

use std::io::{BufRead, BufReader};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::antigravity::{antigravity_line_media, seed_antigravity_pending};
use super::claude::ClaudeParseState;
use super::codex::{codex_fact_state_for, CodexPending};
use super::metadata::{collect_metadata, finalize_workspace_metadata};
use super::pi_omp::push_omp_malformed_event;
use super::raw::{NativeFlavor, RawLine};
use super::{
    carried_clock, extract_events, extract_provider_facts, ParseResult, ParsedEvent,
    ParsedMediaObject, ParsedProviderFact, ParsedSourceLine, Role, SessionMetadata,
};
#[cfg(test)]
use super::{FallbackClock, LAST_CLOCK};
use crate::media_redaction::{redact_source_line_with_media, InlineImageRedaction};
use crate::pipeline::source::{SourceBytes, Witness};

/// Files above this size go through the byte-oriented `parse_large_file` (1 MB).
pub(super) const LARGE_FILE_THRESHOLD: u64 = 1_048_576;
pub(super) fn parsed_media_objects(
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

pub(super) fn capture_text_source_lines(
    content: &str,
) -> (Vec<ParsedSourceLine>, Vec<ParsedMediaObject>) {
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
#[cfg(test)]
pub(crate) fn parse_buffered_and_large_for_test(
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

// ---------------------------------------------------------------------------
// Byte-oriented parser (large files)
// ---------------------------------------------------------------------------

/// Read line by line from `offset` up to `end_limit` (or the file's length when
/// opened). This used to memory-map the file, which turned a transcript that
/// another process truncated mid-parse into a SIGBUS; a short read here just
/// ends the batch at the last complete line. Lines are bytes, so a line that is
/// not UTF-8 is still consumed rather than stopping the parse.
pub(super) fn parse_large_file(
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
        BufReader::with_capacity(
            (limit - offset).min(1024 * 1024) as usize,
            source.reader(offset, limit)?,
        )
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
    // Only replay prior bytes if this batch consumes that provider state.
    // Antigravity tool result records inherit their call id from the adjacent
    // preceding planner. On incremental resume (offset > 0) the planner may live in
    // the prior batch, so seed from the record before `offset`.
    let mut antigravity_pending =
        std::cell::LazyCell::new(|| seed_antigravity_pending(source, offset));
    let mut codex_pending = CodexPending::default();
    let mut codex_facts = std::cell::LazyCell::new(|| codex_fact_state_for(source, offset));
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

pub(super) fn parse_buffered(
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
    let mut antigravity_pending =
        std::cell::LazyCell::new(|| seed_antigravity_pending(source, offset));
    let mut codex_pending = CodexPending::default();
    let mut codex_facts = std::cell::LazyCell::new(|| codex_fact_state_for(source, offset));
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
/// The `raw_type` of the notice for a transcript line that is not UTF-8.
pub(crate) const UNREADABLE_LINE_TYPE: &str = "longhouse_unreadable_line";

/// The visible notice for a transcript line that is not UTF-8 text. The line
/// cannot be parsed, but its raw bytes ship and stay in the archive.
pub(super) fn unreadable_line_event(
    session_id: &str,
    line_offset: u64,
    byte_len: usize,
) -> ParsedEvent {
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
pub(super) fn skipped_record_event(
    session_id: &str,
    line_offset: u64,
    raw_line: &str,
) -> ParsedEvent {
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
// ---------------------------------------------------------------------------
// Byte utilities
// ---------------------------------------------------------------------------

pub(super) fn trim_bytes(bytes: &[u8]) -> &[u8] {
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
