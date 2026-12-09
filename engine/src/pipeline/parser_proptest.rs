//! Property-based tests for the session transcript parser (`pipeline/parser.rs`).
//!
//! Covers:
//! 1. Never-panic fuzzing on malformed, truncated, non-UTF-8, control-char,
//!    surrogate-escape, and deeply nested inputs across every supported provider.
//! 2. Streaming / incremental chunking equivalence (both growing-file prefix
//!    parsing and bounded `end_limit` slicing across arbitrary byte boundaries,
//!    including mid-line cuts, plus `parse_buffered` vs `parse_large_file` parity).
//! 3. Determinism & idempotence across repeated parses.
//! 4. Content & timestamp/offset order preservation on valid synthetic transcripts.
//! 5. Direct invariants on `extract_assistant_events` and
//!    `strip_longhouse_continuation_wrapper`.

use std::path::Path;

use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use serde_json::{json, Value};

use super::items::ItemFacts;
use super::parser::{
    extract_assistant_events, parse_buffered_and_large_for_test, parse_source,
    strip_longhouse_continuation_wrapper, ParsedEvent, Role,
};
use super::source::{MemorySource, SourceIdentity, Witness, WorkspaceWitness};

fn proptest_config(default_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(default_cases);
    ProptestConfig {
        cases,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// Fixed deterministic witness for property testing so timestamps are reproducible
/// and cursor transcripts can anchor clockless lines.
struct FixedWitness {
    fallback: DateTime<Utc>,
    cursor_anchor: Option<(DateTime<Utc>, DateTime<Utc>)>,
}

impl FixedWitness {
    fn new(with_cursor_anchor: bool) -> Self {
        let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        Self {
            fallback: base,
            cursor_anchor: with_cursor_anchor.then_some((base, base)),
        }
    }
}

impl Witness for FixedWitness {
    fn subagent_meta(&self) -> Option<String> {
        None
    }
    fn cursor_transcript_timestamps(&self) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
        self.cursor_anchor
    }
    fn workspace(&self) -> Option<WorkspaceWitness> {
        None
    }
    fn git_info(&self, _cwd: &str) -> (Option<String>, Option<String>) {
        (None, None)
    }
    fn blob(&self, _reference: &str, _mime_type: &str) -> Option<Vec<u8>> {
        None
    }
    fn fallback_time(&self) -> DateTime<Utc> {
        self.fallback
    }
}

/// Comparable projection of `ParsedEvent` for exact equality checks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EventSnapshot {
    uuid: String,
    parent_uuid: Option<String>,
    session_id: String,
    timestamp: DateTime<Utc>,
    role: Role,
    content_text: Option<String>,
    tool_name: Option<String>,
    tool_input_json: Option<String>,
    tool_output_text: Option<String>,
    tool_call_id: Option<String>,
    source_offset: u64,
    raw_type: String,
    item: ItemFacts,
    raw_line: Option<String>,
}

impl From<&ParsedEvent> for EventSnapshot {
    fn from(event: &ParsedEvent) -> Self {
        Self {
            uuid: event.uuid.clone(),
            parent_uuid: event.parent_uuid.clone(),
            session_id: event.session_id.clone(),
            timestamp: event.timestamp,
            role: event.role.clone(),
            content_text: event.content_text.clone(),
            tool_name: event.tool_name.clone(),
            tool_input_json: event
                .tool_input_json
                .as_ref()
                .map(|raw| raw.get().to_string()),
            tool_output_text: event.tool_output_text.clone(),
            tool_call_id: event.tool_call_id.clone(),
            source_offset: event.source_offset,
            raw_type: event.raw_type.clone(),
            item: event.item.clone(),
            raw_line: event.raw_line.clone(),
        }
    }
}

fn snapshot_events(events: &[ParsedEvent]) -> Vec<EventSnapshot> {
    events.iter().map(EventSnapshot::from).collect()
}

// ---------------------------------------------------------------------------
// Strategies
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum JsonlProvider {
    Claude,
    Codex,
    Cursor,
    Pi,
    Omp,
    Antigravity,
}

impl JsonlProvider {
    fn provider_arg(self) -> Option<&'static str> {
        match self {
            Self::Claude => Some("claude"),
            Self::Codex => Some("codex"),
            Self::Cursor => Some("cursor"),
            Self::Pi => Some("pi"),
            Self::Omp => Some("omp"),
            Self::Antigravity => Some("antigravity"),
        }
    }

    fn identity(self) -> SourceIdentity {
        let path = match self {
            Self::Claude => "/tmp/sessions/11111111-2222-4333-8444-555555555555.jsonl",
            Self::Codex => {
                "/tmp/codex/rollout-2026-06-01T12-00-00-11111111-2222-4333-8444-555555555556.jsonl"
            }
            Self::Cursor => "/tmp/cursor/11111111-2222-4333-8444-555555555557.jsonl",
            Self::Pi => "/tmp/pi/2026-06-01T12-00-00-000Z_11111111-2222-4333-8444-555555555558.jsonl",
            Self::Omp => "/tmp/omp/2026-06-01T12-00-00-000Z_omp-session-001.jsonl",
            Self::Antigravity => {
                "/tmp/.gemini/antigravity/brain/11111111-2222-4333-8444-555555555559/trajectory.jsonl"
            }
        };
        SourceIdentity::from_path(Path::new(path))
    }
}

fn arb_jsonl_provider() -> impl Strategy<Value = JsonlProvider> {
    prop_oneof![
        Just(JsonlProvider::Claude),
        Just(JsonlProvider::Codex),
        Just(JsonlProvider::Cursor),
        Just(JsonlProvider::Pi),
        Just(JsonlProvider::Omp),
        Just(JsonlProvider::Antigravity),
    ]
}

/// Safe non-empty user/assistant text containing ASCII, punctuation, quotes,
/// newlines, and Unicode, while avoiding provider XML wrapper prefixes that
/// intentionally transform or hide messages (like `<command-name>` or
/// `<longhouse_continuation_context>`).
fn arb_message_text() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-zA-Z0-9][a-zA-Z0-9 _.,:;!?/'\"()\\[\\]-]{0,40}",
        "[a-zA-Z0-9]{1,8} (日本語|café|🚀|naïve|αβγ) [a-zA-Z0-9]{1,8}",
        "[a-zA-Z0-9]{1,12}\n[a-zA-Z0-9]{1,12}",
    ]
}

fn arb_tool_name() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("Bash".to_string()),
        Just("Read".to_string()),
        Just("Edit".to_string()),
        Just("Grep".to_string()),
        "[a-zA-Z][a-zA-Z0-9_]{1,14}",
    ]
}

#[derive(Debug, Clone)]
enum SyntheticTurn {
    UserText(String),
    AssistantText(String),
    ToolCall {
        name: String,
        call_id: String,
        arg_val: String,
    },
    ToolResult {
        call_id: String,
        output: String,
    },
}

fn arb_synthetic_turns() -> impl Strategy<Value = Vec<SyntheticTurn>> {
    prop::collection::vec(
        prop_oneof![
            arb_message_text().prop_map(SyntheticTurn::UserText),
            arb_message_text().prop_map(SyntheticTurn::AssistantText),
            (arb_tool_name(), "[a-z0-9]{4,10}", "[a-zA-Z0-9_./-]{1,20}",).prop_map(
                |(name, call_id, arg_val)| SyntheticTurn::ToolCall {
                    name,
                    call_id: format!("call_{call_id}"),
                    arg_val,
                }
            ),
            ("[a-z0-9]{4,10}", arb_message_text()).prop_map(|(call_id, output)| {
                SyntheticTurn::ToolResult {
                    call_id: format!("call_{call_id}"),
                    output,
                }
            }),
        ],
        1..12,
    )
}

fn ts_for(idx: usize) -> String {
    let base = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    (base + chrono::Duration::seconds(idx as i64 * 5))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Render a list of synthetic turns into valid JSONL bytes for the given provider.
fn render_provider_jsonl(
    provider: JsonlProvider,
    turns: &[SyntheticTurn],
    trailing_partial: Option<&str>,
) -> Vec<u8> {
    let mut lines: Vec<String> = Vec::new();
    let sid = "11111111-2222-4333-8444-555555555555";

    match provider {
        JsonlProvider::Codex => {
            lines.push(
                json!({
                    "type": "session_meta",
                    "timestamp": ts_for(0),
                    "payload": {
                        "id": sid,
                        "cwd": "/tmp/work"
                    }
                })
                .to_string(),
            );
        }
        JsonlProvider::Pi => {
            lines.push(
                json!({
                    "type": "session",
                    "version": 3,
                    "id": sid,
                    "timestamp": ts_for(0),
                    "cwd": "/tmp/work"
                })
                .to_string(),
            );
        }
        JsonlProvider::Omp => {
            lines.push(
                json!({
                    "type": "session",
                    "version": 3,
                    "provider": "omp",
                    "id": "omp-native-001",
                    "timestamp": ts_for(0),
                    "cwd": "/tmp/work"
                })
                .to_string(),
            );
        }
        JsonlProvider::Claude | JsonlProvider::Cursor | JsonlProvider::Antigravity => {}
    }

    for (i, turn) in turns.iter().enumerate() {
        let ts = ts_for(i + 1);
        let uid = format!("msg-{i:04}");
        let line = match provider {
            JsonlProvider::Claude => match turn {
                SyntheticTurn::UserText(text) => json!({
                    "type": "user",
                    "uuid": uid,
                    "sessionId": sid,
                    "timestamp": ts,
                    "cwd": "/tmp/work",
                    "message": { "role": "user", "content": text }
                }),
                SyntheticTurn::AssistantText(text) => json!({
                    "type": "assistant",
                    "uuid": uid,
                    "sessionId": sid,
                    "timestamp": ts,
                    "message": {
                        "role": "assistant",
                        "stop_reason": "end_turn",
                        "content": [{ "type": "text", "text": text }]
                    }
                }),
                SyntheticTurn::ToolCall {
                    name,
                    call_id,
                    arg_val,
                } => json!({
                    "type": "assistant",
                    "uuid": uid,
                    "sessionId": sid,
                    "timestamp": ts,
                    "message": {
                        "role": "assistant",
                        "stop_reason": "tool_use",
                        "content": [{
                            "type": "tool_use",
                            "id": call_id,
                            "name": name,
                            "input": { "command": arg_val }
                        }]
                    }
                }),
                SyntheticTurn::ToolResult { call_id, output } => json!({
                    "type": "user",
                    "uuid": uid,
                    "sessionId": sid,
                    "timestamp": ts,
                    "message": {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": output
                        }]
                    }
                }),
            },
            JsonlProvider::Codex => match turn {
                SyntheticTurn::UserText(text) => json!({
                    "type": "response_item",
                    "timestamp": ts,
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": text }]
                    }
                }),
                SyntheticTurn::AssistantText(text) => json!({
                    "type": "response_item",
                    "timestamp": ts,
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }]
                    }
                }),
                SyntheticTurn::ToolCall {
                    name,
                    call_id,
                    arg_val,
                } => json!({
                    "type": "response_item",
                    "timestamp": ts,
                    "payload": {
                        "type": "function_call",
                        "name": name,
                        "call_id": call_id,
                        "arguments": json!({ "arg": arg_val }).to_string()
                    }
                }),
                SyntheticTurn::ToolResult { call_id, output } => json!({
                    "type": "response_item",
                    "timestamp": ts,
                    "payload": {
                        "type": "function_call_output",
                        "call_id": call_id,
                        "output": output
                    }
                }),
            },
            JsonlProvider::Cursor => match turn {
                SyntheticTurn::UserText(text) => json!({
                    "role": "user",
                    "timestamp": ts,
                    "message": {
                        "content": [{ "type": "text", "text": format!("<user_query>{text}</user_query>") }]
                    }
                }),
                SyntheticTurn::AssistantText(text) => json!({
                    "role": "assistant",
                    "timestamp": ts,
                    "message": {
                        "content": [{ "type": "text", "text": text }]
                    }
                }),
                SyntheticTurn::ToolCall {
                    name,
                    call_id,
                    arg_val,
                } => json!({
                    "role": "assistant",
                    "timestamp": ts,
                    "message": {
                        "content": [{
                            "type": "tool_use",
                            "id": call_id,
                            "name": name,
                            "input": { "arg": arg_val }
                        }]
                    }
                }),
                SyntheticTurn::ToolResult { call_id, output } => json!({
                    "role": "user",
                    "timestamp": ts,
                    "message": {
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": output
                        }]
                    }
                }),
            },
            JsonlProvider::Pi | JsonlProvider::Omp => match turn {
                SyntheticTurn::UserText(text) => json!({
                    "type": "message",
                    "id": uid,
                    "timestamp": ts,
                    "message": {
                        "role": "user",
                        "content": [{ "type": "text", "text": text }]
                    }
                }),
                SyntheticTurn::AssistantText(text) => json!({
                    "type": "message",
                    "id": uid,
                    "timestamp": ts,
                    "message": {
                        "role": "assistant",
                        "stopReason": "stop",
                        "content": [{ "type": "text", "text": text }]
                    }
                }),
                SyntheticTurn::ToolCall {
                    name,
                    call_id,
                    arg_val,
                } => json!({
                    "type": "message",
                    "id": uid,
                    "timestamp": ts,
                    "message": {
                        "role": "assistant",
                        "stopReason": "toolUse",
                        "content": [{
                            "type": "toolCall",
                            "id": call_id,
                            "name": name,
                            "arguments": { "arg": arg_val }
                        }]
                    }
                }),
                SyntheticTurn::ToolResult { call_id, output } => json!({
                    "type": "message",
                    "id": uid,
                    "timestamp": ts,
                    "message": {
                        "role": "toolResult",
                        "toolCallId": call_id,
                        "content": [{ "type": "text", "text": output }]
                    }
                }),
            },
            JsonlProvider::Antigravity => match turn {
                SyntheticTurn::UserText(text) => json!({
                    "step_index": i as u64 + 1,
                    "source": "USER",
                    "type": "USER_INPUT",
                    "created_at": ts,
                    "content": text
                }),
                SyntheticTurn::AssistantText(text) => json!({
                    "step_index": i as u64 + 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "created_at": ts,
                    "content": text
                }),
                SyntheticTurn::ToolCall {
                    name,
                    call_id,
                    arg_val,
                } => json!({
                    "step_index": i as u64 + 1,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "created_at": ts,
                    "tool_calls": [{
                        "id": call_id,
                        "name": name,
                        "args": { "arg": arg_val }
                    }]
                }),
                SyntheticTurn::ToolResult { call_id, output } => json!({
                    "step_index": i as u64 + 1,
                    "source": "SYSTEM",
                    "type": "TOOL_RESULT",
                    "created_at": ts,
                    "tool_call_id": call_id,
                    "content": output
                }),
            },
        };
        lines.push(line.to_string());
    }

    let mut out = lines.join("\n").into_bytes();
    out.push(b'\n');
    if let Some(partial) = trailing_partial {
        out.extend_from_slice(partial.as_bytes());
    }
    out
}

/// Strategy generating nasty/malformed byte sequences: random bytes, invalid UTF-8,
/// control chars, truncated JSON, deeply nested JSON, surrogate escapes, CRLF mixes.
fn arb_hostile_bytes() -> impl Strategy<Value = Vec<u8>> {
    let raw_fragment = prop_oneof![
        // Pure arbitrary bytes (hits invalid UTF-8, NUL, control chars)
        prop::collection::vec(any::<u8>(), 0..128),
        // Deeply nested JSON arrays / objects (recursion safety)
        (1usize..160).prop_map(|depth| {
            let mut s = String::with_capacity(depth * 2 + 2);
            for _ in 0..depth {
                s.push('[');
            }
            for _ in 0..depth {
                s.push(']');
            }
            s.push('\n');
            s.into_bytes()
        }),
        // Deeply nested JSON objects inside `message.content`
        (1usize..140).prop_map(|depth| {
            let mut s = String::from(r#"{"type":"assistant","message":{"content":"#);
            for _ in 0..depth {
                s.push_str(r#"{"a":"#);
            }
            s.push('1');
            for _ in 0..depth {
                s.push('}');
            }
            s.push_str("}}\n");
            s.into_bytes()
        }),
        // Broken / lone UTF-16 surrogates & weird escapes
        prop_oneof![
            Just(br#"{"type":"user","message":{"content":"\uD800\uDFFF"}}"#.to_vec()),
            Just(br#"{"sessionId":"s1","messages":[{"type":"user","content":"\uD83D"}]}"#.to_vec()),
            Just(b"{\"type\":\"user\",\"timestamp\":\"not-a-ts\",\"message\":{\"content\":\"\x00\x07\x1b\"}}\r\n".to_vec()),
            Just(b"{\"role\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":null,\"name\":123,\"input\":[1,2]}]}}\n".to_vec()),
            Just(b"{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"tool_calls\":\"oops\"}\n".to_vec()),
            Just(b"{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"arguments\":\"{truncated\"}}\n".to_vec()),
            Just(b"\xff\xfe\xfd\x80\xc0\xaf\n{\"type\":\"user\",\"message\":{\"content\":\"after bad utf8\"}}\n".to_vec()),
            Just(b"   \t \r\n\n\r\n".to_vec()),
        ],
        // Valid-ish JSON with arbitrary keys/types truncated at a random index
        (
            prop::collection::vec(
                prop_oneof![
                    Just(r#"{"type":"user","uuid":"u1","timestamp":"2026-06-01T00:00:00Z","message":{"content":"hi"}}"#.to_string()),
                    Just(r#"{"type":"assistant","uuid":"a1","message":{"content":[{"type":"text","text":"yo"},{"type":"thinking","thinking":"hm"}]}}"#.to_string()),
                    Just(r#"{"type":"session","id":"omp-1","cwd":"/tmp"}"#.to_string()),
                    Just(r#"{"type":"message","id":"m1","message":{"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"Bash","arguments":"not-obj"}]}}"#.to_string()),
                ],
                1..5,
            ),
            0usize..40,
        )
            .prop_map(|(lines, cut_from_end)| {
                let mut joined = lines.join("\n").into_bytes();
                let keep = joined.len().saturating_sub(cut_from_end);
                joined.truncate(keep);
                joined
            }),
    ];
    prop::collection::vec(raw_fragment, 0..6).prop_map(|parts| {
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(&part);
        }
        out
    })
}

// ---------------------------------------------------------------------------
// Property 1: Never panics on malformed/arbitrary/hostile inputs across every provider
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(proptest_config(96))]

    #[test]
    fn proptest_parser_never_panics_on_hostile_bytes_all_providers(
        body in arb_hostile_bytes(),
        provider_idx in 0usize..8,
        offset_frac in 0u64..=100,
        limit_frac in prop::option::of(0u64..=120),
        prepend_omp_header in any::<bool>(),
    ) {
        let (identity, provider_arg, bytes) = match provider_idx {
            0 => (JsonlProvider::Claude.identity(), Some("claude"), body),
            1 => (JsonlProvider::Codex.identity(), Some("codex"), body),
            2 => (JsonlProvider::Cursor.identity(), Some("cursor"), body),
            3 => (JsonlProvider::Pi.identity(), Some("pi"), body),
            4 => {
                let mut data = Vec::new();
                if prepend_omp_header {
                    data.extend_from_slice(
                        br#"{"type":"session","version":3,"provider":"omp","id":"omp-fuzz","cwd":"/tmp"}"#,
                    );
                    data.push(b'\n');
                }
                data.extend_from_slice(&body);
                (JsonlProvider::Omp.identity(), Some("omp"), data)
            }
            5 => (JsonlProvider::Antigravity.identity(), Some("antigravity"), body),
            6 => (
                SourceIdentity::from_path(Path::new("/tmp/gemini/session-1.json")),
                Some("gemini"),
                body,
            ),
            _ => (JsonlProvider::Claude.identity(), None, body),
        };

        let len = bytes.len() as u64;
        let offset = (len * offset_frac) / 100;
        let end_limit = limit_frac.map(|f| (len * f) / 100);
        let is_gemini = provider_idx == 6;

        let source = MemorySource::new(identity, bytes);
        let witness = FixedWitness::new(true);
        let res = parse_source(&source, &witness, offset, end_limit, provider_arg);

        if let Ok(parsed) = res {
            if !is_gemini {
                prop_assert!(
                    parsed.last_good_offset >= offset,
                    "last_good_offset {} < offset {}",
                    parsed.last_good_offset,
                    offset
                );
                let upper = end_limit.unwrap_or(len).min(len).max(offset);
                prop_assert!(
                    parsed.last_good_offset <= upper,
                    "last_good_offset {} exceeded upper bound {} (offset={}, end_limit={:?}, len={})",
                    parsed.last_good_offset,
                    upper,
                    offset,
                    end_limit,
                    len
                );
                for ev in &parsed.events {
                    prop_assert!(ev.source_offset >= offset);
                    prop_assert!(ev.source_offset < parsed.last_good_offset);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Property 2: Streaming / chunking equivalence & buffered vs large parity
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(proptest_config(64))]

    #[test]
    fn proptest_parser_streaming_chunk_equivalence_all_providers(
        provider in arb_jsonl_provider(),
        turns in arb_synthetic_turns(),
        raw_cuts in prop::collection::vec(0usize..1000, 1..8),
        has_partial_tail in any::<bool>(),
    ) {
        let partial = has_partial_tail.then_some(r#"{"type":"user","message":{"content":"incomp"#);
        let bytes = render_provider_jsonl(provider, &turns, partial);
        let total_len = bytes.len() as u64;
        let identity = provider.identity();
        let witness = FixedWitness::new(true);

        // Single-pass reference parse
        let full_source = MemorySource::new(identity.clone(), bytes.clone());
        let full = parse_source(&full_source, &witness, 0, None, provider.provider_arg())
            .expect("valid synthetic transcript must parse");

        // Complete bytes length (excluding any partial trailing line without '\n')
        let expected_good_offset = if has_partial_tail {
            total_len - partial.unwrap().len() as u64
        } else {
            total_len
        };
        prop_assert_eq!(full.last_good_offset, expected_good_offset);

        // Build sorted unique byte cut points across [1..=total_len]
        let mut cuts: Vec<u64> = raw_cuts
            .into_iter()
            .map(|c| (c as u64) % (total_len + 1))
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        if cuts.last().copied() != Some(total_len) {
            cuts.push(total_len);
        }

        // For OMP, the header line must be complete before the first parse can succeed.
        let header_end = if matches!(provider, JsonlProvider::Omp) {
            bytes
                .iter()
                .position(|&b| b == b'\n')
                .map(|idx| idx as u64 + 1)
                .unwrap_or(total_len)
        } else {
            0
        };

        // Variant A: Growing-file simulation (truncated prefix at each cut, end_limit = None)
        {
            let mut cursor = 0u64;
            let mut chunked_events: Vec<ParsedEvent> = Vec::new();
            for &cut in &cuts {
                if cut < header_end {
                    continue;
                }
                let prefix_source = MemorySource::new(identity.clone(), bytes[..cut as usize].to_vec());
                let res = parse_source(&prefix_source, &witness, cursor, None, provider.provider_arg())
                    .expect("incremental prefix parse must succeed");
                prop_assert!(
                    res.last_good_offset >= cursor && res.last_good_offset <= cut,
                    "prefix cut {}: cursor {} -> last_good_offset {}",
                    cut,
                    cursor,
                    res.last_good_offset
                );
                cursor = res.last_good_offset;
                chunked_events.extend(res.events);
            }
            prop_assert_eq!(cursor, full.last_good_offset);
            prop_assert_eq!(snapshot_events(&chunked_events), snapshot_events(&full.events));
        }

        // Variant B: Bounded end_limit slicing on the full source
        {
            let mut cursor = 0u64;
            let mut bounded_events: Vec<ParsedEvent> = Vec::new();
            for &cut in &cuts {
                if cut < header_end {
                    continue;
                }
                let res = parse_source(
                    &full_source,
                    &witness,
                    cursor,
                    Some(cut),
                    provider.provider_arg(),
                )
                .expect("bounded parse must succeed");
                prop_assert!(
                    res.last_good_offset >= cursor && res.last_good_offset <= cut,
                    "bounded cut {}: cursor {} -> last_good_offset {}",
                    cut,
                    cursor,
                    res.last_good_offset
                );
                cursor = res.last_good_offset;
                bounded_events.extend(res.events);
            }
            prop_assert_eq!(cursor, full.last_good_offset);
            prop_assert_eq!(snapshot_events(&bounded_events), snapshot_events(&full.events));
        }

        // Variant C: parse_buffered vs parse_large_file exact parity (including mid-line end_limit)
        {
            let mid_cut = cuts[cuts.len() / 2].max(header_end);
            let (buffered, large) = parse_buffered_and_large_for_test(
                &full_source,
                &witness,
                0,
                Some(mid_cut),
                provider.provider_arg(),
            )
            .expect("buffered and large parse must succeed");
            prop_assert_eq!(buffered.last_good_offset, large.last_good_offset);
            prop_assert_eq!(snapshot_events(&buffered.events), snapshot_events(&large.events));
            prop_assert_eq!(buffered.candidate_records, large.candidate_records);
        }
    }
}

// ---------------------------------------------------------------------------
// Property 3: Determinism & idempotence across all providers (incl. Gemini)
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(proptest_config(64))]

    #[test]
    fn proptest_parser_determinism_and_idempotence(
        provider in arb_jsonl_provider(),
        turns in arb_synthetic_turns(),
        inject_bad_line in any::<bool>(),
    ) {
        let mut bytes = render_provider_jsonl(provider, &turns, None);
        if inject_bad_line {
            bytes.extend_from_slice(b"{not valid json\n");
            bytes.extend_from_slice(b"\xff\xfe bad utf8\n");
        }
        let identity = provider.identity();
        let witness = FixedWitness::new(true);

        let src1 = MemorySource::new(identity.clone(), bytes.clone());
        let src2 = MemorySource::new(identity, bytes);

        let r1 = parse_source(&src1, &witness, 0, None, provider.provider_arg()).unwrap();
        let r2 = parse_source(&src2, &witness, 0, None, provider.provider_arg()).unwrap();

        prop_assert_eq!(r1.last_good_offset, r2.last_good_offset);
        prop_assert_eq!(r1.candidate_records, r2.candidate_records);
        prop_assert_eq!(r1.last_clock, r2.last_clock);
        prop_assert_eq!(snapshot_events(&r1.events), snapshot_events(&r2.events));
        prop_assert_eq!(
            serde_json::to_string(&r1.metadata).unwrap(),
            serde_json::to_string(&r2.metadata).unwrap()
        );
        prop_assert_eq!(
            serde_json::to_string(&r1.provider_facts).unwrap(),
            serde_json::to_string(&r2.provider_facts).unwrap()
        );
        prop_assert_eq!(
            serde_json::to_string(&r1.source_lines).unwrap(),
            serde_json::to_string(&r2.source_lines).unwrap()
        );
    }

    #[test]
    fn proptest_gemini_json_determinism_and_content_preservation(
        turns in prop::collection::vec(
            prop_oneof![
                arb_message_text().prop_map(|t| (true, t)),
                arb_message_text().prop_map(|t| (false, t)),
            ],
            1..10,
        )
    ) {
        let messages: Vec<Value> = turns
            .iter()
            .enumerate()
            .map(|(i, (is_user, text))| {
                json!({
                    "id": format!("g-{i}"),
                    "timestamp": ts_for(i + 1),
                    "type": if *is_user { "user" } else { "gemini" },
                    "content": text,
                })
            })
            .collect();
        let doc = json!({
            "sessionId": "22222222-3333-4444-8555-666666666666",
            "startTime": ts_for(0),
            "messages": messages,
        });
        let bytes = serde_json::to_vec(&doc).unwrap();
        let identity = SourceIdentity::from_path(Path::new("/tmp/gemini/session.json"));
        let witness = FixedWitness::new(false);

        let r1 = parse_source(
            &MemorySource::new(identity.clone(), bytes.clone()),
            &witness,
            0,
            None,
            Some("gemini"),
        )
        .unwrap();
        let r2 = parse_source(
            &MemorySource::new(identity, bytes),
            &witness,
            0,
            None,
            Some("gemini"),
        )
        .unwrap();

        prop_assert_eq!(snapshot_events(&r1.events), snapshot_events(&r2.events));
        prop_assert_eq!(r1.events.len(), turns.len());
        for (ev, (is_user, text)) in r1.events.iter().zip(turns.iter()) {
            prop_assert_eq!(
                &ev.role,
                if *is_user { &Role::User } else { &Role::Assistant }
            );
            prop_assert_eq!(ev.content_text.as_deref(), Some(text.trim()));
        }
        for pair in r1.events.windows(2) {
            prop_assert!(pair[0].timestamp <= pair[1].timestamp);
        }
    }
}

// ---------------------------------------------------------------------------
// Property 4: Content & timestamp/offset order preservation
// ---------------------------------------------------------------------------

proptest! {
    #![proptest_config(proptest_config(64))]

    #[test]
    fn proptest_parser_preserves_content_and_order_all_providers(
        provider in arb_jsonl_provider(),
        turns in arb_synthetic_turns(),
    ) {
        let bytes = render_provider_jsonl(provider, &turns, None);
        let identity = provider.identity();
        let witness = FixedWitness::new(true);
        let source = MemorySource::new(identity, bytes);

        let parsed = parse_source(&source, &witness, 0, None, provider.provider_arg()).unwrap();

        // Timestamps and source offsets are monotonically non-decreasing.
        for pair in parsed.events.windows(2) {
            prop_assert!(
                pair[0].timestamp <= pair[1].timestamp,
                "timestamp inverted for {:?}: {:?} > {:?}",
                provider,
                pair[0].timestamp,
                pair[1].timestamp
            );
            prop_assert!(
                pair[0].source_offset <= pair[1].source_offset,
                "source_offset inverted for {:?}: {} > {}",
                provider,
                pair[0].source_offset,
                pair[1].source_offset
            );
        }

        // Every generated non-empty user/assistant text must survive in exact order.
        let expected_texts: Vec<(Role, String)> = turns
            .iter()
            .filter_map(|t| match t {
                SyntheticTurn::UserText(s) => Some((Role::User, s.trim().to_string())),
                SyntheticTurn::AssistantText(s) => Some((Role::Assistant, s.trim().to_string())),
                _ => None,
            })
            .collect();

        let actual_texts: Vec<(Role, String)> = parsed
            .events
            .iter()
            .filter_map(|ev| match (&ev.role, ev.content_text.as_deref()) {
                (Role::User | Role::Assistant, Some(text)) if ev.tool_name.is_none() => {
                    Some((ev.role.clone(), text.trim().to_string()))
                }
                _ => None,
            })
            .collect();

        prop_assert_eq!(
            actual_texts,
            expected_texts,
            "content/order mismatch for {:?}",
            provider
        );

        // Every generated tool call preserves its tool_name in order.
        let expected_tools: Vec<String> = turns
            .iter()
            .filter_map(|t| match t {
                SyntheticTurn::ToolCall { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        let actual_tools: Vec<String> = parsed
            .events
            .iter()
            .filter_map(|ev| {
                if ev.role == Role::Assistant {
                    ev.tool_name.clone()
                } else {
                    None
                }
            })
            .collect();
        prop_assert_eq!(
            actual_tools,
            expected_tools,
            "tool call order/name mismatch for {:?}",
            provider
        );
    }
}

// ---------------------------------------------------------------------------
// Property 5: Direct invariants on `extract_assistant_events` & continuation wrapper
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum AssistantBlock {
    Text(String),
    WhitespaceText(String),
    ToolUse {
        id: String,
        name: String,
        obj_input: bool,
    },
    Thinking(String),
    RedactedThinking,
    Unknown(String),
}

fn arb_assistant_blocks() -> impl Strategy<Value = Vec<AssistantBlock>> {
    prop::collection::vec(
        prop_oneof![
            arb_message_text().prop_map(AssistantBlock::Text),
            "[ \t\n]{0,6}".prop_map(AssistantBlock::WhitespaceText),
            ("[a-z0-9]{0,8}", arb_tool_name(), any::<bool>()).prop_map(|(id, name, obj_input)| {
                AssistantBlock::ToolUse {
                    id,
                    name,
                    obj_input,
                }
            }),
            prop_oneof![Just(String::new()), arb_message_text()].prop_map(AssistantBlock::Thinking),
            Just(AssistantBlock::RedactedThinking),
            "[a-z_]{1,12}".prop_map(AssistantBlock::Unknown),
        ],
        0..10,
    )
}

proptest! {
    #![proptest_config(proptest_config(96))]

    #[test]
    fn proptest_extract_assistant_events_never_panics_arbitrary_str(
        content in "\\PC{0,256}",
        stop_reason in prop::option::of("[a-z_]{0,16}"),
    ) {
        let mut events = Vec::new();
        let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        extract_assistant_events(
            &content,
            stop_reason.as_deref(),
            "sess-1",
            "msg-1",
            ts,
            42,
            &content,
            &mut events,
        );
        // At most one event carries raw_line.
        let raw_line_count = events.iter().filter(|e| e.raw_line.is_some()).count();
        prop_assert!(raw_line_count <= 1);
    }

    #[test]
    fn proptest_extract_assistant_events_structured_invariants(
        blocks in arb_assistant_blocks(),
        stop_reason in prop::option::of(prop_oneof![
            Just("end_turn".to_string()),
            Just("tool_use".to_string()),
            Just("max_tokens".to_string()),
        ]),
    ) {
        let json_blocks: Vec<Value> = blocks
            .iter()
            .enumerate()
            .map(|(i, b)| match b {
                AssistantBlock::Text(t) | AssistantBlock::WhitespaceText(t) => {
                    json!({ "type": "text", "text": t })
                }
                AssistantBlock::ToolUse { id, name, obj_input } => json!({
                    "type": "tool_use",
                    "id": if id.is_empty() { "".to_string() } else { format!("tu_{i}_{id}") },
                    "name": name,
                    "input": if *obj_input { json!({ "k": i }) } else { json!([1, 2, 3]) }
                }),
                AssistantBlock::Thinking(t) => json!({ "type": "thinking", "thinking": t }),
                AssistantBlock::RedactedThinking => json!({ "type": "redacted_thinking", "data": "enc" }),
                AssistantBlock::Unknown(kind) => {
                    let safe_kind = if matches!(kind.as_str(), "text" | "tool_use" | "thinking" | "redacted_thinking") {
                        "custom_other"
                    } else {
                        kind.as_str()
                    };
                    json!({ "type": safe_kind, "text": "ignored" })
                }
            })
            .collect();

        let content_str = serde_json::to_string(&json_blocks).unwrap();
        let ts = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
        let mut events = Vec::new();
        extract_assistant_events(
            &content_str,
            stop_reason.as_deref(),
            "sess-1",
            "msg-1",
            ts,
            128,
            "raw-line-sentinel",
            &mut events,
        );

        let expected_emitted: usize = blocks
            .iter()
            .filter(|b| match b {
                AssistantBlock::Text(t) => !t.trim().is_empty(),
                AssistantBlock::WhitespaceText(_) | AssistantBlock::Unknown(_) => false,
                AssistantBlock::ToolUse { .. }
                | AssistantBlock::Thinking(_)
                | AssistantBlock::RedactedThinking => true,
            })
            .count();

        prop_assert_eq!(events.len(), expected_emitted);

        // Exactly the first event carries `raw_line`, rest are `None`.
        for (idx, ev) in events.iter().enumerate() {
            if idx == 0 {
                prop_assert_eq!(ev.raw_line.as_deref(), Some("raw-line-sentinel"));
            } else {
                prop_assert!(ev.raw_line.is_none());
            }
            prop_assert_eq!(ev.source_offset, 128);
            prop_assert_eq!(ev.timestamp, ts);
        }

        // All generated texts survive verbatim in order.
        let expected_texts: Vec<&str> = blocks
            .iter()
            .filter_map(|b| match b {
                AssistantBlock::Text(t) if !t.trim().is_empty() => Some(t.as_str()),
                _ => None,
            })
            .collect();
        let actual_texts: Vec<&str> = events
            .iter()
            .filter_map(|ev| {
                if ev.role == Role::Assistant && ev.tool_name.is_none() {
                    ev.content_text.as_deref()
                } else {
                    None
                }
            })
            .collect();
        prop_assert_eq!(actual_texts, expected_texts);

        // Tool inputs are kept iff the input was a JSON object.
        let expected_tool_flags: Vec<(&str, bool)> = blocks
            .iter()
            .filter_map(|b| match b {
                AssistantBlock::ToolUse { name, obj_input, .. } => {
                    Some((name.as_str(), *obj_input))
                }
                _ => None,
            })
            .collect();
        let actual_tool_flags: Vec<(&str, bool)> = events
            .iter()
            .filter_map(|ev| {
                ev.tool_name
                    .as_deref()
                    .map(|name| (name, ev.tool_input_json.is_some()))
            })
            .collect();
        prop_assert_eq!(actual_tool_flags, expected_tool_flags);
    }

    #[test]
    fn proptest_strip_continuation_wrapper_roundtrip_and_safety(
        brief in "[a-zA-Z0-9 \n<>/_-]{0,80}",
        user_msg in "[a-zA-Z0-9 .,!?-]{1,60}",
        arbitrary in "\\PC{0,128}",
    ) {
        // Never panics on arbitrary text.
        let _ = strip_longhouse_continuation_wrapper(&arbitrary);

        // Wrapped message round-trips cleanly even when the brief contains
        // quoted wrapper tags.
        let wrapped = format!(
            "<longhouse_continuation_context>\n{brief}\n</longhouse_continuation_context>\n<longhouse_user_message>\n{user_msg}\n</longhouse_user_message>"
        );
        let stripped = strip_longhouse_continuation_wrapper(&wrapped);
        prop_assert_eq!(stripped, Some(user_msg.as_str()));
    }
}

// ---------------------------------------------------------------------------
// Deterministic regression tests for bugs shrunk by proptest
// ---------------------------------------------------------------------------

/// Regression test for the shrunk counterexample found by
/// `proptest_parser_streaming_chunk_equivalence_all_providers`:
/// `parse_buffered` previously opened `source.reader(offset, u64::MAX)` instead
/// of bounding the reader to `end_limit`, so a mid-line `end_limit` (e.g. byte 1
/// of a 182-byte Claude line) read past `end_limit`, emitted the line, and
/// advanced `last_good_offset` past `end_limit` (disagreeing with `parse_large_file`).
#[test]
fn regression_parse_buffered_respects_mid_line_end_limit() {
    let body = render_provider_jsonl(
        JsonlProvider::Claude,
        &[SyntheticTurn::UserText("A".to_string())],
        None,
    );
    let source = MemorySource::new(JsonlProvider::Claude.identity(), body.clone());
    let witness = FixedWitness::new(true);

    // Mid-line cut at byte 1 must not consume the line or advance past 1.
    let bounded = parse_source(&source, &witness, 0, Some(1), Some("claude")).unwrap();
    assert_eq!(bounded.last_good_offset, 0);
    assert!(bounded.events.is_empty());

    let (buffered, large) =
        parse_buffered_and_large_for_test(&source, &witness, 0, Some(1), Some("claude")).unwrap();
    assert_eq!(buffered.last_good_offset, 0);
    assert_eq!(large.last_good_offset, 0);
    assert!(buffered.events.is_empty());
    assert!(large.events.is_empty());

    // Continuing from offset 0 with end_limit = full length parses the line cleanly.
    let full = parse_source(
        &source,
        &witness,
        0,
        Some(body.len() as u64),
        Some("claude"),
    )
    .unwrap();
    assert_eq!(full.last_good_offset, body.len() as u64);
    assert_eq!(full.events.len(), 1);
    assert_eq!(full.events[0].content_text.as_deref(), Some("A"));
}
