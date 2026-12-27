//! Pure domain logic for `session.runtime.apply.v2` (runtime event reduction,
//! live previews, pause/interaction projections, Console failure classification,
//! delegation sanitization, and runtime metadata sanitization).
//!
//! Zero SQLite, zero Tokio, zero I/O (`#![forbid(unsafe_code)]` at crate root).

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use uuid::Uuid;

use crate::time::{format_python_utc_iso as format_iso_utc, parse_sqlite_utc as parse_iso_utc};
use crate::transcript::call_text;

pub const CATALOG_RUNTIME_APPLY_LIMIT: usize = 1024;
pub const MANAGED_SESSION_LEASE_SOURCE: &str = "engine_attached_lease";
pub const MANAGED_CODEX_FRESHNESS_MS: i64 = 15 * 60 * 1000;
/// How long background work stays believed after its last evidence. Every writer of a
/// delegation clip uses this one: a second copy at 2 minutes once made sessions with
/// helpers still running go quiet after one of them finished.
pub const DELEGATION_DEFAULT_FRESHNESS_MS: i64 = 30 * 60 * 1000;
pub const DELEGATION_TERMINAL_CLOCK_SKEW_SECS: i64 = 5;
pub const DELEGATION_KIND_LIMIT: usize = 8;
pub const DELEGATION_COUNT_LIMIT: usize = 256;
pub const RUNTIME_FAILURES_KEPT: usize = 8;
pub const TOOL_TAIL_MAX_LINES: usize = 40;
pub const TOOL_TAIL_MAX_CHARS: usize = 4096;

pub const PAUSE_KIND_STRUCTURED_QUESTION: &str = "structured_question";
pub const PAUSE_KIND_PERMISSION_PROMPT: &str = "permission_prompt";
pub const PAUSE_KIND_PLAN_APPROVAL: &str = "plan_approval";
pub const REPLY_TRANSPORT_CLAUDE_PULL: &str = "claude_pull";
pub const REPLY_TRANSPORT_CURSOR_POLL: &str = "cursor_poll";
pub const REPLY_TRANSPORT_MANAGED_PUSH: &str = "managed_push";
pub const EVENT_ORIGIN_LIVE_PROVISIONAL: &str = "live_provisional";

/// Parsed runtime event from `session.runtime.apply.v2`.
#[derive(Debug, Clone)]
pub struct RuntimeEventInput {
    pub runtime_key: String,
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub run_id: Option<String>,
    pub provider: String,
    pub device_id: Option<String>,
    pub source: String,
    pub kind: String,
    pub phase: Option<String>,
    pub tool_name: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub freshness_ms: Option<i64>,
    pub dedupe_key: String,
    pub payload: Map<String, Value>,
}

/// `progress_kind` of the event a Machine Agent posts when the provider took
/// a run's prompt. A turn acknowledged before that (OMP is acknowledged at
/// spawn, while it is still starting) keeps its message sending until it.
pub const PROMPT_DELIVERED_PROGRESS_KIND: &str = "prompt_delivered";

pub fn is_known_runtime_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "phase_signal"
            | "delegation_signal"
            | "wake_signal"
            | "invocation_closed"
            | "progress_signal"
            | "terminal_signal"
            | "binding_signal"
            | "status_assertion"
            | "pause_request"
            | "pause_resolution"
    )
}

pub fn is_stateless_runtime_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        "delegation_signal" | "wake_signal" | "invocation_closed"
    )
}

pub fn is_explicit_closed_terminal(state: &str) -> bool {
    state == "user_closed"
}

pub fn is_run_end_terminal(state: &str) -> bool {
    matches!(state, "session_ended" | "process_gone")
}

pub fn is_run_terminal(state: &str) -> bool {
    matches!(state, "run_completed" | "run_failed" | "run_cancelled")
}

pub fn is_execution_terminal(state: &str) -> bool {
    is_explicit_closed_terminal(state) || is_run_end_terminal(state) || is_run_terminal(state)
}

pub fn is_working_raw_phase(phase: &str) -> bool {
    matches!(
        phase.trim().to_ascii_lowercase().as_str(),
        "thinking" | "running" | "compacting"
    )
}

pub fn is_attention_phase(phase: &str) -> bool {
    phase == "blocked"
}

pub fn is_managed_codex_runtime_source(source: &str) -> bool {
    matches!(
        source.trim(),
        "engine_attached_lease" | "codex_bridge" | "codex_bridge_live" | "codex_exec"
    )
}

pub fn phase_freshness_ms(phase: Option<&str>) -> Option<i64> {
    let p = phase.unwrap_or("").trim();
    match p {
        "thinking" => Some(90_000),
        "running" => Some(600_000),
        "compacting" => Some(600_000),
        "blocked" => Some(90_000),
        "needs_user" => Some(600_000),
        "stalled" => Some(600_000),
        "idle" => Some(600_000),
        _ => None,
    }
}

pub fn phase_signal_freshness_ms(event: &RuntimeEventInput, phase: &str) -> Option<i64> {
    let provider = event.provider.trim().to_ascii_lowercase();
    let source = event.source.trim().to_ascii_lowercase();
    if let Some(ms) = event.freshness_ms {
        return Some(ms);
    }
    if provider == "codex" && source == "codex_bridge" {
        return Some(MANAGED_CODEX_FRESHNESS_MS);
    }
    phase_freshness_ms(Some(phase))
}

pub fn phase_reanchors(prev_phase: Option<&str>, next_phase: &str) -> bool {
    let Some(prev) = prev_phase else {
        return true;
    };
    if is_attention_phase(next_phase) {
        return prev != next_phase;
    }
    !is_working_raw_phase(prev) && is_working_raw_phase(next_phase)
}

pub fn payload_timestamp(payload: &Map<String, Value>, key: &str) -> Option<DateTime<Utc>> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .and_then(parse_iso_utc)
}

pub fn stale_managed_lease_observed_at(
    event: &RuntimeEventInput,
    latest_phase_signal_at: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let latest = latest_phase_signal_at?;
    if event.source.trim() != MANAGED_SESSION_LEASE_SOURCE {
        return None;
    }
    let lease_obs = payload_timestamp(&event.payload, "lease_observed_at")
        .or_else(|| payload_timestamp(&event.payload, "observed_at"))?;
    if lease_obs >= latest {
        return None;
    }
    Some(lease_obs)
}

pub fn managed_lease_refresh_at(
    event: &RuntimeEventInput,
    fallback: DateTime<Utc>,
) -> DateTime<Utc> {
    if event.source.trim() != MANAGED_SESSION_LEASE_SOURCE {
        return fallback;
    }
    payload_timestamp(&event.payload, "lease_refresh_at").unwrap_or(fallback)
}

pub fn console_turn_outcome_for_run_terminal(terminal_state: &str) -> Option<&'static str> {
    match terminal_state {
        "run_completed" => Some("completed"),
        "run_failed" => Some("failed"),
        "run_cancelled" => Some("cancelled"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Provider failure classification & Console terminal failure
// ---------------------------------------------------------------------------

pub use crate::provider_failure::{classify_provider_failure, failure_class_of_code, failure_code};

fn is_failed_run_end_reason(reason: &str) -> bool {
    matches!(
        reason,
        "run_failed"
            | "failed"
            | "machine_slept"
            | "provider_auth_invalid"
            | "provider_auth_required"
            | "provider_auth_missing"
            | "provider_auth_helper_failed"
            | "provider_quota_exceeded"
            | "provider_rate_limited"
            | "provider_model_unavailable"
            | "provider_update_required"
            | "provider_unavailable"
            | "provider_unreachable"
            | "provider_crashed"
            | "provider_error"
            | "provider_launch_failed"
    )
}

pub fn exit_status_for_terminal(terminal_state: &str, payload: &Map<String, Value>) -> String {
    if let Some(explicit) = payload
        .get("exit_status")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return explicit.chars().take(64).collect();
    }
    if terminal_state == "run_failed" {
        if let Some(reason) = payload
            .get("terminal_reason")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if is_failed_run_end_reason(reason) && !matches!(reason, "run_failed" | "failed") {
                return reason.to_string();
            }
        }
        let detail = payload.get("stderr_tail").and_then(|v| v.as_str());
        let cls = classify_provider_failure(detail);
        if cls != "other" {
            return failure_code(cls).to_string();
        }
        return "run_failed".to_string();
    }
    if let Some(code) = payload.get("exit_code").and_then(|v| v.as_i64()) {
        return format!("exit_{code}").chars().take(64).collect();
    }
    terminal_state.chars().take(64).collect()
}

fn provider_display_name(provider_id: &str) -> String {
    match provider_id {
        "claude" => "Claude Code".to_string(),
        "codex" => "Codex".to_string(),
        "cursor" => "Cursor".to_string(),
        "opencode" => "OpenCode".to_string(),
        "pi" => "Pi".to_string(),
        "omp" => "OMP".to_string(),
        "antigravity" => "Antigravity".to_string(),
        "gemini" => "Gemini".to_string(),
        "" => "Provider".to_string(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                None => "Provider".to_string(),
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            }
        }
    }
}

/// Mirrors `zerg.services.console_turn_failures.console_terminal_failure`.
pub fn console_terminal_failure(
    terminal_state: Option<&str>,
    terminal_reason: Option<&str>,
    detail: Option<&str>,
    provider: Option<&str>,
) -> (Option<String>, Option<String>) {
    let state = terminal_state
        .filter(|s| !s.is_empty())
        .unwrap_or("run_failed");
    if state == "run_completed" {
        return (None, None);
    }
    if state != "run_failed" {
        return (None, Some(state.to_string()));
    }
    let reason = terminal_reason.unwrap_or("");
    let provider_id = provider.unwrap_or("").trim().to_ascii_lowercase();
    if matches!(
        reason,
        "provider_auth_required"
            | "provider_auth_missing"
            | "provider_auth_invalid"
            | "provider_auth_helper_failed"
    ) {
        let label = provider_display_name(&provider_id);
        let message = if reason == "provider_auth_missing" && provider_id == "omp" {
            "OMP has no OpenAI credential; run `omp /login` on the selected machine.".to_string()
        } else if reason == "provider_auth_invalid" && provider_id == "codex" {
            "Codex rejected its OpenAI credential; run `codex login` on the selected machine."
                .to_string()
        } else if reason == "provider_auth_helper_failed" {
            let base = "OMP's OpenAI credential helper failed on the selected machine; inspect its error there.";
            let helper_detail: String = detail
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !helper_detail.is_empty() {
                let trunc: String = helper_detail.chars().take(300).collect();
                format!("{base} Helper reported: {trunc}")
            } else {
                base.to_string()
            }
        } else if reason == "provider_auth_required" && provider_id == "opencode" {
            "OpenCode could not authenticate its configured model provider; run `opencode auth login` on the selected machine.".to_string()
        } else {
            format!("{label} requires authentication; sign in to {label} on the selected machine.")
        };
        return (Some(reason.to_string()), Some(message));
    }
    if reason == "delivery_unknown" {
        let message = detail
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                "Longhouse lost contact with the machine before confirming delivery.".to_string()
            });
        return (Some("delivery_unknown".to_string()), Some(message));
    }
    // The provider never took the prompt (it exited, or refused, before it
    // was ready): the message was not delivered, and OMP's own words say why.
    if reason == "provider_launch_failed" {
        let message = detail
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                format!(
                    "{} could not start on the selected machine.",
                    provider_display_name(&provider_id)
                )
            });
        return (Some(reason.to_string()), Some(message));
    }
    let rendered = detail.unwrap_or("").trim();
    let cls = failure_class_of_code(Some(reason))
        .unwrap_or_else(|| classify_provider_failure(Some(rendered)));
    let code = if cls != "other" {
        Some(failure_code(cls).to_string())
    } else {
        None
    };
    if !rendered.is_empty() {
        let tail: String = rendered
            .chars()
            .rev()
            .take(1000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return (code, Some(format!("{state}: {tail}")));
    }
    (None, Some(state.to_string()))
}

pub fn invocation_close_notice(
    reason: &str,
    stopped: &[Map<String, Value>],
    cleanup: Option<&str>,
) -> String {
    let descriptions: Vec<String> = stopped
        .iter()
        .map(|item| {
            let s = item
                .get("description")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    item.get("kind")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    item.get("id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("background work")
                .trim();
            s.chars().take(512).collect()
        })
        .collect();
    let count = stopped.len();
    let task_noun = if count == 1 {
        "background task"
    } else {
        "background tasks"
    };
    let summary = descriptions.join("; ");
    let mut notice = if reason == "machine_agent_restart" {
        format!("Longhouse restarted; {count} {task_noun} stopped: {summary}")
    } else {
        format!("Stopped {count} {task_noun}: {summary}")
    };
    let cleanup_line = match cleanup.unwrap_or("") {
        "survivors" => Some("Some processes didn't exit and may still be running."),
        "unverified" => Some(
            "Longhouse couldn't confirm all its processes exited, and left any that remain alone.",
        ),
        _ => None,
    };
    if let Some(line) = cleanup_line {
        if !notice.ends_with('.') {
            notice.push('.');
        }
        notice.push(' ');
        notice.push_str(line);
    }
    notice
}

/// The text of a wake's receipt, from the trigger the engine reports
/// (`{kind, task_ids, summary}`, see `WakeTrigger` in the engine's
/// `claude_print.rs` and `omp_print.rs`). Clients key on the label prefixes:
/// iOS drops a "Background task finished: " receipt whose body matches the
/// provider's own notification row.
pub fn wake_trigger_summary(trigger: &Map<String, Value>) -> String {
    let label = match trigger
        .get("kind")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
    {
        "monitor_event" => "Monitor event",
        "task_completed" => "Background task finished",
        "subagent_result" => "Background agent finished",
        "scheduled" => "Scheduled wake-up",
        _ => "Background work update",
    };
    let mut summary = trigger
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if summary.is_empty() {
        summary = trigger
            .get("task_ids")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .take(8)
                    .filter_map(|id| match id {
                        Value::String(s) => Some(s.trim().to_string()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    })
                    .filter(|id| !id.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
    }
    if summary.is_empty() {
        return label.to_string();
    }
    format!("{label}: {}", summary.chars().take(512).collect::<String>())
}

// ---------------------------------------------------------------------------
// Pause / Interaction pure helpers
// ---------------------------------------------------------------------------

pub fn clean_opt_str(v: Option<&Value>) -> Option<String> {
    let val = v?;
    let s = match val {
        Value::Null => return None,
        Value::String(s) => s.trim().to_string(),
        other => other.to_string().trim().to_string(),
    };
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn parse_bool_loose(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on"
        ),
        Some(Value::Number(n)) => n.as_i64().map(|i| i != 0).unwrap_or(false),
        _ => false,
    }
}

pub fn terminal_interaction_status(value: &str) -> &'static str {
    match value.trim() {
        "resolved" => "resolved",
        "rejected" => "rejected",
        "failed" => "failed",
        "expired" => "expired",
        _ => "resolved",
    }
}

pub fn pause_runtime_request_key(event: &RuntimeEventInput) -> String {
    if let Some(rk) = clean_opt_str(event.payload.get("request_key")) {
        return rk;
    }
    let provider = {
        let p = event.provider.trim();
        if p.is_empty() {
            "unknown"
        } else {
            p
        }
    };
    let runtime_key = event.runtime_key.trim();
    let provider_req_id = clean_opt_str(event.payload.get("provider_request_id"))
        .or_else(|| clean_opt_str(event.payload.get("request_id")));
    let suffix = provider_req_id
        .or_else(|| {
            let d = event.dedupe_key.trim();
            if d.is_empty() {
                None
            } else {
                Some(d.to_string())
            }
        })
        .unwrap_or_else(|| "request".to_string());
    format!("{provider}:{runtime_key}:{suffix}")
}

pub fn pause_interaction_id(request_key: &str) -> String {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("longhouse-pause:{request_key}").as_bytes(),
    )
    .to_string()
}

const QUESTION_PAYLOAD_KEYS: &[&str] = &[
    "questions",
    "question",
    "prompt",
    "input",
    "schema",
    "plan",
    "steps",
    "proposal",
];

pub fn request_payload_from_event_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    if let Some(obj) = payload
        .get("request_payload")
        .and_then(|v| v.as_object())
        .filter(|m| !m.is_empty())
    {
        return obj.clone();
    }
    if let Some(obj) = payload
        .get("request_payload_json")
        .and_then(|v| v.as_object())
        .filter(|m| !m.is_empty())
    {
        return obj.clone();
    }
    if clean_opt_str(payload.get("kind")).as_deref() == Some(PAUSE_KIND_PLAN_APPROVAL) {
        let plan = payload
            .get("plan")
            .or_else(|| payload.get("proposal"))
            .or_else(|| payload.get("summary"))
            .or_else(|| payload.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        let question = clean_opt_str(payload.get("question"))
            .or_else(|| clean_opt_str(payload.get("prompt")))
            .or_else(|| clean_opt_str(Some(&plan)))
            .unwrap_or_else(|| "Approve this plan?".to_string());
        let mut m = Map::new();
        m.insert(
            "questions".to_string(),
            json!([{
                "id": "approval",
                "question": question,
                "options": [
                    {"label": "Approve", "value": "approve"},
                    {"label": "Reject", "value": "reject"},
                ],
            }]),
        );
        m.insert("plan".to_string(), plan);
        m.insert(
            "steps".to_string(),
            payload.get("steps").cloned().unwrap_or(Value::Null),
        );
        return m;
    }
    let mut out = Map::new();
    for key in QUESTION_PAYLOAD_KEYS {
        if let Some(v) = payload.get(*key) {
            out.insert((*key).to_string(), v.clone());
        }
    }
    out
}

pub fn normalize_questions(payload: &Map<String, Value>) -> Vec<Value> {
    let raw_list: Vec<Value> = match payload.get("questions") {
        Some(Value::Array(arr)) => arr.clone(),
        None if payload.contains_key("question")
            || payload.contains_key("prompt")
            || payload.contains_key("options") =>
        {
            vec![Value::Object(payload.clone())]
        }
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for (idx, item) in raw_list.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let question_id = clean_opt_str(obj.get("id"))
            .or_else(|| clean_opt_str(obj.get("name")))
            .or_else(|| clean_opt_str(obj.get("key")))
            .unwrap_or_else(|| format!("question_{}", idx + 1));
        let mut options = Vec::new();
        let raw_opts = obj
            .get("options")
            .and_then(|v| v.as_array())
            .or_else(|| obj.get("choices").and_then(|v| v.as_array()));
        if let Some(arr) = raw_opts {
            for opt in arr {
                let (label, description, value) = if let Some(om) = opt.as_object() {
                    let lbl = clean_opt_str(om.get("label"))
                        .or_else(|| clean_opt_str(om.get("value")))
                        .or_else(|| clean_opt_str(om.get("text")));
                    let desc = clean_opt_str(om.get("description"))
                        .or_else(|| clean_opt_str(om.get("detail")));
                    let val = clean_opt_str(om.get("value")).or_else(|| lbl.clone());
                    (lbl, desc, val)
                } else {
                    let lbl = clean_opt_str(Some(opt));
                    (lbl.clone(), None, lbl)
                };
                if let Some(lbl) = label {
                    options.push(json!({
                        "label": lbl,
                        "description": description,
                        "value": value,
                    }));
                }
            }
        }
        let multi_select = if obj.contains_key("multi_select") {
            parse_bool_loose(obj.get("multi_select"))
        } else {
            parse_bool_loose(obj.get("multiSelect"))
        };
        out.push(json!({
            "id": question_id,
            "header": clean_opt_str(obj.get("header")).or_else(|| clean_opt_str(obj.get("title"))),
            "question": clean_opt_str(obj.get("question"))
                .or_else(|| clean_opt_str(obj.get("prompt")))
                .or_else(|| clean_opt_str(obj.get("label")))
                .unwrap_or_else(|| "Answer required".to_string()),
            "multi_select": multi_select,
            "options": options,
        }));
    }
    out
}

pub fn build_pause_runtime_projection(event: &RuntimeEventInput) -> Map<String, Value> {
    let request_payload = request_payload_from_event_payload(&event.payload);
    let request_key = pause_runtime_request_key(event);
    let expires_at = payload_timestamp(&event.payload, "expires_at").map(format_iso_utc);
    let mut m = Map::new();
    m.insert("id".to_string(), json!(pause_interaction_id(&request_key)));
    m.insert("request_key".to_string(), json!(request_key));
    m.insert(
        "session_id".to_string(),
        json!(event.session_id.as_deref().unwrap_or("None")),
    );
    m.insert("runtime_key".to_string(), json!(event.runtime_key.trim()));
    m.insert("run_id".to_string(), json!(event.run_id));
    m.insert(
        "kind".to_string(),
        json!(clean_opt_str(event.payload.get("kind"))
            .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string())),
    );
    m.insert("status".to_string(), json!("pending"));
    let provider = {
        let p = event.provider.trim();
        if p.is_empty() {
            "unknown"
        } else {
            p
        }
    };
    m.insert("provider".to_string(), json!(provider));
    m.insert(
        "can_respond".to_string(),
        json!(parse_bool_loose(event.payload.get("can_respond"))),
    );
    m.insert(
        "title".to_string(),
        json!(clean_opt_str(event.payload.get("title"))),
    );
    m.insert(
        "summary".to_string(),
        json!(clean_opt_str(event.payload.get("summary"))),
    );
    m.insert(
        "tool_name".to_string(),
        json!(clean_opt_str(event.payload.get("tool_name")).or_else(|| event.tool_name.clone())),
    );
    m.insert(
        "questions".to_string(),
        json!(normalize_questions(&request_payload)),
    );
    m.insert(
        "occurred_at".to_string(),
        json!(format_iso_utc(event.occurred_at)),
    );
    m.insert(
        "last_seen_at".to_string(),
        json!(format_iso_utc(event.occurred_at)),
    );
    m.insert("resolved_at".to_string(), Value::Null);
    m.insert("expires_at".to_string(), json!(expires_at));
    m
}

// ---------------------------------------------------------------------------
// Live preview pure helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LivePreviewCandidate {
    pub session_id: String,
    pub thread_id: Option<String>,
    pub turn_key: String,
    pub seq: Option<i64>,
    pub preview_text: String,
    pub provisional_cursor: String,
    pub provisional_complete: bool,
    pub preview_observed_at: DateTime<Utc>,
    pub source: String,
    pub last_observation_id: String,
    pub preview_role: String,
    pub tool_name: Option<String>,
    pub tool_input_json: Option<Value>,
    pub tool_output_text: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_call_state: Option<String>,
    pub kind: String,
    pub text_is_delta: bool,
}

impl LivePreviewCandidate {
    fn base(
        session_id: &str,
        preview_text: String,
        preview_observed_at: DateTime<Utc>,
        source: &str,
        observation_id: &str,
    ) -> Self {
        Self {
            session_id: session_id.to_string(),
            thread_id: None,
            turn_key: String::new(),
            seq: None,
            preview_text,
            provisional_cursor: String::new(),
            provisional_complete: false,
            preview_observed_at,
            source: source.to_string(),
            last_observation_id: observation_id.to_string(),
            preview_role: "assistant".to_string(),
            tool_name: None,
            tool_input_json: None,
            tool_output_text: None,
            tool_call_id: None,
            tool_call_state: None,
            kind: PREVIEW_KIND_REPLY.to_string(),
            text_is_delta: false,
        }
    }

    pub fn effective_kind(&self) -> String {
        if self.kind == PREVIEW_KIND_REPLY {
            preview_kind(self.tool_name.as_deref())
        } else {
            self.kind.clone()
        }
    }
}

const PREVIEW_KIND_REPLY: &str = "reply";
const PREVIEW_KIND_THINKING: &str = "thinking";
const PREVIEW_KIND_TOOL: &str = "tool";
const PREVIEW_KIND_SUBAGENT: &str = "subagent";
// Reasoning accumulates per session here and is cut at this many characters.
const THINKING_MAX_CHARS: usize = 8000;
const LIVE_PREVIEW_SOURCES: &[&str] = &[
    "codex_bridge_live",
    "codex_console_live",
    "antigravity_acp",
    "antigravity_print",
    "claude_print",
    "cursor_acp",
    "cursor_print",
    "opencode_run",
    "opencode_server_bridge",
    "pi_print",
    "omp_print",
    "omp_helm_channel",
    "pi_helm_channel",
    "antigravity_helm_db",
    "claude_helm_channel",
    "codex_app_server",
];
const SUBAGENT_TOOL_NAMES: &[&str] = &["agent", "task", "spawn_agent", "invoke_subagent", "swarm"];

pub fn preview_kind(tool_name: Option<&str>) -> String {
    let name = tool_name.unwrap_or("").trim();
    if name.is_empty() {
        return PREVIEW_KIND_REPLY.to_string();
    }
    if SUBAGENT_TOOL_NAMES
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
    {
        PREVIEW_KIND_SUBAGENT.to_string()
    } else {
        PREVIEW_KIND_TOOL.to_string()
    }
}

fn take_chars_tail(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    chars[chars.len() - max_chars..].iter().collect()
}

fn take_chars_head(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

pub fn bounded_tail(text: Option<&str>) -> Option<String> {
    let t = text?;
    if t.is_empty() {
        return None;
    }
    if t.len() <= TOOL_TAIL_MAX_CHARS && t.matches('\n').count() < TOOL_TAIL_MAX_LINES {
        return Some(t.to_string());
    }
    let lines: Vec<&str> = t.lines().collect();
    let start = lines.len().saturating_sub(TOOL_TAIL_MAX_LINES);
    let tail = lines[start..].join("\n");
    let chars: Vec<char> = tail.chars().collect();
    let cstart = chars.len().saturating_sub(TOOL_TAIL_MAX_CHARS);
    let res: String = chars[cstart..].iter().collect();
    if res.is_empty() {
        None
    } else {
        Some(res)
    }
}

pub fn build_provisional_key(
    source: &str,
    session_id: &str,
    thread_id: Option<&str>,
    turn_id: Option<&str>,
) -> String {
    let t = thread_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-thread");
    let u = turn_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-turn");
    format!("{source}:{session_id}:{t}:{u}")
}

pub fn build_provisional_cursor(key: &str, seq: Option<i64>) -> String {
    match seq {
        Some(n) => format!("{key}:{n}"),
        None => format!("{key}:unknown-seq"),
    }
}

pub fn item_scoped_turn_id(turn_id: Option<&str>, item_id: Option<&str>) -> Option<String> {
    match item_id.map(str::trim).filter(|s| !s.is_empty()) {
        None => turn_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Some(iid) => Some(format!(
            "{}#{}",
            turn_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown-turn"),
            iid
        )),
    }
}

fn coerce_seq(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn is_shell_command_tool(tool_name: Option<&str>) -> bool {
    let n = tool_name.unwrap_or("").trim().to_ascii_lowercase();
    matches!(
        n.as_str(),
        "bash" | "exec" | "shell" | "sh" | "zsh" | "run_command" | "command"
    )
}

fn tool_call_state(value: Option<&Value>, completed: bool) -> String {
    let s = value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();
    if completed || matches!(s.as_str(), "completed" | "failed" | "cancelled") {
        "completed".to_string()
    } else {
        "running".to_string()
    }
}

pub fn is_claude_print_live_text_event(event: &RuntimeEventInput) -> bool {
    event.provider.trim().eq_ignore_ascii_case("claude")
        && event.kind == "progress_signal"
        && event.source.trim().eq_ignore_ascii_case("claude_print")
        && event
            .payload
            .get("live_text")
            .and_then(|v| v.as_str())
            .is_some()
        && event.payload.get("progress_kind").and_then(|v| v.as_str())
            == Some("claude_print_stream")
}

pub fn is_pi_print_stream_event(event: &RuntimeEventInput) -> bool {
    event.provider.trim().eq_ignore_ascii_case("pi")
        && event.kind == "progress_signal"
        && event.source.trim().eq_ignore_ascii_case("pi_print")
        && event.payload.get("progress_kind").and_then(|v| v.as_str()) == Some("pi_print_stream")
}

pub fn is_omp_print_stream_event(event: &RuntimeEventInput) -> bool {
    event.provider.trim().eq_ignore_ascii_case("omp")
        && event.kind == "progress_signal"
        && event.source.trim().eq_ignore_ascii_case("omp_print")
        && event.payload.get("progress_kind").and_then(|v| v.as_str()) == Some("omp_print_stream")
}

pub fn candidate_should_replace(
    cand_turn_key: &str,
    cand_seq: Option<i64>,
    cand_at: DateTime<Utc>,
    exist_turn_key: &str,
    exist_seq: Option<i64>,
    exist_at: DateTime<Utc>,
) -> bool {
    if cand_turn_key != exist_turn_key {
        return cand_at >= exist_at;
    }
    match (cand_seq, exist_seq) {
        (Some(cs), Some(es)) => {
            if cs != es {
                cs > es
            } else {
                cand_at >= exist_at
            }
        }
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => cand_at >= exist_at,
    }
}

fn opt_payload_str(payload: &Map<String, Value>, key: &str) -> Option<String> {
    payload.get(key).and_then(|v| clean_opt_str(Some(v)))
}

fn native_value<'a>(raw: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(value) = raw.get(*key) {
            if !value.is_null() {
                return Some(value);
            }
        }
    }
    None
}

fn loose_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn native_tool_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn pi_tool_phase(raw_type: &str) -> Option<&'static str> {
    let normalized = raw_type.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "tool_execution_start" | "tool_call" | "toolcall" | "tool_start" => Some("running"),
        "tool_execution_update" | "tool_update" => Some("running"),
        "tool_execution_end" | "tool_result" | "toolresult" | "tool_end" => Some("completed"),
        _ => None,
    }
}

fn tool_call_text(args: Option<&Value>) -> Option<String> {
    let map = args?.as_object()?;
    for key in [
        "command",
        "cmd",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
    ] {
        if let Some(value) = map.get(key).and_then(|v| clean_opt_str(Some(v))) {
            if !value.is_empty() {
                return Some(take_chars_head(&value, 400));
            }
        }
    }
    serde_json::to_string(args?)
        .ok()
        .map(|s| take_chars_head(&s, 400))
}

fn subagent_label(args: Option<&Value>) -> Option<String> {
    let map = args?.as_object()?;
    for key in ["description", "name"] {
        if let Some(value) = map.get(key).and_then(|v| clean_opt_str(Some(v))) {
            if !value.is_empty() {
                return Some(take_chars_head(&value, 120));
            }
        }
    }
    if let Some(tasks) = map.get("tasks").and_then(Value::as_array) {
        if let Some(first) = tasks.first().and_then(Value::as_object) {
            for key in ["name", "description", "task"] {
                if let Some(value) = first.get(key).and_then(|v| clean_opt_str(Some(v))) {
                    if !value.is_empty() {
                        return Some(take_chars_head(&value, 120));
                    }
                }
            }
        }
    }
    for key in ["prompt", "message", "task"] {
        if let Some(value) = map.get(key).and_then(|v| clean_opt_str(Some(v))) {
            if !value.is_empty() {
                return Some(take_chars_head(&value, 120));
            }
        }
    }
    None
}

fn console_live_tool_input(tool_name: Option<&str>, text: &str) -> Value {
    if is_shell_command_tool(tool_name) {
        json!({"command": text})
    } else {
        json!({"summary": text})
    }
}

fn set_turn(
    cand: &mut LivePreviewCandidate,
    thread_id: Option<String>,
    turn_key: String,
    seq: Option<i64>,
) {
    cand.thread_id = thread_id;
    cand.turn_key = turn_key;
    cand.seq = seq;
    cand.provisional_cursor = build_provisional_cursor(&cand.turn_key, seq);
}

fn payload_thread_id(payload: &Map<String, Value>, event: &RuntimeEventInput) -> Option<String> {
    opt_payload_str(payload, "thread_id").or_else(|| event.thread_id.clone())
}

fn payload_observed_at(event: &RuntimeEventInput) -> DateTime<Utc> {
    event.occurred_at
}

#[derive(Debug, Clone)]
struct ReasoningStep {
    delta: String,
    item: Option<String>,
    reset: bool,
    seq: Option<i64>,
}

fn reasoning_step(event: &RuntimeEventInput) -> Option<ReasoningStep> {
    let payload = &event.payload;
    let raw = payload.get("event").and_then(Value::as_object)?;
    if event.kind != "progress_signal" {
        return None;
    }
    let provider = event.provider.trim().to_ascii_lowercase();
    let source = event.source.trim().to_ascii_lowercase();
    let progress_kind = payload.get("progress_kind").and_then(Value::as_str);
    let seq = coerce_seq(payload.get("seq"));
    if provider == "claude"
        && source == "claude_print"
        && progress_kind == Some("claude_print_stream")
        && raw.get("type").and_then(Value::as_str) == Some("stream_event")
    {
        if raw.get("parent_tool_use_id").is_some_and(|v| !v.is_null()) {
            return None;
        }
        let inner = raw.get("event").and_then(Value::as_object)?;
        let kind = inner.get("type").and_then(Value::as_str);
        if kind == Some("message_start") {
            return Some(ReasoningStep {
                delta: String::new(),
                item: None,
                reset: true,
                seq,
            });
        }
        if kind == Some("content_block_start") {
            let block = inner.get("content_block").and_then(Value::as_object);
            if block
                .and_then(|b| b.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t == "thinking" || t == "redacted_thinking")
            {
                return Some(ReasoningStep {
                    delta: String::new(),
                    item: None,
                    reset: true,
                    seq,
                });
            }
        }
        if kind == Some("content_block_delta") {
            let delta = inner.get("delta").and_then(Value::as_object);
            if delta.and_then(|d| d.get("type")).and_then(Value::as_str) == Some("thinking_delta") {
                return Some(ReasoningStep {
                    delta: delta
                        .and_then(|d| d.get("thinking"))
                        .map(|v| loose_text(Some(v)))
                        .unwrap_or_default(),
                    item: None,
                    reset: false,
                    seq,
                });
            }
        }
        return None;
    }
    if provider == "codex"
        && source == "codex_app_server"
        && progress_kind == Some("codex_app_server_jsonrpc")
    {
        let method = raw.get("method").and_then(Value::as_str).unwrap_or("");
        let params = raw.get("params").and_then(Value::as_object);
        let item = params
            .and_then(|p| p.get("itemId"))
            .and_then(|v| clean_opt_str(Some(v)));
        if method == "item/reasoning/summaryTextDelta" || method == "item/reasoning/textDelta" {
            return Some(ReasoningStep {
                delta: params
                    .and_then(|p| p.get("delta"))
                    .map(|v| loose_text(Some(v)))
                    .unwrap_or_default(),
                item,
                reset: false,
                seq,
            });
        }
        if method == "item/reasoning/summaryPartAdded" {
            return Some(ReasoningStep {
                delta: "\n\n".to_string(),
                item,
                reset: false,
                seq,
            });
        }
    }
    None
}

struct ThinkingEntry {
    text: String,
    item: Option<String>,
    seq: i64,
}

impl Default for ThinkingEntry {
    fn default() -> Self {
        Self {
            text: String::new(),
            item: None,
            seq: -1,
        }
    }
}

#[derive(Default)]
struct LiveItemMemory {
    thinking: HashMap<String, ThinkingEntry>,
    tools: HashMap<(String, String), (String, Option<Value>)>,
}

impl LiveItemMemory {
    fn remember_tool(&mut self, session_id: &str, tool_id: &str, name: &str, args: Option<Value>) {
        self.tools.insert(
            (session_id.to_string(), tool_id.to_string()),
            (name.to_string(), args),
        );
        if self.tools.len() > 512 {
            if let Some(key) = self.tools.keys().next().cloned() {
                self.tools.remove(&key);
            }
        }
    }

    fn tool(&self, session_id: &str, tool_id: &str) -> Option<(String, Option<Value>)> {
        self.tools
            .get(&(session_id.to_string(), tool_id.to_string()))
            .cloned()
    }

    fn thinking_text(&mut self, event: &RuntimeEventInput) -> Option<String> {
        let step = reasoning_step(event)?;
        let sid = event.session_id.clone()?;
        let result = {
            let state = self.thinking.entry(sid).or_default();
            if let Some(seq) = step.seq {
                if seq <= state.seq {
                    return (!state.text.is_empty()).then_some(state.text.clone());
                }
                state.seq = seq;
            }
            if step.reset || (step.item.is_some() && step.item != state.item) {
                state.text.clear();
            }
            if let Some(item) = step.item {
                state.item = Some(item);
            }
            if !step.delta.is_empty() {
                state.text.push_str(&step.delta);
                state.text = take_chars_tail(&state.text, THINKING_MAX_CHARS);
            }
            (!state.text.is_empty()).then_some(state.text.clone())
        };
        if result.is_some() && self.thinking.len() > 256 {
            if let Some(key) = self.thinking.keys().next().cloned() {
                self.thinking.remove(&key);
            }
        }
        result
    }
}

static LIVE_ITEM_MEMORY: LazyLock<Mutex<LiveItemMemory>> =
    LazyLock::new(|| Mutex::new(LiveItemMemory::default()));

fn live_item_memory() -> &'static Mutex<LiveItemMemory> {
    &LIVE_ITEM_MEMORY
}

fn claude_print_item_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let raw = payload.get("event").and_then(Value::as_object)?;
    let session_id = event.session_id.as_deref()?;
    if raw.get("parent_tool_use_id").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let raw_type = raw.get("type").and_then(Value::as_str).unwrap_or("");
    let seq = coerce_seq(payload.get("seq"));
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let observed_at = payload_observed_at(event);
    let make = |item: &str, text: String| {
        let turn_key = build_provisional_key(
            "claude_print",
            session_id,
            thread_id.as_deref(),
            item_scoped_turn_id(turn_id.as_deref(), Some(item)).as_deref(),
        );
        let mut cand = LivePreviewCandidate::base(
            session_id,
            text,
            observed_at,
            "claude_print",
            observation_id,
        );
        set_turn(&mut cand, thread_id.clone(), turn_key, seq);
        cand
    };
    if let Some(step) = reasoning_step(event) {
        if step.delta.is_empty() {
            return None;
        }
        let mut cand = make("thinking", step.delta);
        cand.kind = PREVIEW_KIND_THINKING.to_string();
        cand.text_is_delta = true;
        return Some(cand);
    }
    let message = raw.get("message").and_then(Value::as_object);
    let content = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)?;
    if raw_type == "assistant" {
        let calls: Vec<&Map<String, Value>> = content
            .iter()
            .filter_map(|b| b.as_object())
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .filter(|b| b.get("id").and_then(Value::as_str).is_some())
            .collect();
        let call = calls.last()?;
        let tool_id = call.get("id").and_then(Value::as_str).unwrap_or("");
        let name = call
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("tool");
        let args = call
            .get("input")
            .and_then(Value::as_object)
            .map(|m| Value::Object(m.clone()));
        {
            let mut memory = live_item_memory().lock().unwrap_or_else(|e| e.into_inner());
            memory.remember_tool(session_id, tool_id, name, args.clone());
        }
        let kind = preview_kind(Some(name));
        let text = (kind == PREVIEW_KIND_SUBAGENT)
            .then(|| subagent_label(args.as_ref()))
            .flatten()
            .or_else(|| tool_call_text(args.as_ref()))
            .unwrap_or_else(|| name.to_string());
        let mut cand = make(tool_id, text);
        cand.kind = kind;
        cand.tool_name = Some(name.to_string());
        cand.tool_input_json = args;
        cand.tool_call_id = Some(tool_id.to_string());
        cand.tool_call_state = Some("running".to_string());
        return Some(cand);
    }
    if raw_type == "user" {
        let results: Vec<&Map<String, Value>> = content
            .iter()
            .filter_map(|b| b.as_object())
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            .filter(|b| b.get("tool_use_id").and_then(Value::as_str).is_some())
            .collect();
        let result = results.last()?;
        let tool_id = result
            .get("tool_use_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let remembered = {
            let memory = live_item_memory().lock().unwrap_or_else(|e| e.into_inner());
            memory.tool(session_id, tool_id)
        };
        let (name, args) = match remembered {
            Some((name, args)) => (name, args),
            None => ("tool".to_string(), None),
        };
        let output = match result.get("content") {
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.as_object())
                .map(|part| loose_text(part.get("text")))
                .collect::<String>(),
            other => native_tool_text(other),
        };
        let kind = preview_kind(Some(&name));
        let text = (kind == PREVIEW_KIND_SUBAGENT)
            .then(|| subagent_label(args.as_ref()))
            .flatten()
            .or_else(|| (!output.trim().is_empty()).then(|| output.trim().to_string()))
            .unwrap_or_else(|| name.clone());
        let mut cand = make(tool_id, text);
        cand.kind = kind;
        cand.tool_name = Some(name);
        cand.tool_input_json = args;
        cand.tool_output_text = bounded_tail(Some(output.as_str()));
        cand.tool_call_id = Some(tool_id.to_string());
        cand.tool_call_state = Some(
            if parse_bool_loose(result.get("is_error")) {
                "failed"
            } else {
                "completed"
            }
            .to_string(),
        );
        cand.provisional_complete = true;
        return Some(cand);
    }
    None
}

fn codex_reasoning_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let step = reasoning_step(event)?;
    if step.delta.trim().is_empty() {
        return None;
    }
    let session_id = event.session_id.as_deref()?;
    let seq = coerce_seq(payload.get("seq"));
    let thread_id = payload_thread_id(payload, event);
    let turn_key = build_provisional_key(
        "codex_app_server",
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(
            opt_payload_str(payload, "turn_id").as_deref(),
            Some("thinking"),
        )
        .as_deref(),
    );
    let mut cand = LivePreviewCandidate::base(
        session_id,
        step.delta,
        payload_observed_at(event),
        "codex_app_server",
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.kind = PREVIEW_KIND_THINKING.to_string();
    cand.text_is_delta = true;
    Some(cand)
}

fn helm_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
    source: &str,
) -> Option<LivePreviewCandidate> {
    let session_id = event.session_id.as_deref()?;
    let text = payload
        .get("live_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let thread_id = payload_thread_id(payload, event);
    let turn_id =
        opt_payload_str(payload, "turn_id").or_else(|| opt_payload_str(payload, "run_id"));
    let mut turn_key =
        build_provisional_key(source, session_id, thread_id.as_deref(), turn_id.as_deref());
    let labelled = opt_payload_str(payload, "preview_kind");
    let kind = match labelled.as_deref() {
        Some(PREVIEW_KIND_THINKING) | Some(PREVIEW_KIND_TOOL) | Some(PREVIEW_KIND_SUBAGENT) => {
            labelled.unwrap()
        }
        _ => PREVIEW_KIND_REPLY.to_string(),
    };
    let tool_name = if kind == PREVIEW_KIND_TOOL || kind == PREVIEW_KIND_SUBAGENT {
        opt_payload_str(payload, "tool_name")
    } else {
        None
    };
    if kind != PREVIEW_KIND_REPLY {
        let tool_call_id = opt_payload_str(payload, "tool_call_id").unwrap_or_else(|| kind.clone());
        turn_key = build_provisional_key(
            source,
            session_id,
            thread_id.as_deref(),
            item_scoped_turn_id(turn_id.as_deref(), Some(&tool_call_id)).as_deref(),
        );
    }
    let tool_input = payload.get("tool_input").filter(|v| v.is_object()).cloned();
    let state = opt_payload_str(payload, "tool_state");
    let seq = coerce_seq(payload.get("seq"));
    let mut cand = LivePreviewCandidate::base(
        session_id,
        text,
        payload_observed_at(event),
        source,
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.kind = kind;
    cand.tool_name = tool_name.clone();
    cand.tool_input_json = if tool_name.is_some() {
        tool_input
    } else {
        None
    };
    cand.tool_output_text = tool_name
        .as_ref()
        .and_then(|_| opt_payload_str(payload, "tool_output"))
        .and_then(|s| bounded_tail(Some(s.as_str())));
    cand.tool_call_id = tool_name
        .as_ref()
        .and_then(|_| opt_payload_str(payload, "tool_call_id"));
    cand.tool_call_state = tool_name.as_ref().map(|_| {
        state
            .filter(|s| matches!(s.as_str(), "running" | "completed" | "failed"))
            .unwrap_or_else(|| "running".to_string())
    });
    cand.provisional_complete = parse_bool_loose(payload.get("turn_completed"))
        || parse_bool_loose(payload.get("completed"));
    Some(cand)
}

fn labelled_console_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
    source: &str,
) -> Option<LivePreviewCandidate> {
    if payload.get("event").is_some_and(Value::is_object) {
        return None;
    }
    if opt_payload_str(payload, "preview_kind").as_deref() != Some(PREVIEW_KIND_THINKING) {
        return None;
    }
    helm_preview_candidate(event, payload, observation_id, source)
}

fn native_tool_candidate(
    event: &RuntimeEventInput,
    _payload: &Map<String, Value>,
    raw: &Map<String, Value>,
    raw_type: &str,
    source: &str,
    observation_id: &str,
    thread_id: Option<String>,
    turn_id: Option<String>,
    seq: Option<i64>,
    observed_at: DateTime<Utc>,
) -> Option<LivePreviewCandidate> {
    let tool_phase = pi_tool_phase(raw_type)?;
    let session_id = event.session_id.as_deref()?;
    let tool_call_id =
        native_value(raw, &["toolCallId", "tool_call_id"]).and_then(|v| clean_opt_str(Some(v)))?;
    let tool_name =
        native_value(raw, &["toolName", "tool_name"]).and_then(|v| clean_opt_str(Some(v)));
    let args = native_value(raw, &["args", "arguments"]).cloned();
    let is_error =
        native_value(raw, &["isError", "is_error"]).is_some_and(|v| parse_bool_loose(Some(v)));
    let result = native_value(raw, &["result", "partialResult", "partial_result"]);
    let mut output = native_tool_text(result);
    if output.is_empty() && is_error {
        output = "Tool failed".to_string();
    }
    let args_text = args
        .as_ref()
        .filter(|v| !v.is_null() && v.as_object().is_some_and(|m| !m.is_empty()))
        .and_then(|v| serde_json::to_string(v).ok())
        .unwrap_or_default();
    let kind = preview_kind(tool_name.as_deref());
    let label = (kind == PREVIEW_KIND_SUBAGENT)
        .then(|| subagent_label(args.as_ref()))
        .flatten();
    let preview_text = label
        .or_else(|| (!output.trim().is_empty()).then(|| output.trim().to_string()))
        .or_else(|| (!args_text.is_empty()).then_some(args_text))
        .or_else(|| tool_name.clone())
        .unwrap_or_else(|| "Tool".to_string());
    let turn_key = build_provisional_key(
        source,
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(turn_id.as_deref(), Some(&tool_call_id)).as_deref(),
    );
    let mut cand = LivePreviewCandidate::base(
        session_id,
        preview_text,
        observed_at,
        source,
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.kind = kind;
    cand.tool_name = tool_name;
    cand.tool_input_json = args.filter(|v| v.is_object());
    cand.tool_output_text = bounded_tail(Some(output.as_str()));
    cand.tool_call_id = Some(tool_call_id);
    cand.tool_call_state = Some(if is_error {
        "failed".to_string()
    } else {
        tool_phase.to_string()
    });
    cand.provisional_complete = tool_phase == "completed";
    Some(cand)
}

fn omp_print_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let session_id = event.session_id.as_deref()?;
    if let Some(labelled) =
        labelled_console_preview_candidate(event, payload, observation_id, "omp_print")
    {
        return Some(labelled);
    }
    let raw = payload.get("event").and_then(Value::as_object)?;
    let raw_type = raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let message = raw.get("message").and_then(Value::as_object);
    let role = message.and_then(|m| m.get("role")).and_then(Value::as_str);
    let mut text = payload
        .get("live_text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if text.is_empty() && role == Some("assistant") {
        if let Some(message) = message {
            if let Some(content) = message.get("content") {
                if let Some(s) = content.as_str() {
                    text = s.trim().to_string();
                } else if let Some(blocks) = content.as_array() {
                    text = blocks
                        .iter()
                        .filter_map(|b| b.as_object())
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .map(|b| loose_text(b.get("text")))
                        .collect::<String>()
                        .trim()
                        .to_string();
                }
            }
        }
    }
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let seq = coerce_seq(payload.get("seq"));
    let observed_at = payload_observed_at(event);
    if text.is_empty() || pi_tool_phase(&raw_type).is_some() {
        return native_tool_candidate(
            event,
            payload,
            raw,
            &raw_type,
            "omp_print",
            observation_id,
            thread_id,
            turn_id,
            seq,
            observed_at,
        );
    }
    let message_index = opt_payload_str(payload, "assistant_message_index");
    let turn_key = build_provisional_key(
        "omp_print",
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(turn_id.as_deref(), message_index.as_deref()).as_deref(),
    );
    let stop_reason = message
        .and_then(|m| m.get("stopReason"))
        .and_then(Value::as_str);
    let terminal = matches!(stop_reason, Some("stop" | "length")) || raw_type == "agent_end";
    let mut cand =
        LivePreviewCandidate::base(session_id, text, observed_at, "omp_print", observation_id);
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.provisional_complete = terminal;
    Some(cand)
}

fn cursor_tool_detail(call: &Map<String, Value>) -> (String, Option<&Map<String, Value>>) {
    for (key, value) in call {
        if let Some(stem) = key.strip_suffix("ToolCall") {
            let label = match stem {
                "shell" => "Shell".to_string(),
                "mcp" => "MCP".to_string(),
                "read" => "Read".to_string(),
                "write" => "Write".to_string(),
                "edit" => "Edit".to_string(),
                "grep" => "Grep".to_string(),
                "glob" => "Glob".to_string(),
                "delete" => "Delete".to_string(),
                "ls" | "listDir" => "List".to_string(),
                "task" => "Task".to_string(),
                "todoWrite" => "TodoWrite".to_string(),
                "semSearch" => "Search".to_string(),
                "webFetch" => "WebFetch".to_string(),
                other if !other.is_empty() => {
                    let mut chars = other.chars();
                    let first = chars.next().unwrap().to_ascii_uppercase();
                    format!("{first}{}", chars.as_str())
                }
                _ => "Tool".to_string(),
            };
            return (label, value.as_object());
        }
    }
    ("Tool".to_string(), None)
}

fn cursor_tool_output(
    success: Option<&Map<String, Value>>,
    rejected: Option<&Map<String, Value>>,
) -> String {
    if let Some(success) = success {
        for key in ["stdout", "interleavedOutput", "content", "output", "text"] {
            if let Some(s) = success.get(key).and_then(Value::as_str) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
        if !success.is_empty() {
            return serde_json::to_string(&Value::Object(success.clone())).unwrap_or_default();
        }
    }
    rejected
        .and_then(|r| r.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_default()
}

fn cursor_print_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    if opt_payload_str(payload, "preview_kind").as_deref() == Some(PREVIEW_KIND_THINKING) {
        return helm_preview_candidate(event, payload, observation_id, "cursor_print");
    }
    let raw = payload.get("event").and_then(Value::as_object)?;
    let session_id = event.session_id.as_deref()?;
    let raw_type = raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let seq = coerce_seq(payload.get("seq"));
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let observed_at = payload_observed_at(event);
    if raw_type == "assistant" {
        let (text, item_id) = if let Some(live) = payload.get("live_text").and_then(Value::as_str) {
            (live.trim().to_string(), opt_payload_str(payload, "item_id"))
        } else {
            let message = raw.get("message").and_then(Value::as_object);
            let text = message
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|b| b.as_object())
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                        .map(|b| loose_text(b.get("text")))
                        .collect::<String>()
                })
                .unwrap_or_default();
            (text, None)
        };
        if text.is_empty() {
            return None;
        }
        let turn_key = build_provisional_key(
            "cursor_print",
            session_id,
            thread_id.as_deref(),
            item_scoped_turn_id(turn_id.as_deref(), item_id.as_deref()).as_deref(),
        );
        let mut cand = LivePreviewCandidate::base(
            session_id,
            text,
            observed_at,
            "cursor_print",
            observation_id,
        );
        set_turn(&mut cand, thread_id, turn_key, seq);
        cand.provisional_complete = parse_bool_loose(payload.get("completed"));
        return Some(cand);
    }
    if raw_type != "tool_call" {
        return None;
    }
    let call_id = opt_payload_str(payload, "call_id").or_else(|| opt_payload_str(raw, "call_id"));
    let call = raw.get("tool_call").and_then(Value::as_object)?;
    let (tool_name, detail) = cursor_tool_detail(call);
    let detail = detail?;
    let args = detail.get("args").and_then(Value::as_object);
    let result = detail.get("result").and_then(Value::as_object);
    let success = result
        .and_then(|r| r.get("success"))
        .and_then(Value::as_object);
    let rejected = result
        .and_then(|r| r.get("rejected"))
        .and_then(Value::as_object);
    let command = args
        .and_then(|a| a.get("command"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let output = cursor_tool_output(success, rejected);
    let subtype = raw
        .get("subtype")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let turn_key = build_provisional_key(
        "cursor_print",
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(turn_id.as_deref(), call_id.as_deref()).as_deref(),
    );
    let description = detail
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let preview_text = if !output.trim().is_empty() {
        output.trim().to_string()
    } else if !command.is_empty() {
        command
    } else if !description.is_empty() {
        description.to_string()
    } else {
        tool_name.clone()
    };
    let mut cand = LivePreviewCandidate::base(
        session_id,
        preview_text,
        observed_at,
        "cursor_print",
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.provisional_complete = subtype == "completed";
    cand.tool_name = Some(tool_name);
    cand.tool_input_json = args.cloned().map(Value::Object);
    cand.tool_output_text = (!output.is_empty()).then_some(output);
    cand.tool_call_id = call_id;
    cand.tool_call_state = Some(if subtype == "completed" {
        "completed".to_string()
    } else {
        "running".to_string()
    });
    Some(cand)
}

fn opencode_run_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let raw = payload.get("event").and_then(Value::as_object)?;
    let session_id = event.session_id.as_deref()?;
    let part = raw.get("part").and_then(Value::as_object);
    let raw_type = raw.get("type").and_then(Value::as_str).unwrap_or("").trim();
    let seq = coerce_seq(payload.get("seq"));
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let observed_at = payload_observed_at(event);
    if raw_type == "text"
        && part.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("text")
    {
        let text = part
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            return None;
        }
        let turn_key = build_provisional_key(
            "opencode_run",
            session_id,
            thread_id.as_deref(),
            turn_id.as_deref(),
        );
        let mut cand = LivePreviewCandidate::base(
            session_id,
            text,
            observed_at,
            "opencode_run",
            observation_id,
        );
        set_turn(&mut cand, thread_id, turn_key, seq);
        return Some(cand);
    }
    if raw_type == "reasoning"
        && part.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("reasoning")
    {
        let text = part
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            return None;
        }
        let turn_key = build_provisional_key(
            "opencode_run",
            session_id,
            thread_id.as_deref(),
            item_scoped_turn_id(turn_id.as_deref(), Some("thinking")).as_deref(),
        );
        let mut cand = LivePreviewCandidate::base(
            session_id,
            take_chars_tail(&text, THINKING_MAX_CHARS),
            observed_at,
            "opencode_run",
            observation_id,
        );
        set_turn(&mut cand, thread_id, turn_key, seq);
        cand.kind = PREVIEW_KIND_THINKING.to_string();
        return Some(cand);
    }
    if raw_type != "tool_use"
        || part.and_then(|p| p.get("type")).and_then(Value::as_str) != Some("tool")
    {
        return None;
    }
    let part = part?;
    let state = part.get("state").and_then(Value::as_object);
    let tool_name = part
        .get("tool")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Tool")
        .to_string();
    let call_id = part.get("callID").and_then(|v| clean_opt_str(Some(v)));
    let status = state
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("pending");
    let tool_input = state
        .and_then(|s| s.get("input"))
        .filter(|v| v.is_object())
        .cloned();
    let metadata = state
        .and_then(|s| s.get("metadata"))
        .and_then(Value::as_object);
    let output = state
        .and_then(|s| s.get("output"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            metadata
                .and_then(|m| m.get("output"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let preview_text = if !output.trim().is_empty() {
        output.trim().to_string()
    } else if let Some(input) = &tool_input {
        serde_json::to_string(input).unwrap_or_default()
    } else {
        tool_name.clone()
    };
    let turn_key = build_provisional_key(
        "opencode_run",
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(turn_id.as_deref(), call_id.as_deref()).as_deref(),
    );
    let mut cand = LivePreviewCandidate::base(
        session_id,
        preview_text,
        observed_at,
        "opencode_run",
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.provisional_complete = matches!(status, "completed" | "error");
    cand.tool_name = Some(tool_name);
    cand.tool_input_json = tool_input;
    cand.tool_output_text = (!output.is_empty()).then_some(output);
    cand.tool_call_id = call_id;
    cand.tool_call_state = Some(if status == "error" {
        "failed".to_string()
    } else if status == "completed" {
        "completed".to_string()
    } else {
        "running".to_string()
    });
    Some(cand)
}

fn pi_print_preview_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    if let Some(labelled) =
        labelled_console_preview_candidate(event, payload, observation_id, "pi_print")
    {
        return Some(labelled);
    }
    let raw = payload.get("event").and_then(Value::as_object)?;
    let session_id = event.session_id.as_deref()?;
    let raw_type = raw
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let seq = coerce_seq(payload.get("seq"));
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let observed_at = payload_observed_at(event);
    if raw_type == "message_update" || raw_type == "message_end" {
        // Pi restates the person's prompt (and tool results) as messages too;
        // only the assistant's message is reply text, as for OMP.
        let role = raw
            .get("message")
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str);
        if role.is_some_and(|role| role != "assistant") {
            return None;
        }
        let item_id = opt_payload_str(payload, "item_id").or_else(|| {
            raw.get("message")
                .and_then(Value::as_object)
                .and_then(|m| m.get("id"))
                .and_then(|v| clean_opt_str(Some(v)))
                .or_else(|| {
                    native_value(raw, &["messageId", "message_id"])
                        .and_then(|v| clean_opt_str(Some(v)))
                })
        });
        let message_text = raw
            .get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| b.as_object())
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                    .map(|b| loose_text(b.get("text")))
                    .collect::<String>()
            })
            .unwrap_or_default();
        let text = payload
            .get("live_text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or(message_text)
            .trim()
            .to_string();
        if text.is_empty() {
            return None;
        }
        let turn_key = build_provisional_key(
            "pi_print",
            session_id,
            thread_id.as_deref(),
            item_scoped_turn_id(turn_id.as_deref(), item_id.as_deref()).as_deref(),
        );
        let mut cand =
            LivePreviewCandidate::base(session_id, text, observed_at, "pi_print", observation_id);
        set_turn(&mut cand, thread_id, turn_key, seq);
        cand.provisional_complete =
            raw_type == "message_end" || parse_bool_loose(payload.get("completed"));
        return Some(cand);
    }
    native_tool_candidate(
        event,
        payload,
        raw,
        &raw_type,
        "pi_print",
        observation_id,
        thread_id,
        turn_id,
        seq,
        observed_at,
    )
}

fn claude_print_live_text_candidate(
    event: &RuntimeEventInput,
    payload: &Map<String, Value>,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let session_id = event.session_id.as_deref()?;
    let text = payload
        .get("live_text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();
    let source = event.source.trim().to_ascii_lowercase();
    let thread_id = payload_thread_id(payload, event);
    let turn_key = build_provisional_key(
        &source,
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(
            opt_payload_str(payload, "turn_id").as_deref(),
            opt_payload_str(payload, "item_id").as_deref(),
        )
        .as_deref(),
    );
    let seq = coerce_seq(payload.get("seq"));
    let mut cand = LivePreviewCandidate::base(
        session_id,
        text,
        payload_observed_at(event),
        &source,
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.provisional_complete = parse_bool_loose(payload.get("completed"));
    Some(cand)
}

/// Pure extraction of a live preview candidate from a runtime event.
pub fn live_preview_candidate_from_runtime_event(
    event: &RuntimeEventInput,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
    let payload = &event.payload;
    let session_id = event.session_id.as_deref()?;
    let provider = event.provider.trim().to_ascii_lowercase();
    if !matches!(
        provider.as_str(),
        "antigravity" | "claude" | "codex" | "cursor" | "opencode" | "pi" | "omp"
    ) {
        return None;
    }
    let source = event.source.trim();
    let source_lc = source.to_ascii_lowercase();
    if !LIVE_PREVIEW_SOURCES.contains(&source_lc.as_str()) {
        return None;
    }
    if event.kind != "progress_signal" {
        return None;
    }
    let progress_kind = payload.get("progress_kind").and_then(Value::as_str);
    if provider == "cursor"
        && source_lc == "cursor_acp"
        && progress_kind == Some("cursor_acp_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "cursor_acp");
    }
    if provider == "cursor"
        && source_lc == "cursor_print"
        && progress_kind == Some("cursor_print_stream")
    {
        return cursor_print_preview_candidate(event, payload, observation_id);
    }
    if provider == "opencode"
        && source_lc == "opencode_run"
        && progress_kind == Some("opencode_run_stream")
    {
        return opencode_run_preview_candidate(event, payload, observation_id);
    }
    if provider == "pi" && source_lc == "pi_print" && progress_kind == Some("pi_print_stream") {
        return pi_print_preview_candidate(event, payload, observation_id);
    }
    if is_claude_print_live_text_event(event) {
        return claude_print_live_text_candidate(event, payload, observation_id);
    }
    if provider == "claude"
        && source_lc == "claude_print"
        && progress_kind == Some("claude_print_stream")
    {
        return claude_print_item_candidate(event, payload, observation_id);
    }
    if provider == "omp" && source_lc == "omp_print" && progress_kind == Some("omp_print_stream") {
        return omp_print_preview_candidate(event, payload, observation_id);
    }
    if provider == "opencode"
        && source_lc == "opencode_server_bridge"
        && progress_kind == Some("opencode_helm_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "opencode_server_bridge");
    }
    if provider == "omp"
        && source_lc == "omp_helm_channel"
        && progress_kind == Some("omp_helm_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "omp_helm_channel");
    }
    if provider == "claude"
        && source_lc == "claude_helm_channel"
        && progress_kind == Some("claude_helm_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "claude_helm_channel");
    }
    if provider == "pi" && source_lc == "pi_helm_channel" && progress_kind == Some("pi_helm_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "pi_helm_channel");
    }
    if provider == "antigravity"
        && source_lc == "antigravity_helm_db"
        && progress_kind == Some("antigravity_helm_stream")
    {
        return helm_preview_candidate(event, payload, observation_id, "antigravity_helm_db");
    }
    if provider == "codex"
        && source_lc == "codex_app_server"
        && progress_kind == Some("codex_app_server_jsonrpc")
    {
        return codex_reasoning_candidate(event, payload, observation_id);
    }
    if !matches!(
        progress_kind,
        Some("bridge_live_transcript_delta") | Some("console_live_tool_item")
    ) {
        return None;
    }
    let is_tool = progress_kind == Some("console_live_tool_item");
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let output = payload
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let preview_text = if is_tool {
        let trimmed = output.trim();
        if !trimmed.is_empty() {
            trimmed.to_string()
        } else {
            command.clone()
        }
    } else {
        payload
            .get("live_text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    if preview_text.is_empty() {
        return None;
    }
    let thread_id = payload_thread_id(payload, event);
    let turn_id = opt_payload_str(payload, "turn_id");
    let item_id = opt_payload_str(payload, "item_id");
    let turn_key = build_provisional_key(
        source,
        session_id,
        thread_id.as_deref(),
        item_scoped_turn_id(turn_id.as_deref(), item_id.as_deref()).as_deref(),
    );
    let seq = coerce_seq(payload.get("seq"));
    let tool_name = if is_tool {
        Some(opt_payload_str(payload, "tool_name").unwrap_or_else(|| "exec".to_string()))
    } else {
        None
    };
    let mut cand = LivePreviewCandidate::base(
        session_id,
        preview_text,
        payload_observed_at(event),
        source,
        observation_id,
    );
    set_turn(&mut cand, thread_id, turn_key, seq);
    cand.provisional_complete = parse_bool_loose(payload.get("turn_completed"))
        || parse_bool_loose(payload.get("completed"))
        || parse_bool_loose(payload.get("item_completed"));
    cand.tool_name = tool_name.clone();
    cand.tool_input_json = if is_tool {
        Some(console_live_tool_input(tool_name.as_deref(), &command))
    } else {
        None
    };
    cand.tool_output_text = if is_tool && !output.is_empty() {
        bounded_tail(Some(output.as_str()))
    } else {
        None
    };
    cand.tool_call_id = if is_tool { item_id } else { None };
    cand.tool_call_state = if is_tool {
        Some(tool_call_state(
            payload.get("status"),
            parse_bool_loose(payload.get("completed")),
        ))
    } else {
        None
    };
    Some(cand)
}

/// Longest serialized tool input a live preview keeps. The saved row carries the
/// whole input; the fact row a page opens on is cut at 8,192 characters.
const PREVIEW_INPUT_CHARS: usize = 8_000;

/// Shorten the longest strings until the input fits, so it stays valid JSON and
/// keeps its small fields (the description, the path) beside a large file body.
fn bounded_tool_input(input: Value) -> Value {
    fn shorten(value: &mut Value, max: usize) {
        match value {
            Value::String(text) => {
                if let Some((at, _)) = text.char_indices().nth(max) {
                    text.truncate(at);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| shorten(item, max)),
            Value::Object(map) => map.values_mut().for_each(|item| shorten(item, max)),
            _ => {}
        }
    }
    let mut bounded = input;
    for max in [4_000, 2_000, 1_000, 500, 160, 40] {
        if bounded.to_string().chars().count() <= PREVIEW_INPUT_CHARS {
            return bounded;
        }
        shorten(&mut bounded, max);
    }
    if bounded.to_string().chars().count() <= PREVIEW_INPUT_CHARS {
        bounded
    } else {
        Value::Null
    }
}

/// Give a wire preview the same call text its saved row will carry, so the agent's
/// own description leads from the first frame. Both preview builders end here.
pub fn with_call_text(mut preview: Value) -> Value {
    let text = call_text(
        preview["tool_name"].as_str(),
        Some(&preview["tool_input_json"]),
        None,
        &[],
    );
    preview["tool_intent"] = json!(text.tool_intent);
    preview["tool_intent_source"] = json!(text.tool_intent_source);
    preview["tool_target"] = json!(text.tool_target);
    preview
}

/// Build the wire `transcript_preview` shape from one candidate.
pub fn preview_payload_from_candidate(candidate: &LivePreviewCandidate) -> Value {
    with_call_text(json!({
        "event_id": candidate.seq.unwrap_or(0),
        "text": candidate.preview_text,
        "role": candidate.preview_role,
        "tool_name": candidate.tool_name,
        "tool_input_json": candidate.tool_input_json.clone().unwrap_or(Value::Null),
        "tool_output_text": candidate.tool_output_text,
        "tool_call_id": candidate.tool_call_id,
        "tool_call_state": candidate.tool_call_state,
        "kind": candidate.effective_kind(),
        "event_origin": EVENT_ORIGIN_LIVE_PROVISIONAL,
        "timestamp": format_iso_utc(candidate.preview_observed_at).replace("+00:00", "Z"),
        "is_provisional": true,
        "is_complete": candidate.provisional_complete,
        "content_cursor": candidate.provisional_cursor,
        "is_stale": false,
        "stale_reason": Value::Null,
    }))
}

/// Observe one runtime event for the live stream: update bounded live-item memory,
/// build the publication candidate and immediate SSE payload. Idempotent per sequence.
pub fn live_preview_publication_from_runtime_event(
    event: &RuntimeEventInput,
    observation_id: &str,
) -> Option<(LivePreviewCandidate, Value)> {
    let thinking_text = if event.session_id.is_some() {
        live_item_memory()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .thinking_text(event)
    } else {
        None
    };
    let mut candidate = live_preview_candidate_from_runtime_event(event, observation_id)?;
    if candidate.text_is_delta {
        if candidate.kind != PREVIEW_KIND_THINKING {
            return None;
        }
        let text = thinking_text?;
        candidate.preview_text = text;
    }
    candidate.tool_input_json = candidate.tool_input_json.map(bounded_tool_input);
    let payload = preview_payload_from_candidate(&candidate);
    Some((candidate, payload))
}

// Runtime metadata & delegation pure helpers
// ---------------------------------------------------------------------------

pub fn canonical_decimal_str(value: Option<&Value>) -> Option<String> {
    let v = value?;
    let numeric = match v {
        Value::Number(n) => n.as_f64()?,
        _ => return None,
    };
    if !numeric.is_finite() {
        return None;
    }
    let s = format!("{numeric:.6}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        Some("0".to_string())
    } else {
        Some(trimmed.to_string())
    }
}

pub fn sanitize_runtime_usage(raw: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    if let Some(raw_ctx) = raw.get("context").and_then(|v| v.as_object()) {
        let mut ctx = Map::new();
        if let Some(t) = raw_ctx
            .get("tokens")
            .and_then(|v| v.as_i64())
            .filter(|&n| n >= 0)
        {
            ctx.insert("tokens".to_string(), json!(t));
        }
        if let Some(w) = raw_ctx
            .get("window")
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
        {
            ctx.insert("window".to_string(), json!(w));
        }
        if let Some(c) = raw_ctx
            .get("compaction_threshold")
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
        {
            ctx.insert("compaction_threshold".to_string(), json!(c));
        }
        if let Some(a) = raw_ctx
            .get("auto_compact_window")
            .and_then(|v| v.as_i64())
            .filter(|&n| n > 0)
        {
            ctx.insert("auto_compact_window".to_string(), json!(a));
        }
        if let Some(pct) = canonical_decimal_str(raw_ctx.get("percent")) {
            ctx.insert("percent".to_string(), json!(pct));
        }
        if !ctx.is_empty() {
            out.insert("context".to_string(), Value::Object(ctx));
        }
    }
    if let Some(cost) = canonical_decimal_str(raw.get("cost_usd")) {
        out.insert("cost_usd".to_string(), json!(cost));
    }
    if let Some(st) = raw
        .get("started_at")
        .and_then(|v| v.as_i64())
        .filter(|&n| n >= 0)
    {
        out.insert("started_at".to_string(), json!(st));
    }
    if let Some(cd) = raw
        .get("cumulative_duration_ms")
        .and_then(|v| v.as_i64())
        .filter(|&n| n >= 0)
    {
        out.insert("cumulative_duration_ms".to_string(), json!(cd));
    }
    if let Some(raw_limits) = raw.get("rate_limits").and_then(|v| v.as_array()) {
        let mut limits = Vec::new();
        for item in raw_limits.iter().take(8) {
            let Some(m) = item.as_object() else {
                continue;
            };
            let kind: String = m
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .chars()
                .take(64)
                .collect();
            if kind.is_empty() {
                continue;
            }
            let mut entry = Map::new();
            entry.insert("kind".to_string(), json!(kind));
            if let Some(pu) = canonical_decimal_str(m.get("percent_used")) {
                entry.insert("percent_used".to_string(), json!(pu));
            }
            if let Some(resets) = m
                .get("resets_at")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let r: String = resets.chars().take(64).collect();
                entry.insert("resets_at".to_string(), json!(r));
            }
            limits.push(Value::Object(entry));
        }
        if !limits.is_empty() {
            out.insert("rate_limits".to_string(), Value::Array(limits));
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

pub fn sanitize_runtime_crons(raw_crons: &[Value]) -> Vec<Value> {
    let mut bounded = Vec::new();
    for cron in raw_crons.iter().take(32) {
        let Some(m) = cron.as_object() else {
            continue;
        };
        let cron_id: String = m
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(256)
            .collect();
        let schedule: String = m
            .get("schedule")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        if cron_id.is_empty() || schedule.is_empty() {
            continue;
        }
        let mut item = Map::new();
        item.insert("id".to_string(), json!(cron_id));
        item.insert("schedule".to_string(), json!(schedule));
        item.insert(
            "recurring".to_string(),
            json!(parse_bool_loose(m.get("recurring"))),
        );
        if let Some(prompt) = m
            .get("prompt")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let p: String = prompt.chars().take(256).collect();
            item.insert("prompt".to_string(), json!(p));
        }
        bounded.push(Value::Object(item));
    }
    bounded
}

pub fn sanitize_runtime_failure(
    raw: &Map<String, Value>,
    occurred_at: DateTime<Utc>,
) -> Option<Map<String, Value>> {
    let error: String = raw
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(2000)
        .collect();
    if error.is_empty() {
        return None;
    }
    let mut m = Map::new();
    m.insert("at".to_string(), json!(format_iso_utc(occurred_at)));
    m.insert("error".to_string(), json!(error));
    for (key, limit) in [
        ("details", 2000usize),
        ("error_type", 64usize),
        ("failure_class", 32usize),
        ("source", 32usize),
        ("provider", 32usize),
    ] {
        if let Some(val) = raw
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let s: String = val.chars().take(limit).collect();
            m.insert(key.to_string(), json!(s));
        }
    }
    for key in [
        "status_code",
        "error_id",
        "retry_attempt",
        "max_retries",
        "retry_in_ms",
    ] {
        if let Some(val) = raw
            .get(key)
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
        {
            m.insert(key.to_string(), json!(val));
        }
    }
    if let Some(terminal) = raw.get("terminal").and_then(Value::as_bool) {
        m.insert("terminal".to_string(), json!(terminal));
    }
    Some(m)
}

pub fn copy_delegation_item_metadata(
    target: &mut Map<String, Value>,
    source: &Map<String, Value>,
    fallback: Option<&Map<String, Value>>,
) {
    let pick_str = |k: &str, max_len: usize| -> Option<String> {
        let from = |m: &Map<String, Value>| {
            m.get(k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(max_len).collect::<String>())
        };
        from(source).or_else(|| fallback.and_then(from))
    };
    for (k, max_len) in [
        ("agent_type", 64usize),
        ("model", 128),
        ("parent_agent_id", 256),
        ("subagent_name", 128),
        ("agent_nickname", 128),
        ("team_name", 128),
    ] {
        if let Some(v) = pick_str(k, max_len) {
            target.insert(k.to_string(), json!(v));
        }
    }
    if let Some(b) = source
        .get("is_fork")
        .and_then(|v| v.as_bool())
        .or_else(|| fallback.and_then(|f| f.get("is_fork").and_then(|v| v.as_bool())))
    {
        target.insert("is_fork".to_string(), json!(b));
    }
    if let Some(d) = source
        .get("spawn_depth")
        .and_then(|v| v.as_i64())
        .filter(|&n| n >= 0)
        .or_else(|| {
            fallback.and_then(|f| {
                f.get("spawn_depth")
                    .and_then(|v| v.as_i64())
                    .filter(|&n| n >= 0)
            })
        })
    {
        target.insert("spawn_depth".to_string(), json!(d));
    }
}

pub fn delegation_active_summary(items: &[Map<String, Value>]) -> (i64, Map<String, Value>) {
    let mut kinds: BTreeMap<String, i64> = BTreeMap::new();
    let mut count: i64 = 0;
    for item in items {
        let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(status, "completed" | "failed" | "cancelled" | "aborted") {
            continue;
        }
        count += 1;
        if let Some(kind) = item
            .get("kind")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            *kinds.entry(kind.to_string()).or_insert(0) += 1;
        }
    }
    let mut km = Map::new();
    for (k, v) in kinds.into_iter().take(DELEGATION_KIND_LIMIT) {
        km.insert(k, json!(v));
    }
    (count, km)
}

pub fn terminal_delegation_record(
    item: &Map<String, Value>,
    status: &str,
    ended_at: DateTime<Utc>,
    fallback_description: Option<&str>,
) -> Map<String, Value> {
    let mut rec = Map::new();
    if let Some(id) = item.get("id").cloned() {
        rec.insert("id".to_string(), id);
    }
    if let Some(kind) = item.get("kind").cloned() {
        rec.insert("kind".to_string(), kind);
    }
    rec.insert("status".to_string(), json!(status));
    let desc = item
        .get("description")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or(fallback_description)
        .map(|s| s.chars().take(512).collect::<String>());
    rec.insert("description".to_string(), json!(desc));
    let first_obs = item
        .get("first_observed_at")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format_iso_utc(ended_at));
    rec.insert("first_observed_at".to_string(), json!(first_obs));
    rec.insert("ended_at".to_string(), json!(format_iso_utc(ended_at)));
    if item.get("internal").and_then(|v| v.as_bool()) == Some(true) {
        rec.insert("internal".to_string(), json!(true));
    }
    copy_delegation_item_metadata(&mut rec, item, None);
    for key in [
        "parent_tool_call_id",
        "native_child_id",
        "native_child_source_path",
        "registered_at",
        "started_at",
        "native_progress",
    ] {
        if let Some(v) = item.get(key) {
            rec.insert(key.to_string(), v.clone());
        }
    }
    rec
}

pub fn merge_recent_delegation_items(groups: &[&[Map<String, Value>]]) -> Option<Vec<Value>> {
    let mut by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for group in groups {
        for item in *group {
            let Some(id) = item
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if !by_id.contains_key(id) {
                order.push(id.to_string());
            }
            by_id.insert(id.to_string(), item.clone());
        }
    }
    if by_id.is_empty() {
        return None;
    }
    let start = order.len().saturating_sub(DELEGATION_COUNT_LIMIT);
    let mut out = Vec::new();
    for id in &order[start..] {
        if let Some(m) = by_id.remove(id) {
            out.push(Value::Object(m));
        }
    }
    Some(out)
}

pub fn normalize_delegation_item(
    raw: &Map<String, Value>,
    occurred_at: DateTime<Utc>,
    previous_items: &HashMap<String, Map<String, Value>>,
    allowed_kinds: Option<&HashSet<&str>>,
) -> Option<Map<String, Value>> {
    let task_id = raw.get("id").and_then(|v| v.as_str())?;
    let kind = raw.get("kind").and_then(|v| v.as_str())?;
    let task_status = raw.get("status").and_then(|v| v.as_str())?;
    if task_id.trim().is_empty()
        || task_id.len() > 256
        || kind.trim().is_empty()
        || kind.len() > 32
        || task_status.trim().is_empty()
        || task_status.len() > 32
    {
        return None;
    }
    if let Some(allowed) = allowed_kinds {
        if !allowed.contains(kind) {
            return None;
        }
    }
    let mut prev = previous_items.get(task_id).cloned().unwrap_or_default();
    let registered_at = raw.get("registered_at");
    if registered_at.is_some() && registered_at != prev.get("registered_at") {
        prev.clear();
    }
    let prev_live_at = prev
        .get("last_live_observed_at")
        .and_then(|v| v.as_str())
        .and_then(parse_iso_utc);
    let live_at = match prev_live_at {
        Some(p) if p > occurred_at => p,
        _ => occurred_at,
    };
    let mut item = Map::new();
    item.insert("id".to_string(), json!(task_id));
    item.insert("kind".to_string(), json!(kind));
    item.insert("status".to_string(), json!(task_status));
    let desc = raw
        .get("description")
        .and_then(|v| v.as_str())
        .map(|s| s.chars().take(512).collect::<String>());
    item.insert("description".to_string(), json!(desc));
    let first_obs = prev
        .get("first_observed_at")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format_iso_utc(occurred_at));
    item.insert("first_observed_at".to_string(), json!(first_obs));
    item.insert(
        "last_live_observed_at".to_string(),
        json!(format_iso_utc(live_at)),
    );
    let is_internal = raw.get("internal").and_then(|v| v.as_bool()) == Some(true)
        || (raw.get("internal").is_none()
            && prev.get("internal").and_then(|v| v.as_bool()) == Some(true));
    if is_internal {
        item.insert("internal".to_string(), json!(true));
    }
    copy_delegation_item_metadata(&mut item, raw, Some(&prev));
    if let Some(tci) = raw
        .get("parent_tool_call_id")
        .or_else(|| prev.get("parent_tool_call_id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && s.len() <= 256)
    {
        item.insert("parent_tool_call_id".to_string(), json!(tci));
    }
    if let Some(ncid) = raw
        .get("native_child_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && s.len() <= 256)
    {
        item.insert("native_child_id".to_string(), json!(ncid));
    }
    if let Some(ncsp) = raw
        .get("native_child_source_path")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty() && s.len() <= 2048)
    {
        item.insert("native_child_source_path".to_string(), json!(ncsp));
    }
    if let Some(reg) = raw.get("registered_at").and_then(|v| v.as_str()) {
        item.insert("registered_at".to_string(), json!(reg));
    }
    if let Some(started) = raw
        .get("started_at")
        .and_then(|v| v.as_str())
        .and_then(parse_iso_utc)
        .or_else(|| {
            prev.get("started_at")
                .and_then(|v| v.as_str())
                .and_then(parse_iso_utc)
        })
    {
        item.insert("started_at".to_string(), json!(format_iso_utc(started)));
    }
    if let Some(progress_val) = raw.get("native_progress").filter(|v| !v.is_null()) {
        let pm = progress_val.as_object()?;
        let validated = validate_delegation_progress(pm)?;
        item.insert("native_progress".to_string(), Value::Object(validated));
    } else if let Some(pp) = prev.get("native_progress").filter(|v| !v.is_null()) {
        item.insert("native_progress".to_string(), pp.clone());
    }
    Some(item)
}

/// Strictly validate `native_progress` matching Python `SessionDelegationProgress`
/// (`extra="forbid"`, valid ISO-8601 `observed_at`, non-negative integer counters,
/// string fields). Returns `None` on invalid input so bad progress never poisons
/// or renews an existing delegation registry.
pub fn validate_delegation_progress(raw: &Map<String, Value>) -> Option<Map<String, Value>> {
    const ALLOWED_KEYS: &[&str] = &[
        "observed_at",
        "status",
        "current_tool",
        "last_intent",
        "tool_count",
        "requests",
        "tokens",
        "context_tokens",
        "context_window",
        "duration_ms",
        "step_label",
    ];
    for key in raw.keys() {
        if !ALLOWED_KEYS.contains(&key.as_str()) {
            return None;
        }
    }
    let mut out = Map::new();
    if let Some(v) = raw.get("observed_at").filter(|v| !v.is_null()) {
        let s = v.as_str()?;
        let dt = parse_iso_utc(s)?;
        out.insert("observed_at".to_string(), json!(format_iso_utc(dt)));
    }
    for (k, max_len) in [
        ("status", 64usize),
        ("current_tool", 128usize),
        ("last_intent", 256usize),
    ] {
        if let Some(v) = raw.get(k).filter(|v| !v.is_null()) {
            let s = v.as_str()?;
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.insert(
                    k.to_string(),
                    json!(trimmed.chars().take(max_len).collect::<String>()),
                );
            }
        }
    }
    for k in [
        "tool_count",
        "requests",
        "tokens",
        "context_tokens",
        "context_window",
        "duration_ms",
    ] {
        if let Some(v) = raw.get(k).filter(|v| !v.is_null()) {
            if v.is_boolean() {
                return None;
            }
            let n = v.as_i64()?;
            if n < 0 {
                return None;
            }
            out.insert(k.to_string(), json!(n));
        }
    }
    Some(out)
}

pub fn sanitize_delegation_progress(raw: &Map<String, Value>) -> Map<String, Value> {
    validate_delegation_progress(raw).unwrap_or_default()
}

pub fn normalize_task_notification_terminal_status(raw: Option<&str>) -> Option<&'static str> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "succeeded" | "success" => Some("completed"),
        "failed" | "error" => Some("failed"),
        "cancelled" | "canceled" | "stopped" => Some("cancelled"),
        "aborted" | "killed" => Some("aborted"),
        _ => None,
    }
}

pub fn delegation_freshness_window(raw_ms: Option<i64>) -> Duration {
    let ms = match raw_ms {
        Some(n) if n > 0 && n <= DELEGATION_DEFAULT_FRESHNESS_MS => n,
        _ => DELEGATION_DEFAULT_FRESHNESS_MS,
    };
    Duration::milliseconds(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pi restates the person's prompt as a `message_end` with role `user`.
    /// That prompt is never reply text: a Console turn whose prompt arrived
    /// wrapped as `<automated ...>` once streamed it as the reply's first
    /// preview. Only the assistant's message is.
    #[test]
    fn a_pi_prompt_echo_is_not_reply_text() {
        let pi_event = |message: Value| RuntimeEventInput {
            runtime_key: "rk".into(),
            session_id: Some("s1".into()),
            thread_id: None,
            run_id: Some("r1".into()),
            provider: "pi".into(),
            device_id: None,
            source: "pi_print".into(),
            kind: "progress_signal".into(),
            phase: None,
            tool_name: None,
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: "d1".into(),
            payload: json!({
                "progress_kind": "pi_print_stream",
                "seq": 3,
                "event": {"type": "message_end", "message": message},
            })
            .as_object()
            .cloned()
            .unwrap(),
        };
        let prompt = "<automated source=\"x\">\nhello\n</automated>";
        let user = pi_event(json!({"role": "user", "content": [{"type": "text", "text": prompt}]}));
        assert!(live_preview_candidate_from_runtime_event(&user, "o1").is_none());
        let reply =
            json!({"role": "assistant", "content": [{"type": "text", "text": "the reply"}]});
        let cand = live_preview_candidate_from_runtime_event(&pi_event(reply), "o2")
            .expect("reply preview");
        assert_eq!(cand.preview_text, "the reply");
    }

    fn trigger(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("trigger object")
    }

    /// The shapes the engine sends (claude_print.rs `task_trigger` and
    /// `unknown_trigger`, `scheduled_trigger`). The Rust port read
    /// `description`/`status`, which no producer sends, and every Claude wake
    /// read "Background task_completed completed: task_completed".
    #[test]
    fn a_wake_reads_as_what_woke_it() {
        let cases = [
            (
                json!({"kind": "task_completed", "task_ids": ["b1"], "summary": "Run the checks"}),
                "Background task finished: Run the checks",
            ),
            (
                json!({"kind": "task_completed", "task_ids": ["b1", "b2"], "summary": ""}),
                "Background task finished: b1, b2",
            ),
            (
                json!({"kind": "subagent_result", "task_ids": [], "summary": "Review the diff"}),
                "Background agent finished: Review the diff",
            ),
            (
                json!({"kind": "monitor_event", "task_ids": ["m1"], "summary": "CI went green"}),
                "Monitor event: CI went green",
            ),
            (
                json!({"kind": "scheduled", "task_ids": [], "summary": "Check the deploy"}),
                "Scheduled wake-up: Check the deploy",
            ),
            (
                json!({"kind": "unknown", "task_ids": [], "summary": ""}),
                "Background work update",
            ),
            (json!({}), "Background work update"),
        ];
        for (input, expected) in cases {
            assert_eq!(wake_trigger_summary(&trigger(input)), expected);
        }
        let long = "x".repeat(600);
        let text =
            wake_trigger_summary(&trigger(json!({"kind": "task_completed", "summary": long})));
        assert_eq!(
            text.chars().count(),
            "Background task finished: ".len() + 512
        );
    }

    #[test]
    fn a_launch_failure_keeps_its_code_and_the_providers_words() {
        let detail =
            "OMP exited (exit status: 3) before it was ready: error: model x is not configured";
        assert_eq!(
            console_terminal_failure(
                Some("run_failed"),
                Some("provider_launch_failed"),
                Some(detail),
                Some("omp"),
            ),
            (
                Some("provider_launch_failed".to_string()),
                Some(detail.to_string())
            )
        );
        let (code, message) = console_terminal_failure(
            Some("run_failed"),
            Some("provider_launch_failed"),
            None,
            Some("omp"),
        );
        assert_eq!(code.as_deref(), Some("provider_launch_failed"));
        assert_eq!(
            message.as_deref(),
            Some("OMP could not start on the selected machine.")
        );
    }

    #[test]
    fn test_classify_provider_failure_order() {
        assert_eq!(
            classify_provider_failure(Some(
                "Your computer went to sleep mid-response (server_error)"
            )),
            "machine_slept"
        );
        assert_eq!(
            classify_provider_failure(Some("Error 429: insufficient_quota exceeded")),
            "quota"
        );
        assert_eq!(
            classify_provider_failure(Some("HTTP 429 too many requests")),
            "rate_limit"
        );
        assert_eq!(
            classify_provider_failure(Some("401 invalid_api_key")),
            "auth"
        );
        assert_eq!(
            classify_provider_failure(Some("503 service unavailable")),
            "server"
        );
        assert_eq!(
            classify_provider_failure(Some("connection reset by peer")),
            "network"
        );
        assert_eq!(
            classify_provider_failure(Some("exited before the turn ended")),
            "crash"
        );
        assert_eq!(classify_provider_failure(Some("mystery")), "other");
    }

    #[test]
    fn test_pause_request_key_and_uuid5() {
        let ev = RuntimeEventInput {
            runtime_key: "claude:sess-1".to_string(),
            session_id: Some("11111111-1111-1111-1111-111111111111".to_string()),
            thread_id: None,
            run_id: None,
            provider: "claude".to_string(),
            device_id: Some("dev-1".to_string()),
            source: "claude_hook".to_string(),
            kind: "pause_request".to_string(),
            phase: None,
            tool_name: Some("AskUserQuestion".to_string()),
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: "d1".to_string(),
            payload: json!({
                "provider_request_id": "req-42",
                "kind": "structured_question",
                "question": "Proceed?",
                "options": ["Yes", "No"]
            })
            .as_object()
            .unwrap()
            .clone(),
        };
        let key = pause_runtime_request_key(&ev);
        assert_eq!(key, "claude:claude:sess-1:req-42");
        let proj = build_pause_runtime_projection(&ev);
        assert_eq!(proj["id"].as_str().unwrap(), pause_interaction_id(&key));
        assert_eq!(proj["questions"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn thinking_preview_accumulates_from_sequence_zero() {
        let session_id = Uuid::new_v4().hyphenated().to_string();
        let event = RuntimeEventInput {
            runtime_key: format!("claude:{session_id}"),
            session_id: Some(session_id),
            thread_id: None,
            run_id: None,
            provider: "claude".to_string(),
            device_id: Some("dev-1".to_string()),
            source: "claude_print".to_string(),
            kind: "progress_signal".to_string(),
            phase: None,
            tool_name: None,
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: "thinking-0".to_string(),
            payload: json!({
                "progress_kind": "claude_print_stream",
                "seq": 0,
                "event": {
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_delta",
                        "delta": {"type": "thinking_delta", "thinking": "first thought"}
                    }
                }
            })
            .as_object()
            .unwrap()
            .clone(),
        };
        let (_, preview) = live_preview_publication_from_runtime_event(&event, "obs-0")
            .expect("first thinking delta must publish a preview");
        assert_eq!(preview["kind"], json!("thinking"));
        assert_eq!(preview["text"], json!("first thought"));
    }

    #[test]
    fn test_canonical_decimal_str() {
        assert_eq!(
            canonical_decimal_str(Some(&json!(0.0))).as_deref(),
            Some("0")
        );
        assert_eq!(
            canonical_decimal_str(Some(&json!(12.50000))).as_deref(),
            Some("12.5")
        );
        assert_eq!(
            canonical_decimal_str(Some(&json!(42))).as_deref(),
            Some("42")
        );
        assert_eq!(canonical_decimal_str(Some(&json!(true))), None);
    }

    #[test]
    fn cursor_print_accepts_dynamic_tool_call_and_thinking_previews() {
        let session_id = Uuid::new_v4().hyphenated().to_string();
        let make_ev = |source: &str, dedupe: &str, payload: Value| RuntimeEventInput {
            runtime_key: format!("cursor:{session_id}"),
            session_id: Some(session_id.clone()),
            thread_id: None,
            run_id: Some("run-1".to_string()),
            provider: "cursor".to_string(),
            device_id: Some("dev-1".to_string()),
            source: source.to_string(),
            kind: "progress_signal".to_string(),
            phase: None,
            tool_name: None,
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: dedupe.to_string(),
            payload: payload.as_object().unwrap().clone(),
        };

        let grep_ev = make_ev(
            "cursor_print",
            "d1",
            json!({
                "progress_kind": "cursor_print_stream",
                "seq": 1,
                "call_id": "call-grep",
                "event": {
                    "type": "tool_call",
                    "subtype": "started",
                    "call_id": "call-grep",
                    "tool_call": {
                        "grepToolCall": {
                            "args": { "pattern": "needle" }
                        }
                    }
                }
            }),
        );
        let (_, grep_preview) = live_preview_publication_from_runtime_event(&grep_ev, "obs-1")
            .expect("grepToolCall must publish a preview");
        assert_eq!(grep_preview["kind"], json!("tool"));
        assert_eq!(grep_preview["tool_name"], json!("Grep"));

        let think_ev = make_ev(
            "cursor_print",
            "d2",
            json!({
                "progress_kind": "cursor_print_stream",
                "seq": 2,
                "preview_kind": "thinking",
                "tool_call_id": "thinking:1",
                "live_text": "checking needle",
                "event": { "type": "thinking", "subtype": "delta", "text": "checking needle" }
            }),
        );
        let (_, think_preview) = live_preview_publication_from_runtime_event(&think_ev, "obs-2")
            .expect("cursor_print thinking preview must publish");
        assert_eq!(think_preview["kind"], json!("thinking"));
        assert_eq!(think_preview["text"], json!("checking needle"));

        let acp_ev = make_ev(
            "cursor_acp",
            "d3",
            json!({
                "progress_kind": "cursor_acp_stream",
                "seq": 3,
                "preview_kind": "tool",
                "tool_call_id": "c1",
                "tool_name": "Search",
                "tool_state": "running",
                "live_text": "grep needle",
                "tool_input": { "pattern": "needle" }
            }),
        );
        let (_, acp_preview) = live_preview_publication_from_runtime_event(&acp_ev, "obs-3")
            .expect("cursor_acp tool preview must publish");
        assert_eq!(acp_preview["kind"], json!("tool"));
        assert_eq!(acp_preview["tool_name"], json!("Search"));
    }

    #[test]
    fn a_live_call_leads_with_the_agents_own_description() {
        let frame = |tool_input: Value| {
            let event = RuntimeEventInput {
                runtime_key: "cursor:sess-1".to_string(),
                session_id: Some("sess-1".to_string()),
                thread_id: None,
                run_id: Some("run-1".to_string()),
                provider: "cursor".to_string(),
                device_id: Some("dev-1".to_string()),
                source: "cursor_acp".to_string(),
                kind: "progress_signal".to_string(),
                phase: None,
                tool_name: None,
                occurred_at: Utc::now(),
                freshness_ms: None,
                dedupe_key: "d1".to_string(),
                payload: json!({
                    "progress_kind": "cursor_acp_stream",
                    "seq": 1,
                    "preview_kind": "tool",
                    "tool_call_id": "c1",
                    "tool_name": "Bash",
                    "tool_state": "running",
                    "live_text": "cd /repo && make check",
                    "tool_input": tool_input,
                })
                .as_object()
                .unwrap()
                .clone(),
            };
            live_preview_publication_from_runtime_event(&event, "obs-1").unwrap()
        };

        let (_, described) =
            frame(json!({"command": "cd /repo && make check", "description": "Check the build"}));
        assert_eq!(described["tool_intent"], json!("Check the build"));
        assert_eq!(described["tool_intent_source"], json!("authored"));
        assert_eq!(described["tool_target"], json!("cd /repo && make check"));

        let (_, bare) = frame(json!({"command": "cd /repo && make check"}));
        assert_eq!(bare["tool_intent"], json!("make check"));
        assert_eq!(bare["tool_intent_source"], json!("derived"));

        // A huge command must not cost the row its description: what is stored parses.
        let (stored, huge) =
            frame(json!({"command": "\"é\n".repeat(20_000), "description": "Load the fixture"}));
        assert_eq!(huge["tool_intent"], json!("Load the fixture"));
        let kept = stored.tool_input_json.unwrap();
        assert!(kept.to_string().chars().count() <= PREVIEW_INPUT_CHARS);
        assert!(kept["command"].as_str().unwrap().len() > 500);
    }

    #[test]
    fn codex_console_item_completed_marks_preview_complete() {
        let ev = RuntimeEventInput {
            runtime_key: "codex:sess-1".to_string(),
            session_id: Some("sess-1".to_string()),
            thread_id: Some("thread-1".to_string()),
            run_id: Some("run-1".to_string()),
            provider: "codex".to_string(),
            device_id: Some("dev-1".to_string()),
            source: "codex_bridge_live".to_string(),
            kind: "progress_signal".to_string(),
            phase: None,
            tool_name: None,
            occurred_at: Utc::now(),
            freshness_ms: None,
            dedupe_key: "console:live:run-1:call_q1:1".to_string(),
            payload: json!({
                "progress_kind": "bridge_live_transcript_delta",
                "turn_id": "turn-1",
                "item_id": "call_q1",
                "seq": 1,
                "item_seq": 1,
                "delta": "",
                "live_text": "Use broader key?",
                "item_completed": true,
                "turn_completed": false
            })
            .as_object()
            .unwrap()
            .clone(),
        };
        let (cand, preview) = live_preview_publication_from_runtime_event(&ev, "obs-codex-1")
            .expect("codex item_completed reply must publish");
        assert!(cand.provisional_complete);
        assert_eq!(preview["is_complete"], json!(true));
        assert_eq!(preview["kind"], json!("reply"));
    }

    #[test]
    fn console_terminal_failure_preserves_delivery_unknown_code() {
        let (code, msg) = console_terminal_failure(
            Some("run_failed"),
            Some("delivery_unknown"),
            Some("engine restarted after submit"),
            Some("opencode"),
        );
        assert_eq!(code.as_deref(), Some("delivery_unknown"));
        assert_eq!(msg.as_deref(), Some("engine restarted after submit"));
    }
}
