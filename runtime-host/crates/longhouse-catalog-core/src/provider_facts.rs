//! Pure functional domain rules for session provider facts, turn-end pending background
//! task sealing, and terminal task-notification extraction.
//!
//! A stopped loop is not a finished session. A turn end marks where the main
//! loop stopped (the model answered without calling a tool, or was stopped); a
//! task notice or wake can start the model again. So a turn end records what was
//! still running at that point, and the record is never restated from live
//! state: catalogd seals it when it writes the end (`pending_at_turn_ends`, written
//! by `sealed_turn_pending_facts` in catalogd as a `turn.pending_background`
//! fact beside the end). Reads serve the sealed `turn_end.pending_background`;
//! none recounts. A sealed record and the live count are two facts about two
//! times and stay two fields. The footer reads "Turn ended 12:09 AM . 2 commands
//! kept running", never "Turn finished". Timers count: a timer set to wake the
//! loop means the loop did not stop for good.
//!
//! Incident (2026-12-10): an Antigravity Console session read `Thinking 9h 56m`
//! with Stop lit while its transcript said `Turn finished`. The model had
//! answered with two backgrounded commands still running; both printed results
//! and hung on exit, the agent kept the prompt open ten hours, and the parser had
//! marked a turn end at every answer-only reply. About 2,800 of 3,950
//! answer-only planner steps (465 transcripts) were followed by a task notice or
//! another system message that woke the model again, not by new input.
//!
//! Turn ends written before their provider's seal shipped carry no seal and read
//! as plain ends (or as Claude's own agent count); replaying a session's facts
//! through `session.provider_facts.insert.v2` seals them, and nothing does that
//! automatically.

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

use crate::time::parse_sqlite_utc;

pub const TURN_PENDING_BACKGROUND: &str = "turn.pending_background";
pub const TASK_FACT_KINDS: &[&str] = &["delegation.background", "delegation.task_notification"];
pub const TURN_ENDING_KINDS: &[&str] = &["turn.end", "turn.duration"];
/// Cap on open task ids carried in one seal; the newest are kept.
pub const SEALED_OPEN_TASK_LIMIT: usize = 256;
pub const PROVIDER_FACT_PAYLOAD_MAX_BYTES: usize = 8 * 1024;
pub const CAPTURE_FACT_PAYLOAD_MAX_BYTES: usize = 64 * 1024;
pub const PROVIDER_FACT_KINDS: &[&str] = &[
    "turn.duration",
    "turn.end",
    "step.thinking",
    "session.recap",
    "session.goal",
    "session.title",
    "session.cost",
    "session.permission_mode",
    "session.worktree",
    "step.usage",
    "step.api_error",
    "message.phase",
    "tool.intent",
    "tool.executed",
    "input.queue",
    "context.compaction",
    "delegation.metadata",
    "delegation.spawn",
    "delegation.activity",
    "delegation.background",
    "delegation.waiting",
    "delegation.scheduled",
    "delegation.task_notification",
    "session.checklist",
    "capture.witness",
];

pub const TERMINAL_DELEGATION_STATUSES: &[&str] = &[
    "completed",
    "failed",
    "timed_out",
    "cancelled",
    "canceled",
    "killed",
    "stopped",
    "aborted",
];

#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedProviderFact {
    pub kind: String,
    pub at: DateTime<Utc>,
    pub source_position: i64,
    pub payload: Map<String, Value>,
}

/// Mirrors `zerg.services.background_tasks.task_kind`.
pub fn task_kind(tool_name: Option<&str>) -> &'static str {
    match tool_name.unwrap_or("").to_ascii_lowercase().as_str() {
        "run_command" | "bash" => "shell",
        "invoke_subagent" | "invoke-subagent" | "swarm" | "agent" => "subagent",
        "schedule" => "timer",
        _ => "other",
    }
}

/// Mirrors `zerg.services.background_tasks.TASK_STATUS_CALL_STATE`.
pub fn is_terminal_task_status(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "fired"
            | "failed"
            | "timed_out"
            | "cancelled"
            | "canceled"
            | "killed"
            | "stopped"
            | "aborted"
    )
}

/// Mirrors `zerg.services.background_tasks.task_notification_entries`.
pub fn task_notification_entries(payload: &Value) -> Vec<Map<String, Value>> {
    let Some(obj) = payload.as_object() else {
        return Vec::new();
    };
    let mut entries = vec![obj.clone()];
    if let Some(extra) = obj.get("additional_items").and_then(|v| v.as_array()) {
        let source = obj.get("source").cloned();
        for item in extra {
            if let Some(item_obj) = item.as_object() {
                let mut entry = item_obj.clone();
                if let Some(ref src) = source {
                    if !src.is_null()
                        && src.as_str().map(|s| !s.is_empty()).unwrap_or(true)
                        && !entry.contains_key("source")
                    {
                        entry.insert("source".to_string(), src.clone());
                    }
                }
                entries.push(entry);
            }
        }
    }
    entries
}

fn newest_capped(open_tasks: &[(String, String)]) -> Vec<(String, String)> {
    if open_tasks.len() <= SEALED_OPEN_TASK_LIMIT {
        open_tasks.to_vec()
    } else {
        open_tasks[open_tasks.len() - SEALED_OPEN_TASK_LIMIT..].to_vec()
    }
}

/// Fold task starts and notices, in source order, into the tasks still open at
/// each turn end's position (oldest start first, capped at `SEALED_OPEN_TASK_LIMIT`).
///
/// `open_before` is the newest earlier seal, so the next end folds on from it
/// instead of from the start of the source. A seal is written where work was
/// running and where it all stopped; a source with no background work gets none.
/// Antigravity starts are `task-N` handles; Claude's are `backgroundTaskId` (a
/// Bash command sent to the background) and async Agent `agentId`, ended by a
/// `<task-notification>`, a `TaskStop` result, or the resume notice listing every
/// orphaned id (`*`). Census 2026-12-10: 20 of 1,203 shell starts and 0 of 302
/// agent starts never closed. Where the provider counts its own agents (Claude
/// `pendingBackgroundAgentCount`) that count replaces the sealed agent count.
pub fn pending_at_turn_ends(
    task_facts: &[(i64, String, Value)],
    turn_end_positions: &[i64],
    open_before: &[(String, String)],
) -> BTreeMap<i64, Vec<(String, String)>> {
    let mut open_tasks: Vec<(String, String)> = open_before.to_vec();
    let mut ends: Vec<i64> = turn_end_positions.to_vec();
    ends.sort_unstable();
    ends.dedup();

    let mut sorted_facts: Vec<&(i64, String, Value)> = task_facts.iter().collect();
    sorted_facts.sort_by_key(|f| f.0);

    let mut result: BTreeMap<i64, Vec<(String, String)>> = BTreeMap::new();
    let mut next_end = 0usize;

    // Fast Claude commands can enqueue their terminal notice before Bash
    // returns the handle. A replay of that tool call cannot reopen it.
    let mut settled = HashSet::new();
    for (position, kind, payload) in sorted_facts {
        while next_end < ends.len() && ends[next_end] <= *position {
            result.insert(ends[next_end], newest_capped(&open_tasks));
            next_end += 1;
        }
        if kind == "delegation.background" {
            let task_id = payload
                .get("task_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let call = payload
                .get("tool_use_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !task_id.is_empty() && !settled.contains(&(task_id.clone(), call.to_owned())) {
                open_tasks.retain(|(id, _)| id != &task_id);
                let tool_name = payload.get("tool_name").and_then(|v| v.as_str());
                open_tasks.push((task_id, task_kind(tool_name).to_string()));
            }
        } else if kind == "delegation.task_notification" {
            for entry in task_notification_entries(payload) {
                let task_id = entry
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let status = entry.get("status").and_then(|v| v.as_str()).unwrap_or("");
                if !is_terminal_task_status(status) {
                    continue;
                }
                if task_id == "*" {
                    open_tasks.clear();
                } else if !task_id.is_empty() {
                    let call = entry
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    settled.insert((task_id.to_owned(), call.to_owned()));
                    open_tasks.retain(|(id, _)| id != task_id);
                }
            }
        }
    }
    for &pos in &ends[next_end..] {
        result.insert(pos, newest_capped(&open_tasks));
    }
    result
}

/// Open tasks counted by kind. The session label, background line and turn-end
/// footer must name kinds with the same nouns (see `counted_delegation_kinds` in
/// `transcript/projection.rs`; the engine's live work uses `shell` for
/// `run_command`).
pub fn count_by_kind(open_tasks: &[(String, String)]) -> BTreeMap<String, usize> {
    let mut kinds = BTreeMap::new();
    for (_, kind) in open_tasks {
        *kinds.entry(kind.clone()).or_insert(0) += 1;
    }
    kinds
}

/// Mirrors `_normalize_task_notification_terminal_status`.
pub fn normalize_task_notification_terminal_status(
    raw_status: Option<&str>,
) -> Option<&'static str> {
    let cleaned = raw_status?.trim().to_ascii_lowercase();
    if !TERMINAL_DELEGATION_STATUSES.contains(&cleaned.as_str()) {
        return None;
    }
    if cleaned == "completed" {
        Some("completed")
    } else if cleaned == "failed" || cleaned == "timed_out" {
        Some("failed")
    } else {
        Some("cancelled")
    }
}

fn is_valid_fact_kind(kind: &str) -> bool {
    if kind.is_empty() || kind.len() > 64 {
        return false;
    }
    let bytes = kind.as_bytes();
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_exact_int(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Number(n)) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}

/// Mirrors `zerg.catalogd.handlers.validators._validate_provider_fact`.
pub fn validate_provider_fact(
    item: &Value,
    range_start: Option<i64>,
    range_end: Option<i64>,
) -> Result<ValidatedProviderFact, String> {
    let obj = item.as_object().ok_or_else(|| {
        "provider facts must be objects with kind, at, source_position, and payload".to_string()
    })?;
    let required = ["kind", "at", "source_position", "payload"];
    if obj.len() != 4 || !required.iter().all(|k| obj.contains_key(*k)) {
        return Err(
            "provider facts must be objects with kind, at, source_position, and payload"
                .to_string(),
        );
    }
    let kind = obj["kind"]
        .as_str()
        .ok_or_else(|| "provider fact kind must be a lowercase dotted identifier".to_string())?;
    if !is_valid_fact_kind(kind) || !PROVIDER_FACT_KINDS.contains(&kind) {
        return Err(format!("provider fact kind '{kind}' is not catalogued"));
    }
    let pos_val = &obj["source_position"];
    let position = pos_val.as_i64().filter(|&p| p >= 0).ok_or_else(|| {
        "provider fact source_position must be an unsigned 64-bit integer".to_string()
    })?;
    if let (Some(rs), Some(re)) = (range_start, range_end) {
        if position < rs || position >= re {
            return Err("provider fact source_position is outside the envelope".to_string());
        }
    }
    let mut payload = obj["payload"]
        .as_object()
        .cloned()
        .ok_or_else(|| "provider fact payload must be a small JSON object".to_string())?;
    let payload_str = serde_json::to_string(&Value::Object(payload.clone()))
        .map_err(|_| "provider fact payload must be a small JSON object".to_string())?;
    let max_bytes = if kind.starts_with("capture.") {
        CAPTURE_FACT_PAYLOAD_MAX_BYTES
    } else {
        PROVIDER_FACT_PAYLOAD_MAX_BYTES
    };
    if payload_str.chars().count() > max_bytes {
        return Err("provider fact payload must be a small JSON object".to_string());
    }

    match kind {
        "turn.duration" => {
            if !is_exact_int(payload.get("duration_ms")) {
                return Err("turn.duration facts need an integer duration_ms".to_string());
            }
        }
        "session.checklist" => {
            let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("");
            if op != "replace" && op != "upsert" {
                return Err("session.checklist facts need op 'replace' or 'upsert'".to_string());
            }
            let items = payload
                .get("items")
                .and_then(|v| v.as_array())
                .filter(|a| !a.is_empty() && a.len() <= 64)
                .ok_or_else(|| "session.checklist facts need 1..64 items".to_string())?;
            for entry in items {
                let eobj = entry
                    .as_object()
                    .ok_or_else(|| "session.checklist items must be JSON objects".to_string())?;
                let has_title = eobj
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                let has_id = eobj
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if op == "replace" && !has_title {
                    return Err("session.checklist replace items need non-empty title".to_string());
                }
                if op == "upsert" && !has_id && !has_title {
                    return Err("session.checklist upsert items need id or title".to_string());
                }
            }
        }
        "session.recap" => {
            if !payload
                .get("text")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                return Err("session.recap facts need non-empty text".to_string());
            }
        }
        "session.goal" => {
            if !payload
                .get("status")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                return Err("session.goal facts need a non-empty status".to_string());
            }
        }
        // The provider title is write-once downstream: the first one freezes the
        // anchor (title_source = provider) and later ones stay facts only. Claude
        // rewrites `ai-title` on every prompt (714 writes in one session) but the
        // text changed in 1 of 289 titled sessions, so renaming on each write
        // would churn for nothing.
        "session.title" => {
            if !payload
                .get("title")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                return Err("session.title facts need a non-empty title".to_string());
            }
        }
        "step.usage" => {
            if !is_exact_int(payload.get("output_tokens")) {
                return Err("step.usage facts need integer output_tokens".to_string());
            }
        }
        "context.compaction" => {
            let has_int = [
                "pre_tokens",
                "post_tokens",
                "replacement_items",
                "tokens_saved",
            ]
            .iter()
            .any(|k| is_exact_int(payload.get(*k)));
            if !has_int {
                return Err(
                    "context.compaction facts need pre_tokens, post_tokens, replacement_items or tokens_saved"
                        .to_string(),
                );
            }
        }
        "turn.end" => {
            if !payload
                .get("outcome")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                return Err("turn.end facts need a non-empty outcome".to_string());
            }
        }
        "message.phase" => {
            let phase = payload.get("phase").and_then(|v| v.as_str()).unwrap_or("");
            if phase != "commentary" && phase != "final_answer" {
                return Err("message.phase facts need phase commentary or final_answer".to_string());
            }
        }
        "step.thinking" => {
            if !is_exact_int(payload.get("block_count")) {
                return Err("step.thinking facts need integer block_count".to_string());
            }
        }
        "session.permission_mode" => {
            let has_pm = payload
                .get("permission_mode")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !has_pm {
                if let Some(fb) = payload
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                {
                    payload.insert("permission_mode".to_string(), Value::String(fb));
                } else {
                    return Err(
                        "session.permission_mode facts need a non-empty permission_mode"
                            .to_string(),
                    );
                }
            }
        }
        _ => {}
    }

    let at_raw = obj["at"]
        .as_str()
        .ok_or_else(|| "provider fact at must be an ISO-8601 timestamp".to_string())?;
    let at = parse_sqlite_utc(at_raw)
        .ok_or_else(|| "provider fact at must be an ISO-8601 timestamp".to_string())?;

    Ok(ValidatedProviderFact {
        kind: kind.to_string(),
        at,
        source_position: position,
        payload,
    })
}

/// Mirrors `zerg.catalogd.handlers.validators._partition_provider_facts`.
pub fn partition_provider_facts(
    items: &[Value],
    range_start: Option<i64>,
    range_end: Option<i64>,
) -> (Vec<ValidatedProviderFact>, Vec<String>) {
    let mut parsed = Vec::new();
    let mut dropped = Vec::new();
    let mut seen: HashSet<(i64, String)> = HashSet::new();
    for (idx, item) in items.iter().enumerate() {
        if idx >= 1_000 {
            dropped.push(format!(
                "provider_facts truncated at 1000 facts ({} sent)",
                items.len()
            ));
            break;
        }
        match validate_provider_fact(item, range_start, range_end) {
            Ok(fact) => {
                let key = (fact.source_position, fact.kind.clone());
                if !seen.insert(key) {
                    dropped.push(
                        "provider_facts must not repeat a source position and kind".to_string(),
                    );
                    continue;
                }
                parsed.push(fact);
            }
            Err(e) => dropped.push(e),
        }
    }
    (parsed, dropped)
}

/// Mirrors `zerg.catalogd.handlers.validators._validate_provider_facts`.
pub fn validate_provider_facts(
    items: &[Value],
    range_start: Option<i64>,
    range_end: Option<i64>,
) -> Result<Vec<ValidatedProviderFact>, String> {
    if items.len() > 1_000 {
        return Err("provider_facts must contain at most 1000 facts".to_string());
    }
    let (parsed, dropped) = partition_provider_facts(items, range_start, range_end);
    if let Some(first_err) = dropped.into_iter().next() {
        return Err(first_err);
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn early_terminal_notice_does_not_reopen_a_command() {
        let facts = vec![
            (
                10,
                "delegation.task_notification".into(),
                json!({"task_id":"fast","status":"completed","tool_use_id":"a"}),
            ),
            (
                11,
                "delegation.background".into(),
                json!({"task_id":"fast","tool_name":"Bash","tool_use_id":"a"}),
            ),
            (
                21,
                "delegation.background".into(),
                json!({"task_id":"fast","tool_name":"Bash","tool_use_id":"b"}),
            ),
        ];
        let seals = pending_at_turn_ends(&facts, &[20, 30], &[]);
        assert!(seals[&20].is_empty());
        assert_eq!(seals[&30].len(), 1);
    }

    #[test]
    fn pending_at_turn_ends_tracks_starts_notices_and_wildcard() {
        let task_facts = vec![
            (
                10,
                "delegation.background".to_string(),
                json!({"task_id": "t1", "tool_name": "run_command"}),
            ),
            (
                20,
                "delegation.background".to_string(),
                json!({"task_id": "t2", "tool_name": "Agent"}),
            ),
            (
                40,
                "delegation.task_notification".to_string(),
                json!({"task_id": "t1", "status": "completed"}),
            ),
            (
                60,
                "delegation.task_notification".to_string(),
                json!({"task_id": "*", "status": "stopped"}),
            ),
        ];
        let sealed = pending_at_turn_ends(&task_facts, &[30, 50, 70], &[]);
        assert_eq!(
            sealed[&30],
            vec![
                ("t1".to_string(), "shell".to_string()),
                ("t2".to_string(), "subagent".to_string()),
            ]
        );
        assert_eq!(
            sealed[&50],
            vec![("t2".to_string(), "subagent".to_string())]
        );
        assert!(sealed[&70].is_empty());

        let counts = count_by_kind(&sealed[&30]);
        assert_eq!(counts.get("shell"), Some(&1));
        assert_eq!(counts.get("subagent"), Some(&1));
    }

    #[test]
    fn validate_provider_fact_handles_permission_mode_fallback() {
        let f = json!({
            "kind": "session.permission_mode",
            "at": "2026-12-12T00:00:00Z",
            "source_position": 4,
            "payload": {"mode": "bypass"}
        });
        let validated = validate_provider_fact(&f, None, None).unwrap();
        assert_eq!(validated.payload["permission_mode"], "bypass");
    }

    #[test]
    fn validate_provider_facts_rejects_duplicate_pos_kind() {
        let f1 = json!({
            "kind": "turn.end",
            "at": "2026-12-12T00:00:00Z",
            "source_position": 5,
            "payload": {"outcome": "ok"}
        });
        let err = validate_provider_facts(&[f1.clone(), f1], None, None).unwrap_err();
        assert!(err.contains("repeat"));
    }
}
