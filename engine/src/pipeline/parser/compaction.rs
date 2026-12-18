//! Context compaction for the line-based transcripts (Claude, Codex, Pi, OMP,
//! Antigravity): one pass over a parse's source lines that finds each
//! provider's compaction records by their exact native shape, and puts one
//! `CompactionFacts` on the row each record already produced.
//!
//! Nothing here guesses. A record is a compaction only by the provider's own
//! flag, every number is a provider field (or a sum of them, named in
//! `derived`), and a Claude summary is paired with its marker only through
//! Claude's `parentUuid` chain. OpenCode and Cursor build the same facts in
//! their own renderers.
//!
//! Known gap: the parser is stateless across chunks, so a summary whose key is
//! not in its own chunk takes the first ancestor the chunk cannot see, which is
//! exact for any two-chunk split. A Claude compaction shipped in three or more
//! chunks (marker, attachments and summary each alone) shows as two rows;
//! Claude writes them in one burst, so that needs two ship cuts inside it.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use super::{NativeFlavor, ParseResult, Role};
use crate::pipeline::items::{
    CompactionFacts, CompactionKind, CompactionPart, CompactionSummary, ItemFacts,
};

/// How far a Claude summary's parent chain is followed. Real chains are 0 to
/// 8 rows of attachments (441 compactions, 2026-12-10).
const MAX_CHAIN: usize = 64;
/// The server's limits on a compaction (`render_objects._validate_compaction`):
/// a record over them would fail its whole envelope, so it is never written.
const MAX_ID_BYTES: usize = 255;
const MAX_TRIGGER_CHARS: usize = 32;
// Must stay inside the host's render validation (`MAX_COMPACTION_COVERS` in
// the runtime's object_store.rs): an oversized list would fail the whole envelope.
const MAX_COVERS: usize = 256;

/// A provider id usable as a compaction key: not blank, within the server's limit.
fn id(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty() && value.len() <= MAX_ID_BYTES)
}

/// The fields any of the five providers' compaction records use.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Probe {
    #[serde(rename = "type")]
    kind: Option<String>,
    subtype: Option<String>,
    uuid: Option<String>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    #[serde(rename = "isCompactSummary")]
    is_compact_summary: Option<bool>,
    #[serde(rename = "compactMetadata")]
    compact_metadata: Option<Value>,
    #[serde(rename = "microcompactMetadata")]
    microcompact_metadata: Option<Value>,
    payload: Option<Value>,
    message: Option<Value>,
    id: Option<String>,
    summary: Option<String>,
    #[serde(rename = "tokensBefore")]
    tokens_before: Option<u64>,
    #[serde(rename = "tokensAfter")]
    tokens_after: Option<u64>,
    source: Option<String>,
    status: Option<String>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

/// What one source line says about a compaction.
enum Found {
    Facts(CompactionFacts),
    /// A Claude summary: its parent, to be resolved to a marker.
    ClaudeSummary {
        parent: Option<String>,
    },
}

fn is_candidate(line: &str) -> bool {
    line.contains("ompact") || line.contains("\"CHECKPOINT\"")
}

/// The two fields of a Claude line that chain it to its parent.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Link {
    uuid: Option<String>,
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
}

fn count(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn claude_marker(probe: &Probe, uuid: &str) -> CompactionFacts {
    let micro = probe.subtype.as_deref() == Some("microcompact_boundary");
    let meta = if micro {
        probe.microcompact_metadata.as_ref()
    } else {
        probe.compact_metadata.as_ref()
    };
    let mut facts = CompactionFacts::new(uuid, CompactionPart::Marker);
    if micro {
        facts.kind = CompactionKind::Micro;
    }
    if let Some(meta) = meta {
        facts.trigger = meta
            .get("trigger")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && value.chars().count() <= MAX_TRIGGER_CHARS)
            .map(str::to_ascii_lowercase);
        facts.pre_tokens = count(meta.get("preTokens"));
        facts.post_tokens = count(meta.get("postTokens"));
        facts.duration_ms = count(meta.get("durationMs"));
        facts.tokens_saved = count(meta.get("tokensSaved"));
    }
    facts
}

fn codex_compacted(payload: &Value, fallback_key: &str) -> CompactionFacts {
    let key = id(payload
        .get("compaction_response_id")
        .and_then(Value::as_str))
    .unwrap_or(fallback_key);
    let mut facts = CompactionFacts::new(key, CompactionPart::Whole);
    facts.pre_tokens = count(
        payload
            .pointer("/latest_token_usage_record/usage/input_tokens")
            .or_else(|| payload.pointer("/latest_token_usage_record/input_tokens")),
    );
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let encrypted = payload
        .get("replacement_history")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("compaction")
                    && item.get("encrypted_content").is_some()
            })
        });
    facts.summary = if !message.is_empty() {
        Some(CompactionSummary::Text)
    } else if encrypted {
        Some(CompactionSummary::Encrypted)
    } else {
        None
    };
    facts
}

fn probe_line(line: &str, flavor: Option<NativeFlavor>, event_key: &str) -> Option<Found> {
    if !is_candidate(line) {
        return None;
    }
    let probe: Probe = serde_json::from_str(line).ok()?;
    let kind = probe.kind.as_deref().unwrap_or("");
    match (flavor, kind) {
        (None, "system")
            if matches!(
                probe.subtype.as_deref(),
                Some("compact_boundary" | "microcompact_boundary")
            ) =>
        {
            let uuid = id(probe.uuid.as_deref()).unwrap_or(event_key);
            Some(Found::Facts(claude_marker(&probe, uuid)))
        }
        (None, _) if probe.is_compact_summary == Some(true) => Some(Found::ClaudeSummary {
            parent: id(probe.parent_uuid.as_deref()).map(str::to_string),
        }),
        (None, "compacted") => Some(Found::Facts(codex_compacted(
            probe.payload.as_ref()?,
            event_key,
        ))),
        (None, "CHECKPOINT") if probe.source.as_deref() == Some("SYSTEM") => {
            if probe
                .status
                .as_deref()
                .is_some_and(|status| status != "DONE")
            {
                return None;
            }
            // The resume summary. Its tokens are the summarising call's: the
            // conversation it read (input plus cached) and the summary it wrote.
            let mut facts = CompactionFacts::new(event_key, CompactionPart::Whole);
            facts.summary = Some(CompactionSummary::Text);
            if let Some(input) = probe.input_tokens {
                facts.pre_tokens = Some(input + probe.cache_read_tokens.unwrap_or(0));
                facts.derived.push("pre_tokens".to_string());
            }
            // No output is no summary size: Antigravity wrote no count.
            facts.summary_tokens = probe.output_tokens.filter(|output| *output > 0);
            Some(Found::Facts(facts))
        }
        (Some(_), "compaction") => {
            let mut facts = CompactionFacts::new(
                id(probe.id.as_deref()).unwrap_or(event_key),
                CompactionPart::Whole,
            );
            facts.pre_tokens = probe.tokens_before;
            facts.post_tokens = probe.tokens_after;
            facts.summary = probe
                .summary
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .map(|_| CompactionSummary::Text);
            Some(Found::Facts(facts))
        }
        (Some(_), "message")
            if probe
                .message
                .as_ref()
                .and_then(|message| message.get("role"))
                .and_then(Value::as_str)
                == Some("compactionSummary") =>
        {
            let message = probe.message.as_ref()?;
            let mut facts = CompactionFacts::new(
                id(probe.id.as_deref()).unwrap_or(event_key),
                CompactionPart::Whole,
            );
            facts.pre_tokens = count(message.get("tokensBefore"));
            facts.summary = Some(CompactionSummary::Text);
            Some(Found::Facts(facts))
        }
        _ => None,
    }
}

/// The marker a Claude summary belongs to: its own uuid when the chain
/// reaches a marker in this parse, else the first ancestor this parse cannot
/// see (a marker, or an attachment a marker in an earlier parse lists in
/// `covers`).
fn resolve_claude_key(
    parent: Option<&str>,
    links: &HashMap<String, String>,
    markers: &HashMap<String, usize>,
) -> Option<String> {
    let mut current = parent?.to_string();
    for _ in 0..MAX_CHAIN {
        if markers.contains_key(&current) {
            return Some(current);
        }
        match links.get(&current) {
            Some(next) => current = next.clone(),
            None => return Some(current),
        }
    }
    Some(current)
}

fn set_compaction(result: &mut ParseResult, indices: &[usize], facts: CompactionFacts) {
    let marker_label = match (facts.part, facts.kind) {
        (CompactionPart::Marker, CompactionKind::Micro) => Some("Context microcompacted"),
        (CompactionPart::Marker, CompactionKind::Full) => Some("Conversation compacted"),
        _ => None,
    };
    let no_text =
        facts.part == CompactionPart::Whole && facts.summary != Some(CompactionSummary::Text);
    for &index in indices {
        let event = &mut result.events[index];
        event.role = Role::System;
        if let Some(label) = marker_label {
            event.content_text = Some(label.to_string());
        } else if no_text {
            event.content_text = Some("Conversation compacted".to_string());
        }
        // The row keeps the time the provider stamped on it.
        let provider_time = event.item.provider_time.take();
        event.item = ItemFacts::compaction(facts.clone());
        event.item.provider_time = provider_time;
    }
}

/// A row's own key when the provider gave no usable id: its uuid, or failing
/// that its byte offset, which the same file always gives the same row.
fn row_key(uuid: &str, source_offset: u64) -> String {
    id(Some(uuid)).map_or_else(|| format!("line:{source_offset}"), str::to_string)
}

/// Put `CompactionFacts` on every compaction row this parse produced.
pub(super) fn annotate_compactions(result: &mut ParseResult, flavor: Option<NativeFlavor>) {
    if result.events.is_empty() {
        return;
    }
    let mut events_at: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, event) in result.events.iter().enumerate() {
        events_at
            .entry(event.source_offset)
            .or_default()
            .push(index);
    }

    // Claude marker uuid -> its slot in `marker_facts`.
    let mut markers: HashMap<String, usize> = HashMap::new();
    let mut marker_facts: Vec<(Vec<usize>, CompactionFacts)> = Vec::new();
    let mut summaries: Vec<(Vec<usize>, Option<String>, String)> = Vec::new();

    for line in &result.source_lines {
        let Some(indices) = events_at.get(&line.source_offset) else {
            continue;
        };
        let event_key = row_key(&result.events[indices[0]].uuid, line.source_offset);
        match probe_line(&line.raw_line, flavor, &event_key) {
            Some(Found::Facts(facts)) => {
                if facts.part == CompactionPart::Marker {
                    markers.insert(facts.key.clone(), marker_facts.len());
                }
                marker_facts.push((indices.clone(), facts));
            }
            Some(Found::ClaudeSummary { parent }) => {
                summaries.push((indices.clone(), parent, event_key))
            }
            None => {}
        }
    }

    // The rows Claude writes between a marker and its summary (attachments)
    // are the summary's parent chain. Read only when this parse holds a
    // Claude compaction.
    let mut links: HashMap<String, String> = HashMap::new();
    if !summaries.is_empty() || !markers.is_empty() {
        for line in &result.source_lines {
            if !line.raw_line.contains("parentUuid") {
                continue;
            }
            let Ok(link) = serde_json::from_str::<Link>(&line.raw_line) else {
                continue;
            };
            if let (Some(uuid), Some(parent)) =
                (id(link.uuid.as_deref()), id(link.parent_uuid.as_deref()))
            {
                links.insert(uuid.to_string(), parent.to_string());
            }
        }
    }

    let mut paired: Vec<bool> = vec![false; marker_facts.len()];
    for (indices, parent, event_key) in summaries {
        let key = resolve_claude_key(parent.as_deref(), &links, &markers).unwrap_or(event_key);
        if let Some(&slot) = markers.get(&key) {
            paired[slot] = true;
        }
        let mut facts = CompactionFacts::new(key, CompactionPart::Summary);
        facts.summary = Some(CompactionSummary::Text);
        set_compaction(result, &indices, facts);
    }
    for (slot, (indices, mut facts)) in marker_facts.into_iter().enumerate() {
        // A microcompact has no summary; only a full marker lists what it covers.
        if facts.part == CompactionPart::Marker
            && facts.kind == CompactionKind::Full
            && !paired[slot]
        {
            // The summary is not in this parse: list the rows chained under
            // this marker so a summary parsed later can still be paired.
            let mut covers: Vec<String> = links
                .keys()
                .filter(|uuid| {
                    resolve_claude_key(Some(uuid.as_str()), &links, &markers).as_deref()
                        == Some(facts.key.as_str())
                })
                .cloned()
                .collect();
            covers.sort();
            covers.truncate(MAX_COVERS);
            facts.covers = covers;
        }
        set_compaction(result, &indices, facts);
    }
}
