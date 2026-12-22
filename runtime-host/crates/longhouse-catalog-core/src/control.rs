//! Pure domain logic for managed control command identity, send-reply outcomes,
//! canonical control-grant authorization, and bounded pause interaction projections.

use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub const MANAGED_CONTROL_COMMAND_PREFIX: &str = "managed-control:";
pub const MANAGED_CONTROL_COMMAND_ID_MAX_CHARS: usize = 96;
pub const SEND_TEXT_COMMAND: &str = "session.send_text";
pub const STEER_TEXT_COMMAND: &str = "session.steer_text";
pub const CONSOLE_STEER_SEPARATOR: &str = ":steer:";
pub const MACHINE_OPERATION_TIMEOUT_GRACE_SECS: i64 = 30;
pub const LATE_REPLY_RECEIPT_WINDOW_SECS: i64 = 24 * 3600;

pub const CANONICAL_AUTH_PROVIDERS: &[&str] = &[
    "antigravity",
    "claude",
    "codex",
    "cursor",
    "omp",
    "opencode",
    "pi",
];

pub fn is_canonical_auth_provider(provider: &str) -> bool {
    let norm = provider.trim().to_ascii_lowercase();
    CANONICAL_AUTH_PROVIDERS.contains(&norm.as_str())
}

pub fn canonical_operation_for_capability(capability: &str) -> Option<&'static str> {
    match capability {
        "send" => Some("send_input"),
        "interrupt" => Some("interrupt"),
        "terminate" => Some("terminate"),
        _ => None,
    }
}

pub fn is_receipt_recorded_command(command_type: &str) -> bool {
    matches!(command_type, SEND_TEXT_COMMAND | STEER_TEXT_COMMAND)
}

pub fn is_terminal_operation_status(status: &str) -> bool {
    matches!(status, "failed" | "succeeded" | "timed_out")
}

/// Mirrors `zerg.services.send_command_identity.managed_control_command_id`.
pub fn managed_control_command_id(session_id: &str, command_type: &str, seed: &str) -> String {
    let full = format!("{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{seed}");
    if full.chars().count() <= MANAGED_CONTROL_COMMAND_ID_MAX_CHARS {
        return full;
    }
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    format!(
        "{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{}",
        &digest[..20]
    )
}

/// Mirrors `zerg.services.send_command_identity.parse_managed_control_command_id`.
pub fn parse_managed_control_command_id(command_id: &str) -> Option<(&str, &str)> {
    let rest = command_id.strip_prefix(MANAGED_CONTROL_COMMAND_PREFIX)?;
    let (session_id, after_sid) = rest.split_once(':')?;
    let (command_type, seed) = after_sid.split_once(':')?;
    if session_id.is_empty() || command_type.is_empty() || seed.is_empty() {
        return None;
    }
    Some((session_id, command_type))
}

/// Mirrors `zerg.services.send_command_identity.drain_attempt_request_id`.
///
/// A requeued receipt's next attempt needs its own command id: a refused attempt
/// is a finished command to the engine and catalogd, so replaying the same id
/// would be answered `operation_finished` and drop the message. Only definite
/// non-deliveries are requeued, so a new id cannot inject the text twice.
pub fn drain_attempt_request_id(receipt_id: &str, error_json: Option<&str>) -> String {
    let parsed = error_json
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    if let Some(Value::Object(map)) = parsed {
        if map.get("reason").and_then(|v| v.as_str()) == Some("transient") {
            if let Some(attempts) = map.get("attempts").and_then(|v| v.as_i64()) {
                if attempts > 0 {
                    return format!("{receipt_id}:retry-{attempts}");
                }
            }
        }
    }
    receipt_id.to_string()
}

/// Mirrors `zerg.services.send_command_identity.receipt_command_seeds`.
pub fn receipt_command_seeds(
    receipt_id: &str,
    delivery_request_id: Option<&str>,
    error_json: Option<&str>,
    delivery_attempts: Option<i64>,
) -> BTreeSet<String> {
    let mut seeds = BTreeSet::new();
    seeds.insert(receipt_id.to_string());
    seeds.insert(drain_attempt_request_id(receipt_id, error_json));
    if let Some(att) = delivery_attempts {
        if att != 0 {
            seeds.insert(format!("{receipt_id}:retry-{att}"));
        }
    }
    if let Some(drid) = delivery_request_id {
        if !drid.is_empty() {
            seeds.insert(drid.to_string());
        }
    }
    seeds
}

/// Mirrors `zerg.services.send_command_identity.parse_console_steer_command_id`.
pub fn parse_console_steer_command_id(command_id: &str) -> Option<&str> {
    if command_id.starts_with(MANAGED_CONTROL_COMMAND_PREFIX) {
        return None;
    }
    let (run_id, client_request_id) = command_id.split_once(CONSOLE_STEER_SEPARATOR)?;
    if run_id.is_empty() || client_request_id.is_empty() {
        return None;
    }
    Some(client_request_id)
}

/// The Console run a steer command was sent into.
pub fn console_steer_run_id(command_id: &str) -> Option<&str> {
    parse_console_steer_command_id(command_id)?;
    command_id
        .split_once(CONSOLE_STEER_SEPARATOR)
        .map(|(run_id, _)| run_id)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendReplyOutcome {
    pub delivered: bool,
    pub error: Option<String>,
    pub transcript_event_id: Option<String>,
    pub requeue: bool,
}

/// Mirrors `zerg.services.send_command_identity.send_reply_outcome`.
pub fn send_reply_outcome(
    ok: bool,
    result: &Value,
    error: &Value,
    managed_control: bool,
) -> Option<SendReplyOutcome> {
    if ok {
        if !managed_control {
            return Some(SendReplyOutcome {
                delivered: true,
                error: None,
                transcript_event_id: None,
                requeue: false,
            });
        }
        let result_obj = result.as_object()?;
        let exit_val = result_obj.get("exit_code")?;
        let exit_code = match exit_val {
            Value::Number(n) => n
                .as_i64()
                .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))?,
            Value::String(s) => s.trim().parse::<i64>().ok()?,
            _ => return None,
        };
        if exit_code == 0 {
            let event_id = result_obj
                .get("transcript_event_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && s.chars().count() <= 128)
                .map(str::to_string);
            return Some(SendReplyOutcome {
                delivered: true,
                error: None,
                transcript_event_id: event_id,
                requeue: false,
            });
        }
        let detail = result_obj
            .get("stderr")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                result_obj
                    .get("stdout")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| format!("Machine Agent send exited with {exit_code}"));
        return Some(SendReplyOutcome {
            delivered: false,
            error: Some(detail),
            transcript_event_id: None,
            requeue: false,
        });
    }

    let err_obj = error.as_object();
    let code = err_obj
        .and_then(|m| m.get("code"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if matches!(
        code,
        "command_indeterminate" | "delivery_unknown" | "steer_outcome_unknown"
    ) {
        return None;
    }
    let text = err_obj
        .and_then(|m| m.get("message"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Machine Agent control command failed");
    let err_msg = if code.is_empty() {
        text.to_string()
    } else {
        format!("{code}: {text}")
    };
    let requeue = matches!(
        code,
        "session_not_attached" | "turn_active" | "input_not_claimed"
    );
    Some(SendReplyOutcome {
        delivered: false,
        error: Some(err_msg),
        transcript_event_id: None,
        requeue,
    })
}

/// One typed control observation read from `live_session_connections`.
#[derive(Debug, Clone)]
pub struct ControlHeadObs {
    pub run_id: String,
    pub provider: String,
    pub connection_id: String,
    pub lease_generation: String,
    pub state: String,
    pub lease_ttl_ms: i64,
    pub granted_operations: Vec<String>,
    pub observed_at: DateTime<Utc>,
    pub source: String,
}

/// Mirrors `authorize_exact_control_fact` for exact connection heads from `live_session_connections`.
pub fn authorize_exact_control_heads(
    expected_run_id: &str,
    expected_provider: &str,
    expected_connection_id: &str,
    expected_lease_generation: &str,
    operation: &str,
    heads: &[ControlHeadObs],
    now: DateTime<Utc>,
    asserted_at: Option<DateTime<Utc>>,
) -> Result<(), &'static str> {
    if heads.is_empty() {
        return Err("control_head_missing");
    }
    let mut best: Option<(&ControlHeadObs, DateTime<Utc>)> = None;
    let mut rejected = 0usize;
    for head in heads {
        if head.lease_ttl_ms <= 0 {
            rejected += 1;
            continue;
        }
        // Mirrors `_validated_grants`: granted_operations must be sorted, unique, and supported.
        let valid_grants = head.granted_operations.iter().all(|op| {
            matches!(
                op.as_str(),
                "send_input" | "interrupt" | "terminate" | "tail_output" | "resume"
            )
        }) && head
            .granted_operations
            .windows(2)
            .all(|w| w[0] < w[1]);
        if !valid_grants {
            rejected += 1;
            continue;
        }
        let anchor = match asserted_at {
            Some(a) if a > head.observed_at => a,
            _ => head.observed_at,
        };
        let valid_until = anchor + Duration::milliseconds(head.lease_ttl_ms);
        if valid_until <= now {
            continue;
        }
        match best {
            None => best = Some((head, valid_until)),
            Some((cur, _)) => {
                if (head.observed_at, &head.source) > (cur.observed_at, &cur.source) {
                    best = Some((head, valid_until));
                }
            }
        }
    }
    if rejected > 0 {
        return Err("control_head_rejected");
    }
    let Some((winner, _)) = best else {
        return Err("lease_expired");
    };
    if winner.provider.trim() != expected_provider
        || winner.run_id.trim() != expected_run_id
        || winner.connection_id.trim() != expected_connection_id
        || winner.lease_generation.trim() != expected_lease_generation
    {
        return Err("identity_diverged");
    }
    if !winner.granted_operations.iter().any(|op| op == operation) {
        return Err("not_granted");
    }
    if winner.state != "attached" {
        return Err("connection_unavailable");
    }
    Ok(())
}

/// Mirrors `zerg.catalogd.store_mixins._session_facts._stored_live_control_grant_matches`.
pub fn stored_live_control_grant_matches(stored: &Value, current: &Value) -> bool {
    let Some(s_obj) = stored.as_object() else {
        return false;
    };
    let Some(c_obj) = current.as_object() else {
        return false;
    };
    let conn_id = s_obj.get("connection_id");
    let mut cat_conn_id = s_obj.get("catalog_connection_id").and_then(|v| v.as_i64());
    let mut id_src = s_obj
        .get("identity_source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if cat_conn_id.is_none() {
        if let Some(int_cid) = conn_id.and_then(|v| v.as_i64()) {
            cat_conn_id = Some(int_cid);
            id_src = "legacy_synthetic".to_string();
        }
    }
    let cur_cat_cid = c_obj.get("catalog_connection_id").and_then(|v| v.as_i64());
    let s_conn_str = match conn_id {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return false,
    };
    let c_conn_str = match c_obj.get("connection_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return false,
    };
    cat_conn_id.is_some()
        && cat_conn_id == cur_cat_cid
        && s_conn_str == c_conn_str
        && s_obj.get("run_id").and_then(|v| v.as_str()).unwrap_or("")
            == c_obj.get("run_id").and_then(|v| v.as_str()).unwrap_or("")
        && s_obj
            .get("lease_generation")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            == c_obj
                .get("lease_generation")
                .and_then(|v| v.as_str())
                .unwrap_or("")
        && id_src
            == c_obj
                .get("identity_source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        other => other.to_string(),
    }
}

/// Mirrors `zerg.catalogd.store_mixins._common._bounded_pause_projection`.
pub fn bounded_pause_projection(value: &Value, compact: bool) -> Option<Value> {
    let map = value.as_object()?;
    let mut out = Map::new();
    let limits: &[(&str, usize)] = &[
        ("id", 128),
        ("request_key", 255),
        ("session_id", 64),
        ("runtime_key", 255),
        ("kind", 64),
        ("status", 32),
        ("provider", 64),
        ("title", if compact { 96 } else { 160 }),
        ("summary", if compact { 128 } else { 256 }),
        ("tool_name", 128),
        ("occurred_at", 64),
        ("last_seen_at", 64),
        ("resolved_at", 64),
        ("expires_at", 64),
    ];
    for &(key, max_b) in limits {
        let v = match map.get(key) {
            Some(Value::Null) | None => Value::Null,
            Some(other) => Value::String(truncate_utf8(&value_to_py_str(other), max_b)),
        };
        out.insert(key.to_string(), v);
    }
    let can_respond = match map.get("can_respond") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|i| i != 0).unwrap_or(false),
        _ => false,
    };
    out.insert("can_respond".to_string(), Value::Bool(can_respond));

    let mut questions = Vec::new();
    if let Some(raw_qs) = map.get("questions").and_then(|v| v.as_array()) {
        for raw_q in raw_qs.iter().take(3) {
            let Some(q_obj) = raw_q.as_object() else {
                continue;
            };
            let mut options = Vec::new();
            if let Some(raw_opts) = q_obj.get("options").and_then(|v| v.as_array()) {
                for raw_opt in raw_opts.iter().take(4) {
                    let Some(o_obj) = raw_opt.as_object() else {
                        continue;
                    };
                    let label = o_obj
                        .get("label")
                        .filter(|v| !v.is_null())
                        .map(value_to_py_str)
                        .unwrap_or_default();
                    let description = o_obj
                        .get("description")
                        .and_then(|v| match v {
                            Value::Null => None,
                            Value::String(s) if s.is_empty() => None,
                            other => Some(truncate_utf8(
                                &value_to_py_str(other),
                                if compact { 32 } else { 64 },
                            )),
                        });
                    let val = o_obj.get("value").and_then(|v| match v {
                        Value::Null => None,
                        other => Some(truncate_utf8(
                            &value_to_py_str(other),
                            if compact { 32 } else { 48 },
                        )),
                    });
                    options.push(json!({
                        "label": truncate_utf8(&label, if compact { 32 } else { 48 }),
                        "description": description,
                        "value": val,
                    }));
                }
            }
            let qid = q_obj
                .get("id")
                .filter(|v| !v.is_null())
                .map(value_to_py_str)
                .unwrap_or_default();
            let header = q_obj.get("header").and_then(|v| match v {
                Value::Null => None,
                Value::String(s) if s.is_empty() => None,
                other => Some(truncate_utf8(
                    &value_to_py_str(other),
                    if compact { 48 } else { 64 },
                )),
            });
            let question = q_obj
                .get("question")
                .and_then(|v| match v {
                    Value::Null => None,
                    Value::String(s) if s.is_empty() => None,
                    other => Some(value_to_py_str(other)),
                })
                .unwrap_or_else(|| "Answer required".to_string());
            let multi_select = q_obj
                .get("multi_select")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            questions.push(json!({
                "id": truncate_utf8(&qid, 128),
                "header": header,
                "question": truncate_utf8(&question, if compact { 128 } else { 192 }),
                "multi_select": multi_select,
                "options": options,
            }));
        }
    }
    out.insert("questions".to_string(), Value::Array(questions));
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_requeued_receipt_retries_under_a_new_command_id() {
        let first = drain_attempt_request_id("r1", None);
        let transient = r#"{"reason":"transient","attempts":2}"#;
        let retry = drain_attempt_request_id("r1", Some(transient));
        assert_eq!(first, "r1");
        assert_eq!(retry, "r1:retry-2");
    }

    #[test]
    fn managed_control_command_id_hashes_long_seeds() {
        let short = managed_control_command_id("sid-1", SEND_TEXT_COMMAND, "abc");
        assert_eq!(short, "managed-control:sid-1:session.send_text:abc");
        assert_eq!(
            parse_managed_control_command_id(&short),
            Some(("sid-1", SEND_TEXT_COMMAND))
        );

        let long_seed = "x".repeat(80);
        let hashed = managed_control_command_id(
            "11111111-1111-1111-1111-111111111111",
            SEND_TEXT_COMMAND,
            &long_seed,
        );
        assert!(hashed.len() <= MANAGED_CONTROL_COMMAND_ID_MAX_CHARS);
        assert_eq!(
            parse_managed_control_command_id(&hashed),
            Some(("11111111-1111-1111-1111-111111111111", SEND_TEXT_COMMAND))
        );
    }

    #[test]
    fn send_reply_outcome_covers_indeterminate_requeue_and_exit_code() {
        assert_eq!(
            send_reply_outcome(
                false,
                &json!({}),
                &json!({"code": "delivery_unknown", "message": "timeout"}),
                true
            ),
            None
        );
        let req = send_reply_outcome(
            false,
            &json!({}),
            &json!({"code": "turn_active", "message": "busy"}),
            true,
        )
        .unwrap();
        assert!(!req.delivered && req.requeue);
        assert_eq!(req.error.as_deref(), Some("turn_active: busy"));

        let ok = send_reply_outcome(
            true,
            &json!({"exit_code": 0, "transcript_event_id": "evt-1"}),
            &json!({}),
            true,
        )
        .unwrap();
        assert!(ok.delivered);
        assert_eq!(ok.transcript_event_id.as_deref(), Some("evt-1"));
    }

    #[test]
    fn authorize_exact_control_checks_expiry_and_grant() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
        let obs = ControlHeadObs {
            run_id: "r1".into(),
            provider: "claude".into(),
            connection_id: "c1".into(),
            lease_generation: "g1".into(),
            state: "attached".into(),
            lease_ttl_ms: 60_000,
            granted_operations: vec!["send_input".into()],
            observed_at: t0,
            source: "provider_control".into(),
        };
        assert_eq!(
            authorize_exact_control_heads(
                "r1",
                "claude",
                "c1",
                "g1",
                "send_input",
                &[obs.clone()],
                t0 + Duration::seconds(30),
                None,
            ),
            Ok(())
        );
        assert_eq!(
            authorize_exact_control_heads(
                "r1",
                "claude",
                "c1",
                "g1",
                "interrupt",
                &[obs.clone()],
                t0 + Duration::seconds(30),
                None,
            ),
            Err("not_granted")
        );
        assert_eq!(
            authorize_exact_control_heads(
                "r1",
                "claude",
                "c1",
                "g1",
                "send_input",
                &[obs],
                t0 + Duration::seconds(90),
                None,
            ),
            Err("lease_expired")
        );
    }
}
