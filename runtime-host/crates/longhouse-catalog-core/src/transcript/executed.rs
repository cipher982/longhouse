//! Codex's own record of the commands it ran, joined to the script calls that
//! ran them.
//!
//! A Codex `exec` call's input is JavaScript, usually a helper the model saved
//! earlier, so the command is not in it. Codex also writes one record per
//! command it executed (the engine's `tool.executed` fact) but names no call in
//! it. Time joins the two: only one script runs at a time, and a command starts
//! inside the script that started it. On 27,702 records (30 days, 102 rollouts)
//! 27,591 fell in exactly one script, 111 in none and 0 in two.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// Rows and records are stamped by different writers in one process.
const CLOCK_SLACK_MS: i64 = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutedCommand {
    pub command: String,
    pub truncated: bool,
    pub cwd: Option<String>,
    pub process_id: Option<i64>,
    pub started_at_ms: i64,
    pub completed_at_ms: Option<i64>,
}

/// What Codex recorded while one script call ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptEvidence {
    /// Commands this script started, in start order.
    pub ran: Vec<ExecutedCommand>,
    /// Processes earlier scripts started that were still going when this one
    /// began. Only filled for a script that started nothing itself.
    pub in_flight: Vec<i64>,
}

/// One transcript row, as much of it as the join reads.
pub struct ScriptRow<'a> {
    pub role: &'a str,
    pub tool_name: Option<&'a str>,
    pub tool_call_id: Option<&'a str>,
    pub at_ms: Option<i64>,
}

fn executed_commands(facts: &[Value]) -> Vec<ExecutedCommand> {
    let mut seen = HashSet::new();
    let mut commands: Vec<ExecutedCommand> = facts
        .iter()
        .filter(|fact| fact.get("kind").and_then(Value::as_str) == Some("tool.executed"))
        .filter_map(|fact| {
            let parsed;
            let payload = match fact.get("payload")? {
                Value::String(text) => {
                    parsed = serde_json::from_str::<Value>(text).ok()?;
                    &parsed
                }
                payload => payload,
            };
            Some(ExecutedCommand {
                command: payload.get("command")?.as_str()?.to_string(),
                truncated: payload["command_truncated"] == true,
                cwd: payload["cwd"].as_str().map(str::to_string),
                process_id: match &payload["process_id"] {
                    Value::String(id) => id.parse().ok(),
                    id => id.as_i64(),
                },
                started_at_ms: payload.get("started_at_ms")?.as_i64()?,
                completed_at_ms: payload["completed_at_ms"].as_i64(),
            })
        })
        // A replayed source can hold the same record twice.
        .filter(|ran| seen.insert((ran.started_at_ms, ran.process_id, ran.command.clone())))
        .collect();
    commands.sort_by_key(|ran| ran.started_at_ms);
    commands
}

/// Evidence per `exec` call id. A call with no result ran at most until the
/// next prompt. With no prompt after it either, it may still be running, but
/// only if `reaches_tail`: no row is missing after the last one.
pub fn codex_script_evidence<'a>(
    rows: impl IntoIterator<Item = ScriptRow<'a>>,
    facts: &[Value],
    reaches_tail: bool,
) -> HashMap<String, ScriptEvidence> {
    let commands = executed_commands(facts);
    if commands.is_empty() {
        return HashMap::new();
    }
    let mut calls: Vec<(i64, &str)> = Vec::new();
    let mut ended: HashMap<&str, i64> = HashMap::new();
    let mut prompts: Vec<i64> = Vec::new();
    for row in rows {
        if let ("user", Some(at)) = (row.role, row.at_ms) {
            prompts.push(at);
        }
        let (Some(id), Some(at)) = (row.tool_call_id, row.at_ms) else {
            continue;
        };
        if row.role == "tool" {
            ended.entry(id).or_insert(at);
        } else if row
            .tool_name
            .is_some_and(|name| name.eq_ignore_ascii_case("exec"))
        {
            calls.push((at, id));
        }
    }
    calls.sort_unstable();
    prompts.sort_unstable();

    let mut evidence: HashMap<String, ScriptEvidence> = HashMap::new();
    for ran in &commands {
        let started_by = calls.partition_point(|(at, _)| *at <= ran.started_at_ms + CLOCK_SLACK_MS);
        let Some((called_at, id)) = started_by.checked_sub(1).map(|index| calls[index]) else {
            continue;
        };
        let inside = match ended.get(id) {
            Some(end) => ran.started_at_ms <= end + CLOCK_SLACK_MS,
            None => match prompts.iter().find(|at| **at > called_at) {
                Some(next_prompt) => ran.started_at_ms <= *next_prompt,
                None => reaches_tail,
            },
        };
        if inside {
            evidence
                .entry(id.to_string())
                .or_default()
                .ran
                .push(ran.clone());
        }
    }
    for (at, id) in calls {
        if evidence.contains_key(id) {
            continue;
        }
        let in_flight: Vec<i64> = commands
            .iter()
            .take_while(|ran| ran.started_at_ms < at)
            .filter(|ran| ran.completed_at_ms.is_none_or(|end| end >= at))
            .filter_map(|ran| ran.process_id)
            .collect();
        if !in_flight.is_empty() {
            evidence.entry(id.to_string()).or_default().in_flight = in_flight;
        }
    }
    evidence
}
