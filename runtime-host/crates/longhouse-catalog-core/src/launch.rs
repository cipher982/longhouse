//! Pure functional domain rules for managed-local launches and launch lifecycle projection.
//!
//! Mirrors:
//! - `zerg.services.agents.session_graph_writes.primary_thread_id_for_session`
//! - `zerg.services.managed_local_launcher` (`managed_local_run_id_for_session`,
//!   `managed_local_resume_run_id`, `managed_provider_has_lease_observer`,
//!   `managed_provider_requires_readiness_proof`)
//! - `zerg.provider_contract.managed_provider_contracts` (`control_plane`,
//!   `connection_capabilities`)
//! - `zerg.services.session_launch_lifecycle` (`normalize_launch_error_code`,
//!   `format_launch_error_message`)
//! - `zerg.services.live_catalog_launch.live_launch_result`

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const LIVE_CATALOG_CARD_REVISION: &str = "live-catalog-v1";
pub const MANAGED_LOCAL_LAUNCH_OUTBOX_KIND: &str = "managed_local_launch.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderControlContract {
    pub control_plane: &'static str,
    pub can_send_input: i64,
    pub can_interrupt: i64,
    pub can_terminate: i64,
    pub can_tail_output: i64,
    pub can_resume: i64,
}

/// Deterministic primary-thread UUIDv5 for a session.
pub fn primary_thread_id_for_session(session_id: &str) -> String {
    let name = format!("longhouse:primary-thread:{session_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

/// Deterministic run UUIDv5 for a managed-local launch.
pub fn managed_local_run_id_for_session(session_id: &str) -> String {
    let name = format!("longhouse:managed-local-run:{session_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

/// Deterministic run UUIDv5 for an idempotent managed-session resume attempt.
pub fn managed_local_resume_run_id(session_id: &str, resume_attempt_id: &str) -> String {
    let name = format!("longhouse:managed-local-resume:{session_id}:{resume_attempt_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

/// Mirrors `managed_provider_has_lease_observer`.
pub fn managed_provider_has_lease_observer(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "claude" | "codex" | "opencode" | "cursor" | "pi" | "omp"
    )
}

/// Mirrors `managed_provider_requires_readiness_proof`.
pub fn managed_provider_requires_readiness_proof(provider: &str) -> bool {
    provider.trim().eq_ignore_ascii_case("antigravity")
}

/// Mirrors `require_contract_for_provider(provider)` for control plane and connection capabilities.
pub fn provider_control_contract(provider: &str) -> Option<ProviderControlContract> {
    match provider.trim().to_ascii_lowercase().as_str() {
        "codex" => Some(ProviderControlContract {
            control_plane: "codex_bridge",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 0,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "claude" => Some(ProviderControlContract {
            control_plane: "claude_channel_bridge",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "opencode" => Some(ProviderControlContract {
            control_plane: "opencode_server_bridge",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "antigravity" => Some(ProviderControlContract {
            control_plane: "antigravity_hook_inbox",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "cursor" => Some(ProviderControlContract {
            control_plane: "cursor_helm",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "pi" => Some(ProviderControlContract {
            control_plane: "pi_helm_channel",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        "omp" => Some(ProviderControlContract {
            control_plane: "omp_helm_channel",
            can_send_input: 1,
            can_interrupt: 1,
            can_terminate: 1,
            can_tail_output: 1,
            can_resume: 1,
        }),
        _ => None,
    }
}

/// Mirrors `zerg.services.session_launch_lifecycle.normalize_launch_error_code`.
pub fn normalize_launch_error_code(code: Option<&str>) -> &'static str {
    match code.unwrap_or("").trim() {
        "invalid_request" => "invalid_request",
        "device_not_enrolled" => "device_not_enrolled",
        "provider_unsupported" => "provider_unsupported",
        "cwd_not_allowed" => "cwd_not_allowed",
        "cwd_not_found" => "cwd_not_found",
        "machine_offline" => "machine_offline",
        "provider_launch_failed" => "provider_launch_failed",
        "transcript_not_found" => "transcript_not_found",
        "launch_timeout" => "launch_timeout",
        _ => "provider_launch_failed",
    }
}

/// Mirrors `LAUNCH_ERROR_TITLES`.
pub fn launch_error_title(code: &str) -> Option<&'static str> {
    match code {
        "invalid_request" => Some("Launch request is invalid"),
        "device_not_enrolled" => Some("Machine is not enrolled"),
        "provider_unsupported" => Some("Launch is unavailable on this machine"),
        "cwd_not_allowed" => Some("Check the workspace path"),
        "cwd_not_found" => Some("Check the workspace path"),
        "machine_offline" => Some("Machine is offline"),
        "provider_launch_failed" => Some("Provider failed to start"),
        "transcript_not_found" => Some("Transcript no longer exists on this machine"),
        "launch_timeout" => Some("Launch timed out"),
        _ => None,
    }
}

/// Mirrors `zerg.services.session_launch_lifecycle.format_launch_error_message`.
pub fn format_launch_error_message(code: Option<&str>, message: Option<&str>) -> Option<String> {
    let title = code.and_then(launch_error_title);
    let detail = message.unwrap_or("").trim();
    match (title, detail.is_empty()) {
        (Some(t), false) => Some(format!("{t}: {detail}")),
        (Some(t), true) => Some(t.to_string()),
        (None, false) => Some(detail.to_string()),
        (None, true) => None,
    }
}

/// Mirrors `_json_launch_result(live_launch_result(attempt))`.
pub fn project_live_launch_result(
    session_id: &str,
    state: Option<&str>,
    execution_lifetime: Option<&str>,
    error_code: Option<&str>,
    error_message: Option<&str>,
) -> Value {
    let projected_state = match state.unwrap_or("pending") {
        "failed" => "launch_failed",
        "abandoned" => "launch_orphaned",
        "adopted" => "live",
        "dispatched" => "launching_unknown",
        _ => "launching",
    };
    let normalized_code = error_code.map(|c| normalize_launch_error_code(Some(c)));
    let formatted_msg = format_launch_error_message(normalized_code, error_message);
    json!({
        "session_id": session_id,
        "launch_state": projected_state,
        "execution_lifetime": execution_lifetime.filter(|s| !s.is_empty()).unwrap_or("live_control"),
        "launch_error_code": normalized_code,
        "launch_error_message": formatted_msg,
    })
}

/// Recursively canonicalize JSON object keys (sorted) to match Python's `json.dumps(..., sort_keys=True, separators=(",", ":"))`.
pub fn canonical_json_compact(value: &Value) -> String {
    fn sort_value(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for k in keys {
                    out.insert(k.clone(), sort_value(&map[k]));
                }
                Value::Object(out)
            }
            Value::Array(arr) => Value::Array(arr.iter().map(sort_value).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string(&sort_value(value)).unwrap_or_else(|_| "{}".to_string())
}

/// Escape non-ASCII characters as `\uXXXX` (including UTF-16 surrogate pairs) to match
/// Python's `json.dumps(..., sort_keys=True, separators=(",", ":"), ensure_ascii=True)`.
pub fn canonical_json_ascii_compact(value: &Value) -> String {
    let raw = canonical_json_compact(value);
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// Compute SHA-256 hex digest matching Python's `hashlib.sha256(json.dumps(val, sort_keys=True, separators=(",", ":")).encode("utf-8")).hexdigest()`.
pub fn compute_launch_fingerprint(replay_contract: &Value) -> String {
    let canonical = canonical_json_ascii_compact(replay_contract);
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_uuids_match_python_uuid5() {
        let sid = "11111111-1111-4111-8111-111111111111";
        let aid = "22222222-2222-4222-8222-222222222222";
        assert_eq!(
            primary_thread_id_for_session(sid),
            "27dc2a38-fc27-56b9-b052-47e2db31f54c"
        );
        assert_eq!(
            managed_local_run_id_for_session(sid),
            "9c6e7aad-5611-582e-9c5b-33fc0977a0b1"
        );
        assert_eq!(
            managed_local_resume_run_id(sid, aid),
            "34a295e2-5167-5e4a-bd4b-40e323a96af9"
        );
    }

    #[test]
    fn provider_contracts_cover_all_managed_providers() {
        let codex = provider_control_contract("codex").unwrap();
        assert_eq!(codex.control_plane, "codex_bridge");
        assert_eq!(codex.can_terminate, 0);
        let claude = provider_control_contract("claude").unwrap();
        assert_eq!(claude.control_plane, "claude_channel_bridge");
        assert_eq!(claude.can_terminate, 1);
        assert!(managed_provider_requires_readiness_proof("antigravity"));
        assert!(!managed_provider_has_lease_observer("antigravity"));
        assert!(managed_provider_has_lease_observer("claude"));
        assert!(provider_control_contract("unknown").is_none());
    }

    #[test]
    fn launch_result_projection_formats_errors() {
        let res = project_live_launch_result(
            "11111111-1111-4111-8111-111111111111",
            Some("failed"),
            Some("live_control"),
            Some("launch_timeout"),
            Some("timed out after 30s"),
        );
        assert_eq!(res["launch_state"], "launch_failed");
        assert_eq!(res["launch_error_code"], "launch_timeout");
        assert_eq!(
            res["launch_error_message"],
            "Launch timed out: timed out after 30s"
        );
    }

    #[test]
    fn launch_fingerprint_matches_python_ascii_escaping() {
        let a = json!({"b": "café 🚀", "a": 1});
        let b = json!({"a": 1, "b": "café 🚀"});
        assert_eq!(
            compute_launch_fingerprint(&a),
            "3ed12ffea1503b8c47c25a9adcc7ac1e30f2e0b10550a1279f7b47a936584e47"
        );
        assert_eq!(compute_launch_fingerprint(&a), compute_launch_fingerprint(&b));
    }
}
