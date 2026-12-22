//! Golden file tests for the session parser.
//!
//! Invokes `longhouse-engine parse --dump-events` and snapshots the output
//! as a committed `*.expected.json` file. Only stable contract fields are
//! retained (role, raw_type, content_text, tool_name, item) — unstable fields like
//! uuid and fallback-generated timestamps are stripped before comparison so
//! that fixture evolution doesn't cause spurious failures.
//!
//! # Regenerating snapshots
//!
//! ```bash
//! UPDATE_GOLDENS=1 cargo test -p longhouse-engine --test golden_parser_contract
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

use pretty_assertions::assert_eq;
use serde::{Deserialize, Serialize};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Snapshot types — only stable contract fields
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct SnapshotEvent {
    kind: String,
    role: String,
    raw_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    action_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_input_json: Option<Value>,
    /// Canonical item facts: phase and its source, reasoning visibility, tool
    /// intent, turn end reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    item: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct Snapshot {
    event_count: usize,
    events: Vec<SnapshotEvent>,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn engine_bin() -> PathBuf {
    // Always use the repo-local binary — never the one on PATH.
    // Prefer Cargo's freshly-built test binary, but fall back to the
    // release artifact for standalone snapshot refresh/debug flows.
    if let Some(bin) = option_env!("CARGO_BIN_EXE_longhouse-engine") {
        let path = PathBuf::from(bin);
        if path.exists() {
            return path;
        }
    }

    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("engine/ must live below the repo root")
                .join(".build")
                .join("cargo-target")
        })
        .join("release")
        .join("longhouse-engine")
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

fn parse_to_snapshot(input_path: &Path) -> Snapshot {
    parse_to_snapshot_with_provider(input_path, None)
}

/// The engine's parsed events for a transcript, one JSON value each, exactly
/// as `longhouse-engine parse --dump-events` prints them.
fn dump_events(input_path: &Path, provider: Option<&str>) -> Vec<Value> {
    let bin = engine_bin();
    assert!(
        bin.exists(),
        "Engine binary not found at {}. Run `make test-engine` or build through scripts/build/cargo.py.",
        bin.display()
    );

    let mut cmd = Command::new(&bin);
    cmd.args(["parse", "--dump-events"]);
    if let Some(provider) = provider {
        cmd.args(["--provider", provider]);
    }
    let output = cmd
        .arg(input_path)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run engine: {}", e));

    assert!(
        output.status.success(),
        "Engine parse failed for {}:\n{}",
        input_path.display(),
        String::from_utf8_lossy(&output.stderr)
    );

    // stderr has human-readable summary; stdout has one JSON event per line
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("Invalid event JSON: {}\nLine: {}", e, line))
        })
        .collect()
}

fn parse_to_snapshot_with_provider(input_path: &Path, provider: Option<&str>) -> Snapshot {
    let mut events: Vec<SnapshotEvent> = Vec::new();

    for v in dump_events(input_path, provider) {
        let raw_type = v["raw_type"].as_str().unwrap_or("").to_string();
        let action_kind = action_kind_for_raw_type(&raw_type);

        events.push(SnapshotEvent {
            kind: if action_kind.is_some() {
                "action".to_string()
            } else {
                "event".to_string()
            },
            role: v["role"].as_str().unwrap_or("").to_string(),
            raw_type,
            action_kind,
            content_text: v["content_text"].as_str().map(|s| s.to_string()),
            tool_name: v["tool_name"].as_str().map(|s| s.to_string()),
            tool_input_json: if v["tool_input_json"].is_null() {
                None
            } else {
                Some(v["tool_input_json"].clone())
            },
            item: v.get("item").filter(|item| !item.is_null()).cloned(),
        });
    }

    Snapshot {
        event_count: events.len(),
        events,
    }
}

fn action_kind_for_raw_type(raw_type: &str) -> Option<String> {
    match raw_type {
        "codex_turn_interrupted" | "codex_turn_interrupted_marker" => {
            Some("turn_interrupted".to_string())
        }
        _ => None,
    }
}

fn run_golden_test(input_path: &Path, expected_path: &Path) {
    run_golden_test_with_provider(input_path, expected_path, None)
}

fn run_golden_test_with_provider(input_path: &Path, expected_path: &Path, provider: Option<&str>) {
    let actual = parse_to_snapshot_with_provider(input_path, provider);

    if std::env::var("UPDATE_GOLDENS").is_ok() {
        let json = serde_json::to_string_pretty(&actual).expect("serialize snapshot");
        std::fs::write(expected_path, json + "\n").expect("write golden file");
        println!("Updated golden: {}", expected_path.display());
        return;
    }

    assert!(
        expected_path.exists(),
        "Golden file missing: {}\nRun: UPDATE_GOLDENS=1 cargo test -p longhouse-engine --test golden_parser_contract",
        expected_path.display()
    );

    let expected_json = std::fs::read_to_string(expected_path).expect("read golden file");
    let expected: Snapshot = serde_json::from_str(&expected_json).expect("parse golden file");

    assert_eq!(expected, actual);
}

// ---------------------------------------------------------------------------
// Golden tests — one per provider
// ---------------------------------------------------------------------------

#[test]
fn golden_claude_basic() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_test(&base.join("basic.jsonl"), &base.join("basic.expected.json"));
}

#[test]
fn golden_claude_task_notification() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_test(
        &base.join("task_notification.jsonl"),
        &base.join("task_notification.expected.json"),
    );
}

#[test]
fn claude_preserves_parent_links_for_sibling_head_projection() {
    let path = fixtures_dir()
        .join("golden")
        .join("claude")
        .join("branch_siblings.jsonl");
    let output = Command::new(engine_bin())
        .args(["parse", "--dump-events"])
        .arg(path)
        .output()
        .expect("run engine parser");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events: Vec<Value> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("parse event JSON"))
        .collect();
    let users: Vec<(&str, Option<&str>)> = events
        .iter()
        .filter(|event| event["role"] == "user")
        .map(|event| {
            (
                event["uuid"].as_str().expect("user uuid"),
                event["parent_uuid"].as_str(),
            )
        })
        .collect();

    assert_eq!(
        users,
        vec![
            ("root-0000-0000-0000-000000000001", None),
            (
                "abandoned-0000-0000-0000-000000000003",
                Some("assistant-0000-0000-0000-000000000002")
            ),
            (
                "resend-0000-0000-0000-000000000004",
                Some("assistant-0000-0000-0000-000000000002")
            ),
            (
                "followup-0000-0000-0000-000000000005",
                Some("resend-0000-0000-0000-000000000004")
            ),
        ]
    );
}

#[test]
fn golden_codex_basic() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_test(&base.join("basic.jsonl"), &base.join("basic.expected.json"));
}

#[test]
fn golden_codex_search_tools() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_test(
        &base.join("search_tools.jsonl"),
        &base.join("search_tools.expected.json"),
    );
}

#[test]
fn golden_codex_turn_interrupted() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_test(
        &base.join("turn_interrupted.jsonl"),
        &base.join("turn_interrupted.expected.json"),
    );
}

/// Codex `/goal` (from a real rollout, objective and replies replaced): the
/// goal and its status changes are `session.goal` facts from
/// `thread_goal_updated`, and the goal continuation Codex sends as a user
/// message before each goal turn is a system row with its whole text, not a
/// prompt and not dropped.
#[test]
fn golden_codex_goal() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_test(&base.join("goal.jsonl"), &base.join("goal.expected.json"));
    run_golden_facts_test(
        &base.join("goal.jsonl"),
        &base.join("goal.facts.expected.json"),
    );
    let snapshot = parse_to_snapshot(&base.join("goal.jsonl"));
    let goal_rows: Vec<_> = snapshot
        .events
        .iter()
        .filter(|event| {
            event
                .content_text
                .as_deref()
                .is_some_and(|text| text.starts_with("<codex_internal_context source=\"goal\">"))
        })
        .collect();
    assert_eq!(goal_rows.len(), 1);
    assert_eq!(goal_rows[0].role, "system");
    assert!(snapshot.events.iter().all(|event| event.role != "user"));
    let goals: Vec<_> = parse_to_facts_snapshot(&base.join("goal.jsonl"))
        .facts
        .into_iter()
        .filter(|fact| fact.kind == "session.goal")
        .map(|fact| fact.payload["status"].clone())
        .collect();
    assert_eq!(goals, vec![Value::from("active"), Value::from("paused")]);
}

#[test]
fn golden_antigravity_legacy_json_basic() {
    let base = fixtures_dir()
        .join("golden")
        .join("antigravity_legacy_json");
    run_golden_test(&base.join("basic.json"), &base.join("basic.expected.json"));
}

/// A legacy `logs.json` (real shape from 2025-06, text replaced) holds every
/// CLI session of one project, each numbering its messages from 0. Every
/// prompt is a row under its own id; the first session's ids are unchanged.
#[test]
fn golden_antigravity_legacy_logs_name_each_session_message() {
    let base = fixtures_dir()
        .join("golden")
        .join("antigravity_legacy_json");
    let input = base.join("logs.json");
    run_golden_test(&input, &base.join("logs.expected.json"));
    let events = dump_events(&input, Some("antigravity"));
    assert_eq!(events.len(), 8, "every prompt is a row");
    let ids: std::collections::HashSet<&str> = events
        .iter()
        .filter_map(|event| event["uuid"].as_str())
        .collect();
    assert_eq!(ids.len(), 8, "three sessions' message 0 are three rows");
    let first = uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        b"gemini:5f1c2a40-0000-4000-8000-000000000001:0",
    )
    .to_string();
    assert_eq!(events[0]["uuid"], first.as_str());
}

// ---------------------------------------------------------------------------
// Provider facts — the side channel beside the transcript
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct SnapshotFact {
    kind: String,
    at: String,
    source_offset: u64,
    payload: Value,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct FactsSnapshot {
    fact_count: usize,
    facts: Vec<SnapshotFact>,
}

fn parse_to_facts_snapshot(input_path: &Path) -> FactsSnapshot {
    parse_to_facts_snapshot_from(input_path, 0)
}

fn parse_to_facts_snapshot_from(input_path: &Path, offset: u64) -> FactsSnapshot {
    parse_to_facts_snapshot_with_provider(input_path, offset, None)
}

fn parse_to_facts_snapshot_with_provider(
    input_path: &Path,
    offset: u64,
    provider: Option<&str>,
) -> FactsSnapshot {
    let bin = engine_bin();
    let mut cmd = Command::new(&bin);
    cmd.args(["parse", "--dump-facts", "--offset", &offset.to_string()]);
    if let Some(provider) = provider {
        cmd.args(["--provider", provider]);
    }
    let output = cmd
        .arg(input_path)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run engine: {}", e));
    assert!(
        output.status.success(),
        "Engine parse failed for {}:\n{}",
        input_path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let facts = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let v: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("Invalid fact JSON: {}\nLine: {}", e, line));
            SnapshotFact {
                kind: v["kind"].as_str().unwrap_or("").to_string(),
                at: v["at"].as_str().unwrap_or("").to_string(),
                source_offset: v["source_offset"].as_u64().unwrap_or(0),
                payload: v["payload"].clone(),
            }
        })
        .collect::<Vec<_>>();
    FactsSnapshot {
        fact_count: facts.len(),
        facts,
    }
}

fn run_golden_facts_test(input_path: &Path, expected_path: &Path) {
    let actual = parse_to_facts_snapshot(input_path);
    if std::env::var("UPDATE_GOLDENS").is_ok() {
        let json = serde_json::to_string_pretty(&actual).expect("serialize facts snapshot");
        std::fs::write(expected_path, json + "\n").expect("write golden facts file");
        println!("Updated golden facts: {}", expected_path.display());
        return;
    }
    assert!(
        expected_path.exists(),
        "Golden facts file missing: {}. Run with UPDATE_GOLDENS=1 to create it.",
        expected_path.display()
    );
    let expected_json = std::fs::read_to_string(expected_path).expect("read golden facts file");
    let expected: FactsSnapshot =
        serde_json::from_str(&expected_json).expect("parse golden facts file");
    assert_eq!(expected, actual);
}

/// Antigravity's own records carry usage (on the planner step), the model's
/// reasoning, the failed model calls and the compaction checkpoint. Each must
/// reach the facts side channel or the render stream, never be dropped.
#[test]
fn golden_antigravity_native_facts_and_thinking() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_facts_test(
        &base.join("native.jsonl"),
        &base.join("native.facts.expected.json"),
    );
    let events = parse_to_snapshot(&base.join("native.jsonl"));
    assert!(
        events
            .events
            .iter()
            .any(|event| event.raw_type == "antigravity_thinking"),
        "planner thinking must become a render event"
    );
    assert!(
        events
            .events
            .iter()
            .all(|event| event.raw_type != "antigravity_error"),
        "ERROR_MESSAGE is a fact, not a render event"
    );
}

/// The planner's `thinking` is a render event, the way Pi's thinking blocks are.
#[test]
fn golden_antigravity_thinking() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_test(
        &base.join("thinking.jsonl"),
        &base.join("thinking.expected.json"),
    );
    let events = parse_to_snapshot(&base.join("thinking.jsonl"));
    assert!(events
        .events
        .iter()
        .any(|event| event.raw_type == "antigravity_thinking"));
}

/// A Claude turn ends on a `system/turn_duration` line the transcript never
/// shows. The parser must surface it as a provider fact, not a render event,
/// with the provider's own wall-clock accounting intact.
#[test]
fn golden_claude_turn_duration_facts() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_facts_test(
        &base.join("turn_duration.jsonl"),
        &base.join("turn_duration.facts.expected.json"),
    );
    // The same fixture must not leak the fact line into the event stream.
    let events = parse_to_snapshot(&base.join("turn_duration.jsonl"));
    assert!(
        events
            .events
            .iter()
            .all(|event| event.raw_type != "turn_duration"),
        "turn_duration must not become a render event"
    );
}

/// The provider's own title and its away recap are facts, not transcript
/// rows: the title has no clock, the recap sheds its terminal chrome.
#[test]
fn golden_claude_recap_and_title_facts() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_facts_test(
        &base.join("recap_title.jsonl"),
        &base.join("recap_title.facts.expected.json"),
    );
    let events = parse_to_snapshot(&base.join("recap_title.jsonl"));
    assert_eq!(
        events.event_count, 3,
        "only the user and assistant rows and the turn end are events"
    );
}

/// Codex closes a turn on `task_complete` (or `turn_aborted`, which unlike
/// Claude still carries the duration). The usage fact is stamped on that same
/// line from the last `token_count`, with the model and effort the turn's
/// `turn_context` named, and Codex's own context accounting (`total_tokens`)
/// rather than a sum of overlapping input classes. Stream and terminal errors
/// and the compaction record are facts beside the transcript.
#[test]
fn golden_codex_turn_signal_facts() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_facts_test(
        &base.join("rollout-turn_signals.jsonl"),
        &base.join("rollout-turn_signals.facts.expected.json"),
    );
    let events = parse_to_snapshot(&base.join("rollout-turn_signals.jsonl"));
    assert!(
        events.events.iter().all(|event| !matches!(
            event.raw_type.as_str(),
            "task_complete" | "token_count" | "turn_context" | "stream_error"
        )),
        "turn signal lines must not become render events"
    );
    let compacted_events: Vec<_> = events
        .events
        .iter()
        .filter(|event| event.raw_type == "compacted")
        .collect();
    assert_eq!(compacted_events.len(), 1);
    assert_eq!(compacted_events[0].role, "system");
    assert_eq!(
        compacted_events[0].content_text.as_deref(),
        Some("Conversation compacted")
    );
    // The third turn was stopped before any model call reported tokens: it
    // closes with a duration and no usage, never the previous turn's counts
    // relabelled with this turn's model.
    let facts = parse_to_facts_snapshot(&base.join("rollout-turn_signals.jsonl"));
    let durations = facts
        .facts
        .iter()
        .filter(|f| f.kind == "turn.duration")
        .count();
    let usages = facts
        .facts
        .iter()
        .filter(|f| f.kind == "step.usage")
        .count();
    assert_eq!((durations, usages), (3, 2));
    let stopped = facts
        .facts
        .iter()
        .find(|f| f.kind == "turn.duration" && f.payload["duration_ms"] == 4800)
        .expect("the stopped third turn has a duration");
    assert!(
        !facts
            .facts
            .iter()
            .any(|f| f.kind == "step.usage" && f.source_offset == stopped.source_offset),
        "a turn without token_count yields no usage fact"
    );
}

/// The engine resumes mid-file. When the batch starts on the closing line,
/// the turn's `turn_context` and `token_count` lie before the offset; the
/// parser replays them from a bounded window so the usage fact is unchanged.
#[test]
fn golden_codex_facts_survive_incremental_resume() {
    let base = fixtures_dir().join("golden").join("codex");
    let path = base.join("rollout-turn_signals.jsonl");
    let bytes = std::fs::read(&path).expect("read fixture");
    let needle = b"\"type\":\"task_complete\"";
    let hit = bytes
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("fixture has a task_complete line");
    let line_start = bytes[..hit]
        .iter()
        .rposition(|&b| b == b'\n')
        .map(|nl| nl + 1)
        .unwrap_or(0) as u64;
    let full = parse_to_facts_snapshot(&path);
    let resumed = parse_to_facts_snapshot_from(&path, line_start);
    let full_at_offset = full
        .facts
        .iter()
        .filter(|fact| fact.source_offset == line_start)
        .cloned()
        .collect::<Vec<_>>();
    let resumed_at_offset = resumed
        .facts
        .iter()
        .filter(|fact| fact.source_offset == line_start)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(full_at_offset, resumed_at_offset);
    let usage = resumed_at_offset
        .iter()
        .find(|fact| fact.kind == "step.usage")
        .expect("resume still yields the usage fact");
    assert_eq!(usage.payload["model"], "gpt-5.6-luna");
    assert_eq!(usage.payload["effort"], "xhigh");
    assert_eq!(usage.payload["context_tokens"], 25210);
}

/// Usage lands once per turn on the line that ends it, never on tool-use
/// hops; API retries and compaction accounting are facts beside the same
/// compaction system event the transcript already shows.
#[test]
fn golden_claude_usage_error_and_compaction_facts() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_facts_test(
        &base.join("usage_errors_compaction.jsonl"),
        &base.join("usage_errors_compaction.facts.expected.json"),
    );
    let events = parse_to_snapshot(&base.join("usage_errors_compaction.jsonl"));
    assert!(
        events
            .events
            .iter()
            .any(|event| event.raw_type == "compact_boundary"),
        "the compaction boundary stays a visible system event"
    );
}

// ---------------------------------------------------------------------------
// Canonical item facts: message.phase, step.thinking, turn.end, tool.intent
// ---------------------------------------------------------------------------

fn items_of(snapshot: &Snapshot) -> Vec<&Value> {
    snapshot
        .events
        .iter()
        .filter_map(|event| event.item.as_ref())
        .collect()
}

fn has_item(snapshot: &Snapshot, expected: Value) -> bool {
    items_of(snapshot).into_iter().any(|item| *item == expected)
}

/// Claude: the stop reason of the message carrying each text block splits
/// commentary from the answer; a signature-only thinking block is withheld
/// reasoning; `turn_duration` ends a turn and an interrupt marker ends one
/// interrupted; a tool call's `description` is its intent.
#[test]
fn golden_claude_items() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_test(&base.join("items.jsonl"), &base.join("items.expected.json"));
    let snapshot = parse_to_snapshot(&base.join("items.jsonl"));
    for expected in [
        serde_json::json!({"phase": "commentary", "phase_source": "derived"}),
        serde_json::json!({"phase": "final", "phase_source": "derived"}),
        serde_json::json!({"kind": "reasoning", "visibility": "withheld"}),
        serde_json::json!({"kind": "reasoning", "visibility": "full"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "completed"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "interrupted"}),
        serde_json::json!({"intent": "Run the test suite"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// Codex labels the phase itself; reasoning is encrypted (withheld) unless a
/// summary is shared; `task_complete` and `turn_aborted` end turns. Codex
/// tool calls carry no intent.
#[test]
fn golden_codex_items() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_test(
        &base.join("rollout-items.jsonl"),
        &base.join("rollout-items.expected.json"),
    );
    let snapshot = parse_to_snapshot(&base.join("rollout-items.jsonl"));
    for expected in [
        serde_json::json!({"phase": "commentary", "phase_source": "native"}),
        serde_json::json!({"phase": "final", "phase_source": "native"}),
        serde_json::json!({"kind": "reasoning", "visibility": "withheld"}),
        serde_json::json!({"kind": "reasoning", "visibility": "summary"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "completed"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "interrupted"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// Pi: `stopReason` splits commentary (`toolUse`) from the answer (`stop`) and
/// says why a turn ended. Pi tool calls carry no intent.
#[test]
fn golden_pi_items() {
    let base = fixtures_dir().join("golden").join("pi");
    run_golden_test(&base.join("items.jsonl"), &base.join("items.expected.json"));
    let snapshot = parse_to_snapshot(&base.join("items.jsonl"));
    for expected in [
        serde_json::json!({"phase": "commentary", "phase_source": "derived"}),
        serde_json::json!({"phase": "final", "phase_source": "derived"}),
        serde_json::json!({"kind": "reasoning", "visibility": "full"}),
        // A signature with no text: withheld, not dropped.
        serde_json::json!({"kind": "reasoning", "visibility": "withheld"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "completed"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "aborted"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// OMP as Pi, and each call states its purpose (`intent`, or `arguments.i`).
#[test]
fn golden_omp_items() {
    let base = fixtures_dir().join("golden").join("omp");
    run_golden_test(&base.join("items.jsonl"), &base.join("items.expected.json"));
    let snapshot = parse_to_snapshot(&base.join("items.jsonl"));
    for expected in [
        serde_json::json!({"phase": "commentary", "phase_source": "derived"}),
        serde_json::json!({"phase": "final", "phase_source": "derived"}),
        serde_json::json!({"kind": "reasoning", "visibility": "full"}),
        serde_json::json!({"kind": "reasoning", "visibility": "withheld"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "completed"}),
        serde_json::json!({"intent": "Run the test suite"}),
        serde_json::json!({"intent": "Read the notes"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// Antigravity: a planner step that calls tools is commentary and one that
/// calls none is the answer (derived); `toolSummary` is the call's intent.
#[test]
fn golden_antigravity_items() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_test(
        &base.join("native.jsonl"),
        &base.join("native.expected.json"),
    );
    let snapshot = parse_to_snapshot(&base.join("native.jsonl"));
    for expected in [
        serde_json::json!({"phase": "final", "phase_source": "derived"}),
        serde_json::json!({"kind": "reasoning", "visibility": "full"}),
        serde_json::json!({"intent": "Sleep 6 seconds"}),
        // A finished answer-only planner ends its turn; a CANCELED one was stopped.
        serde_json::json!({"kind": "turn_end", "end_reason": "completed"}),
        serde_json::json!({"kind": "turn_end", "end_reason": "interrupted"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// Antigravity background tasks: a backgrounded call's handle, progress
/// pings, a timer that fires, a kill, a kill that errors, cancel and finish
/// notices, a record written twice (adjacent and out of order), a hook
/// injection and a failed model call.
#[test]
fn golden_antigravity_background_tasks() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_test(
        &base.join("background.jsonl"),
        &base.join("background.expected.json"),
    );
    run_golden_facts_test(
        &base.join("background.jsonl"),
        &base.join("background.facts.expected.json"),
    );
    let snapshot = parse_to_snapshot(&base.join("background.jsonl"));
    let tool_names: Vec<_> = snapshot
        .events
        .iter()
        .filter_map(|event| event.tool_name.as_deref())
        .collect();
    assert!(
        !tool_names
            .iter()
            .any(|name| *name == "system-message" || *name == "generic"),
        "hook injections and duplicate records must not become tool rows: {tool_names:?}"
    );
    let notices = snapshot
        .events
        .iter()
        .filter(|event| event.raw_type == "antigravity_task_notification")
        .count();
    assert_eq!(
        notices, 3,
        "timer fire, cancel and finish are task notices; a progress ping is not"
    );
    for expected in [
        serde_json::json!({"outcome": "background"}),
        serde_json::json!({"outcome": "failed"}),
    ] {
        assert!(has_item(&snapshot, expected.clone()), "missing {expected}");
    }
}

/// Antigravity: one conversation ran twice at once after a server restart
/// (real records of a worker, 2026-12-07, text replaced), and both runs
/// appended to one transcript, each numbering steps from where the
/// conversation stood. Every record is real work, so every record is a row;
/// the later of two under one step index takes an id from its byte offset,
/// and a background-task handle written twice is still read once.
#[test]
fn golden_antigravity_branched_steps() {
    let base = fixtures_dir().join("golden").join("antigravity");
    let input = base.join("branched.jsonl");
    run_golden_test(&input, &base.join("branched.expected.json"));
    let events = dump_events(&input, None);
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|event| event["uuid"].as_str())
        .collect();
    let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
    assert_eq!(
        unique.len(),
        ids.len(),
        "a reused step index names two rows: {ids:?}"
    );
    let offsets: std::collections::HashSet<u64> = events
        .iter()
        .filter_map(|event| event["source_offset"].as_u64())
        .collect();
    let lines = std::fs::read_to_string(&input).unwrap().lines().count();
    assert_eq!(
        offsets.len(),
        lines - 1,
        "every record but the copy is served"
    );
    let reused = ids.iter().filter(|id| id.contains("-at-")).count();
    assert!(
        reused >= 20,
        "the second run's steps carry offset ids: {reused}"
    );
    // A reused planner's calls pair with the results that follow it.
    let calls: std::collections::HashSet<&str> = events
        .iter()
        .filter(|event| event["tool_name"].is_string() && event["role"] == "assistant")
        .filter_map(|event| event["tool_call_id"].as_str())
        .collect();
    assert_eq!(
        calls.len(),
        events
            .iter()
            .filter(|event| event["raw_type"] == "antigravity_tool_call")
            .count(),
        "every call has its own id"
    );
}

/// Antigravity: a message the user sends while a step is still running is
/// stamped when it is sent but written at the next step_index, after that
/// step's results. Served order is (time, source position); it must be the
/// provider's step order, with the steer after the results before it.
#[test]
fn golden_antigravity_steer_sorts_at_its_step() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_test(&base.join("steer.jsonl"), &base.join("steer.expected.json"));
    let events = dump_events(&base.join("steer.jsonl"), None);
    let key = |event: &Value| {
        (
            event["timestamp"].as_str().unwrap_or_default().to_string(),
            event["source_offset"].as_u64().unwrap_or_default(),
        )
    };
    let mut served = events.iter().collect::<Vec<_>>();
    served.sort_by_key(|event| key(event));
    let order = |rows: &[&Value]| {
        rows.iter()
            .map(|event| event["uuid"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        order(&served),
        order(&events.iter().collect::<Vec<_>>()),
        "served order must be step order"
    );
    let steer = events
        .iter()
        .find(|event| event["uuid"] == "antigravity-step-4-user")
        .expect("the steer is a user row");
    // Timed at the step the provider put ahead of it, not before it.
    assert_eq!(steer["timestamp"], "2026-12-10T16:20:55Z");
}

#[test]
fn golden_claude_fidelity_signals() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_test(
        &base.join("claude_fidelity_signals.jsonl"),
        &base.join("claude_fidelity_signals.expected.json"),
    );
}

#[test]
fn golden_claude_fidelity_signals_facts() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_facts_test(
        &base.join("claude_fidelity_signals.jsonl"),
        &base.join("claude_fidelity_signals.facts.expected.json"),
    );
}

#[test]
fn golden_antigravity_checklist_facts() {
    let base = fixtures_dir().join("golden").join("antigravity");
    run_golden_facts_test(
        &base.join("checklist.jsonl"),
        &base.join("checklist.facts.expected.json"),
    );
}

#[test]
fn golden_claude_checklist_facts() {
    let base = fixtures_dir().join("golden").join("claude");
    run_golden_facts_test(
        &base.join("checklist.jsonl"),
        &base.join("checklist.facts.expected.json"),
    );
}

#[test]
fn golden_codex_checklist_facts() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_facts_test(
        &base.join("checklist.jsonl"),
        &base.join("checklist.facts.expected.json"),
    );
}

/// Codex writes the exact text of every command it ran beside the script that
/// ran it. A record with no start time cannot be joined to a script, and an
/// empty command says nothing: neither is a fact.
#[test]
fn golden_codex_executed_command_facts() {
    let base = fixtures_dir().join("golden").join("codex");
    run_golden_facts_test(
        &base.join("executed-commands.jsonl"),
        &base.join("executed-commands.facts.expected.json"),
    );
}

// Cursor's checklist facts need the store's session anchor, which this CLI
// harness cannot supply: src/pipeline/source.rs
// cursor_checklist_facts_order_from_the_store_anchor.

/// OMP 19 goal mode with a Cursor-backed turn: the goal and its progress come
/// from `mode_change`, leaving goal mode clears it, and the checklist arrives
/// live from `user_todo_edit` before the turn's final message is written.
#[test]
fn golden_omp_goal_live_turn_facts() {
    let base = fixtures_dir().join("golden").join("omp");
    run_golden_test_with_provider(
        &base.join("goal-live-turn.jsonl"),
        &base.join("goal-live-turn.expected.json"),
        Some("omp"),
    );
    // Each started tool is a provisional call row before the final message
    // repeats it as the complete call.
    let snapshot = parse_to_snapshot_with_provider(&base.join("goal-live-turn.jsonl"), Some("omp"));
    let starts: Vec<_> = snapshot
        .events
        .iter()
        .filter(|event| event.raw_type == "omp_tool_execution_start")
        .collect();
    assert_eq!(starts.len(), 2);
    for event in starts {
        assert_eq!(event.role, "assistant");
        assert_eq!(event.item, Some(serde_json::json!({"kind": "tool_start"})));
    }
    let input_path = base.join("goal-live-turn.jsonl");
    let expected_path = base.join("goal-live-turn.facts.expected.json");
    let actual = parse_to_facts_snapshot_with_provider(&input_path, 0, Some("omp"));
    if std::env::var("UPDATE_GOLDENS").is_ok() {
        let json = serde_json::to_string_pretty(&actual).expect("serialize facts snapshot");
        std::fs::write(&expected_path, json + "\n").expect("write golden facts file");
        return;
    }
    let expected_json = std::fs::read_to_string(&expected_path).expect("read golden facts file");
    let expected: FactsSnapshot =
        serde_json::from_str(&expected_json).expect("parse golden facts file");
    assert_eq!(expected, actual);
}

/// OMP 19.4.9 records a background job's last frame as `custom/job_result`
/// after the call's own result said only that the job started. The frame is a
/// second tool result on the same call id, so the card settles with the job's
/// output, as it does in OMP's own transcript.
#[test]
fn golden_omp_background_job_result() {
    let base = fixtures_dir().join("golden").join("omp");
    run_golden_test_with_provider(
        &base.join("background-job-result.jsonl"),
        &base.join("background-job-result.expected.json"),
        Some("omp"),
    );
    let events = dump_events(&base.join("background-job-result.jsonl"), Some("omp"));
    let results: Vec<_> = events
        .iter()
        .filter(|event| event["role"] == "tool")
        .collect();
    assert_eq!(results.len(), 2);
    assert!(results[0]["tool_call_id"]
        .as_str()
        .is_some_and(|id| id.starts_with("call_1zp5")));
    assert_eq!(results[0]["tool_call_id"], results[1]["tool_call_id"]);
    assert!(results[0]["tool_output_text"]
        .as_str()
        .is_some_and(|text| text.starts_with("Backgrounded early")));
    assert_eq!(results[1]["raw_type"], "omp_job_result");
    assert_eq!(results[1]["tool_name"], "bash");
    assert_eq!(
        results[1]["tool_output_text"],
        "SMOKE-STEP-1\nSMOKE-STEP-2\nSMOKE-STEP-3"
    );
}

#[test]
fn golden_omp_checklist_facts() {
    let base = fixtures_dir().join("golden").join("omp");
    let input_path = base.join("checklist.jsonl");
    let expected_path = base.join("checklist.facts.expected.json");
    let actual = parse_to_facts_snapshot_with_provider(&input_path, 0, Some("omp"));
    if std::env::var("UPDATE_GOLDENS").is_ok() {
        let json = serde_json::to_string_pretty(&actual).expect("serialize facts snapshot");
        std::fs::write(&expected_path, json + "\n").expect("write golden facts file");
        return;
    }
    let expected_json = std::fs::read_to_string(&expected_path).expect("read golden facts file");
    let expected: FactsSnapshot =
        serde_json::from_str(&expected_json).expect("parse golden facts file");
    assert_eq!(expected, actual);
}
