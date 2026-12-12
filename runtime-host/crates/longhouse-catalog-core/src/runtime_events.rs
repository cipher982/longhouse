//! Pure domain logic for `session.runtime.apply.v2` (runtime event reduction,
//! live previews, pause/interaction projections, Console failure classification,
//! delegation sanitization, and runtime metadata sanitization).
//!
//! Zero SQLite, zero Tokio, zero I/O (`#![forbid(unsafe_code)]` at crate root).

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use uuid::Uuid;

use crate::time::{format_python_utc_iso as format_iso_utc, parse_sqlite_utc as parse_iso_utc};

pub const CATALOG_RUNTIME_APPLY_LIMIT: usize = 1024;
pub const MANAGED_SESSION_LEASE_SOURCE: &str = "engine_attached_lease";
pub const MANAGED_CODEX_FRESHNESS_MS: i64 = 15 * 60 * 1000;
pub const DELEGATION_DEFAULT_FRESHNESS_MS: i64 = 30 * 60 * 1000;
pub const DELEGATION_TERMINAL_CLOCK_SKEW_SECS: i64 = 60;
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

pub fn failure_code(cls: &str) -> &'static str {
    match cls {
        "machine_slept" => "machine_slept",
        "auth" => "provider_auth_invalid",
        "quota" => "provider_quota_exceeded",
        "rate_limit" => "provider_rate_limited",
        "model" => "provider_model_unavailable",
        "server" => "provider_unavailable",
        "network" => "provider_unreachable",
        "crash" => "provider_crashed",
        _ => "provider_error",
    }
}

pub fn failure_class_of_code(code: Option<&str>) -> Option<&'static str> {
    match code.unwrap_or("") {
        "machine_slept" => Some("machine_slept"),
        "provider_auth_invalid"
        | "provider_auth_required"
        | "provider_auth_missing"
        | "provider_auth_helper_failed" => Some("auth"),
        "provider_quota_exceeded" => Some("quota"),
        "provider_rate_limited" => Some("rate_limit"),
        "provider_model_unavailable" => Some("model"),
        "provider_unavailable" => Some("server"),
        "provider_unreachable" => Some("network"),
        "provider_crashed" => Some("crash"),
        "provider_error" => Some("other"),
        _ => None,
    }
}

fn contains_word(haystack: &str, word: &str) -> bool {
    let bytes = haystack.as_bytes();
    let wbytes = word.as_bytes();
    if wbytes.is_empty() || wbytes.len() > bytes.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i + wbytes.len() <= bytes.len() {
        if &bytes[i..i + wbytes.len()] == wbytes {
            let left_ok = i == 0 || !is_word(bytes[i - 1]);
            let right_ok = i + wbytes.len() == bytes.len() || !is_word(bytes[i + wbytes.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn contains_5xx_word(haystack: &str) -> bool {
    let bytes = haystack.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    if bytes.len() < 3 {
        return false;
    }
    for i in 0..=bytes.len() - 3 {
        if bytes[i] == b'5' && bytes[i + 1].is_ascii_digit() && bytes[i + 2].is_ascii_digit() {
            let left_ok = i == 0 || !is_word(bytes[i - 1]);
            let right_ok = i + 3 == bytes.len() || !is_word(bytes[i + 3]);
            if left_ok && right_ok {
                return true;
            }
        }
    }
    false
}

/// Mirrors `zerg.services.provider_failure.classify_provider_failure`.
pub fn classify_provider_failure(text: Option<&str>) -> &'static str {
    let raw = text.unwrap_or("");
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let h = collapsed.to_ascii_lowercase();

    // 1. machine_slept
    if h.contains("went to sleep")
        || h.contains("sleep mid-response")
        || ["computer", "machine", "laptop", "system"]
            .iter()
            .any(|noun| {
                ["asleep", "sleeping", "suspended"].iter().any(|st| {
                    h.contains(&format!("{noun} {st}"))
                        || h.contains(&format!("{noun} was {st}"))
                        || h.contains(&format!("{noun} is {st}"))
                })
            })
        || ["system", "machine", "laptop"].iter().any(|noun| {
            contains_word(&h, &format!("{noun} sleep"))
                || contains_word(&h, &format!("{noun} went to sleep"))
        })
    {
        return "machine_slept";
    }

    // 2. quota
    if h.contains("insufficient_quota")
        || h.contains("insufficient quota")
        || h.contains("exceeded your current quota")
        || h.contains("credit balance")
        || h.contains("out of credits")
        || h.contains("billing")
        || h.contains("usage_limit")
        || h.contains("usage limit")
        || h.contains("quota_exceeded")
        || h.contains("quota exceeded")
        || (h.contains("resource_exhausted") && h.contains("quota"))
        || (h.contains("resource exhausted") && h.contains("quota"))
        || h.contains("payment required")
        || contains_word(&h, "402")
        || h.contains("hit your limit")
        || h.contains("hit your usage limit")
        || h.contains("session limit")
        || h.contains("weekly limit")
        || h.contains("daily limit")
        || h.contains("monthly limit")
        || h.contains("-hour limit")
        || h.contains("upgrade to plus")
        || h.contains("upgrade to pro")
        || h.contains("upgrade to max")
        || h.contains("upgrade to team")
        || h.contains("billing_error")
        || h.contains("account_on_hold")
        || h.contains("account is on hold")
    {
        return "quota";
    }

    // 3. auth
    if h.contains("invalid_api_key")
        || h.contains("invalid api key")
        || h.contains("incorrect api key")
        || h.contains("api key not valid")
        || h.contains("api_key_invalid")
        || h.contains("authentication")
        || h.contains("unauthorized")
        || h.contains("unauthorised")
        || h.contains("not logged in")
        || h.contains("please run /login")
        || h.contains("login again")
        || h.contains("log in again")
        || h.contains("permission_denied")
        || h.contains("permission denied")
        || contains_word(&h, "401")
        || contains_word(&h, "403")
        || h.contains("token expired")
        || h.contains("token has expired")
        || h.contains("refresh_token")
        || h.contains("refresh token")
        || h.contains("invalid_grant")
        || h.contains("invalid grant")
        || h.contains("sign in again")
        || h.contains("signin again")
        || h.contains("signed in again")
        || h.contains("signed out")
        || h.contains("logged out")
        || h.contains("re-authenticate")
        || h.contains("reauthenticate")
        || h.contains("session expired")
        || h.contains("authentication_failed")
        || h.contains("oauth_org_not_allowed")
        || h.contains("cloud_credential_error")
    {
        return "auth";
    }

    // 4. rate_limit
    if h.contains("rate_limit")
        || h.contains("rate limit")
        || h.contains("too many requests")
        || contains_word(&h, "429")
        || h.contains("resource_exhausted")
        || h.contains("resource exhausted")
    {
        return "rate_limit";
    }

    // 5. model
    if h.contains("model_not_found")
        || h.contains("model not found")
        || h.contains("unknown model")
        || h.contains("no such model")
        || h.contains("invalid model")
        || h.contains("not_found_error")
        || contains_word(&h, "404")
        || h.find("model ").is_some_and(|idx| {
            let window = &h[idx + 6..(idx + 120).min(h.len())];
            window.contains("does not exist")
                || window.contains("not found")
                || window.contains("not available")
                || window.contains("unavailable")
        })
    {
        return "model";
    }

    // 6. server
    if h.contains("overloaded")
        || h.contains("server_error")
        || h.contains("server error")
        || h.contains("internal error")
        || h.contains("internal server error")
        || h.contains("service unavailable")
        || h.contains("bad gateway")
        || h.contains("gateway timeout")
        || contains_5xx_word(&h)
        || h.contains("unavailable")
    {
        return "server";
    }

    // 7. network
    if h.contains("connection refused")
        || h.contains("connection reset")
        || h.contains("connection closed")
        || h.contains("connection dropped")
        || h.contains("connection error")
        || h.contains("connection failed")
        || h.contains("network")
        || h.contains("timeout")
        || h.contains("timed out")
        || h.contains("time out")
        || h.contains("dns")
        || h.contains("could not resolve")
        || h.contains("stream disconnected")
        || h.contains("socket")
        || h.contains("econn")
        || h.contains("unreachable")
        || h.contains("eof")
    {
        return "network";
    }

    // 8. crash
    if h.contains("panic")
        || h.contains("segmentation fault")
        || h.contains("sigsegv")
        || h.contains("sigkill")
        || h.contains("killed")
        || h.contains("core dumped")
        || h.contains("exited unexpectedly")
        || h.contains("crash")
        || h.contains("exited unsuccessfully")
        || h.contains("exited before the turn ended")
        || h.contains("exited during the turn")
    {
        return "crash";
    }

    "other"
}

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

pub fn wake_trigger_summary(trigger: &Map<String, Value>) -> String {
    let kind = trigger
        .get("kind")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("background");
    let description = trigger
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let status = trigger
        .get("status")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("completed");
    let label = if !description.is_empty() {
        description.chars().take(200).collect::<String>()
    } else if !kind.is_empty() {
        kind.to_string()
    } else {
        "background work".to_string()
    };
    format!("Background {kind} {status}: {label}")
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

/// Pure extraction of a live preview candidate from a runtime event.
/// Handles the primary live preview lanes (bridge_live_transcript_delta,
/// console_live_tool_item, claude_print live_text, helm channel streams).
pub fn live_preview_candidate_from_runtime_event(
    event: &RuntimeEventInput,
    observation_id: &str,
) -> Option<LivePreviewCandidate> {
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
    if !matches!(
        source_lc.as_str(),
        "codex_bridge_live"
            | "codex_console_live"
            | "antigravity_acp"
            | "antigravity_print"
            | "claude_print"
            | "cursor_print"
            | "opencode_run"
            | "opencode_server_bridge"
            | "pi_print"
            | "omp_print"
            | "omp_helm_channel"
            | "pi_helm_channel"
            | "antigravity_helm_db"
            | "claude_helm_channel"
            | "codex_app_server"
    ) {
        return None;
    }
    if event.kind != "progress_signal" {
        return None;
    }
    let progress_kind = event.payload.get("progress_kind").and_then(|v| v.as_str());

    // Claude print live_text
    if is_claude_print_live_text_event(event) {
        let text = event
            .payload
            .get("live_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let thread_id =
            clean_opt_str(event.payload.get("thread_id")).or_else(|| event.thread_id.clone());
        let turn_id = item_scoped_turn_id(
            clean_opt_str(event.payload.get("turn_id")).as_deref(),
            clean_opt_str(event.payload.get("item_id")).as_deref(),
        );
        let turn_key = build_provisional_key(
            &source_lc,
            session_id,
            thread_id.as_deref(),
            turn_id.as_deref(),
        );
        let seq = coerce_seq(event.payload.get("seq"));
        return Some(LivePreviewCandidate {
            session_id: session_id.to_string(),
            thread_id,
            provisional_cursor: build_provisional_cursor(&turn_key, seq),
            turn_key,
            seq,
            preview_text: text.to_string(),
            provisional_complete: parse_bool_loose(event.payload.get("completed")),
            preview_observed_at: event.occurred_at,
            source: source_lc,
            last_observation_id: observation_id.to_string(),
            preview_role: "assistant".to_string(),
            tool_name: None,
            tool_input_json: None,
            tool_output_text: None,
            tool_call_id: None,
            tool_call_state: None,
            kind: "reply".to_string(),
        });
    }

    // Helm channel streams (omp/claude/pi/antigravity/opencode)
    if matches!(
        progress_kind,
        Some("omp_helm_stream")
            | Some("claude_helm_stream")
            | Some("pi_helm_stream")
            | Some("antigravity_helm_stream")
            | Some("opencode_helm_stream")
    ) {
        let text = event
            .payload
            .get("live_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let thread_id =
            clean_opt_str(event.payload.get("thread_id")).or_else(|| event.thread_id.clone());
        let turn_id = item_scoped_turn_id(
            clean_opt_str(event.payload.get("turn_id")).as_deref(),
            clean_opt_str(event.payload.get("item_id")).as_deref(),
        );
        let turn_key = build_provisional_key(
            &source_lc,
            session_id,
            thread_id.as_deref(),
            turn_id.as_deref(),
        );
        let seq = coerce_seq(event.payload.get("seq"));
        return Some(LivePreviewCandidate {
            session_id: session_id.to_string(),
            thread_id,
            provisional_cursor: build_provisional_cursor(&turn_key, seq),
            turn_key,
            seq,
            preview_text: text.to_string(),
            provisional_complete: parse_bool_loose(event.payload.get("completed")),
            preview_observed_at: event.occurred_at,
            source: source_lc,
            last_observation_id: observation_id.to_string(),
            preview_role: "assistant".to_string(),
            tool_name: clean_opt_str(event.payload.get("tool_name")),
            tool_input_json: event.payload.get("tool_input").cloned(),
            tool_output_text: bounded_tail(event.payload.get("output").and_then(|v| v.as_str())),
            tool_call_id: clean_opt_str(event.payload.get("tool_call_id")),
            tool_call_state: clean_opt_str(event.payload.get("tool_call_state")),
            kind: clean_opt_str(event.payload.get("kind")).unwrap_or_else(|| "reply".to_string()),
        });
    }

    if !matches!(
        progress_kind,
        Some("bridge_live_transcript_delta") | Some("console_live_tool_item")
    ) {
        return None;
    }

    let is_tool = progress_kind == Some("console_live_tool_item");
    let command = event
        .payload
        .get("command")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let output = event
        .payload
        .get("output")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let preview_text = if is_tool {
        let trimmed_out = output.trim();
        if !trimmed_out.is_empty() {
            trimmed_out.to_string()
        } else {
            command.to_string()
        }
    } else {
        event
            .payload
            .get("live_text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };
    if preview_text.is_empty() {
        return None;
    }
    let thread_id =
        clean_opt_str(event.payload.get("thread_id")).or_else(|| event.thread_id.clone());
    let turn_id_raw = clean_opt_str(event.payload.get("turn_id"));
    let item_id_raw = clean_opt_str(event.payload.get("item_id"));
    let scoped = item_scoped_turn_id(turn_id_raw.as_deref(), item_id_raw.as_deref());
    let turn_key =
        build_provisional_key(source, session_id, thread_id.as_deref(), scoped.as_deref());
    let seq = coerce_seq(event.payload.get("seq"));
    let tool_name = if is_tool {
        Some(clean_opt_str(event.payload.get("tool_name")).unwrap_or_else(|| "exec".to_string()))
    } else {
        None
    };
    let tool_input_json = if is_tool {
        if is_shell_command_tool(tool_name.as_deref()) {
            Some(json!({ "command": command }))
        } else {
            Some(json!({ "summary": command }))
        }
    } else {
        None
    };
    let completed = parse_bool_loose(event.payload.get("turn_completed"))
        || parse_bool_loose(event.payload.get("completed"));
    Some(LivePreviewCandidate {
        session_id: session_id.to_string(),
        thread_id,
        provisional_cursor: build_provisional_cursor(&turn_key, seq),
        turn_key,
        seq,
        preview_text,
        provisional_complete: completed,
        preview_observed_at: event.occurred_at,
        source: source.to_string(),
        last_observation_id: observation_id.to_string(),
        preview_role: "assistant".to_string(),
        tool_name,
        tool_input_json,
        tool_output_text: if is_tool && !output.is_empty() {
            bounded_tail(Some(output))
        } else {
            None
        },
        tool_call_id: if is_tool { item_id_raw } else { None },
        tool_call_state: if is_tool {
            Some(tool_call_state(
                event.payload.get("status"),
                parse_bool_loose(event.payload.get("completed")),
            ))
        } else {
            None
        },
        kind: "reply".to_string(),
    })
}

// ---------------------------------------------------------------------------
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
    for (key, limit) in [("details", 2000usize), ("error_type", 64usize)] {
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
}
