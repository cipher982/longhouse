//! Pure functional domain rules for provider interactions (questions, approvals, plan approvals)
//! and run terminal exit status classification.
//!
//! Mirrors:
//! - `zerg.services.session_pause_requests`
//! - `zerg.services.session_runtime._exit_status_for_terminal`

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::time::{format_python_utc_iso, parse_sqlite_utc};

pub const PAUSE_KIND_STRUCTURED_QUESTION: &str = "structured_question";
pub const PAUSE_KIND_PERMISSION_PROMPT: &str = "permission_prompt";
pub const PAUSE_KIND_PLAN_APPROVAL: &str = "plan_approval";

pub const EXECUTION_OWNED_REPLY_TRANSPORTS: &[&str] =
    &["managed_push", "console_push", "terminal"];

pub const EXECUTION_TERMINAL_STATES: &[&str] = &[
    "session_ended",
    "process_gone",
    "run_completed",
    "run_failed",
    "run_cancelled",
    "user_closed",
];

pub const FAILED_RUN_END_REASONS: &[&str] = &[
    "failed",
    "run_failed",
    "machine_slept",
    "provider_auth_required",
    "provider_auth_missing",
    "provider_auth_invalid",
    "provider_auth_helper_failed",
    "provider_launch_failed",
    "turn_start_process_gone",
    "turn_start_ambiguous",
    "turn_start_outcome_unknown",
    "adapter_unavailable",
    "provider_quota_exceeded",
    "provider_rate_limited",
    "provider_model_unavailable",
    "provider_unavailable",
    "provider_unreachable",
    "provider_crashed",
    "provider_error",
];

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

/// Deterministic UUIDv5 for a pause request key.
pub fn pause_request_id(request_key: &str) -> String {
    let name = format!("longhouse-pause:{request_key}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

/// Mirrors `make_pause_request_key`.
pub fn make_pause_request_key(
    provider: Option<&str>,
    runtime_key: Option<&str>,
    provider_request_id: Option<&str>,
    fallback: Option<&str>,
) -> String {
    let p = clean_str(provider).unwrap_or("unknown");
    let rk = clean_str(runtime_key).unwrap_or("unknown");
    let suffix = clean_str(provider_request_id)
        .or_else(|| clean_str(fallback))
        .unwrap_or("unknown");
    format!("{p}:{rk}:{suffix}")
}

/// Mirrors `_execution_owned_interaction`.
pub fn is_execution_owned_interaction(kind: &str, reply_transport: Option<&str>) -> bool {
    kind == PAUSE_KIND_PERMISSION_PROMPT
        || reply_transport
            .map(|rt| EXECUTION_OWNED_REPLY_TRANSPORTS.contains(&rt))
            .unwrap_or(false)
}

/// Mirrors `state in EXECUTION_TERMINAL_STATES`.
pub fn is_execution_terminal_state(state: Option<&str>) -> bool {
    state
        .map(|s| EXECUTION_TERMINAL_STATES.contains(&s))
        .unwrap_or(false)
}

/// Mirrors `zerg.services.session_pause_requests._terminal_status`.
pub fn normalize_terminal_status(value: &str) -> &'static str {
    match value.trim() {
        "resolved" => "resolved",
        "rejected" => "rejected",
        "failed" => "failed",
        "expired" => "expired",
        _ => "resolved",
    }
}

pub fn clean_str(v: Option<&str>) -> Option<&str> {
    v.map(str::trim).filter(|s| !s.is_empty())
}

pub fn val_clean_str(v: Option<&Value>) -> Option<String> {
    let val = v?;
    match val {
        Value::Null => None,
        Value::String(s) => clean_str(Some(s)).map(str::to_string),
        other => {
            let s = other.to_string();
            clean_str(Some(&s)).map(str::to_string)
        }
    }
}

pub fn val_bool(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on"
        ),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

/// Mirrors `zerg.services.session_pause_requests._request_payload`.
pub fn extract_request_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    let explicit = payload
        .get("request_payload")
        .and_then(|v| v.as_object())
        .or_else(|| {
            payload
                .get("request_payload_json")
                .and_then(|v| v.as_object())
        });
    if let Some(exp) = explicit {
        if !exp.is_empty() {
            return exp.clone();
        }
    }
    if val_clean_str(payload.get("kind")).as_deref() == Some(PAUSE_KIND_PLAN_APPROVAL) {
        let plan = payload
            .get("plan")
            .or_else(|| payload.get("proposal"))
            .or_else(|| payload.get("summary"))
            .or_else(|| payload.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        let question = val_clean_str(payload.get("question"))
            .or_else(|| val_clean_str(payload.get("prompt")))
            .or_else(|| val_clean_str(Some(&plan)))
            .unwrap_or_else(|| "Approve this plan?".to_string());
        let mut out = Map::new();
        out.insert(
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
        out.insert("plan".to_string(), plan);
        out.insert(
            "steps".to_string(),
            payload.get("steps").cloned().unwrap_or(Value::Null),
        );
        return out;
    }
    let mut out = Map::new();
    for key in QUESTION_PAYLOAD_KEYS {
        if let Some(v) = payload.get(*key) {
            out.insert((*key).to_string(), v.clone());
        }
    }
    out
}

/// Mirrors `zerg.services.session_pause_requests._normalize_questions`.
pub fn normalize_questions(payload: &Map<String, Value>) -> Vec<Value> {
    let single_holder;
    let raw_questions: &[Value] = if let Some(arr) = payload.get("questions").and_then(|v| v.as_array()) {
        arr.as_slice()
    } else if payload.get("questions").map_or(true, Value::is_null)
        && (payload.contains_key("question")
            || payload.contains_key("prompt")
            || payload.contains_key("options"))
    {
        single_holder = [Value::Object(payload.clone())];
        &single_holder
    } else {
        return Vec::new();
    };

    let mut questions = Vec::new();
    for (idx, item) in raw_questions.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let question_id = val_clean_str(obj.get("id"))
            .or_else(|| val_clean_str(obj.get("name")))
            .or_else(|| val_clean_str(obj.get("key")))
            .unwrap_or_else(|| format!("question_{}", idx + 1));

        let mut options = Vec::new();
        let raw_opts = obj
            .get("options")
            .and_then(|v| v.as_array())
            .or_else(|| obj.get("choices").and_then(|v| v.as_array()));
        if let Some(opt_arr) = raw_opts {
            for opt in opt_arr {
                let (label, description, value) = if let Some(oobj) = opt.as_object() {
                    let lbl = val_clean_str(oobj.get("label"))
                        .or_else(|| val_clean_str(oobj.get("value")))
                        .or_else(|| val_clean_str(oobj.get("text")));
                    let desc = val_clean_str(oobj.get("description"))
                        .or_else(|| val_clean_str(oobj.get("detail")));
                    let val = val_clean_str(oobj.get("value")).or_else(|| lbl.clone());
                    (lbl, desc, val)
                } else {
                    let lbl = val_clean_str(Some(opt));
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
        let header = val_clean_str(obj.get("header")).or_else(|| val_clean_str(obj.get("title")));
        let question_text = val_clean_str(obj.get("question"))
            .or_else(|| val_clean_str(obj.get("prompt")))
            .or_else(|| val_clean_str(obj.get("label")))
            .unwrap_or_else(|| "Answer required".to_string());
        let multi_select = if obj.contains_key("multi_select") {
            val_bool(obj.get("multi_select"))
        } else {
            val_bool(obj.get("multiSelect"))
        };
        questions.push(json!({
            "id": question_id,
            "header": header,
            "question": question_text,
            "multi_select": multi_select,
            "options": options,
        }));
    }
    questions
}

/// Mirrors `zerg.services.session_pause_requests.build_pause_runtime_projection`.
pub fn build_pause_runtime_projection(
    session_id: &str,
    runtime_key: &str,
    run_id: Option<&str>,
    provider: &str,
    tool_name: Option<&str>,
    occurred_at: DateTime<Utc>,
    request_key: &str,
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    let req_payload = extract_request_payload(payload);
    let expires_iso = payload
        .get("expires_at")
        .and_then(|v| v.as_str())
        .and_then(parse_sqlite_utc)
        .map(format_python_utc_iso);
    let occ_iso = format_python_utc_iso(occurred_at);
    let kind = val_clean_str(payload.get("kind"))
        .unwrap_or_else(|| PAUSE_KIND_STRUCTURED_QUESTION.to_string());
    let effective_tool = val_clean_str(payload.get("tool_name"))
        .or_else(|| clean_str(tool_name).map(str::to_string));

    let mut out = Map::new();
    out.insert("id".to_string(), json!(pause_request_id(request_key)));
    out.insert("request_key".to_string(), json!(request_key));
    out.insert("session_id".to_string(), json!(session_id));
    out.insert(
        "runtime_key".to_string(),
        json!(clean_str(Some(runtime_key)).unwrap_or("")),
    );
    out.insert("run_id".to_string(), json!(run_id));
    out.insert("kind".to_string(), json!(kind));
    out.insert("status".to_string(), json!("pending"));
    out.insert(
        "provider".to_string(),
        json!(clean_str(Some(provider)).unwrap_or("unknown")),
    );
    out.insert(
        "can_respond".to_string(),
        json!(val_bool(payload.get("can_respond"))),
    );
    out.insert(
        "title".to_string(),
        json!(val_clean_str(payload.get("title"))),
    );
    out.insert(
        "summary".to_string(),
        json!(val_clean_str(payload.get("summary"))),
    );
    out.insert("tool_name".to_string(), json!(effective_tool));
    out.insert(
        "questions".to_string(),
        Value::Array(normalize_questions(&req_payload)),
    );
    out.insert("occurred_at".to_string(), json!(occ_iso));
    out.insert("last_seen_at".to_string(), json!(occ_iso));
    out.insert("resolved_at".to_string(), Value::Null);
    out.insert("expires_at".to_string(), json!(expires_iso));
    out
}

/// Mirrors `zerg.services.session_runtime._exit_status_for_terminal`.
pub fn exit_status_for_terminal(terminal_state: &str, payload: &Map<String, Value>) -> String {
    if let Some(explicit) = val_clean_str(payload.get("exit_status")) {
        return explicit.chars().take(64).collect();
    }
    if terminal_state == "run_failed" {
        if let Some(reason) = val_clean_str(payload.get("terminal_reason")) {
            if FAILED_RUN_END_REASONS.contains(&reason.as_str())
                && reason != "run_failed"
                && reason != "failed"
            {
                return reason;
            }
        }
        return "run_failed".to_string();
    }
    if let Some(code) = payload.get("exit_code").and_then(|v| match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }) {
        return format!("exit_{code}").chars().take(64).collect();
    }
    terminal_state.chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_request_id_and_questions_work() {
        let id = pause_request_id("claude:rk-1:req-1");
        assert_eq!(id.len(), 36);
        let payload: Map<String, Value> = serde_json::from_value(json!({
            "question": "Proceed?",
            "options": [{"label": "Yes", "value": "yes"}, "No"]
        }))
        .unwrap();
        let qs = normalize_questions(&payload);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0]["id"], "question_1");
        assert_eq!(qs[0]["options"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn execution_owned_and_terminal_rules_match_python() {
        assert!(is_execution_owned_interaction("permission_prompt", None));
        assert!(is_execution_owned_interaction(
            "structured_question",
            Some("managed_push")
        ));
        assert!(!is_execution_owned_interaction(
            "structured_question",
            None
        ));
        assert!(is_execution_terminal_state(Some("process_gone")));
        assert!(!is_execution_terminal_state(Some("finished")));
    }
}
