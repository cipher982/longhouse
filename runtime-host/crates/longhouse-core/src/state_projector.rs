//! Pure Rust canonical session-state projector: the only implementation of
//! the session state contract.
//!
//! The semantics (independent fact axes, reducer invariants, presentation and
//! access-label rules) are written down in `schemas/session_state_contract.yml`;
//! this file is where they are enforced. Rules that are not obvious from the
//! code sit on the function or constant that holds them.
//!
//! Projection happens on every read and again per stream subscriber, through
//! two catalogd round trips, and a row ships as several overlapping shapes
//! (`session_state`, `runtime_display`, `timeline_card`, flat aliases). A state
//! change costs ~150-600 ms against a ~25-50 ms network floor (2026-12-04
//! review). The cheaper design is to project once on write into a per-session
//! state row and stream a compact delta; it is not built. The one read-time
//! computation that design must keep is machine staleness, so a silent machine
//! never keeps reading `Running`.

use crate::state_contract::*;
use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Machine-offline grace. It is separate from the 15 s activity lease: a paused
/// engine makes the host stale and activity unknown while the run stays running.
pub const HEARTBEAT_STALE_SECONDS: i64 = 120;
/// How long a re-asserted activity observation stays served: 15 s from the
/// newest of its receipt and the engine's last `status_assertion`. Short on
/// purpose, because freshness is "is the machine still reporting", not "how long
/// should a phase last". A lease renewed only by hook events would have served
/// `unknown` for 34% of in-turn time at 15 s (25% at 60 s, 11% at 300 s) across
/// 58,533 Claude turns, because hook gaps are median 7 s, p90 30 s, 23% over
/// 15 s. The engine therefore re-asserts every `STATUS_ASSERTION_INTERVAL` (5 s)
/// without changing phase. Expiry is `activity unknown`, never Idle or Ended.
const ACTIVITY_OBSERVATION_LEASE_SECONDS: i64 = 15;
// Bound cold starts without extending ordinary activity evidence.
const STARTUP_GRACE_SECONDS: i64 = 60;
/// An observation received more than this long after it was made earns no
/// receipt anchor, so a drained backlog (or a replay) cannot look busy.
const MAX_OBSERVATION_DELAY_SECONDS: i64 = 60;
/// A transcript this far past the observed phase supersedes the phase claim.
const PHASE_SUPERSEDED_SKEW_SECONDS: i64 = 30;
/// How long a retained continuation (launch contract) head still offers Resume
/// after the Machine Agent last observed it. The heartbeat identity budget
/// cannot refresh hundreds of contracts per payload, so heads are kept well past
/// their short observation expiry for this bounded horizon. A retained contract
/// is continuation input, never liveness or control proof.
const CONTINUATION_RETENTION_HOURS: i64 = 12;

use longhouse_catalog_core::heads::SLEEP_ERROR_AFTER_WAKE_SECS;
use longhouse_catalog_core::provider_failure::{
    describe_failure, failure_badge_key, failure_headline,
};
use longhouse_catalog_core::state_reducer::GRANTED_OPERATIONS;
use longhouse_catalog_core::timeline::FAILED_RUN_END_REASONS;

const SEND_CLOCK_SKEW_SECONDS: i64 = 5;

#[derive(Debug, Clone)]
struct ProjectedProviderFailure {
    failure_class: &'static str,
    headline: String,
    observed_at: DateTime<Utc>,
}

fn api_error_is_terminal(payload: &Map<String, Value>) -> bool {
    if let Some(t) = payload.get("terminal").and_then(Value::as_bool) {
        return t;
    }
    if payload.get("stop_reason").and_then(Value::as_str) == Some("error") {
        return true;
    }
    payload.get("retry_attempt").is_none()
}

fn project_provider_failure(
    facts: Option<&Map<String, Value>>,
    provider: Option<&str>,
    machine: Option<&str>,
    turn_started_at: Option<DateTime<Utc>>,
    last_user_input_at: Option<DateTime<Utc>>,
) -> Option<ProjectedProviderFailure> {
    let facts_map = facts?;
    let provider_facts = facts_map.get("provider_facts").and_then(Value::as_array)?;

    // Find newest terminal step.api_error
    let mut best_err: Option<(DateTime<Utc>, i64, Map<String, Value>)> = None;
    let mut best_usage: Option<(DateTime<Utc>, i64)> = None;

    for fact in provider_facts {
        let Some(kind) = fact.get("kind").and_then(Value::as_str) else {
            continue;
        };
        let Some(at) = opt_wire_dt(fact.get("at")) else {
            continue;
        };
        let pos = fact
            .get("source_position")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let payload = fact
            .get("payload")
            .and_then(|raw| {
                if let Some(o) = raw.as_object() {
                    Some(o.clone())
                } else {
                    raw.as_str()
                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                        .and_then(|v| v.as_object().cloned())
                }
            })
            .unwrap_or_default();

        if kind == "step.api_error" {
            if !api_error_is_terminal(&payload) {
                continue;
            }
            if best_err
                .as_ref()
                .is_none_or(|(ea, ep, _)| (at, pos) > (*ea, *ep))
            {
                best_err = Some((at, pos, payload));
            }
        } else if kind == "step.usage" {
            if payload.get("is_error").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if best_usage
                .as_ref()
                .is_none_or(|(ua, up)| (at, pos) > (*ua, *up))
            {
                best_usage = Some((at, pos));
            }
        }
    }

    let (err_at, err_pos, payload) = best_err?;

    // Cleared by a strictly newer non-error step.usage
    if best_usage.is_some_and(|(ua, up)| (ua, up) > (err_at, err_pos)) {
        return None;
    }
    // Cleared by a newer turn start or user input (with skew margin on send time)
    if turn_started_at.is_some_and(|ts| ts > err_at) {
        return None;
    }
    if last_user_input_at.is_some_and(|ui| ui - Duration::seconds(SEND_CLOCK_SKEW_SECONDS) > err_at)
    {
        return None;
    }

    // Check if the error fell inside or just after a recorded machine sleep
    let slept = facts_map
        .get("machine_sleeps")
        .and_then(Value::as_array)
        .is_some_and(|sleeps| {
            sleeps.iter().any(|s| {
                let slept_at = opt_wire_dt(s.get("slept_at"));
                let woke_at = opt_wire_dt(s.get("woke_at"));
                match (slept_at, woke_at) {
                    (Some(sa), Some(wa)) => {
                        sa <= err_at
                            && err_at <= wa + Duration::seconds(SLEEP_ERROR_AFTER_WAKE_SECS)
                    }
                    _ => false,
                }
            })
        });

    let words: String = ["error", "details", "error_type", "code"]
        .iter()
        .filter_map(|k| payload.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let status_code = payload
        .get("status_code")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);
    let code = payload
        .get("code")
        .or_else(|| payload.get("error_type"))
        .and_then(Value::as_str);
    let explicit_class = payload.get("failure_class").and_then(Value::as_str);
    let described = describe_failure(
        Some(&words),
        status_code,
        code,
        explicit_class,
        slept,
        provider,
        machine,
    );
    Some(ProjectedProviderFailure {
        failure_class: described.failure_class,
        headline: described.headline,
        observed_at: err_at,
    })
}

fn provider_failure_headline(end_reason: Option<&str>, machine: Option<&str>) -> Option<String> {
    let reason = end_reason?;
    if reason == "machine_slept" {
        return Some(failure_headline("machine_slept", machine));
    }
    Some(
        match reason {
            "provider_quota_exceeded" => "Usage limit reached",
            "provider_rate_limited" => "Rate limited",
            "provider_model_unavailable" => "Model unavailable",
            "provider_update_required" => "CLI update needed",
            "provider_unavailable" => "Provider unavailable",
            "provider_unreachable" => "Provider unreachable",
            "provider_crashed" => "Provider crashed",
            "provider_error" => "Provider error",
            _ => return None,
        }
        .to_string(),
    )
}

const RUN_END_TERMINAL_STATES: &[&str] = &["process_gone", "session_ended"];
const RUN_TERMINAL_STATES: &[&str] = &["run_cancelled", "run_completed", "run_failed"];

#[derive(Debug, Clone, Deserialize)]
pub struct GoldenCorpusRow {
    pub row: Value,
    pub commit_seq: i64,
    pub observed_at: String,
    pub expected_session_state: Value,
    pub expected_timeline_anchor_at: Option<String>,
}

/// The head the projector chose for one fact family: which evidence the served
/// state rests on. Serves the OpenAPI schema `FactHeadDiagnostic`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct FactHeadDiagnostic {
    pub family: &'static str,
    pub subject_key: String,
    pub source: String,
    pub source_epoch: String,
    pub evidence_hash: String,
    pub observed_at: String,
    pub valid_until: String,
    pub updated_commit_seq: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct ProjectedCatalogSession {
    pub session_state: SessionStateFacts,
    /// The winning activity and control heads; a family with no winner is absent.
    pub fact_sources: Vec<FactHeadDiagnostic>,
    pub timeline_anchor_at: Option<String>,
    pub last_activity_at: Option<String>,
}

/// Format a UTC `DateTime` identically to Pydantic v2's RFC 3339 serializer:
/// 6-digit microseconds when non-zero, whole seconds when zero, `Z` suffix.
pub fn format_utc(dt: DateTime<Utc>) -> String {
    if dt.timestamp_subsec_micros() != 0 {
        dt.to_rfc3339_opts(SecondsFormat::Micros, true)
    } else {
        dt.to_rfc3339_opts(SecondsFormat::Secs, true)
    }
}

/// Parse an RFC 3339 / ISO-8601 datetime string. Rejects naive strings unless `allow_naive` is true.
pub fn parse_dt(raw: &Value, allow_naive: bool) -> Option<DateTime<Utc>> {
    let s = raw.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&Utc));
    }
    // Space separator with offset, e.g. "2026-12-04 03:12:39.481532+00:00"
    let normalized = if s.len() > 10 && s.as_bytes()[10] == b' ' {
        let mut owned = s.to_string();
        owned.replace_range(10..11, "T");
        owned
    } else {
        s.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return Some(dt.with_timezone(&Utc));
    }
    if allow_naive {
        for fmt in [
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%dT%H:%M:%S",
            "%Y-%m-%d %H:%M:%S%.f",
            "%Y-%m-%d %H:%M:%S",
        ] {
            if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
                return Some(DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc));
            }
        }
    }
    None
}

fn opt_wire_dt(val: Option<&Value>) -> Option<DateTime<Utc>> {
    val.and_then(|v| parse_dt(v, false))
}

fn opt_catalog_dt(val: Option<&Value>) -> Option<DateTime<Utc>> {
    val.and_then(|v| parse_dt(v, true))
}

fn text_of(val: Option<&Value>) -> Option<String> {
    let v = val?;
    match v {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Bool(b) => {
            if *b {
                Some("True".to_string())
            } else {
                None
            }
        }
        Value::Number(n) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                None
            } else {
                Some(n.to_string())
            }
        }
        other => {
            let s = other.to_string();
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
    }
}

fn as_obj(val: Option<&Value>) -> Option<&Map<String, Value>> {
    val.and_then(Value::as_object)
}

fn str_field(obj: Option<&Map<String, Value>>, key: &str) -> Option<String> {
    text_of(obj.and_then(|m| m.get(key)))
}

fn i64_field(obj: Option<&Map<String, Value>>, key: &str) -> Option<i64> {
    obj.and_then(|m| m.get(key))
        .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
}

fn bool_field(obj: Option<&Map<String, Value>>, key: &str) -> bool {
    obj.and_then(|m| m.get(key))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn supported_operations(provider: Option<&str>) -> HashSet<&'static str> {
    match provider.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "claude" | "opencode" | "cursor" | "pi" | "omp" => [
            "interrupt",
            "reattach",
            "resume",
            "send_input",
            "tail_output",
            "terminate",
        ]
        .into_iter()
        .collect(),
        "codex" => [
            "fork_thread",
            "interrupt",
            "reattach",
            "resume",
            "send_input",
            "tail_output",
            "terminate",
        ]
        .into_iter()
        .collect(),
        "antigravity" => ["interrupt", "send_input", "tail_output", "terminate"]
            .into_iter()
            .collect(),
        _ => HashSet::new(),
    }
}

pub fn tool_status_phrase(tool: Option<&str>) -> Option<String> {
    let raw = tool?.trim();
    if raw.is_empty() {
        return None;
    }
    let mut split = raw.splitn(2, char::is_whitespace);
    let first = split.next().unwrap_or("");
    let rest = split.next().unwrap_or("").trim();
    let name = first
        .split(|c| matches!(c, '(' | '{' | '['))
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(first);

    let is_command_line = if rest.is_empty() {
        false
    } else {
        !matches!(
            serde_json::from_str::<Value>(rest),
            Ok(Value::Object(_)) | Ok(Value::Array(_))
        )
    };
    if is_command_line {
        return Some("Running a command".to_string());
    }

    if name.eq_ignore_ascii_case("manage_task") {
        let tail = raw[name.len()..].trim();
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(tail) {
            if let Some(act_raw) = map.get("Action").and_then(Value::as_str) {
                let mut action = act_raw.trim();
                if action.starts_with('"') && action.ends_with('"') && action.len() >= 2 {
                    action = &action[1..action.len() - 1];
                }
                match action.to_ascii_lowercase().as_str() {
                    "kill" => return Some("Stopping a background task".to_string()),
                    "send_input" => return Some("Sending input to a background task".to_string()),
                    _ => {}
                }
            }
        }
    }

    if let Some(status) = lookup_tool_status(name) {
        return Some(status.to_string());
    }
    let lower = name.to_ascii_lowercase();
    if let Some(status) = lookup_tool_status_lower(&lower) {
        return Some(status.to_string());
    }

    let mcp_parts: Vec<&str> = name.split("__").collect();
    if mcp_parts.len() == 3 && mcp_parts[0] == "mcp" {
        let replaced = mcp_parts[2].replace('_', " ");
        let method = if replaced.trim().is_empty() {
            mcp_parts[2]
        } else {
            replaced.trim()
        };
        let truncated: String = method.chars().take(32).collect();
        return Some(format!("Using {truncated}"));
    }

    let truncated: String = name.chars().take(32).collect();
    Some(format!("Using {truncated}"))
}

fn lookup_tool_status(name: &str) -> Option<&'static str> {
    Some(match name {
        "Bash" | "shell" | "shell_command" | "exec_command" | "run_shell_command"
        | "run_terminal_cmd" | "run_command" | "exec" | "local_shell_call" => "Running a command",
        "write_stdin" => "Sending input to a command",
        "eval" => "Running code",
        "Monitor" => "Watching a command",
        "BashOutput" => "Reading command output",
        "manage_task" => "Checking a background task",
        "KillShell" => "Stopping a command",
        "Read" | "read_file" | "ReadFile" | "view_file" | "read_many_files"
        | "view_file_outline" | "view_code_item" | "NotebookRead" => "Reading files",
        "view_image" => "Viewing an image",
        "Edit"
        | "MultiEdit"
        | "StrReplace"
        | "str_replace_editor"
        | "search_replace"
        | "replace"
        | "edit_file"
        | "apply_patch"
        | "replace_file_content"
        | "multi_replace_file_content" => "Editing files",
        "delete" | "delete_file" => "Deleting a file",
        "NotebookEdit" => "Editing a notebook",
        "Write" | "write_file" | "write_to_file" | "create_file" => "Writing a file",
        "Grep"
        | "find"
        | "codebase_search"
        | "grep_search"
        | "search_content"
        | "search_file_content" => "Searching",
        "recall" => "Searching past sessions",
        "Glob" | "LS" | "list_files" | "list" | "list_dir" | "list_directory" | "find_by_name" => {
            "Listing files"
        }
        "WebFetch" | "web_fetch" | "fetch" | "read_url_content" => "Fetching a page",
        "WebSearch" | "web_search" | "web_search_call" | "search_web" | "google_web_search"
        | "web__run" => "Searching the web",
        "Agent" | "Task" | "subagent" | "invoke_subagent" | "spawn_agent" => "Running a subagent",
        "manage_subagents" => "Managing subagents",
        "followup_task" | "send_message" | "SendMessage" => "Messaging a subagent",
        "list_agents" | "ListAgents" => "Checking subagents",
        "interrupt_agent" | "close_agent" => "Stopping a subagent",
        "Workflow" | "run_workflow" => "Running a workflow",
        "swarm" => "Running subagents",
        "swarm_note" => "Updating the board",
        "post_message" => "Posting to the board",
        "read_board" => "Reading the board",
        "TodoWrite" | "update_plan" | "todo" | "update_steps" => "Updating the plan",
        "TodoRead" => "Reading the plan",
        "TaskCreate" | "TaskUpdate" => "Updating tasks",
        "TaskList" | "TaskGet" => "Reading tasks",
        "enter_plan_mode" | "EnterPlanMode" => "Planning",
        "exit_plan_mode" | "ExitPlanMode" => "Finishing the plan",
        "goal" | "create_goal" | "update_goal" => "Updating the goal",
        "get_goal" => "Reading the goal",
        "AskUserQuestion" | "request_user_input" | "AskQuestion" | "ask_question" | "question"
        | "ask" => "Asking a question",
        "wait" | "AwaitShell" | "swarm_wait" => "Waiting",
        "wait_agent" => "Waiting on a subagent",
        "schedule" | "ScheduleWakeup" => "Scheduling a wake-up",
        "StructuredOutput" | "yield" => "Returning a result",
        "ToolSearch" | "tool_search" | "tool_search_call" | "GetDynamicTools" => "Finding tools",
        "Skill" => "Loading a skill",
        "CallDynamicTool" => "Using a tool",
        "TaskStop" => "Stopping a task",
        "Artifact" => "Publishing an artifact",
        _ => return None,
    })
}

fn lookup_tool_status_lower(lower: &str) -> Option<&'static str> {
    Some(match lower {
        "bash" | "shell" | "shell_command" | "exec_command" | "run_shell_command"
        | "run_terminal_cmd" | "run_command" | "exec" | "local_shell_call" => "Running a command",
        "write_stdin" => "Sending input to a command",
        "eval" => "Running code",
        "monitor" => "Watching a command",
        "bashoutput" => "Reading command output",
        "manage_task" => "Checking a background task",
        "killshell" => "Stopping a command",
        "read" | "read_file" | "readfile" | "view_file" | "read_many_files"
        | "view_file_outline" | "view_code_item" | "notebookread" => "Reading files",
        "view_image" => "Viewing an image",
        "edit"
        | "multiedit"
        | "strreplace"
        | "str_replace_editor"
        | "search_replace"
        | "replace"
        | "edit_file"
        | "apply_patch"
        | "replace_file_content"
        | "multi_replace_file_content" => "Editing files",
        "delete" | "delete_file" => "Deleting a file",
        "notebookedit" => "Editing a notebook",
        "write" | "write_file" | "write_to_file" | "create_file" => "Writing a file",
        "grep"
        | "find"
        | "codebase_search"
        | "grep_search"
        | "search_content"
        | "search_file_content" => "Searching",
        "recall" => "Searching past sessions",
        "glob" | "ls" | "list_files" | "list" | "list_dir" | "list_directory" | "find_by_name" => {
            "Listing files"
        }
        "webfetch" | "web_fetch" | "fetch" | "read_url_content" => "Fetching a page",
        "websearch" | "web_search" | "web_search_call" | "search_web" | "google_web_search"
        | "web__run" => "Searching the web",
        "agent" | "task" | "subagent" | "invoke_subagent" | "spawn_agent" => "Running a subagent",
        "manage_subagents" => "Managing subagents",
        "followup_task" | "send_message" | "sendmessage" => "Messaging a subagent",
        "list_agents" | "listagents" => "Checking subagents",
        "interrupt_agent" | "close_agent" => "Stopping a subagent",
        "workflow" | "run_workflow" => "Running a workflow",
        "swarm" => "Running subagents",
        "swarm_note" => "Updating the board",
        "post_message" => "Posting to the board",
        "read_board" => "Reading the board",
        "todowrite" | "update_plan" | "todo" | "update_steps" => "Updating the plan",
        "todoread" => "Reading the plan",
        "taskcreate" | "taskupdate" => "Updating tasks",
        "tasklist" | "taskget" => "Reading tasks",
        "enter_plan_mode" | "enterplanmode" => "Planning",
        "exit_plan_mode" | "exitplanmode" => "Finishing the plan",
        "goal" | "create_goal" | "update_goal" => "Updating the goal",
        "get_goal" => "Reading the goal",
        "askuserquestion" | "request_user_input" | "askquestion" | "ask_question" | "question"
        | "ask" => "Asking a question",
        "wait" | "awaitshell" | "swarm_wait" => "Waiting",
        "wait_agent" => "Waiting on a subagent",
        "schedule" | "schedulewakeup" => "Scheduling a wake-up",
        "structuredoutput" | "yield" => "Returning a result",
        "toolsearch" | "tool_search" | "tool_search_call" | "getdynamictools" => "Finding tools",
        "skill" => "Loading a skill",
        "calldynamictool" => "Using a tool",
        "taskstop" => "Stopping a task",
        "artifact" => "Publishing an artifact",
        _ => return None,
    })
}

fn canonicalize_evidence_value(val: &Value, field: Option<&str>) -> Option<Value> {
    match val {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_evidence_value(v, Some(k.as_str()))?);
            }
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Some(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(canonicalize_evidence_value(item, field)?);
            }
            Some(Value::Array(out))
        }
        Value::Number(n) => {
            if n.is_f64() && n.as_i64().is_none() && n.as_u64().is_none() {
                return None;
            }
            Some(Value::Number(n.clone()))
        }
        Value::String(s) => {
            let is_ts_field = matches!(
                field,
                Some(
                    "observed_at"
                        | "valid_until"
                        | "source_mtime"
                        | "hook_observed_at"
                        | "claimed_at"
                        | "response_at"
                )
            );
            if is_ts_field && s.contains('T') {
                if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                    return Some(Value::String(
                        dt.with_timezone(&Utc)
                            .to_rfc3339_opts(SecondsFormat::Micros, true),
                    ));
                }
            }
            Some(Value::String(s.clone()))
        }
        other => Some(other.clone()),
    }
}

fn canonical_evidence_hash(value: &Value) -> Option<String> {
    let canonical = canonicalize_evidence_value(value, None)?;
    let encoded = serde_json::to_string(&canonical).ok()?;
    let digest = Sha256::digest(encoded.as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn authority_rank(family: &str, authority_class: &str) -> Option<u8> {
    match (family, authority_class) {
        ("activity", "provider_runtime")
        | ("delegation", "provider_runtime")
        | ("control", "provider_control")
        | ("continuation", "retained_launch_contract") => Some(1),
        _ => None,
    }
}

/// Provider phase to the canonical activity state.
///
/// `needs_user` and `blocked` both land on `quiescent`: a wait is a claim about
/// the user, and only a keyed pending interaction (question, approval) licenses
/// it. The Claude hook emits no blocked/needs_user activity of its own. A phase
/// outside this list is `unknown` and its raw kind stays in `raw_kind`; it is
/// never coerced onto a known state.
fn activity_state_from_kind(kind: &str) -> &'static str {
    match kind {
        "thinking" | "compacting" => "thinking",
        "running" => "executing",
        "idle" | "needs_user" | "blocked" => "quiescent",
        "stalled" => "stalled",
        _ => "unknown",
    }
}

fn head_value_obj(head: &Map<String, Value>) -> Option<Value> {
    if let Some(v @ Value::Object(_)) = head.get("value") {
        return Some(v.clone());
    }
    match head.get("value_json") {
        Some(Value::String(s)) => {
            let parsed: Value = serde_json::from_str(s).ok()?;
            if parsed.is_object() {
                Some(parsed)
            } else {
                None
            }
        }
        Some(v @ Value::Object(_)) => Some(v.clone()),
        _ => None,
    }
}

fn head_receipt(head: &Map<String, Value>) -> Option<DateTime<Utc>> {
    opt_catalog_dt(head.get("received_at"))
}

struct WinningHead<'a> {
    head: &'a Map<String, Value>,
    value: Value,
    observed_at: DateTime<Utc>,
    valid_until: DateTime<Utc>,
}

impl WinningHead<'_> {
    fn diagnostic(&self, family: &'static str) -> FactHeadDiagnostic {
        let text = |key: &str| str_field(Some(self.head), key).unwrap_or_default();
        FactHeadDiagnostic {
            family,
            subject_key: text("subject_key"),
            source: text("source"),
            source_epoch: text("source_epoch"),
            evidence_hash: text("evidence_hash"),
            observed_at: format_utc(self.observed_at),
            valid_until: format_utc(self.valid_until),
            updated_commit_seq: i64_field(Some(self.head), "updated_commit_seq"),
        }
    }
}

fn select_effective_head<'a>(
    heads: &'a [Value],
    family: &str,
    session_id: &str,
    expected_run_id: Option<&str>,
    require_run_binding: bool,
    retain_expired: bool,
    now: DateTime<Utc>,
    asserted_at: Option<DateTime<Utc>>,
    allowed_control_coords: Option<&HashSet<(String, String, String)>>,
    control_assertions: Option<&HashMap<(String, String, String), (String, DateTime<Utc>)>>,
) -> Option<WinningHead<'a>> {
    let mut best: Option<(
        (bool, u8, DateTime<Utc>, String, String, String),
        WinningHead<'a>,
    )> = None;

    for raw_head in heads {
        let Some(head) = raw_head.as_object() else {
            continue;
        };
        if head.get("family").and_then(Value::as_str) != Some(family) {
            continue;
        }
        let Some(value) = head_value_obj(head) else {
            continue;
        };
        let Some(val_obj) = value.as_object() else {
            continue;
        };
        if head.get("session_id").and_then(Value::as_str) != Some(session_id)
            || val_obj.get("session_id").and_then(Value::as_str) != Some(session_id)
        {
            continue;
        }
        let Some(source) = head
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if val_obj.get("source").and_then(Value::as_str) != Some(source) {
            continue;
        }
        if family == "control" {
            // Only control heads are re-hashed on read, because they grant
            // authority. Re-hashing every head cost ~3.6 ms per busy session
            // (~140 ms per 40-row page); other families are hashed once when
            // catalogd writes them.
            let expected_hash = head.get("evidence_hash").and_then(Value::as_str);
            if canonical_evidence_hash(&value).as_deref() != expected_hash {
                continue;
            }
        }
        let subject_key = head
            .get("subject_key")
            .and_then(Value::as_str)
            .unwrap_or("");
        match family {
            "activity" | "delegation" => {
                let Some(rid) = str_field(Some(val_obj), "run_id") else {
                    continue;
                };
                if subject_key != format!("run:{rid}") {
                    continue;
                }
            }
            "control" => {
                let Some(cid) = str_field(Some(val_obj), "connection_id") else {
                    continue;
                };
                let Some(lg) = str_field(Some(val_obj), "lease_generation") else {
                    continue;
                };
                if subject_key != format!("connection:{cid}:{lg}") {
                    continue;
                }
                let Some(raw_grants) = val_obj.get("granted_operations").and_then(Value::as_array)
                else {
                    continue;
                };
                let mut grants_vec = Vec::with_capacity(raw_grants.len());
                let mut grants_valid = true;
                for g in raw_grants {
                    let Some(gs) = g.as_str() else {
                        grants_valid = false;
                        break;
                    };
                    if !GRANTED_OPERATIONS.contains(&gs) {
                        grants_valid = false;
                        break;
                    }
                    grants_vec.push(gs);
                }
                if !grants_valid {
                    continue;
                }
                let mut sorted_unique = grants_vec.clone();
                sorted_unique.sort_unstable();
                sorted_unique.dedup();
                if sorted_unique != grants_vec {
                    continue;
                }
            }
            "continuation" => {
                let cs = val_obj.get("contract_state").and_then(Value::as_str);
                if !matches!(cs, Some("valid" | "invalid")) {
                    continue;
                }
                if subject_key != format!("resume:{session_id}") {
                    continue;
                }
            }
            _ => continue,
        }

        let Some(auth_class) = val_obj.get("authority_class").and_then(Value::as_str) else {
            continue;
        };
        let Some(rank) = authority_rank(family, auth_class) else {
            continue;
        };
        let Some(observed_at) = opt_wire_dt(val_obj.get("observed_at")) else {
            continue;
        };
        let val_run_id = str_field(Some(val_obj), "run_id");
        if require_run_binding {
            if expected_run_id.is_none() || val_run_id.as_deref() != expected_run_id {
                continue;
            }
        }

        let mut effective_asserted_at = asserted_at;
        if family == "control" {
            let coord = (
                val_run_id.clone().unwrap_or_default(),
                str_field(Some(val_obj), "connection_id").unwrap_or_default(),
                str_field(Some(val_obj), "lease_generation").unwrap_or_default(),
            );
            if let Some(allowed) = allowed_control_coords {
                if !allowed.contains(&coord) {
                    continue;
                }
            }
            if effective_asserted_at.is_none() {
                if let Some(map) = control_assertions {
                    if let Some((conn_state, last_health)) = map.get(&coord) {
                        let head_state = val_obj
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if conn_state == &head_state
                            && matches!(head_state.as_str(), "attached" | "degraded")
                        {
                            effective_asserted_at = Some(*last_health);
                        }
                    }
                }
            }
        }

        let valid_until = if family == "control" {
            let Some(ttl_ms) = i64_field(Some(val_obj), "lease_ttl_ms").filter(|v| *v > 0) else {
                continue;
            };
            let anchor = match effective_asserted_at {
                Some(a) if a > observed_at => a,
                _ => observed_at,
            };
            anchor + Duration::milliseconds(ttl_ms)
        } else {
            let Some(declared) = opt_wire_dt(
                val_obj
                    .get("valid_until")
                    .or_else(|| head.get("valid_until")),
            ) else {
                continue;
            };
            if family == "activity" {
                let mut anchors: Vec<DateTime<Utc>> = Vec::new();
                if let Some(recv) = head_receipt(head) {
                    if recv - observed_at <= Duration::seconds(MAX_OBSERVATION_DELAY_SECONDS) {
                        anchors.push(recv);
                    }
                }
                if let Some(a) = effective_asserted_at {
                    anchors.push(a);
                }
                if let Some(max_anchor) = anchors.into_iter().max() {
                    max_anchor + Duration::seconds(ACTIVITY_OBSERVATION_LEASE_SECONDS)
                } else {
                    observed_at
                }
            } else {
                declared
            }
        };

        let fresh = valid_until > now;
        if !fresh && !retain_expired {
            continue;
        }
        let tie_key = (
            fresh,
            rank,
            observed_at,
            head.get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            head.get("source_epoch")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            head.get("evidence_hash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        );
        let replace = match &best {
            None => true,
            Some((best_key, _)) => tie_key > *best_key,
        };
        if replace {
            best = Some((
                tie_key,
                WinningHead {
                    head,
                    value,
                    observed_at,
                    valid_until,
                },
            ));
        }
    }

    best.map(|(_, w)| w)
}

#[derive(Debug, Clone)]
struct ConsoleControlProj {
    turn_state: String,
    machine_online: bool,
    adapter_available: bool,
    interrupt_adapter_available: bool,
    can_start_turn: bool,
    start_turn_blocked_by: Option<String>,
    can_interrupt_active_turn: bool,
    invocation_close_adapter_available: bool,
}

impl ConsoleControlProj {
    fn from_catalog_facts(obj: Option<&Map<String, Value>>) -> Self {
        let raw_ts = str_field(obj, "turn_state")
            .unwrap_or_else(|| "idle".to_string())
            .to_ascii_lowercase();
        let turn_state = match raw_ts.as_str() {
            "idle" | "queued" | "starting" | "active" | "draining" => raw_ts,
            _ => "idle".to_string(),
        };
        let blocked = match str_field(obj, "start_turn_blocked_by").as_deref() {
            None => None,
            Some(
                b @ ("session_closed"
                | "execution_target_missing"
                | "native_thread_missing"
                | "machine_offline"
                | "adapter_unavailable"),
            ) => Some(b.to_string()),
            Some(_) => Some("adapter_unavailable".to_string()),
        };
        Self {
            turn_state,
            machine_online: bool_field(obj, "machine_online"),
            adapter_available: bool_field(obj, "adapter_available"),
            interrupt_adapter_available: bool_field(obj, "interrupt_adapter_available"),
            can_start_turn: bool_field(obj, "can_start_turn"),
            start_turn_blocked_by: blocked,
            can_interrupt_active_turn: bool_field(obj, "can_interrupt_active_turn"),
            invocation_close_adapter_available: bool_field(
                obj,
                "invocation_close_adapter_available",
            ),
        }
    }

    fn connection(&self) -> &'static str {
        if !self.machine_online {
            "disconnected"
        } else if !self.adapter_available {
            "degraded"
        } else {
            "connected"
        }
    }

    fn turn_is_executing(&self) -> bool {
        matches!(self.turn_state.as_str(), "starting" | "active" | "draining")
    }

    fn interrupt_unavailable_reason(&self) -> &'static str {
        if !self.machine_online {
            "machine_offline"
        } else if !self.interrupt_adapter_available {
            "unsupported"
        } else if !self.turn_is_executing() {
            "no_active_turn"
        } else {
            "interrupt_unavailable"
        }
    }
}

fn project_delegation_task(
    item: &Map<String, Value>,
    children: Option<&Map<String, Value>>,
) -> SessionDelegationTask {
    let parent_tool_call_id = str_field(Some(item), "parent_tool_call_id");
    let native_child_id = str_field(Some(item), "native_child_id");
    let item_id = str_field(Some(item), "id").unwrap_or_default();

    let child = children.and_then(|ch| {
        parent_tool_call_id
            .as_deref()
            .and_then(|k| ch.get(k))
            .or_else(|| {
                native_child_id
                    .as_deref()
                    .and_then(|k| ch.get(&format!("native:{k}")))
            })
            .or_else(|| ch.get(&format!("native:{item_id}")))
            .and_then(Value::as_object)
    });

    let native_progress = as_obj(item.get("native_progress")).map(|np| {
        let last_intent = str_field(Some(np), "last_intent");
        let current_tool = str_field(Some(np), "current_tool");
        let status = str_field(Some(np), "status");
        let step_label = last_intent
            .clone()
            .or_else(|| tool_status_phrase(current_tool.as_deref()))
            .or_else(|| {
                if status.as_deref().map(str::to_ascii_lowercase).as_deref() == Some("thinking") {
                    Some("Thinking".to_string())
                } else {
                    None
                }
            });
        SessionDelegationProgress {
            observed_at: opt_catalog_dt(np.get("observed_at")).map(format_utc),
            status,
            current_tool,
            last_intent,
            tool_count: i64_field(Some(np), "tool_count"),
            requests: i64_field(Some(np), "requests"),
            tokens: i64_field(Some(np), "tokens").or_else(|| i64_field(child, "tokens")),
            context_tokens: i64_field(Some(np), "context_tokens")
                .or_else(|| i64_field(child, "context_tokens")),
            context_window: i64_field(Some(np), "context_window")
                .or_else(|| i64_field(child, "context_window")),
            duration_ms: i64_field(Some(np), "duration_ms")
                .or_else(|| i64_field(child, "duration_ms")),
            step_label,
        }
    });

    let is_fork = item
        .get("is_fork")
        .and_then(Value::as_bool)
        .or_else(|| child.and_then(|c| c.get("is_fork").and_then(Value::as_bool)));
    let spawn_depth =
        i64_field(Some(item), "spawn_depth").or_else(|| i64_field(child, "spawn_depth"));

    SessionDelegationTask {
        id: item_id,
        kind: str_field(Some(item), "kind").unwrap_or_else(|| "other".to_string()),
        status: str_field(Some(item), "status").unwrap_or_else(|| "running".to_string()),
        description: str_field(Some(item), "description"),
        agent_type: str_field(Some(item), "agent_type").or_else(|| str_field(child, "agent_type")),
        model: str_field(Some(item), "model").or_else(|| str_field(child, "model")),
        is_fork,
        parent_agent_id: str_field(Some(item), "parent_agent_id")
            .or_else(|| str_field(child, "parent_agent_id")),
        spawn_depth,
        first_observed_at: opt_catalog_dt(item.get("first_observed_at")).map(format_utc),
        started_at: opt_catalog_dt(item.get("started_at"))
            .or_else(|| opt_catalog_dt(child.and_then(|c| c.get("started_at"))))
            .map(format_utc),
        last_activity_at: opt_catalog_dt(item.get("last_activity_at"))
            .or_else(|| opt_catalog_dt(child.and_then(|c| c.get("last_activity_at"))))
            .map(format_utc),
        session_id: str_field(Some(item), "session_id").or_else(|| str_field(child, "session_id")),
        user_messages: i64_field(Some(item), "user_messages")
            .or_else(|| i64_field(child, "user_messages")),
        assistant_messages: i64_field(Some(item), "assistant_messages")
            .or_else(|| i64_field(child, "assistant_messages")),
        tool_calls: i64_field(Some(item), "tool_calls").or_else(|| i64_field(child, "tool_calls")),
        registered_at: opt_catalog_dt(item.get("registered_at")).map(format_utc),
        native_progress,
        ended_at: opt_catalog_dt(item.get("ended_at"))
            .or_else(|| opt_catalog_dt(child.and_then(|c| c.get("ended_at"))))
            .map(format_utc),
    }
}

fn project_delegation(
    winner: Option<&WinningHead<'_>>,
    now: DateTime<Utc>,
    children: Option<&Map<String, Value>>,
    lease_valid_until: Option<DateTime<Utc>>,
) -> SessionDelegationFacts {
    let Some(w) = winner else {
        return SessionDelegationFacts::default();
    };
    let val_obj = w.value.as_object();
    let source = str_field(Some(w.head), "source");
    let lease_active = lease_valid_until.is_some_and(|l| l > now);
    let raw_items_val = val_obj.and_then(|m| m.get("items"));
    let raw_recent_val = val_obj.and_then(|m| m.get("recent_items"));

    let mut kinds = BTreeMap::new();
    if let Some(raw_kinds) = val_obj
        .and_then(|m| m.get("kinds"))
        .and_then(Value::as_object)
    {
        for (k, v) in raw_kinds {
            if !k.trim().is_empty() {
                if let Some(n) = v.as_i64().filter(|n| !v.is_boolean() && *n > 0) {
                    kinds.insert(k.clone(), n as usize);
                }
            }
        }
    }
    let mut count = i64_field(val_obj, "count")
        .filter(|n| *n >= 0)
        .map(|n| n as usize)
        .unwrap_or_else(|| kinds.values().sum());

    let items = if let Some(arr) = raw_items_val.and_then(Value::as_array) {
        let projected: Vec<SessionDelegationTask> = arr
            .iter()
            .filter_map(Value::as_object)
            .map(|m| project_delegation_task(m, children))
            .collect();
        count = projected.len();
        kinds.clear();
        for task in &projected {
            *kinds.entry(task.kind.clone()).or_insert(0) += 1;
        }
        Some(projected)
    } else {
        None
    };

    let recent_items = raw_recent_val.and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_object)
            .map(|m| project_delegation_task(m, children))
            .collect()
    });

    // Preserve the last reported count for historical copy. Only pending
    // evidence may expose actionable tasks or block a parent.
    if w.valid_until <= now && (!lease_active || count == 0) {
        let empty_items = match raw_items_val {
            Some(Value::Array(arr)) if arr.is_empty() => Some(Vec::new()),
            _ => None,
        };
        return SessionDelegationFacts {
            state: "unknown".to_string(),
            count,
            kinds,
            items: empty_items,
            recent_items,
            blocks_parent: false,
            source,
            observed_at: Some(format_utc(w.observed_at)),
            valid_until: Some(format_utc(w.valid_until)),
        };
    }

    let effective_valid_until = if count > 0 && lease_active {
        w.valid_until.max(lease_valid_until.unwrap())
    } else {
        w.valid_until
    };
    let blocks_parent = count > 0
        && val_obj
            .and_then(|m| m.get("blocks_parent"))
            .and_then(Value::as_bool)
            == Some(true);

    SessionDelegationFacts {
        state: if count > 0 { "pending" } else { "none" }.to_string(),
        count,
        kinds,
        items,
        recent_items,
        blocks_parent,
        source,
        observed_at: Some(format_utc(w.observed_at)),
        valid_until: Some(format_utc(effective_valid_until)),
    }
}

fn delegation_counted_str(d: &SessionDelegationFacts) -> String {
    const ORDER: &[(&str, &str)] = &[
        ("subagent", "subagent"),
        ("shell", "command"),
        ("monitor", "monitor"),
        ("workflow", "workflow"),
        ("teammate", "teammate"),
        ("cloud_session", "cloud session"),
        ("mcp_task", "MCP task"),
        ("other", "task"),
    ];
    let known: HashSet<&str> = ORDER.iter().map(|(k, _)| *k).collect();
    let mut parts = Vec::new();
    for (key, noun) in ORDER {
        let cnt = if *key == "other" {
            d.kinds
                .iter()
                .filter(|(k, _)| !known.contains(k.as_str()) || k.as_str() == "other")
                .map(|(_, v)| *v)
                .sum()
        } else {
            *d.kinds.get(*key).unwrap_or(&0)
        };
        if cnt > 0 {
            let suffix = if cnt == 1 { "" } else { "s" };
            parts.push(format!("{cnt} {noun}{suffix}"));
        }
    }
    if parts.is_empty() {
        let noun = if d.count == 1 { "task" } else { "tasks" };
        format!("{} background {noun}", d.count)
    } else {
        parts.join(" · ")
    }
}

fn delegation_label(d: &SessionDelegationFacts, blocked: bool) -> String {
    let counted = delegation_counted_str(d);
    if blocked {
        format!("Waiting on {counted}")
    } else {
        format!("{counted} still running")
    }
}

fn with_background(label: &str, d: &SessionDelegationFacts) -> String {
    if d.state == "pending" && d.count > 0 {
        format!("{label} · {}", delegation_counted_str(d))
    } else {
        label.to_string()
    }
}

fn delegation_has_active_agent(d: &SessionDelegationFacts) -> bool {
    if let Some(items) = &d.items {
        items.iter().any(|item| {
            matches!(item.kind.as_str(), "subagent" | "teammate")
                && !matches!(
                    item.status.trim().to_ascii_lowercase().as_str(),
                    "waiting"
                        | "completed"
                        | "failed"
                        | "killed"
                        | "stopped"
                        | "cancelled"
                        | "canceled"
                        | "aborted"
                        | "timed_out"
                )
        })
    } else {
        *d.kinds.get("subagent").unwrap_or(&0) > 0 || *d.kinds.get("teammate").unwrap_or(&0) > 0
    }
}

/// A transcript that advanced past the moment the phase was observed.
fn phase_superseded(observed_at: Option<&str>, transcript_last_at: Option<&str>) -> bool {
    let parse = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    match (
        observed_at.and_then(parse),
        transcript_last_at.and_then(parse),
    ) {
        (Some(ao), Some(tl)) => tl > ao + Duration::seconds(PHASE_SUPERSEDED_SKEW_SECONDS),
        _ => false,
    }
}

fn last_seen_label(raw_kind: &str) -> Option<&'static str> {
    Some(match raw_kind {
        "thinking" => "Last observed thinking",
        "running" => "Last observed running a tool",
        "compacting" => "Last observed compacting context",
        "idle" | "needs_user" => "Last observed idle",
        "blocked" => "Last observed blocked",
        "stalled" => "Last observed stalled",
        _ => return None,
    })
}

fn turn_time_from_us(us: Option<i64>) -> Option<DateTime<Utc>> {
    let us = us?;
    DateTime::<Utc>::from_timestamp_micros(us)
}

/// Project one catalog row (`{"facts": {...}, "heads": [...]}`) into canonical
/// `SessionStateFacts` + `timeline_anchor_at`.
pub fn project_catalog_session_facts(
    row: &Value,
    commit_seq: i64,
    observed_at_str: &str,
) -> ProjectedCatalogSession {
    let now = DateTime::parse_from_rfc3339(observed_at_str)
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now());

    let facts = as_obj(row.get("facts"));
    let heads: &[Value] = if row.get("heads_truncated").and_then(Value::as_bool) == Some(true) {
        &[]
    } else {
        row.get("heads")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    };

    let catalog = as_obj(facts.and_then(|f| f.get("catalog")));
    let card = as_obj(facts.and_then(|f| f.get("card")));
    let readiness = as_obj(facts.and_then(|f| f.get("readiness")));
    let latest_run = as_obj(facts.and_then(|f| f.get("latest_run")));
    let runtime = as_obj(facts.and_then(|f| f.get("runtime")));
    let primary_thread = as_obj(facts.and_then(|f| f.get("primary_thread")));
    let latest_console_turn = as_obj(facts.and_then(|f| f.get("latest_console_turn")));
    let connections = facts
        .and_then(|f| f.get("connections"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let delegation_children = as_obj(facts.and_then(|f| f.get("delegation_children")));

    let session_id = str_field(catalog, "session_id").unwrap_or_default();
    let provider = str_field(catalog, "provider");
    let supported_ops = supported_operations(provider.as_deref());

    // 1. Mode (run-scoped: latest run owns current mode; birth provenance is fallback)
    let origin_kind = str_field(catalog, "origin_kind");
    let launch_surface = str_field(catalog, "launch_surface");
    let execution_lifetime = str_field(readiness, "execution_lifetime");
    let launch_origin = str_field(latest_run, "launch_origin");
    let has_run = str_field(latest_run, "id").is_some();
    let owns_control = connections.iter().any(|c| {
        matches!(
            str_field(c.as_object(), "acquisition_kind").as_deref(),
            Some("spawned_control" | "adopted_control")
        )
    });
    let mode = if has_run && launch_origin.as_deref() == Some("console_turn") {
        "console"
    } else if has_run && launch_origin.as_deref() == Some("longhouse_continued") {
        "helm"
    } else if has_run && launch_origin.as_deref() == Some("longhouse_spawned") {
        if origin_kind.as_deref() == Some("console") {
            "console"
        } else {
            "helm"
        }
    } else if execution_lifetime.as_deref() == Some("live_control") || owns_control {
        "helm"
    } else if origin_kind.as_deref() == Some("console")
        || execution_lifetime.as_deref() == Some("one_shot")
        || matches!(launch_surface.as_deref(), Some("web" | "ios" | "api"))
    {
        "console"
    } else {
        "shadow"
    }
    .to_string();

    // 2. Disposition
    let closed_at = opt_wire_dt(catalog.and_then(|c| c.get("closed_at")));
    let disposition = match closed_at {
        None => SessionDispositionFacts {
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
        },
        Some(dt) => SessionDispositionFacts {
            state: "closed".to_string(),
            closed_at: Some(format_utc(dt)),
            close_reason: Some(
                str_field(catalog, "close_reason").unwrap_or_else(|| "user_closed".to_string()),
            ),
        },
    };

    // 3. Launch
    let launch = match str_field(readiness, "state").as_deref() {
        Some(s @ ("pending" | "dispatched" | "failed" | "adopted" | "abandoned")) => {
            Some(SessionLaunchFacts {
                state: s.to_string(),
                error_code: str_field(readiness, "error_code"),
                error_message: str_field(readiness, "error_message"),
            })
        }
        _ => None,
    };

    // 4. Console control projection (when not pre-injected, default to offline for Console or ended Helm)
    let resume_info = as_obj(facts.and_then(|f| f.get("resume")));
    let shadow_import = mode == "shadow" && !has_run && bool_field(resume_info, "shadow_import");
    let console_control_map = as_obj(facts.and_then(|f| f.get("console_control")));
    let cp = if console_control_map.is_some() {
        ConsoleControlProj::from_catalog_facts(console_control_map)
    } else if mode == "console"
        || shadow_import
        || (mode == "helm" && opt_wire_dt(latest_run.and_then(|r| r.get("ended_at"))).is_some())
    {
        let device_id =
            str_field(primary_thread, "device_id").or_else(|| str_field(catalog, "device_id"));
        let cwd = str_field(primary_thread, "cwd").or_else(|| str_field(catalog, "cwd"));
        let target_ok = device_id.is_some() && cwd.is_some();
        let resume_obj = as_obj(facts.and_then(|f| f.get("resume")));
        let native_ok = if origin_kind.as_deref() == Some("console") {
            true
        } else {
            let has_pid = str_field(resume_obj, "provider_session_id").is_some();
            let needs_source = matches!(provider.as_deref(), Some("pi" | "omp"))
                && !shadow_import
                && str_field(primary_thread, "origin_kind").as_deref() != Some("shadow");
            has_pid && (!needs_source || str_field(resume_obj, "source_path").is_some())
        };
        let blocked_by = if closed_at.is_some() {
            Some("session_closed".to_string())
        } else if !target_ok {
            Some("execution_target_missing".to_string())
        } else if !native_ok {
            Some("native_thread_missing".to_string())
        } else {
            Some("machine_offline".to_string())
        };
        let ts = str_field(latest_console_turn, "state")
            .unwrap_or_else(|| "idle".to_string())
            .to_ascii_lowercase();
        ConsoleControlProj {
            turn_state: match ts.as_str() {
                "idle" | "queued" | "starting" | "active" | "draining" => ts,
                _ => "idle".to_string(),
            },
            machine_online: false,
            adapter_available: false,
            interrupt_adapter_available: false,
            can_start_turn: false,
            start_turn_blocked_by: blocked_by,
            can_interrupt_active_turn: false,
            invocation_close_adapter_available: false,
        }
    } else {
        ConsoleControlProj::from_catalog_facts(None)
    };

    // 5. Host facts
    let heartbeat = as_obj(facts.and_then(|f| f.get("machine_heartbeat")));
    let heartbeat_at = opt_catalog_dt(heartbeat.and_then(|hb| hb.get("received_at")));
    let host = match heartbeat {
        None => SessionHostFacts {
            state: "unknown".to_string(),
            observed_at: None,
        },
        Some(hb) => match heartbeat_at {
            None => SessionHostFacts {
                state: "unknown".to_string(),
                observed_at: None,
            },
            Some(obs) => {
                // Catalogd reads SQLite's 0/1 flag. Older snapshots may use a JSON boolean.
                let state = if bool_field(Some(hb), "is_offline")
                    || i64_field(Some(hb), "is_offline") == Some(1)
                {
                    "offline"
                } else if now - obs >= Duration::seconds(HEARTBEAT_STALE_SECONDS) {
                    "stale"
                } else {
                    "online"
                };
                SessionHostFacts {
                    state: state.to_string(),
                    observed_at: Some(format_utc(obs)),
                }
            }
        },
    };

    // 6. Run bindings & bound control coordinates
    let latest_run_id = str_field(latest_run, "id");
    let latest_run_ended = opt_wire_dt(latest_run.and_then(|r| r.get("ended_at")));
    let durable_run_id = if latest_run_ended.is_some() {
        None
    } else {
        latest_run_id.clone()
    };
    // A Console process outlives its runs: every background-task wake opens a new
    // run under the same `claude --print` process. Console activity therefore
    // binds to the latest run, not the open one, so the gap between wakes keeps
    // the main loop's last observation instead of discarding it (a Console row
    // once read `Idle 6h ago` mid-turn, 2026-12-04). Helm and Shadow bind to the
    // open run only, and a machine assertion renews only an open run's evidence
    // (`runtime_asserted_at` below).
    let activity_run_id = if mode == "console" {
        latest_run_id.as_deref()
    } else {
        durable_run_id.as_deref()
    };
    let runtime_asserted_at = if durable_run_id.is_some() || mode != "console" {
        let typed = opt_wire_dt(facts.and_then(|f| f.get("activity_asserted_at")));
        let legacy = opt_wire_dt(runtime.and_then(|r| r.get("last_asserted_at")));
        match (typed, legacy) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    } else {
        None
    };

    let mut allowed_control_coords: HashSet<(String, String, String)> = HashSet::new();
    let mut control_assertions: HashMap<(String, String, String), (String, DateTime<Utc>)> =
        HashMap::new();
    for conn in connections {
        let Some(cobj) = conn.as_object() else {
            continue;
        };
        if cobj.get("released_at").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let cstate = str_field(Some(cobj), "state")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(cstate.as_str(), "released" | "ended") {
            continue;
        }
        if let (Some(rid), Some(cid), Some(lg)) = (
            str_field(Some(cobj), "run_id"),
            str_field(Some(cobj), "adapter_connection_id"),
            str_field(Some(cobj), "lease_generation"),
        ) {
            let coord = (rid, cid, lg);
            allowed_control_coords.insert(coord.clone());
            if let Some(lh) = opt_wire_dt(cobj.get("last_health_at")) {
                control_assertions.insert(coord, (cstate, lh));
            }
        }
    }

    // 7. Shadow activity
    let mut activity_winner = select_effective_head(
        heads,
        "activity",
        &session_id,
        activity_run_id,
        true,
        true,
        now,
        runtime_asserted_at,
        None,
        None,
    );
    // An explicit disconnect supersedes the last pre-disconnect phase,
    // even inside its short observation window.
    if mode == "console" && host.state == "offline" {
        if let (Some(head), Some(at)) = (activity_winner.as_mut(), heartbeat_at) {
            if head.observed_at <= at {
                head.valid_until = head.valid_until.min(at).min(now);
            }
        }
    }
    let mut activity = match &activity_winner {
        None => SessionActivityFacts {
            state: "unknown".to_string(),
            raw_kind: None,
            tool: None,
            source: None,
            observed_at: None,
            valid_until: None,
            live_work: None,
        },
        Some(w) => {
            let vobj = w.value.as_object();
            let kind = str_field(vobj, "kind").unwrap_or_default();
            let raw_kind = str_field(vobj, "raw_kind").or_else(|| {
                if kind.is_empty() {
                    None
                } else {
                    Some(kind.clone())
                }
            });
            let state = if w.valid_until > now {
                activity_state_from_kind(&kind)
            } else {
                "unknown"
            };
            SessionActivityFacts {
                state: state.to_string(),
                raw_kind,
                tool: str_field(vobj, "tool_name"),
                source: str_field(Some(w.head), "source"),
                observed_at: Some(format_utc(w.observed_at)),
                valid_until: Some(format_utc(w.valid_until)),
                live_work: vobj
                    .and_then(|value| value.get("live_work"))
                    .filter(|_| w.valid_until > now)
                    .and_then(SessionLiveWork::from_value),
            }
        }
    };

    // 8. Shadow control
    let control_winner = select_effective_head(
        heads,
        "control",
        &session_id,
        durable_run_id.as_deref(),
        true,
        false,
        now,
        None,
        Some(&allowed_control_coords),
        Some(&control_assertions),
    );
    let shadow_control = control_winner.as_ref().map(|w| {
        let vobj = w.value.as_object();
        let connection = match str_field(vobj, "state").as_deref() {
            Some("attached") => "connected",
            Some("degraded") => "degraded",
            Some("detached") => "disconnected",
            _ => "unknown",
        };
        let grants: HashSet<String> = vobj
            .and_then(|m| m.get("granted_operations"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let make_action = |op: &str| {
            if !supported_ops.contains(op) {
                SessionActionAvailability::unavailable("unsupported")
            } else if !grants.contains(op) {
                SessionActionAvailability::unavailable("not_granted")
            } else if connection != "connected" {
                SessionActionAvailability::unavailable("connection_unavailable")
            } else {
                SessionActionAvailability::available()
            }
        };
        let terminal_attached = vobj
            .and_then(|m| m.get("terminal_attached"))
            .and_then(Value::as_bool);
        SessionControlFacts {
            ownership: "owned".to_string(),
            connection: connection.to_string(),
            control_plane: None,
            connection_id: str_field(vobj, "connection_id"),
            lease_generation: str_field(vobj, "lease_generation"),
            terminal_attached,
            actions: SessionControlActions {
                start_turn: SessionActionAvailability::unavailable("not_console"),
                send_input: make_action("send_input"),
                interrupt: make_action("interrupt"),
                terminate: make_action("terminate"),
                reattach: SessionActionAvailability::unavailable("reattach_unavailable"),
                resume: make_action("resume"),
                branch: SessionActionAvailability::unavailable("resume_unavailable"),
            },
            observed_at: Some(format_utc(w.observed_at)),
            valid_until: Some(format_utc(w.valid_until)),
        }
    });

    // 9. Run facts (uses shadow control & shadow activity)
    let run = match latest_run_id.as_deref() {
        None => {
            if launch
                .as_ref()
                .is_some_and(|l| matches!(l.state.as_str(), "pending" | "dispatched"))
            {
                Some(SessionRunFacts {
                    id: None,
                    lifecycle: "starting".to_string(),
                    started_at: opt_wire_dt(readiness.and_then(|c| c.get("created_at")))
                        .or_else(|| opt_wire_dt(catalog.and_then(|c| c.get("started_at"))))
                        .map(format_utc),
                    ended_at: None,
                    end_reason: None,
                })
            } else {
                None
            }
        }
        Some(rid) => {
            let started_at = opt_wire_dt(latest_run.and_then(|r| r.get("started_at")));
            let run_evidence_current = shadow_control.as_ref().is_some_and(|c| {
                control_winner.as_ref().is_some_and(|w| w.valid_until > now)
                    && matches!(c.connection.as_str(), "connected" | "degraded")
            }) || activity_winner.as_ref().is_some_and(|w| {
                w.valid_until > now
                    && matches!(
                        activity.state.as_str(),
                        "thinking" | "executing" | "blocked"
                    )
            }) || launch
                .as_ref()
                .is_some_and(|l| matches!(l.state.as_str(), "pending" | "dispatched"));

            let lifecycle = if latest_run_ended.is_some() {
                "ended"
            } else if mode == "console" {
                match cp.turn_state.as_str() {
                    "queued" | "starting" => "starting",
                    "active" | "draining" => "running",
                    _ => "unknown",
                }
            } else if run_evidence_current {
                "running"
            } else {
                "unknown"
            };

            let end_reason = if latest_run_ended.is_none() {
                None
            } else {
                let exit_status = str_field(latest_run, "exit_status");
                let rt_run_id = str_field(runtime, "run_id");
                let rt_state = str_field(runtime, "terminal_state");
                let rt_reason = str_field(runtime, "terminal_reason");
                let matches_run = rt_run_id.is_none() || rt_run_id.as_deref() == Some(rid);
                let terminal_known = rt_state.as_deref().is_some_and(|s| {
                    RUN_END_TERMINAL_STATES.contains(&s) || RUN_TERMINAL_STATES.contains(&s)
                });
                if matches_run && terminal_known {
                    let rts = rt_state.as_deref().unwrap_or("");
                    if rts == "run_failed"
                        && !rt_reason
                            .as_deref()
                            .is_some_and(|r| FAILED_RUN_END_REASONS.contains(&r))
                    {
                        Some("run_failed".to_string())
                    } else if rts == "run_completed" {
                        if matches!(rt_reason.as_deref(), Some("run_completed" | "exit_0")) {
                            rt_reason
                        } else {
                            exit_status.or_else(|| Some("run_completed".to_string()))
                        }
                    } else if rt_reason.is_some() {
                        rt_reason
                    } else {
                        exit_status.or(rt_state)
                    }
                } else {
                    exit_status
                }
            };

            Some(SessionRunFacts {
                id: Some(rid.to_string()),
                lifecycle: lifecycle.to_string(),
                started_at: started_at.map(format_utc),
                ended_at: latest_run_ended.map(format_utc),
                end_reason,
            })
        }
    };

    // 10. Shadow delegation
    let delegation_run_id = if mode == "console" {
        latest_run_id.as_deref()
    } else {
        durable_run_id.as_deref()
    };
    let mut delegation_winner = select_effective_head(
        heads,
        "delegation",
        &session_id,
        delegation_run_id,
        true,
        true,
        now,
        None,
        None,
        None,
    );
    // Console registries can be valid for 30 minutes. A sleeping machine
    // cannot confirm that work. Carry the earlier deadline on the wire so
    // even a disconnected reader retires the claim without another frame.
    // A heartbeat can never extend the provider's own deadline. Helm has
    // its independent attached-control lease below.
    if mode == "console" {
        let interrupted_at = opt_catalog_dt(heartbeat.and_then(|hb| hb.get("interrupted_at")));
        let resumed_at = opt_catalog_dt(heartbeat.and_then(|hb| hb.get("reconnected_at")));
        if let (Some(head), Some(heartbeat)) = (delegation_winner.as_mut(), heartbeat_at) {
            // A heartbeat after a gap proves reachability only. A task
            // observed before the interruption still needs confirmation.
            let expires = if host.state == "offline" {
                heartbeat.min(now)
            } else if let Some(at) =
                interrupted_at.filter(|_| resumed_at.is_some_and(|t| head.observed_at < t))
            {
                at.max(head.observed_at).min(now)
            } else {
                heartbeat + Duration::seconds(HEARTBEAT_STALE_SECONDS)
            };
            head.valid_until = head.valid_until.min(expires);
        }
    }
    let shadow_delegation =
        project_delegation(delegation_winner.as_ref(), now, delegation_children, None);

    // 11. Served control
    let resume_action = compute_resume_action(
        &mode,
        &supported_ops,
        run.as_ref(),
        &shadow_delegation,
        &cp,
        &host,
        heads,
        &session_id,
        provider.as_deref(),
        str_field(catalog, "cwd").as_deref(),
        as_obj(facts.and_then(|f| f.get("resume"))),
        now,
    );
    // Branch is gated by Resume (same continuation contract, same reasons) plus
    // its own capability: `fork_thread` in the provider schema. `can_resume`
    // never implies fork, and the same-thread continuation oracle must not be
    // reused for branches.
    let branch_action = if resume_action.state != "available" {
        SessionActionAvailability::unavailable(
            resume_action
                .reason
                .as_deref()
                .unwrap_or("resume_unavailable"),
        )
    } else if !supported_ops.contains("fork_thread") {
        SessionActionAvailability::unavailable("fork_unsupported")
    } else if str_field(catalog, "permission_mode_source").is_none() {
        SessionActionAvailability::unavailable("permission_mode_unknown")
    } else {
        SessionActionAvailability::available()
    };

    let (reattach_ok, reattach_reason) = compute_durable_reattach(
        &mode,
        &supported_ops,
        shadow_control.is_some(),
        run.as_ref(),
        latest_run_id.as_deref(),
        connections,
    );

    let ended_helm_continuable = mode == "helm"
        && run.as_ref().is_some_and(|r| r.lifecycle == "ended")
        && disposition.state == "open";
    let start_turn_eligible = mode == "console" || ended_helm_continuable || shadow_import;
    let import_blocker = str_field(resume_info, "blocked_by").filter(|_| shadow_import);
    let start_turn_action = if let Some(reason) = import_blocker {
        SessionActionAvailability::unavailable(reason)
    } else if start_turn_eligible && cp.can_start_turn {
        SessionActionAvailability::available()
    } else {
        SessionActionAvailability::unavailable(if start_turn_eligible {
            cp.start_turn_blocked_by
                .as_deref()
                .unwrap_or("start_turn_unavailable")
        } else {
            "not_console"
        })
    };

    let durable_control_plane = connections
        .iter()
        .rev()
        .filter_map(Value::as_object)
        .find(|c| {
            c.get("released_at").map_or(true, Value::is_null)
                && str_field(Some(c), "control_plane").is_some()
        })
        .and_then(|c| str_field(Some(c), "control_plane"));

    let served_control = if mode == "console" {
        let parked_pending = cp.turn_state == "idle"
            && run
                .as_ref()
                .is_some_and(|r| r.id.is_some() && r.lifecycle == "ended")
            && shadow_delegation.state == "pending"
            && shadow_delegation.count > 0;
        let interrupt_ok = cp.can_interrupt_active_turn
            || (parked_pending && cp.machine_online && cp.invocation_close_adapter_available);
        let interrupt_action = if interrupt_ok {
            SessionActionAvailability::available()
        } else if parked_pending && cp.machine_online && !cp.invocation_close_adapter_available {
            SessionActionAvailability::unavailable("unsupported")
        } else {
            SessionActionAvailability::unavailable(cp.interrupt_unavailable_reason())
        };
        SessionControlFacts {
            ownership: "owned".to_string(),
            connection: cp.connection().to_string(),
            control_plane: durable_control_plane,
            connection_id: None,
            lease_generation: None,
            terminal_attached: None,
            actions: SessionControlActions {
                start_turn: start_turn_action,
                send_input: SessionActionAvailability::unavailable("use_start_turn"),
                interrupt: interrupt_action,
                terminate: SessionActionAvailability::unavailable("unsupported"),
                reattach: SessionActionAvailability::unavailable("not_helm"),
                resume: resume_action,
                branch: branch_action,
            },
            observed_at: None,
            valid_until: None,
        }
    } else if let Some(mut obs) = shadow_control {
        let reattach = if obs.connection != "connected" && reattach_ok {
            SessionActionAvailability::available()
        } else if obs.connection == "connected" {
            SessionActionAvailability::unavailable("already_connected")
        } else {
            SessionActionAvailability::unavailable(reattach_reason)
        };
        obs.control_plane = connections
            .iter()
            .filter_map(Value::as_object)
            .find(|c| {
                str_field(Some(c), "adapter_connection_id") == obs.connection_id
                    && str_field(Some(c), "lease_generation") == obs.lease_generation
            })
            .and_then(|c| str_field(Some(c), "control_plane"));
        obs.actions.start_turn = start_turn_action;
        obs.actions.reattach = reattach;
        obs.actions.resume = resume_action;
        obs.actions.branch = branch_action;
        obs
    } else {
        let owned = mode == "helm";
        let unavail = if owned {
            "control_unknown"
        } else {
            "observe_only"
        };
        SessionControlFacts {
            ownership: if owned { "owned" } else { "unowned" }.to_string(),
            connection: if mode == "shadow" {
                "not_applicable"
            } else {
                "unknown"
            }
            .to_string(),
            control_plane: durable_control_plane,
            connection_id: None,
            lease_generation: None,
            terminal_attached: None,
            actions: SessionControlActions {
                start_turn: start_turn_action,
                send_input: SessionActionAvailability::unavailable(unavail),
                interrupt: SessionActionAvailability::unavailable(unavail),
                terminate: SessionActionAvailability::unavailable(unavail),
                reattach: if mode == "helm" && reattach_ok {
                    SessionActionAvailability::available()
                } else {
                    SessionActionAvailability::unavailable(reattach_reason)
                },
                resume: resume_action,
                branch: branch_action,
            },
            observed_at: None,
            valid_until: None,
        }
    };

    // 12. Helm activity lease hold
    let control_valid_dt = served_control
        .valid_until
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    let transcript_last_at = opt_wire_dt(catalog.and_then(|c| c.get("last_activity_at")));
    let activity_obs_dt = activity_winner.as_ref().map(|w| w.observed_at);
    let superseded = match (activity_obs_dt, transcript_last_at) {
        (Some(ao), Some(tl)) => tl > ao + Duration::seconds(PHASE_SUPERSEDED_SKEW_SECONDS),
        _ => false,
    };
    if !superseded
        && mode == "helm"
        && activity.state == "unknown"
        && matches!(
            activity.raw_kind.as_deref(),
            Some("thinking" | "running" | "compacting")
        )
        && !matches!(activity.source.as_deref(), Some("fallback" | "progress"))
        && matches!(served_control.connection.as_str(), "connected" | "degraded")
        && control_valid_dt.is_some_and(|cv| cv > now)
    {
        if let Some(rk) = activity.raw_kind.as_deref() {
            activity.state = activity_state_from_kind(rk).to_string();
            activity.valid_until = served_control.valid_until.clone();
        }
    }

    // 13. Helm delegation lease hold
    let mut delegation = if mode == "helm"
        && shadow_delegation.observed_at.is_some()
        && matches!(served_control.connection.as_str(), "connected" | "degraded")
        && control_valid_dt.is_some_and(|cv| cv > now)
        && (shadow_delegation.state == "unknown"
            || (shadow_delegation.state == "pending"
                && delegation_winner
                    .as_ref()
                    .is_some_and(|w| w.valid_until < control_valid_dt.unwrap())))
    {
        let helm_winner = select_effective_head(
            heads,
            "delegation",
            &session_id,
            durable_run_id.as_deref(),
            true,
            true,
            now,
            None,
            None,
            None,
        );
        project_delegation(
            helm_winner.as_ref(),
            now,
            delegation_children,
            control_valid_dt,
        )
    } else {
        shadow_delegation
    };

    // 14. Pending interaction
    let pending_interaction =
        project_pending_interaction(as_obj(facts.and_then(|f| f.get("pending_interaction"))));

    // 15. Transcript facts
    let started_at = opt_catalog_dt(catalog.and_then(|c| c.get("started_at"))).unwrap_or(now);
    let last_activity_dt = opt_catalog_dt(card.and_then(|c| c.get("last_activity_at")))
        .or_else(|| opt_catalog_dt(catalog.and_then(|c| c.get("last_activity_at"))))
        .unwrap_or(started_at);
    let user_messages = i64_field(card, "user_messages")
        .or_else(|| i64_field(catalog, "user_messages"))
        .unwrap_or(0);
    let assistant_messages = i64_field(card, "assistant_messages")
        .or_else(|| i64_field(catalog, "assistant_messages"))
        .unwrap_or(0);
    let archive_state = str_field(card, "archive_state").or_else(|| {
        if card.is_none() {
            Some("pending".to_string())
        } else {
            None
        }
    });
    let coords = as_obj(facts.and_then(|f| f.get("transcript_coordinates")));
    let source_rev = i64_field(coords, "source_revision");
    let durable_rev = i64_field(coords, "durable_revision");
    let render_rev = i64_field(coords, "render_revision");
    let transcript_rev = i64_field(coords, "transcript_revision").unwrap_or(0);
    let last_append_at = opt_catalog_dt(coords.and_then(|c| c.get("last_append_at")));
    let legacy_rev = i64_field(catalog, "transcript_revision").unwrap_or(0);

    // Observe-only live_observation: true when shadow mode has a fresh active runtime or open connection
    // For storage-v2 catalog facts, live_observation is derived from capabilities.observe_only (false for historical/imported).
    let live_observation = false;
    let has_expected_content = source_rev.is_some_and(|v| v > 0)
        || durable_rev.is_some_and(|v| v > 0)
        || render_rev.is_some_and(|v| v > 0)
        || legacy_rev > 0
        || user_messages > 0
        || assistant_messages > 0;
    let revision_lag = match (source_rev, render_rev) {
        (Some(sr), Some(rr)) => Some(sr > rr),
        _ => None,
    };
    let lagging = revision_lag == Some(true)
        || (archive_state.as_deref() == Some("pending") && has_expected_content)
        || (revision_lag.is_none() && user_messages > assistant_messages);
    let convergence = if lagging {
        "lagging"
    } else if archive_state.as_deref() == Some("pending") && !has_expected_content {
        "current"
    } else if revision_lag == Some(false)
        || matches!(archive_state.as_deref(), Some("current" | "legacy_hot"))
    {
        "current"
    } else {
        "unknown"
    };
    let transcript = SessionTranscriptFacts {
        convergence: convergence.to_string(),
        source_revision: source_rev,
        durable_revision: durable_rev,
        render_revision: render_rev,
        transcript_revision: transcript_rev,
        last_append_at: last_append_at.map(format_utc),
        searchable: legacy_rev > 0 || user_messages > 0 || assistant_messages > 0,
        live_observation,
    };

    // 16. Turn facts (with Claim B wake-turn clock fix)
    let turn = project_turn_facts(
        catalog.and_then(|c| c.get("turn_state")),
        &activity,
        latest_run,
        latest_console_turn,
    );

    // 17. Timestamps, done_at, working_set, unread
    let last_result_dt = opt_wire_dt(catalog.and_then(|c| c.get("last_console_result_at")));
    let last_read_dt = opt_wire_dt(catalog.and_then(|c| c.get("last_read_at")));
    let done_dt = opt_wire_dt(catalog.and_then(|c| c.get("done_at")));
    let last_result_outcome = str_field(catalog, "last_console_result_outcome");
    let last_user_input_dt = opt_wire_dt(catalog.and_then(|c| c.get("last_user_input_at")));

    // Console has no terminal to exit, so "Done" is the user's desk-close.
    // `done_at` is a timestamp, not a boolean: a result that settles after it
    // keeps the session open with no dispatch race, and a result that landed
    // milliseconds before the click is not buried. A session never jumps
    // between sections on its own: it stays in `open` until Done (Console) or
    // the terminal exits (Helm). Unread is derived here, never stored, and is
    // kept apart from `presentation.primary` so Live Activities do not flicker
    // from Finished to Idle when the result is read.
    let console_turn_live = matches!(
        str_field(latest_console_turn, "state").as_deref(),
        Some("queued" | "starting" | "active" | "draining")
    );
    let working_set = if disposition.state == "closed" {
        "history"
    } else if mode != "console" && run.as_ref().is_some_and(|r| r.lifecycle == "ended") {
        "history"
    } else if mode == "console"
        && (console_turn_live
            || run
                .as_ref()
                .is_some_and(|r| matches!(r.lifecycle.as_str(), "starting" | "running"))
            || (delegation.state == "pending" && delegation.count > 0))
    {
        // Live work outranks Done. Expired activity evidence says nothing about
        // the turn ending, so it never lets a running turn leave Open.
        "open"
    } else if pending_interaction.is_some()
        || matches!(activity.state.as_str(), "thinking" | "executing")
    {
        "open"
    } else if mode == "console" {
        if done_dt.is_some_and(|d| last_result_dt.is_none_or(|res| res <= d)) {
            "history"
        } else {
            "open"
        }
    } else if (delegation.state == "pending" && delegation.count > 0)
        || served_control.terminal_attached == Some(true)
    {
        "open"
    } else {
        "history"
    }
    .to_string();

    // A parked Console can outlive its run. Keep the last report until
    // the session itself leaves Open, without reviving its actions.
    if working_set != "open" && delegation.state != "none" {
        delegation = SessionDelegationFacts {
            recent_items: delegation.recent_items,
            ..Default::default()
        };
    }

    // A terminal session enters Open when its run starts. A Console session
    // enters when it is created, or at the first turn after Done or a terminal.
    // Unknown stays absent: falling back to `now` would change on every read.
    let opened_at = if working_set == "open" {
        let entered = if mode == "console" {
            opt_wire_dt(facts.and_then(|f| f.get("console_opened_at")))
        } else {
            run.as_ref()
                .and_then(|r| r.started_at.as_deref())
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc))
        };
        entered
            .max(opt_catalog_dt(catalog.and_then(|c| c.get("started_at"))))
            .map(format_utc)
    } else {
        None
    };

    let unread = if working_set != "open" {
        false
    } else {
        match last_result_dt {
            None => false,
            Some(res) => {
                let covered_by_done = done_dt.is_some_and(|d| res <= d);
                !covered_by_done && last_read_dt.map_or(true, |rd| res > rd)
            }
        }
    };

    let machine_name = str_field(catalog, "device_id");
    let turn_started_dt = turn
        .as_ref()
        .and_then(|t| t.started_at.as_deref())
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc));
    let provider_failure = project_provider_failure(
        facts,
        provider.as_deref(),
        machine_name.as_deref(),
        turn_started_dt,
        last_user_input_dt,
    );

    // 18. Presentation (Policy v11)
    let presentation = assemble_presentation(
        now,
        opt_wire_dt(readiness.and_then(|r| r.get("expires_at"))),
        &mode,
        &disposition,
        &working_set,
        launch.as_ref(),
        run.as_ref(),
        &activity,
        &delegation,
        &served_control,
        pending_interaction.as_ref(),
        &transcript,
        turn.as_ref(),
        provider_failure.as_ref(),
        machine_name.as_deref(),
    );

    // Only content or progress can advance the inbox clock. A process
    // assertion, control lease, or restated waiting phase cannot.
    let progress =
        opt_catalog_dt(runtime.and_then(|r| r.get("last_progress_at"))).filter(|at| *at <= now);
    let timeline_anchor_at = Some(format_utc(
        progress.map_or(last_activity_dt, |at| at.max(last_activity_dt)),
    ));

    let session_state = SessionStateFacts {
        state_contract_version: STATE_CONTRACT_VERSION,
        presentation_policy_version: PRESENTATION_POLICY_VERSION,
        commit_seq,
        mode,
        disposition,
        launch,
        run,
        activity,
        delegation,
        control: Some(served_control),
        pending_interaction,
        transcript,
        host,
        turn,
        last_user_input_at: last_user_input_dt.map(format_utc),
        last_result_at: last_result_dt.map(format_utc),
        last_result_outcome,
        done_at: done_dt.map(format_utc),
        opened_at,
        unread,
        working_set,
        presentation,
    };

    let fact_sources = [("activity", &activity_winner), ("control", &control_winner)]
        .into_iter()
        .filter_map(|(family, winner)| winner.as_ref().map(|w| w.diagnostic(family)))
        .collect();

    ProjectedCatalogSession {
        session_state,
        fact_sources,
        timeline_anchor_at,
        last_activity_at: Some(format_utc(last_activity_dt)),
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_resume_action(
    mode: &str,
    supported_ops: &HashSet<&str>,
    run: Option<&SessionRunFacts>,
    delegation: &SessionDelegationFacts,
    cp: &ConsoleControlProj,
    host: &SessionHostFacts,
    heads: &[Value],
    session_id: &str,
    provider: Option<&str>,
    cwd: Option<&str>,
    resume_obj: Option<&Map<String, Value>>,
    now: DateTime<Utc>,
) -> SessionActionAvailability {
    if !matches!(mode, "helm" | "console") {
        return SessionActionAvailability::unavailable("not_helm");
    }
    if !supported_ops.contains("resume") {
        return SessionActionAvailability::unavailable("unsupported");
    }
    if run.is_some_and(|r| matches!(r.lifecycle.as_str(), "starting" | "running")) {
        return SessionActionAvailability::unavailable("run_active");
    }
    if mode == "console" {
        if cp.turn_state != "idle" {
            return SessionActionAvailability::unavailable("run_active");
        }
        if run.is_some_and(|r| r.lifecycle == "ended")
            && delegation.state == "pending"
            && delegation.count > 0
        {
            return SessionActionAvailability::unavailable("console_invocation_parked");
        }
    }
    if matches!(host.state.as_str(), "offline" | "stale") {
        return SessionActionAvailability::unavailable("machine_offline");
    }
    if host.state == "unknown" {
        return SessionActionAvailability::unavailable("machine_unknown");
    }
    let Some(winner) = select_effective_head(
        heads,
        "continuation",
        session_id,
        None,
        false,
        true,
        now,
        None,
        None,
        None,
    ) else {
        return SessionActionAvailability::unavailable("contract_missing");
    };
    if now - winner.observed_at > Duration::hours(CONTINUATION_RETENTION_HOURS) {
        return SessionActionAvailability::unavailable("contract_missing");
    }
    let vobj = winner.value.as_object();
    if provider.is_none() || str_field(vobj, "provider").as_deref() != provider {
        return SessionActionAvailability::unavailable("provider_incompatible");
    }
    if str_field(vobj, "contract_state").as_deref() != Some("valid") {
        return SessionActionAvailability::unavailable(
            str_field(vobj, "unavailable_reason").unwrap_or_else(|| "contract_invalid".to_string()),
        );
    }
    if cwd.is_none() || str_field(vobj, "cwd").as_deref() != cwd {
        return SessionActionAvailability::unavailable("workspace_mismatch");
    }
    let provider_session_id = str_field(resume_obj, "provider_session_id");
    if provider_session_id.is_none()
        || str_field(vobj, "provider_session_id") != provider_session_id
    {
        return SessionActionAvailability::unavailable("provider_identity_mismatch");
    }
    SessionActionAvailability::available()
}

fn compute_durable_reattach(
    mode: &str,
    supported_ops: &HashSet<&str>,
    has_observed_control: bool,
    run: Option<&SessionRunFacts>,
    latest_run_id: Option<&str>,
    connections: &[Value],
) -> (bool, &'static str) {
    if !supported_ops.contains("reattach") {
        return (false, "unsupported");
    }
    if mode != "helm" {
        return (false, "not_helm");
    }
    if !has_observed_control
        && run.is_some_and(|r| matches!(r.lifecycle.as_str(), "starting" | "running"))
    {
        return (false, "run_active");
    }
    let mut saw_attached = false;
    for conn in connections {
        let Some(cobj) = conn.as_object() else {
            continue;
        };
        if cobj.get("released_at").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let conn_run = str_field(Some(cobj), "run_id");
        if let (Some(lrid), Some(crid)) = (latest_run_id, conn_run.as_deref()) {
            if lrid != crid {
                continue;
            }
        }
        let state = str_field(Some(cobj), "state")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(state.as_str(), "released" | "ended") {
            continue;
        }
        if !has_observed_control && state == "attached" {
            saw_attached = true;
            continue;
        }
        if bool_field(Some(cobj), "can_resume") {
            return (true, "reattach_available");
        }
    }
    if saw_attached {
        (false, "already_connected")
    } else {
        (false, "reattach_unavailable")
    }
}

fn project_pending_interaction(
    raw: Option<&Map<String, Value>>,
) -> Option<SessionPendingInteractionFacts> {
    let raw = raw?;
    let mut merged = as_obj(raw.get("projection")).cloned().unwrap_or_default();
    for key in [
        "id",
        "session_id",
        "runtime_key",
        "kind",
        "status",
        "provider",
        "can_respond",
        "occurred_at",
        "last_seen_at",
        "resolved_at",
        "expires_at",
    ] {
        if let Some(v) = raw.get(key) {
            merged.insert(key.to_string(), v.clone());
        }
    }
    if str_field(Some(&merged), "status").as_deref() != Some("pending") {
        return None;
    }
    let kind = match str_field(Some(&merged), "kind").as_deref() {
        Some("structured_question") => "question",
        Some("permission_prompt") => "permission",
        Some("plan_approval") => "approval",
        _ => return None,
    };
    let id = str_field(Some(&merged), "id")
        .or_else(|| str_field(Some(&merged), "request_key"))
        .or_else(|| str_field(Some(&merged), "provider_request_id"))?;
    Some(SessionPendingInteractionFacts {
        id,
        kind: kind.to_string(),
        opened_at: opt_catalog_dt(
            merged
                .get("occurred_at")
                .or_else(|| merged.get("created_at")),
        )
        .map(format_utc),
        resolved_at: opt_catalog_dt(merged.get("resolved_at")).map(format_utc),
        provider_request_id: str_field(Some(&merged), "provider_request_id"),
        can_respond: bool_field(Some(&merged), "can_respond"),
    })
}

/// `active_call_count` is `None` (unknown) when the sealed turn state carries no
/// open-call list, which is not the same as zero calls. The turn state is folded
/// at seal time (`render_projection::fold_turn_state`), never recomputed on a
/// read, so it lags the activity axis by one ship. A started Console turn, or a
/// thinking/executing run newer than the sealed turn, moves `started_at`
/// forward.
fn project_turn_facts(
    turn_state_val: Option<&Value>,
    activity: &SessionActivityFacts,
    latest_run: Option<&Map<String, Value>>,
    latest_console_turn: Option<&Map<String, Value>>,
) -> Option<SessionTurnFacts> {
    let parsed_state: Option<Map<String, Value>> = match turn_state_val {
        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| v.as_object().cloned()),
        Some(Value::Object(m)) => Some(m.clone()),
        _ => None,
    };
    let mut started_at = parsed_state
        .as_ref()
        .and_then(|m| i64_field(Some(m), "turn_at_us"))
        .and_then(|us| turn_time_from_us(Some(us)));

    if matches!(
        str_field(latest_console_turn, "state").as_deref(),
        Some("starting" | "active" | "draining")
    ) {
        if let Some(c_at) = opt_wire_dt(latest_console_turn.and_then(|t| t.get("created_at"))) {
            if started_at.map_or(true, |s| c_at > s) {
                started_at = Some(c_at);
            }
        }
    }
    if matches!(activity.state.as_str(), "thinking" | "executing") {
        if let Some(r_at) = opt_wire_dt(latest_run.and_then(|r| r.get("started_at"))) {
            if started_at.map_or(true, |s| r_at > s) {
                started_at = Some(r_at);
            }
        }
    }

    let Some(state) = parsed_state else {
        return Some(SessionTurnFacts {
            started_at: started_at.map(format_utc),
            active_call_count: None,
            lead_call: None,
        });
    };

    // The engine's own list of running calls decides for every call the sealed
    // state had seen by then; a call sealed after the observation still counts.
    let live = activity
        .live_work
        .as_ref()
        .and_then(|work| work.open_calls.as_deref())
        .zip(opt_wire_dt(activity.observed_at.clone().map(Value::from).as_ref()));
    let open_calls: Option<Vec<&Map<String, Value>>> = state
        .get("open")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_object)
                .filter(|call| {
                    live.is_none_or(|(ids, observed_at)| {
                        str_field(Some(call), "id").is_some_and(|id| ids.contains(&id))
                            || turn_time_from_us(i64_field(Some(call), "at_us"))
                                .is_some_and(|at| at > observed_at)
                    })
                })
                .collect()
        });
    let active_call_count = open_calls
        .as_ref()
        .map(Vec::len)
        .max(live.map(|(ids, _)| ids.len()));
    let lead_call = open_calls
        .as_ref()
        .and_then(|calls| calls.first().copied())
        .and_then(|lead| {
            let id = str_field(Some(lead), "id")?;
            let tool = str_field(Some(lead), "tool")?;
            Some(SessionToolCall {
                tool_call_id: id,
                status: tool_status_phrase(Some(&tool)).unwrap_or_else(|| "Working".to_string()),
                tool,
                headline: str_field(Some(lead), "intent"),
                started_at: turn_time_from_us(i64_field(Some(lead), "at_us")).map(format_utc),
            })
        });

    Some(SessionTurnFacts {
        started_at: started_at.map(format_utc),
        active_call_count,
        lead_call,
    })
}

#[allow(clippy::too_many_arguments)]
fn assemble_presentation(
    now: DateTime<Utc>,
    launch_expires: Option<DateTime<Utc>>,
    mode: &str,
    disposition: &SessionDispositionFacts,
    working_set: &str,
    launch: Option<&SessionLaunchFacts>,
    run: Option<&SessionRunFacts>,
    activity: &SessionActivityFacts,
    delegation: &SessionDelegationFacts,
    control: &SessionControlFacts,
    interaction: Option<&SessionPendingInteractionFacts>,
    transcript: &SessionTranscriptFacts,
    turn: Option<&SessionTurnFacts>,
    provider_failure: Option<&ProjectedProviderFailure>,
    machine_name: Option<&str>,
) -> SessionPresentation {
    let badge = |key: &str, label: String, tone: &str, observed_at: Option<String>| {
        SessionPresentationBadge {
            key: key.to_string(),
            label,
            main_label: None,
            tone: tone.to_string(),
            observed_at,
        }
    };

    let active_calls = turn.and_then(|t| t.active_call_count).unwrap_or(0);

    let startup_deadline = run
        .and_then(|r| r.started_at.as_deref())
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc) + Duration::seconds(STARTUP_GRACE_SECONDS));
    let starting_until = launch_expires.or(startup_deadline);
    let primary = if disposition.state == "closed" {
        Some(badge(
            "closed",
            "Closed".to_string(),
            "closed",
            disposition.closed_at.clone(),
        ))
    } else if launch.is_some_and(|l| matches!(l.state.as_str(), "failed" | "abandoned")) {
        Some(badge(
            "launch_failed",
            "Launch failed".to_string(),
            "blocked",
            None,
        ))
    } else if run.is_some_and(|r| r.lifecycle == "starting")
        && starting_until.is_some_and(|at| at > now)
    {
        Some(badge(
            "starting",
            "Starting".to_string(),
            "active",
            run.and_then(|r| r.started_at.clone()),
        ))
    } else if let Some(pi) = interaction.filter(|pi| pi.can_respond) {
        if pi.kind == "question" {
            Some(badge(
                "needs_answer",
                "Needs your answer".to_string(),
                "blocked",
                pi.opened_at.clone(),
            ))
        } else {
            Some(badge(
                "needs_approval",
                "Needs approval".to_string(),
                "blocked",
                pi.opened_at.clone(),
            ))
        }
    } else if activity.state == "thinking"
        && activity.raw_kind.as_deref() == Some("compacting")
        && !phase_superseded(
            activity.observed_at.as_deref(),
            transcript.last_append_at.as_deref(),
        )
    {
        Some(badge(
            "compacting",
            with_background("Compacting context", delegation),
            "thinking",
            activity.observed_at.clone(),
        ))
    } else if activity.state == "thinking"
        && delegation.state == "pending"
        && delegation.count > 0
        && delegation.blocks_parent
        && active_calls == 0
    {
        Some(badge(
            "delegated_work",
            delegation_label(delegation, true),
            "active",
            delegation.observed_at.clone(),
        ))
    } else if activity.state == "thinking" {
        Some(badge(
            "thinking",
            with_background("Thinking", delegation),
            "thinking",
            activity.observed_at.clone(),
        ))
    } else if activity.state == "executing" {
        let base = if active_calls > 1 {
            format!("{active_calls} calls running")
        } else {
            tool_status_phrase(activity.tool.as_deref()).unwrap_or_else(|| "Working".to_string())
        };
        Some(badge(
            "executing",
            with_background(&base, delegation),
            "running",
            activity.observed_at.clone(),
        ))
    } else if activity.state == "stalled" {
        Some(badge(
            "stalled",
            "Stalled".to_string(),
            "stalled",
            activity.observed_at.clone(),
        ))
    } else if delegation.state == "pending"
        && delegation.count > 0
        && matches!(activity.state.as_str(), "quiescent" | "unknown")
    {
        Some(badge(
            "delegated_work",
            delegation_label(delegation, false),
            if delegation_has_active_agent(delegation) {
                "active"
            } else {
                "idle"
            },
            delegation.observed_at.clone(),
        ))
    } else if run.is_some_and(|r| {
        r.lifecycle == "ended"
            && matches!(
                r.end_reason.as_deref(),
                Some(
                    "provider_auth_required"
                        | "provider_auth_missing"
                        | "provider_auth_invalid"
                        | "provider_auth_helper_failed"
                )
            )
    }) {
        Some(badge(
            "provider_auth_required",
            // `failure_headline("auth")` in server/zerg/services/provider_failure.py.
            "Sign-in needed".to_string(),
            "blocked",
            run.and_then(|r| r.ended_at.clone()),
        ))
    } else if let Some(label) = run
        .filter(|r| r.lifecycle == "ended")
        .and_then(|r| provider_failure_headline(r.end_reason.as_deref(), machine_name))
    {
        // Mirrors `failure_headline` in longhouse_catalog_core::provider_failure
        // and `_provider_failure_label`'s own key for an unavailable model.
        Some(badge(
            if run.and_then(|r| r.end_reason.as_deref()) == Some("provider_model_unavailable") {
                "provider_model_unavailable"
            } else {
                "provider_error"
            },
            label,
            "blocked",
            run.and_then(|r| r.ended_at.clone()),
        ))
    } else if run.is_some_and(|r| {
        r.lifecycle == "ended"
            && r.end_reason
                .as_deref()
                .is_some_and(|er| FAILED_RUN_END_REASONS.contains(&er))
    }) {
        Some(badge(
            "ended",
            "Run failed".to_string(),
            "blocked",
            run.and_then(|r| r.ended_at.clone()),
        ))
    } else if let Some(pf) = provider_failure {
        Some(badge(
            failure_badge_key(pf.failure_class),
            pf.headline.clone(),
            "blocked",
            Some(format_utc(pf.observed_at)),
        ))
    } else if activity.state == "quiescent" {
        Some(badge(
            "idle",
            "Idle".to_string(),
            "idle",
            activity.observed_at.clone(),
        ))
    } else if (mode == "console" || control.actions.start_turn.state == "available")
        && run.is_some_and(|r| r.lifecycle == "ended")
    {
        Some(badge(
            "idle",
            "Idle".to_string(),
            "idle",
            run.and_then(|r| r.ended_at.clone()),
        ))
    } else if run.is_some_and(|r| r.lifecycle == "ended") {
        Some(badge(
            "ended",
            "Ended".to_string(),
            "closed",
            run.and_then(|r| r.ended_at.clone()),
        ))
    } else if mode == "console"
        && run.is_some_and(|r| r.lifecycle == "running")
        && activity.raw_kind.is_none()
        && startup_deadline.is_some_and(|at| at > now)
        && delegation.count == 0
    {
        Some(badge(
            "executing",
            "Working".to_string(),
            "running",
            run.and_then(|r| r.started_at.clone()),
        ))
    } else if activity.state == "unknown"
        && delegation.state == "unknown"
        && !matches!(
            activity.raw_kind.as_deref(),
            Some("idle" | "needs_user" | "finished")
        )
        && delegation.count > 0
        && run.is_some_and(|r| r.lifecycle != "ended")
        && delegation
            .observed_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|reported| {
                activity
                    .observed_at
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .is_none_or(|phase| reported >= phase)
            })
    {
        Some(badge(
            "no_recent_activity",
            format!(
                "Last observed: {} running",
                delegation_counted_str(delegation)
            ),
            "quiet",
            delegation.observed_at.clone(),
        ))
    } else if mode == "console"
        && run.is_none()
        && control.ownership == "owned"
        && control.connection == "connected"
        && control.actions.start_turn.state == "available"
    {
        Some(badge("ready", "Ready".to_string(), "idle", None))
    } else if run.is_some()
        && mode == "helm"
        && activity.state == "unknown"
        && matches!(activity.raw_kind.as_deref(), Some("idle" | "needs_user"))
        && (matches!(control.connection.as_str(), "connected" | "degraded")
            || control.terminal_attached == Some(true))
    {
        Some(badge(
            "idle",
            "Idle".to_string(),
            "idle",
            activity.observed_at.clone(),
        ))
    } else if run.is_some()
        && activity.state == "unknown"
        && activity.raw_kind.is_some()
        && (mode == "console" || matches!(control.connection.as_str(), "connected" | "degraded"))
        && activity
            .raw_kind
            .as_deref()
            .and_then(last_seen_label)
            .is_some()
    {
        Some(badge(
            "no_recent_activity",
            last_seen_label(activity.raw_kind.as_deref().unwrap())
                .unwrap()
                .to_string(),
            "quiet",
            activity.observed_at.clone(),
        ))
    } else if run.is_some() {
        Some(badge(
            "activity_unknown",
            "Activity unknown".to_string(),
            "quiet",
            None,
        ))
    } else if mode == "shadow"
        && activity.state == "unknown"
        && activity.raw_kind.is_none()
        && !transcript.live_observation
    {
        Some(badge("imported", "Imported".to_string(), "inactive", None))
    } else {
        None
    }
    .map(|badge: SessionPresentationBadge| SessionPresentationBadge {
        main_label: Some(match badge.key.as_str() {
            "executing" => "Working".to_string(),
            "thinking" => "Thinking".to_string(),
            "compacting" => "Compacting context".to_string(),
            _ => badge.label.clone(),
        }),
        ..badge
    });

    let mut signal = match &primary {
        None => SessionPresentationSignal {
            state: "unknown".to_string(),
            valid_until: None,
        },
        Some(p) if p.key == "closed" || p.tone == "closed" => SessionPresentationSignal {
            state: "closed".to_string(),
            valid_until: None,
        },
        Some(p) if matches!(p.tone.as_str(), "blocked" | "stalled") => SessionPresentationSignal {
            state: "attention".to_string(),
            valid_until: if p.key == "stalled" {
                activity.valid_until.clone()
            } else {
                None
            },
        },
        Some(p) if matches!(p.tone.as_str(), "running" | "thinking" | "active") => {
            let valid_until = if p.key == "delegated_work" {
                delegation.valid_until.clone()
            } else if matches!(activity.state.as_str(), "thinking" | "executing") {
                activity.valid_until.clone()
            } else {
                if p.key == "starting" {
                    starting_until
                } else {
                    startup_deadline
                }
                .map(format_utc)
            };
            SessionPresentationSignal {
                state: if valid_until.is_some() {
                    "working"
                } else {
                    "unknown"
                }
                .to_string(),
                valid_until,
            }
        }
        Some(p) if p.key == "delegated_work" && p.tone == "idle" => SessionPresentationSignal {
            state: "quiet".to_string(),
            valid_until: delegation.valid_until.clone(),
        },
        Some(p) if matches!(p.key.as_str(), "idle" | "ready") => SessionPresentationSignal {
            state: "quiet".to_string(),
            valid_until: None,
        },
        _ => SessionPresentationSignal {
            state: "unknown".to_string(),
            valid_until: None,
        },
    };
    if working_set != "open" && matches!(signal.state.as_str(), "working" | "attention") {
        signal = SessionPresentationSignal {
            state: "quiet".to_string(),
            valid_until: None,
        };
    }

    let access = if disposition.state == "closed"
        || (mode == "shadow" && control.actions.start_turn.state == "available")
    {
        None
    } else if mode == "console" && control.ownership == "owned" {
        if control.actions.start_turn.state == "available" {
            Some(badge(
                "live_control",
                "Live control".to_string(),
                "live",
                control.observed_at.clone(),
            ))
        } else {
            match control.actions.start_turn.reason.as_deref() {
                Some("session_closed") => None,
                Some("machine_offline") => Some(badge(
                    "machine_offline",
                    "Machine offline".to_string(),
                    "degraded",
                    control.observed_at.clone(),
                )),
                Some("adapter_unavailable") => Some(badge(
                    "console_no_turn_path",
                    "Can't send".to_string(),
                    "inactive",
                    control.observed_at.clone(),
                )),
                Some("execution_target_missing") => Some(badge(
                    "console_no_target",
                    "No target".to_string(),
                    "inactive",
                    control.observed_at.clone(),
                )),
                Some("native_thread_missing") => Some(badge(
                    "console_no_target",
                    "No thread".to_string(),
                    "inactive",
                    control.observed_at.clone(),
                )),
                _ => None,
            }
        }
    } else if mode == "helm" && run.is_some_and(|r| r.lifecycle == "ended") {
        None
    } else if control.ownership == "owned"
        && (control.connection == "connected"
            || [
                &control.actions.start_turn,
                &control.actions.send_input,
                &control.actions.interrupt,
                &control.actions.terminate,
            ]
            .iter()
            .any(|a| a.state == "available"))
    {
        Some(badge(
            "live_control",
            "Live control".to_string(),
            "live",
            control.observed_at.clone(),
        ))
    } else if control.actions.reattach.state == "available" {
        Some(badge(
            "reattach",
            "Reattach".to_string(),
            "reattach",
            control.observed_at.clone(),
        ))
    } else if control.connection == "degraded" {
        Some(badge(
            "control_degraded",
            "Control degraded".to_string(),
            "degraded",
            control.observed_at.clone(),
        ))
    } else if control.ownership == "owned" && control.connection == "unknown" {
        Some(badge(
            "control_unknown",
            "Control unknown".to_string(),
            "inactive",
            control.observed_at.clone(),
        ))
    } else if control.ownership == "unowned" && transcript.live_observation {
        Some(badge(
            "observe_only",
            "Observe only".to_string(),
            "observe",
            transcript.last_append_at.clone(),
        ))
    } else if transcript.searchable {
        Some(badge(
            "search_only",
            "Search only".to_string(),
            "search",
            None,
        ))
    } else {
        None
    };

    let transcript_badge = if transcript.convergence == "lagging" {
        Some(badge(
            "transcript_lagging",
            "Transcript catching up".to_string(),
            "inactive",
            transcript.last_append_at.clone(),
        ))
    } else {
        None
    };

    SessionPresentation {
        primary,
        access,
        transcript: transcript_badge,
        signal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_bare_needs_user_or_blocked_phase_is_quiescent_never_a_wait() {
        // A wait is a claim about the user; only a keyed pending interaction
        // licenses it, so these phases must not become a stronger state.
        assert_eq!(activity_state_from_kind("needs_user"), "quiescent");
        assert_eq!(activity_state_from_kind("blocked"), "quiescent");
        assert_eq!(activity_state_from_kind("idle"), "quiescent");
    }

    #[test]
    fn an_unknown_raw_phase_never_coerces_to_a_known_activity_state() {
        assert_eq!(activity_state_from_kind("invented_phase"), "unknown");
        assert_eq!(last_seen_label("invented_phase"), None);
    }

    #[test]
    fn a_past_block_reads_as_last_observed_not_as_a_headline() {
        assert_eq!(last_seen_label("blocked"), Some("Last observed blocked"));
    }

    #[test]
    fn tool_status_phrase_covers_known_tools_commands_and_mcp() {
        assert_eq!(
            tool_status_phrase(Some("Bash")).as_deref(),
            Some("Running a command")
        );
        assert_eq!(
            tool_status_phrase(Some("run_command")).as_deref(),
            Some("Running a command")
        );
        assert_eq!(
            tool_status_phrase(Some("ls -la /tmp")).as_deref(),
            Some("Running a command")
        );
        assert_eq!(
            tool_status_phrase(Some(r#"manage_task {"Action": "kill", "TaskId": "t1"}"#))
                .as_deref(),
            Some("Stopping a background task")
        );
        assert_eq!(
            tool_status_phrase(Some("mcp__github__list_pull_requests")).as_deref(),
            Some("Using list pull requests")
        );
    }

    /// 2026-12-28: a two-hour OMP turn read "Wait 25:15, +8 more running" when
    /// one call ran, because its transcript is written when a reply ends.
    #[test]
    fn the_engines_open_calls_decide_what_the_turn_is_doing() {
        let at_us = |at: &str| at.parse::<DateTime<Utc>>().unwrap().timestamp_micros();
        let call = |id: &str, at: &str| json!({"id": id, "tool": "bash", "at_us": at_us(at)});
        let mut row = json!({
            "facts": {
                "catalog":{"session_id":"s","provider":"omp","origin_kind":"console","started_at":"2026-12-28T20:00:00Z",
                    "turn_state": {"turn_at_us": at_us("2026-12-28T20:00:00Z"), "open": [
                        call("done", "2026-12-28T20:10:00Z"), call("runs", "2026-12-28T20:39:00Z")]}},
                "latest_run":{"id":"r","launch_origin":"console_turn","started_at":"2026-12-28T20:00:00Z"},
                "runtime":{"run_id":"r"}
            },
            "heads":[{
                "family":"activity", "session_id":"s", "subject_key":"run:r", "source":"omp_print",
                "received_at":"2026-12-28T20:40:00Z",
                "value":{"session_id":"s","run_id":"r","source":"omp_print","authority_class":"provider_runtime",
                    "observed_at":"2026-12-28T20:40:00Z","valid_until":"2026-12-28T20:50:00Z",
                    "kind":"running","raw_kind":"running","tool_name":"bash"}}],
            "heads_truncated":false
        });
        let state = |row: &Value, now: &str| project_catalog_session_facts(row, 1, now).session_state;
        let turn = |row: &Value, now: &str| {
            let turn = state(row, now).turn.unwrap();
            (turn.active_call_count, turn.lead_call.map(|call| call.tool_call_id))
        };
        let now = "2026-12-28T20:40:01Z";
        assert_eq!(turn(&row, now), (Some(2), Some("done".into())));

        row["heads"][0]["value"]["live_work"] =
            json!({"open_calls": ["runs"], "retry": {"attempt": 1, "max_attempts": 3}, "unread_inputs": 1, "steer_point": "reply_end"});
        assert_eq!(turn(&row, now), (Some(1), Some("runs".into())));
        let work = state(&row, now).activity.live_work.unwrap();
        assert_eq!(work.steer_point.as_deref(), Some("reply_end"));
        assert_eq!((work.unread_inputs, work.retry.unwrap().attempt), (1, Some(1)));

        // A call the engine knows and the transcript does not yet still counts.
        row["heads"][0]["value"]["live_work"]["open_calls"] = json!(["runs", "unsealed"]);
        assert_eq!(turn(&row, now).0, Some(2));
        // Too many to list is unknown, so the transcript decides.
        row["heads"][0]["value"]["live_work"]["open_calls"] = json!(null);
        assert_eq!(turn(&row, now).0, Some(2));
        // An expired observation states nothing.
        assert_eq!(state(&row, "2026-12-28T23:00:00Z").activity.live_work, None);
    }

    #[test]
    fn a_live_work_list_out_of_bounds_is_unknown_never_shorter() {
        let ids = |n: usize| (0..n).map(|i| format!("call-{i}")).collect::<Vec<_>>();
        let read = |open: Value| SessionLiveWork::from_value(&json!({"open_calls": open})).unwrap().open_calls;
        assert_eq!(read(json!(ids(64))).map(|open| open.len()), Some(64));
        assert_eq!(read(json!(ids(65))), None);
        assert_eq!(read(json!(["ok", 7])), None);
        assert_eq!(read(json!(["x".repeat(257)])), None);
    }

    #[test]
    fn sleeping_console_retains_wait_and_does_not_move_progress_on_wake() {
        let mut row = json!({
            "facts": {
                "catalog":{"session_id":"s","provider":"antigravity","origin_kind":"console","started_at":"2026-12-24T15:27:30Z","last_activity_at":"2026-12-24T18:17:48Z"},
                "latest_run":{"id":"r","launch_origin":"console_turn","started_at":"2026-12-24T16:22:46Z"},
                "runtime":{"run_id":"r"}
            },
            "heads":[], "heads_truncated":false
        });
        for family in ["activity", "delegation"] {
            row["heads"].as_array_mut().unwrap().push(json!({
                "family":family, "session_id":"s", "subject_key":"run:r", "source":"antigravity_acp",
                "received_at":"2026-12-24T18:18:00Z",
                "value":{"session_id":"s","run_id":"r","source":"antigravity_acp","authority_class":"provider_runtime",
                    "observed_at":"2026-12-24T18:18:00Z","valid_until":"2026-12-24T18:20:00Z",
                    "kind":"thinking","raw_kind":"thinking","count":1,"kinds":{"shell":1},"blocks_parent":true}
            }));
        }
        let project = |row: &Value, now: &str| project_catalog_session_facts(row, 1, now);
        let live = project(&row, "2026-12-24T18:18:01Z");
        assert_eq!(
            live.session_state.presentation.primary.unwrap().label,
            "Waiting on 1 command"
        );
        let asleep = project(&row, "2026-12-24T19:30:00Z");
        assert_eq!(asleep.session_state.presentation.signal.state, "unknown");
        assert_eq!(
            asleep.session_state.presentation.primary.unwrap().label,
            "Last observed: 1 command running"
        );
        assert!(!asleep.session_state.delegation.blocks_parent);
        let mut sleeping = row.clone();
        sleeping["heads"][1]["value"]["valid_until"] = json!("2026-12-24T18:48:00Z");
        sleeping["facts"]["machine_heartbeat"] = json!({"received_at":"2026-12-24T18:18:00Z"});
        let waiting = project(&sleeping, "2026-12-24T18:19:59Z").session_state;
        assert_eq!(waiting.delegation.state, "pending");
        assert_eq!(
            waiting.delegation.valid_until.as_deref(),
            Some("2026-12-24T18:20:00Z")
        );
        assert_eq!(
            waiting.presentation.signal.valid_until,
            waiting.delegation.valid_until
        );
        let lost = project(&sleeping, "2026-12-24T18:20:00Z").session_state;
        assert_eq!(lost.host.state, "stale");
        assert_eq!(lost.delegation.state, "unknown");
        assert_eq!(lost.delegation.count, 1);
        assert!(!lost.delegation.blocks_parent);
        assert_eq!(lost.presentation.signal.state, "unknown");
        let mut waking = sleeping.clone();
        waking["facts"]["machine_heartbeat"] = json!({
            "received_at":"2026-12-24T18:28:00Z","interrupted_at":"2026-12-24T18:20:00Z",
            "reconnected_at":"2026-12-24T18:28:00Z"
        });
        let unconfirmed = project(&waking, "2026-12-24T18:28:01Z").session_state;
        assert_eq!(unconfirmed.host.state, "online");
        assert_eq!(unconfirmed.delegation.state, "unknown");
        assert!(!unconfirmed.delegation.blocks_parent);
        assert_eq!(
            unconfirmed.delegation.valid_until,
            lost.delegation.valid_until
        );
        waking["heads"][1]["value"]["observed_at"] = json!("2026-12-24T18:23:00Z");
        assert_eq!(
            project(&waking, "2026-12-24T18:28:01Z")
                .session_state
                .delegation
                .state,
            "unknown"
        );
        waking["heads"][1]["value"]["observed_at"] = json!("2026-12-24T18:28:02Z");
        waking["heads"][1]["received_at"] = json!("2026-12-24T18:28:02Z");
        let confirmed = project(&waking, "2026-12-24T18:28:03Z").session_state;
        assert_eq!(confirmed.delegation.state, "pending");
        for flag in [json!(1), json!(true)] {
            sleeping["facts"]["machine_heartbeat"]["is_offline"] = flag;
            let offline = project(&sleeping, "2026-12-24T18:18:01Z").session_state;
            assert_eq!(offline.host.state, "offline");
            assert_eq!(offline.delegation.state, "unknown");
            assert_eq!(offline.activity.state, "unknown");
            assert_eq!(offline.presentation.signal.state, "unknown");
        }
        let mut parked = row.clone();
        parked["facts"]["latest_run"]["ended_at"] = json!("2026-12-24T18:18:01Z");
        let parked_live = project(&parked, "2026-12-24T18:18:02Z").session_state;
        assert_eq!(parked_live.working_set, "open");
        assert_eq!(parked_live.delegation.state, "pending");
        let mut closed_early = parked.clone();
        closed_early["facts"]["catalog"]["closed_at"] = json!("2026-12-24T18:18:03Z");
        let closed_live = project(&closed_early, "2026-12-24T18:18:04Z").session_state;
        assert_eq!(closed_live.working_set, "history");
        assert_eq!(closed_live.delegation.count, 0);
        assert!(!closed_live.delegation.blocks_parent);
        assert!(closed_live.delegation.items.is_none());
        let expired = project(&parked, "2026-12-24T19:31:00Z").session_state;
        assert_eq!(expired.working_set, "open");
        assert_eq!(expired.delegation.count, 1);
        assert_eq!(expired.delegation.state, "unknown");
        parked["facts"]["catalog"]["closed_at"] = json!("2026-12-24T19:32:00Z");
        let closed = project(&parked, "2026-12-24T19:33:00Z").session_state;
        assert_eq!(closed.working_set, "history");
        assert_eq!(closed.delegation.count, 0);
        row["facts"]["activity_asserted_at"] = json!("2026-12-24T19:31:00Z");
        let awake = project(&row, "2026-12-24T19:31:01Z");
        assert_eq!(
            awake.timeline_anchor_at.as_deref(),
            Some("2026-12-24T18:17:48Z")
        );
        assert_eq!(
            awake.session_state.activity.observed_at,
            live.session_state.activity.observed_at
        );
        row["facts"]["runtime"]["last_progress_at"] = json!("2026-12-24T20:34:28Z");
        assert_eq!(
            project(&row, "2026-12-24T20:34:29Z")
                .timeline_anchor_at
                .as_deref(),
            Some("2026-12-24T20:34:28Z")
        );
    }

    #[test]
    fn claim_b_advances_wake_turn_started_at_to_newer_active_run() {
        let row = json!({
            "facts": {
                "catalog": {
                    "session_id": "s-1",
                    "provider": "claude",
                    "origin_kind": "console",
                    "started_at": "2026-12-04T00:00:00Z",
                    "last_activity_at": "2026-12-04T02:02:47Z",
                    "turn_state": "{\"turn_at_us\": 1764808061000000, \"open\": []}"
                },
                "card": {
                    "archive_state": "current",
                    "user_messages": 2,
                    "assistant_messages": 2,
                    "last_activity_at": "2026-12-04T02:02:47Z"
                },
                "latest_run": {
                    "id": "run-wake",
                    "started_at": "2026-12-04T02:02:46Z",
                    "ended_at": null
                },
                "runtime": {
                    "last_asserted_at": "2026-12-04T02:02:50Z"
                }
            },
            "heads": [
                {
                    "family": "activity",
                    "session_id": "s-1",
                    "subject_key": "run:run-wake",
                    "source": "claude_print",
                    "source_epoch": "run-wake",
                    "evidence_hash": "abc",
                    "received_at": "2026-12-04T02:02:47Z",
                    "valid_until": "2026-12-04T02:12:47Z",
                    "value": {
                        "authority_class": "provider_runtime",
                        "kind": "running",
                        "observed_at": "2026-12-04T02:02:47Z",
                        "provider": "claude",
                        "raw_kind": "running",
                        "run_id": "run-wake",
                        "session_id": "s-1",
                        "source": "claude_print",
                        "tool_name": "Bash",
                        "valid_until": "2026-12-04T02:12:47Z"
                    }
                }
            ],
            "heads_truncated": false
        });
        let proj = project_catalog_session_facts(&row, 42, "2026-12-04T02:02:55Z");
        assert_eq!(proj.session_state.activity.state, "executing");
        assert_eq!(
            proj.session_state
                .turn
                .as_ref()
                .and_then(|t| t.started_at.as_deref()),
            Some("2026-12-04T02:02:46Z")
        );
        assert_eq!(
            proj.session_state
                .presentation
                .primary
                .as_ref()
                .map(|p| p.label.as_str()),
            Some("Running a command")
        );
    }

    #[test]
    fn truncated_heads_project_without_activity_evidence() {
        let row = json!({
            "facts": {
                "catalog": {
                    "session_id": "s-2",
                    "provider": "claude",
                    "origin_kind": "console",
                    "started_at": "2026-12-04T00:00:00Z",
                    "last_activity_at": "2026-12-04T02:00:00Z"
                },
                "latest_run": {
                    "id": "run-1",
                    "started_at": "2026-12-04T01:00:00Z",
                    "ended_at": null
                }
            },
            "heads": [
                {
                    "family": "activity",
                    "session_id": "s-2",
                    "subject_key": "run:run-1",
                    "source": "claude_print",
                    "source_epoch": "run-1",
                    "evidence_hash": "abc",
                    "received_at": "2026-12-04T02:00:00Z",
                    "valid_until": "2026-12-04T02:10:00Z",
                    "value_json": "{\"authority_class\":\"provider_runtime\",\"kind\":\"running\",\"observed_at\":\"2026-12-04T02:00:00Z\",\"provider\":\"claude\",\"raw_kind\":\"running\",\"run_id\":\"run-1\",\"session_id\":\"s-2\",\"source\":\"claude_print\",\"tool_name\":\"Bash\",\"valid_until\":\"2026-12-04T02:10:00Z\"}"
                }
            ],
            "heads_truncated": true
        });
        let proj = project_catalog_session_facts(&row, 99, "2026-12-04T02:00:05Z");
        assert_eq!(proj.session_state.activity.state, "unknown");
        assert_eq!(proj.session_state.activity.observed_at, None);
    }

    #[test]
    fn activity_asserted_at_extends_lease_without_legacy_runtime_assertion() {
        let row = json!({
            "facts": {
                "catalog": {
                    "session_id": "s-3",
                    "provider": "claude",
                    "origin_kind": "console",
                    "started_at": "2026-12-04T00:00:00Z",
                    "last_activity_at": "2026-12-04T02:00:00Z"
                },
                "latest_run": {
                    "id": "run-1",
                    "started_at": "2026-12-04T01:00:00Z",
                    "ended_at": null
                },
                "activity_asserted_at": "2026-12-04T02:14:00Z"
            },
            "heads": [
                {
                    "family": "activity",
                    "session_id": "s-3",
                    "subject_key": "run:run-1",
                    "source": "claude_print",
                    "source_epoch": "run-1",
                    "evidence_hash": "abc",
                    "received_at": "2026-12-04T02:00:00Z",
                    "valid_until": "2026-12-04T02:02:00Z",
                    "value": {
                        "authority_class": "provider_runtime",
                        "kind": "running",
                        "observed_at": "2026-12-04T02:00:00Z",
                        "provider": "claude",
                        "raw_kind": "running",
                        "run_id": "run-1",
                        "session_id": "s-3",
                        "source": "claude_print",
                        "tool_name": "Bash",
                        "valid_until": "2026-12-04T02:02:00Z"
                    }
                }
            ],
            "heads_truncated": false
        });
        let proj = project_catalog_session_facts(&row, 100, "2026-12-04T02:14:10Z");
        assert_eq!(proj.session_state.activity.state, "executing");
    }

    #[test]
    fn failed_run_keeps_its_label_and_is_attention_only_while_open() {
        let row_with_mode = |launch_origin: &str, origin_kind: &str| {
            json!({
                "facts": {
                    "catalog": {
                        "session_id": "s-failed",
                        "provider": "claude",
                        "origin_kind": origin_kind,
                        "started_at": "2026-12-04T00:00:00Z",
                        "last_activity_at": "2026-12-04T02:00:00Z"
                    },
                    "latest_run": {
                        "id": "run-1",
                        "launch_origin": launch_origin,
                        "started_at": "2026-12-04T01:00:00Z",
                        "ended_at": "2026-12-04T02:00:00Z"
                    },
                    "runtime": {
                        "run_id": "run-1",
                        "terminal_state": "run_failed",
                        "terminal_reason": "provider_quota_exceeded"
                    }
                },
                "heads": [],
                "heads_truncated": false
            })
        };

        let history = project_catalog_session_facts(
            &row_with_mode("longhouse_spawned", "cli"),
            1,
            "2026-12-04T02:05:00Z",
        );
        assert_eq!(history.session_state.working_set, "history");
        assert_eq!(
            history
                .session_state
                .presentation
                .primary
                .as_ref()
                .map(|p| p.label.as_str()),
            Some("Usage limit reached")
        );
        assert_eq!(history.session_state.presentation.signal.state, "quiet");
        assert_eq!(history.session_state.presentation.signal.valid_until, None);

        let open = project_catalog_session_facts(
            &row_with_mode("console_turn", "console"),
            2,
            "2026-12-04T02:05:00Z",
        );
        assert_eq!(open.session_state.working_set, "open");
        assert_eq!(open.session_state.presentation.signal.state, "attention");
    }

    #[test]
    fn console_done_is_a_timestamp_and_a_newer_result_reopens_and_marks_unread() {
        let project = |result: Option<&str>, read: Option<&str>, done: Option<&str>| {
            let row = json!({
                "facts": {
                    "catalog": {
                        "session_id": "s-desk",
                        "provider": "claude",
                        "origin_kind": "console",
                        "started_at": "2026-12-04T00:00:00Z",
                        "last_activity_at": "2026-12-04T02:00:00Z",
                        "last_console_result_at": result,
                        "last_console_result_outcome": result.map(|_| "completed"),
                        "last_read_at": read,
                        "done_at": done
                    }
                },
                "heads": [],
                "heads_truncated": false
            });
            let state =
                project_catalog_session_facts(&row, 1, "2026-12-04T03:00:00Z").session_state;
            (state.working_set, state.unread)
        };
        let open_unread = ("open".to_string(), true);
        // Not done: a result nobody has read stays on the Open row as unread.
        assert_eq!(
            project(Some("2026-12-04T02:00:00Z"), None, None),
            open_unread
        );
        // Reading clears unread without moving the row.
        assert_eq!(
            project(
                Some("2026-12-04T02:00:00Z"),
                Some("2026-12-04T02:01:00Z"),
                None
            ),
            ("open".to_string(), false)
        );
        // Done at or after the last result closes it; a result that settles
        // after done_at reopens it with no need to clear done_at.
        assert_eq!(
            project(
                Some("2026-12-04T02:00:00Z"),
                None,
                Some("2026-12-04T02:00:00Z")
            ),
            ("history".to_string(), false)
        );
        assert_eq!(
            project(
                Some("2026-12-04T02:30:00Z"),
                None,
                Some("2026-12-04T02:00:00Z")
            ),
            open_unread
        );
    }

    #[test]
    fn opened_at_is_the_last_entry_into_open_and_absent_outside_it() {
        let project = |origin: &str, done: Option<&str>, turn: Option<&str>| {
            let row = json!({
                "facts": {
                    "catalog": {
                        "session_id": "s-desk",
                        "provider": "claude",
                        "origin_kind": origin,
                        "started_at": "2026-12-01T00:00:00Z",
                        "last_activity_at": "2026-12-04T02:00:00Z",
                        "last_console_result_at": "2026-12-04T02:00:00Z",
                        "done_at": done
                    },
                    "console_opened_at": turn
                },
                "heads": [],
                "heads_truncated": false
            });
            project_catalog_session_facts(&row, 1, "2026-12-04T03:00:00Z")
                .session_state
                .opened_at
        };
        let opened = project("console", None, None).unwrap();
        assert!(opened.starts_with("2026-12-01T00:00:00"), "{opened}");
        let done = Some("2026-12-03T00:00:00Z");
        let opened = project("console", done, Some("2026-12-04T01:00:00Z")).unwrap();
        assert!(opened.starts_with("2026-12-04T01:00:00"), "{opened}");
        assert_eq!(project("console", Some("2026-12-04T02:30:00Z"), None), None);
    }

    #[test]
    fn a_compaction_reads_as_compacting_context_not_thinking() {
        let row = json!({
            "facts": {
                "catalog": {
                    "session_id": "s-4",
                    "provider": "claude",
                    "origin_kind": "console",
                    "started_at": "2026-12-04T00:00:00Z",
                    "last_activity_at": "2026-12-04T02:00:00Z"
                },
                "latest_run": {
                    "id": "run-1",
                    "started_at": "2026-12-04T01:00:00Z",
                    "ended_at": null
                },
                "runtime": {
                    "last_asserted_at": "2026-12-04T02:00:30Z"
                }
            },
            "heads": [
                {
                    "family": "activity",
                    "session_id": "s-4",
                    "subject_key": "run:run-1",
                    "source": "claude_hook",
                    "source_epoch": "run-1",
                    "evidence_hash": "abc",
                    "received_at": "2026-12-04T02:00:00Z",
                    "valid_until": "2026-12-04T02:10:00Z",
                    "value": {
                        "authority_class": "provider_runtime",
                        "kind": "compacting",
                        "observed_at": "2026-12-04T02:00:00Z",
                        "provider": "claude",
                        "raw_kind": "compacting",
                        "run_id": "run-1",
                        "session_id": "s-4",
                        "source": "claude_hook",
                        "valid_until": "2026-12-04T02:10:00Z"
                    }
                }
            ],
            "heads_truncated": false
        });
        let proj = project_catalog_session_facts(&row, 101, "2026-12-04T02:00:40Z");
        assert_eq!(proj.session_state.activity.state, "thinking");
        let primary = proj.session_state.presentation.primary.expect("primary");
        assert_eq!(primary.key, "compacting");
        assert_eq!(primary.label, "Compacting context");
        assert_eq!(primary.tone, "thinking");
    }

    #[test]
    fn the_main_label_of_a_running_tool_names_neither_the_tool_nor_the_command() {
        let row = json!({
            "facts": {
                "catalog": {
                    "session_id": "s-5",
                    "provider": "claude",
                    "origin_kind": "console",
                    "started_at": "2026-12-04T00:00:00Z",
                    "last_activity_at": "2026-12-04T02:00:00Z"
                },
                "latest_run": {
                    "id": "run-1",
                    "started_at": "2026-12-04T01:00:00Z",
                    "ended_at": null
                },
                "runtime": {
                    "last_asserted_at": "2026-12-04T02:00:30Z"
                }
            },
            "heads": [
                {
                    "family": "activity",
                    "session_id": "s-5",
                    "subject_key": "run:run-1",
                    "source": "claude_hook",
                    "source_epoch": "run-1",
                    "evidence_hash": "abc",
                    "received_at": "2026-12-04T02:00:00Z",
                    "valid_until": "2026-12-04T02:10:00Z",
                    "value": {
                        "authority_class": "provider_runtime",
                        "kind": "running",
                        "observed_at": "2026-12-04T02:00:00Z",
                        "provider": "claude",
                        "raw_kind": "running",
                        "tool_name": "Bash",
                        "run_id": "run-1",
                        "session_id": "s-5",
                        "source": "claude_hook",
                        "valid_until": "2026-12-04T02:10:00Z"
                    }
                }
            ],
            "heads_truncated": false
        });
        let proj = project_catalog_session_facts(&row, 101, "2026-12-04T02:00:40Z");
        assert_eq!(proj.session_state.activity.state, "executing");
        let primary = proj.session_state.presentation.primary.expect("primary");
        assert_eq!(primary.key, "executing");
        assert_eq!(primary.label, "Running a command");
        assert_eq!(primary.main_label.as_deref(), Some("Working"));
    }

    #[test]
    fn open_helm_session_with_terminal_provider_fact_error_surfaces_blocked_attention_and_clears_on_recovery(
    ) {
        let base_row = |extra_facts: Value, last_user_input_at: Option<&str>| {
            let mut runtime = json!({
                "last_asserted_at": "2026-12-17T22:18:35Z"
            });
            if let Some(ts) = last_user_input_at {
                runtime["last_user_input_at"] = json!(ts);
            }
            let control_val = json!({
                "authority_class": "provider_control",
                "session_id": "00000000-0000-4000-8000-000000000429",
                "source": "omp_helm",
                "state": "attached",
                "run_id": "run-omp-1",
                "connection_id": "conn-1",
                "lease_generation": "gen-1",
                "terminal_attached": true,
                "granted_operations": ["interrupt", "send_input", "terminate"],
                "lease_ttl_ms": 600_000,
                "observed_at": "2026-12-17T22:18:34Z",
                "valid_until": "2026-12-17T22:25:00Z"
            });
            let control_hash = canonical_evidence_hash(&control_val).unwrap();
            json!({
                "facts": {
                    "catalog": {
                        "session_id": "00000000-0000-4000-8000-000000000429",
                        "provider": "omp",
                        "origin_kind": "cli",
                        "started_at": "2026-12-17T18:53:38Z",
                        "last_activity_at": "2026-12-17T22:18:34Z"
                    },
                    "latest_run": {
                        "id": "run-omp-1",
                        "launch_origin": "longhouse_spawned",
                        "started_at": "2026-12-17T18:53:38Z",
                        "ended_at": null
                    },
                    "connections": [
                        {
                            "run_id": "run-omp-1",
                            "adapter_connection_id": "conn-1",
                            "lease_generation": "gen-1",
                            "control_plane": "omp_helm",
                            "state": "attached",
                            "released_at": null
                        }
                    ],
                    "runtime": runtime,
                    "provider_facts": extra_facts,
                    "machine_sleeps": []
                },
                "heads": [
                    {
                        "family": "control",
                        "session_id": "00000000-0000-4000-8000-000000000429",
                        "subject_key": "connection:conn-1:gen-1",
                        "source": "omp_helm",
                        "source_epoch": "run-omp-1",
                        "evidence_hash": control_hash,
                        "received_at": "2026-12-17T22:18:34Z",
                        "valid_until": "2026-12-17T22:25:00Z",
                        "value": control_val
                    },
                    {
                        "family": "activity",
                        "session_id": "00000000-0000-4000-8000-000000000429",
                        "subject_key": "run:run-omp-1",
                        "source": "omp_helm",
                        "source_epoch": "run-omp-1",
                        "evidence_hash": "h1",
                        "received_at": "2026-12-17T22:18:34Z",
                        "valid_until": "2026-12-17T22:25:00Z",
                        "value": {
                            "authority_class": "provider_runtime",
                            "kind": "idle",
                            "observed_at": "2026-12-17T22:18:34Z",
                            "provider": "omp",
                            "raw_kind": "idle",
                            "run_id": "run-omp-1",
                            "session_id": "00000000-0000-4000-8000-000000000429",
                            "source": "omp_helm",
                            "valid_until": "2026-12-17T22:25:00Z"
                        }
                    }
                ],
                "heads_truncated": false
            })
        };

        // 1. Quota error with no newer successful step.usage -> blocked + attention
        let err_fact = json!({
            "kind": "step.api_error",
            "at": "2026-12-17T22:18:34Z",
            "payload": {
                "error": "Cursor RESOURCE_EXHAUSTED: Unable to reach the model provider",
                "status_code": 429,
                "error_id": 659456,
                "failure_class": "quota",
                "terminal": true
            }
        });
        let errored = project_catalog_session_facts(
            &base_row(json!([err_fact]), None),
            1,
            "2026-12-17T22:19:00Z",
        );
        assert_eq!(errored.session_state.working_set, "open");
        // The QA producers bind a launch to the control head's exact coordinate.
        let coordinates: Vec<_> = errored
            .fact_sources
            .iter()
            .map(|head| (head.family, head.subject_key.as_str()))
            .collect();
        assert_eq!(
            coordinates,
            [("activity", "run:run-omp-1"), ("control", "connection:conn-1:gen-1")]
        );
        let primary = errored
            .session_state
            .presentation
            .primary
            .expect("error primary");
        assert_eq!(primary.key, "provider_error");
        assert_eq!(primary.label, "Usage limit reached");
        assert_eq!(primary.tone, "blocked");
        assert_eq!(errored.session_state.presentation.signal.state, "attention");

        // 2. An errored step.usage at the exact same timestamp (is_error: true) must NOT clear it
        let errored_with_error_usage = project_catalog_session_facts(
            &base_row(
                json!([
                    err_fact,
                    {
                        "kind": "step.usage",
                        "at": "2026-12-17T22:18:34Z",
                        "payload": {"context_tokens": 105538, "is_error": true}
                    }
                ]),
                None,
            ),
            2,
            "2026-12-17T22:19:00Z",
        );
        assert_eq!(
            errored_with_error_usage
                .session_state
                .presentation
                .primary
                .as_ref()
                .map(|p| p.label.as_str()),
            Some("Usage limit reached")
        );

        // 3. A strictly newer non-error step.usage clears the failure back to Idle
        let recovered = project_catalog_session_facts(
            &base_row(
                json!([
                    err_fact,
                    {
                        "kind": "step.usage",
                        "at": "2026-12-17T22:20:00Z",
                        "payload": {"context_tokens": 106000}
                    }
                ]),
                None,
            ),
            3,
            "2026-12-17T22:20:10Z",
        );
        assert_eq!(
            recovered
                .session_state
                .presentation
                .primary
                .as_ref()
                .map(|p| p.key.as_str()),
            Some("idle")
        );
        assert_eq!(recovered.session_state.presentation.signal.state, "quiet");
    }

    #[test]
    fn done_never_hides_work_a_console_session_still_has() {
        let project = |turn_state: Option<&str>, ended_at: Option<&str>, heads: Value| {
            let row = json!({
                "facts": {
                    "catalog": {
                        "session_id": "s-live",
                        "provider": "claude",
                        "origin_kind": "console",
                        "started_at": "2026-12-04T00:00:00Z",
                        "last_activity_at": "2026-12-04T01:00:00Z",
                        "done_at": "2026-12-04T02:30:00Z"
                    },
                    "latest_run": {
                        "id": "run-1",
                        "launch_origin": "console_turn",
                        "started_at": "2026-12-04T01:00:00Z",
                        "ended_at": ended_at
                    },
                    "latest_console_turn": turn_state.map(|state| json!({
                        "turn_id": "t-1", "run_id": "run-1", "state": state
                    }))
                },
                "heads": heads,
                "heads_truncated": false
            });
            project_catalog_session_facts(&row, 1, "2026-12-04T03:00:00Z").session_state
        };
        let head = |family: &str, valid_until: &str, extra: Value| {
            let mut value = json!({
                "authority_class": "provider_runtime",
                "observed_at": "2026-12-04T02:59:00Z",
                "provider": "claude",
                "run_id": "run-1",
                "session_id": "s-live",
                "source": "claude_print",
                "valid_until": valid_until
            });
            for (key, item) in extra.as_object().unwrap() {
                value[key.as_str()] = item.clone();
            }
            json!([{
                "family": family,
                "session_id": "s-live",
                "subject_key": "run:run-1",
                "source": "claude_print",
                "source_epoch": "run-1",
                "evidence_hash": "abc",
                "received_at": "2026-12-04T02:59:00Z",
                "valid_until": valid_until,
                "value": value
            }])
        };

        // The turn runs on although its last activity evidence expired.
        let mut expired = head(
            "activity",
            "2026-12-04T01:05:00Z",
            json!({"kind": "running", "raw_kind": "running"}),
        );
        expired[0]["received_at"] = json!("2026-12-04T01:00:00Z");
        expired[0]["value"]["observed_at"] = json!("2026-12-04T01:00:00Z");
        let running = project(Some("active"), None, expired);
        assert_eq!(running.activity.state, "unknown");
        assert_eq!(running.working_set, "open");
        assert_eq!(running.automated_input_block(), None);

        // A queued turn is work too, with the earlier run over.
        let queued = project(Some("queued"), Some("2026-12-04T02:00:00Z"), json!([]));
        assert_eq!(queued.working_set, "open");

        // Background work outlives the turn that started it.
        let delegated = project(
            Some("completed"),
            Some("2026-12-04T02:00:00Z"),
            head(
                "delegation",
                "2026-12-04T03:10:00Z",
                json!({"count": 1, "kinds": {"agent": 1}}),
            ),
        );
        assert_eq!(delegated.delegation.state, "pending");
        assert_eq!(delegated.working_set, "open");

        let finished = project(Some("completed"), Some("2026-12-04T02:00:00Z"), json!([]));
        assert_eq!(finished.working_set, "history");
        assert_eq!(
            finished.automated_input_block().map(|(code, _)| code),
            Some("session_done")
        );
    }
}
