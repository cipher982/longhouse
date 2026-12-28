#![forbid(unsafe_code)]

//! Pure domain rules for session views, subagent enrichment, input activity
//! gating, and Codex launch visibility repair (Slice 2b-W8j-b).
//!
//! Mirrors:
//! - `zerg.services.codex_launch_visibility_repair`
//! - `zerg.services.session_state_contract.{helm_idle_persists, input_activity_state, infer_context_window}`
//! - `zerg.catalogd.store_mixins._runtime_delegation.{_subagent_native_variants, _extract_activity_head_state, _copy_delegation_item_metadata}`

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::launch::canonical_json_ascii_compact;

/// Activity states into which a turn-start / queue-drain may dispatch.
pub const TURN_START_DISPATCHABLE_ACTIVITY_STATES: &[&str] = &["quiescent", "blocked"];

/// Activity states that a mid-turn steer can enter (and that pause queued expiry).
pub const STEERABLE_ACTIVITY_STATES: &[&str] = &["thinking", "executing"];

/// Idle raw kinds that persist on a live Helm run after their own short TTL expires.
const HELM_PERSISTENT_IDLE_KINDS: &[&str] = &["idle", "needs_user"];

/// Working raw phases matching `zerg.managed_phase_contract.working_raw_phases()`.
const WORKING_RAW_PHASES: &[&str] = &["thinking", "running", "streaming", "tool_calling"];

const LIVE_ACTIVITY_WAITING_STATES: &[&str] = &["waiting", "blocked", "needs_user", "stalled"];

/// Mirrors `zerg.services.session_state_contract.helm_idle_persists`.
pub fn helm_idle_persists(
    mode: &str,
    has_run: bool,
    activity_state: &str,
    activity_raw_kind: Option<&str>,
    control_connection: Option<&str>,
    control_terminal_attached: Option<bool>,
) -> bool {
    if !has_run || mode != "helm" || activity_state != "unknown" {
        return false;
    }
    let raw_kind_matches = activity_raw_kind
        .map(|k| HELM_PERSISTENT_IDLE_KINDS.contains(&k))
        .unwrap_or(false);
    if !raw_kind_matches {
        return false;
    }
    let connected = matches!(control_connection, Some("connected" | "degraded"));
    let terminal = control_terminal_attached == Some(true);
    connected || terminal
}

/// Mirrors `zerg.services.session_state_contract.input_activity_state`.
pub fn input_activity_state(
    mode: &str,
    has_run: bool,
    activity_state: &str,
    activity_raw_kind: Option<&str>,
    has_control: bool,
    control_connection: Option<&str>,
    control_terminal_attached: Option<bool>,
) -> String {
    if has_control
        && helm_idle_persists(
            mode,
            has_run,
            activity_state,
            activity_raw_kind,
            control_connection,
            control_terminal_attached,
        )
    {
        "quiescent".to_string()
    } else {
        activity_state.to_string()
    }
}

pub fn is_steerable_activity_state(state: Option<&str>) -> bool {
    state
        .map(|s| STEERABLE_ACTIVITY_STATES.contains(&s))
        .unwrap_or(false)
}

pub fn is_turn_start_dispatchable_activity_state(state: Option<&str>) -> bool {
    state
        .map(|s| TURN_START_DISPATCHABLE_ACTIVITY_STATES.contains(&s))
        .unwrap_or(false)
}

/// The id that starts `provider` on a model a transcript recorded, or None when
/// the record does not say enough. OMP, Pi and OpenCode ids name the route that
/// pays. Claude writes the same name on every route, but Bedrock and Vertex
/// start it under ids of their own.
pub fn sendable_model(
    provider: &str,
    model: &str,
    native_provider: Option<&str>,
) -> Option<String> {
    let model = model.trim();
    if model.is_empty() || model.starts_with('<') {
        return None;
    }
    let route = native_provider.map(str::trim).filter(|r| !r.is_empty());
    match provider.trim().to_ascii_lowercase().as_str() {
        "omp" | "pi" | "opencode" => {
            let route = route?;
            let prefix = format!("{}/", route.to_ascii_lowercase());
            Some(if model.to_ascii_lowercase().starts_with(&prefix) {
                model.to_string()
            } else {
                format!("{route}/{model}")
            })
        }
        "claude" => (route == Some("anthropic")).then(|| model.to_string()),
        _ => Some(model.to_string()),
    }
}

/// Reasoning effort is chosen by Longhouse at launch, like the model, and is
/// stored in the thread's `provider_config` as `effort`. A provider with no
/// levels refuses one. A level is explicit: nothing is inferred from provider
/// memory (Codex, OMP and Pi keep an effort once one is sent, so "send
/// nothing" cannot mean default). The provider may still clamp it downward;
/// what ran is read from the transcript, not from this value.
pub fn resolve_console_effort(provider: &str, raw: Option<&str>) -> Result<Option<String>, String> {
    let harness = provider.trim().to_ascii_lowercase();
    let allowed: Option<&[&str]> = match harness.as_str() {
        "claude" => Some(&["low", "medium", "high", "xhigh", "max"]),
        "codex" => Some(&[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        "omp" => Some(&[
            "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
        ]),
        "pi" => Some(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        "opencode" => Some(&[
            "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        _ => None,
    };
    let effort = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let Some(levels) = allowed else {
        if effort.is_some() {
            let label = if harness.is_empty() {
                provider
            } else {
                harness.as_str()
            };
            return Err(format!(
                "{label} Console sessions do not take a reasoning effort"
            ));
        }
        return Ok(None);
    };
    let Some(level) = effort else {
        return Ok(None);
    };
    if !levels.contains(&level.as_str()) {
        return Err(format!("effort must be one of: {}", levels.join(", ")));
    }
    Ok(Some(level))
}

/// Mirrors `zerg.catalogd.store_mixins._runtime_delegation._subagent_native_variants`.
pub fn subagent_native_variants(value: Option<&str>) -> Vec<String> {
    let text = value.unwrap_or("").trim();
    if text.is_empty() {
        return Vec::new();
    }
    let mut variants = vec![text.to_string()];
    if let Some(bare) = text.strip_prefix("agent-") {
        if !bare.is_empty() {
            variants.push(bare.to_string());
        }
    } else {
        variants.push(format!("agent-{text}"));
    }
    variants
}

/// Mirrors `zerg.catalogd.store_mixins._runtime_delegation._extract_activity_head_state`.
pub fn extract_activity_head_state(
    state: Option<&str>,
    kind: Option<&str>,
    raw_kind: Option<&str>,
    tool_name: Option<&str>,
    summary: Option<&str>,
    detail: Option<&str>,
) -> (Option<&'static str>, Option<String>, Option<String>) {
    let mut chosen: Option<String> = None;
    for cand in [state, kind, raw_kind].into_iter().flatten() {
        let norm = cand.trim().to_ascii_lowercase();
        if norm.is_empty() {
            continue;
        }
        let is_running = WORKING_RAW_PHASES.contains(&norm.as_str()) || norm == "executing";
        let is_waiting = LIVE_ACTIVITY_WAITING_STATES.contains(&norm.as_str());
        let is_idle = norm == "idle";
        if is_running || is_waiting || is_idle {
            chosen = Some(norm);
            break;
        }
    }
    let Some(raw_state) = chosen else {
        return (None, None, None);
    };
    let live_status =
        if WORKING_RAW_PHASES.contains(&raw_state.as_str()) || raw_state == "executing" {
            "running"
        } else if LIVE_ACTIVITY_WAITING_STATES.contains(&raw_state.as_str()) {
            "waiting"
        } else {
            "idle"
        };
    let out_tool = if live_status == "running" {
        tool_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(64).collect::<String>())
    } else {
        None
    };
    let raw_step = summary.or(detail);
    let out_step = if live_status != "idle" {
        raw_step
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(255).collect::<String>())
    } else {
        None
    };
    (Some(live_status), out_tool, out_step)
}

/// Mirrors `zerg.services.session_state_contract.infer_context_window`.
pub fn infer_context_window(
    provider: Option<&str>,
    model: Option<&str>,
    context_tokens: Option<i64>,
) -> Option<i64> {
    let raw_model = model.unwrap_or("").trim().to_ascii_lowercase();
    let raw_provider = provider.unwrap_or("").trim().to_ascii_lowercase();
    const CLAUDE_1M_TOKENS: &[&str] = &[
        "opus-4-6",
        "opus-4.6",
        "opus-4-7",
        "opus-4.7",
        "opus-5",
        "sonnet-4-6",
        "sonnet-4.6",
    ];
    let is_claude = raw_provider == "claude"
        || raw_model.contains("claude")
        || CLAUDE_1M_TOKENS.iter().any(|t| raw_model.contains(t));
    if !is_claude {
        return None;
    }
    if raw_model.contains("[1m]")
        || raw_model.ends_with("-1m")
        || raw_model.ends_with(":1m")
        || CLAUDE_1M_TOKENS.iter().any(|t| raw_model.contains(t))
    {
        return Some(1_000_000);
    }
    if context_tokens.map(|c| c > 200_000).unwrap_or(false) {
        return Some(1_000_000);
    }
    None
}

/// Mirrors `zerg.catalogd.store_mixins._runtime_delegation._copy_delegation_item_metadata`.
pub fn copy_delegation_item_metadata(
    target: &mut Map<String, Value>,
    raw: &Map<String, Value>,
    fallback: Option<&Map<String, Value>>,
) {
    let pick = |key: &str| -> Option<&Value> {
        match raw.get(key) {
            Some(v) if !v.is_null() => Some(v),
            _ => fallback.and_then(|fb| fb.get(key)).filter(|v| !v.is_null()),
        }
    };

    let agent_type = pick("agent_type")
        .or_else(|| pick("agent_role"))
        .or_else(|| pick("subagent_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(at) = agent_type {
        target.insert(
            "agent_type".to_string(),
            Value::String(at.chars().take(64).collect()),
        );
    } else {
        target.remove("agent_type");
    }

    let model = pick("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(m) = model {
        target.insert(
            "model".to_string(),
            Value::String(m.chars().take(128).collect()),
        );
    } else {
        target.remove("model");
    }

    if let Some(b) = pick("is_fork").and_then(Value::as_bool) {
        target.insert("is_fork".to_string(), Value::Bool(b));
    } else {
        target.remove("is_fork");
    }

    let parent_agent_id = pick("parent_agent_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256);
    if let Some(pid) = parent_agent_id {
        target.insert(
            "parent_agent_id".to_string(),
            Value::String(pid.to_string()),
        );
    } else {
        target.remove("parent_agent_id");
    }

    let raw_depth = pick("spawn_depth").or_else(|| pick("depth"));
    let spawn_depth = raw_depth.and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_i64().filter(|&d| (0..=32).contains(&d))
        }
    });
    if let Some(d) = spawn_depth {
        target.insert("spawn_depth".to_string(), Value::from(d));
    } else {
        target.remove("spawn_depth");
    }
}

/// Mirrors `zerg.services.codex_launch_visibility_repair.CodexLaunchVisibilityRepairFacts`.
#[derive(Debug, Clone)]
pub struct CodexLaunchVisibilityRepairFacts {
    pub session_id: String,
    pub provider: Option<String>,
    pub mode: Option<String>,
    pub execution_home: Option<String>,
    pub control_ownership: Option<String>,
    pub fresh_exact_terminal_attached: bool,
    pub fresh_exact_active_run: bool,
    pub launch_actor: Option<String>,
    pub launch_surface: Option<String>,
    pub origin_kind: Option<String>,
    pub is_sidechain: bool,
    pub environment: Option<String>,
    pub hidden_from_default_timeline: bool,
    pub primary_thread_hidden_from_default_timeline: bool,
    pub user_hidden_from_timeline: bool,
}

/// Mirrors `zerg.services.codex_launch_visibility_repair.CodexLaunchVisibilityRepairPlan`.
#[derive(Debug, Clone)]
pub struct CodexLaunchVisibilityRepairPlan {
    pub session_id: String,
    pub compare_and_set: Value,
    pub updates: Value,
}

/// Mirrors `zerg.services.codex_launch_visibility_repair.codex_launch_visibility_repair_refusals`.
pub fn codex_launch_visibility_repair_refusals(
    facts: &CodexLaunchVisibilityRepairFacts,
) -> Vec<&'static str> {
    let checks: [(bool, &'static str); 13] = [
        (
            facts.provider.as_deref() == Some("codex"),
            "provider_not_codex",
        ),
        (facts.mode.as_deref() == Some("helm"), "mode_not_helm"),
        (
            facts.execution_home.as_deref() == Some("managed_local"),
            "execution_home_not_managed_local",
        ),
        (
            facts.control_ownership.as_deref() == Some("owned"),
            "control_not_owned",
        ),
        (
            facts.fresh_exact_terminal_attached || facts.fresh_exact_active_run,
            "fresh_exact_open_evidence_missing",
        ),
        (facts.launch_actor.is_none(), "launch_actor_already_set"),
        (facts.launch_surface.is_none(), "launch_surface_already_set"),
        (facts.origin_kind.is_none(), "hidden_origin_present"),
        (!facts.is_sidechain, "sidechain"),
        (facts.environment.is_some(), "environment_missing"),
        (
            !matches!(facts.environment.as_deref(), Some("test" | "e2e")),
            "test_environment",
        ),
        (facts.hidden_from_default_timeline, "not_policy_hidden"),
        (!facts.user_hidden_from_timeline, "user_hidden"),
    ];
    checks
        .into_iter()
        .filter_map(|(ok, reason)| (!ok).then_some(reason))
        .collect()
}

/// Mirrors `zerg.services.codex_launch_visibility_repair.plan_codex_launch_visibility_repair`.
pub fn plan_codex_launch_visibility_repair(
    facts: &CodexLaunchVisibilityRepairFacts,
) -> Option<CodexLaunchVisibilityRepairPlan> {
    if !codex_launch_visibility_repair_refusals(facts).is_empty() {
        return None;
    }
    let compare_and_set = json!({
        "provider": facts.provider,
        "mode": facts.mode,
        "execution_home": facts.execution_home,
        "control_ownership": facts.control_ownership,
        "fresh_exact_terminal_attached": facts.fresh_exact_terminal_attached,
        "fresh_exact_active_run": facts.fresh_exact_active_run,
        "launch_actor": Value::Null,
        "launch_surface": Value::Null,
        "origin_kind": Value::Null,
        "is_sidechain": false,
        "environment": facts.environment,
        "hidden_from_default_timeline": true,
        "primary_thread_hidden_from_default_timeline": facts.primary_thread_hidden_from_default_timeline,
        "user_hidden_from_timeline": false,
    });
    let updates = json!({
        "launch_actor": "human_shell",
        "launch_surface": "terminal",
        "hidden_from_default_timeline": false,
    });
    Some(CodexLaunchVisibilityRepairPlan {
        session_id: facts.session_id.clone(),
        compare_and_set,
        updates,
    })
}

/// Mirrors `zerg.services.codex_launch_visibility_repair.codex_launch_visibility_repair_fingerprint`.
pub fn codex_launch_visibility_repair_fingerprint(
    plan: &CodexLaunchVisibilityRepairPlan,
) -> String {
    let payload = json!({
        "session_id": plan.session_id,
        "compare_and_set": plan.compare_and_set,
        "updates": plan.updates,
    });
    let encoded = canonical_json_ascii_compact(&payload);
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_helm_idle_persists_and_input_activity_state() {
        assert_eq!(
            input_activity_state(
                "helm",
                true,
                "unknown",
                Some("idle"),
                true,
                Some("connected"),
                Some(false)
            ),
            "quiescent"
        );
        assert_eq!(
            input_activity_state(
                "helm",
                true,
                "unknown",
                Some("thinking"),
                true,
                Some("connected"),
                Some(false)
            ),
            "unknown"
        );
        assert_eq!(
            input_activity_state(
                "console",
                true,
                "unknown",
                Some("idle"),
                true,
                Some("connected"),
                Some(true)
            ),
            "unknown"
        );
        assert!(is_steerable_activity_state(Some("thinking")));
        assert!(is_turn_start_dispatchable_activity_state(Some("quiescent")));
        assert!(!is_turn_start_dispatchable_activity_state(Some("unknown")));
    }

    #[test]
    fn test_subagent_native_variants() {
        assert_eq!(
            subagent_native_variants(Some("abc")),
            vec!["abc".to_string(), "agent-abc".to_string()]
        );
        assert_eq!(
            subagent_native_variants(Some("agent-abc")),
            vec!["agent-abc".to_string(), "abc".to_string()]
        );
        assert!(subagent_native_variants(Some("  ")).is_empty());
    }

    #[test]
    fn test_infer_context_window() {
        assert_eq!(
            infer_context_window(None, Some("claude-opus-4-6"), None),
            Some(1_000_000)
        );
        assert_eq!(
            infer_context_window(Some("claude"), Some("claude-sonnet-4-5"), Some(250_000)),
            Some(1_000_000)
        );
        assert_eq!(
            infer_context_window(Some("codex"), Some("gpt-5"), Some(250_000)),
            None
        );
    }

    #[test]
    fn test_codex_launch_visibility_repair_plan_and_fingerprint() {
        let facts = CodexLaunchVisibilityRepairFacts {
            session_id: "11111111-1111-4111-8111-111111111111".to_string(),
            provider: Some("codex".to_string()),
            mode: Some("helm".to_string()),
            execution_home: Some("managed_local".to_string()),
            control_ownership: Some("owned".to_string()),
            fresh_exact_terminal_attached: true,
            fresh_exact_active_run: false,
            launch_actor: None,
            launch_surface: None,
            origin_kind: None,
            is_sidechain: false,
            environment: Some("production".to_string()),
            hidden_from_default_timeline: true,
            primary_thread_hidden_from_default_timeline: true,
            user_hidden_from_timeline: false,
        };
        let plan = plan_codex_launch_visibility_repair(&facts).expect("eligible");
        let fp = codex_launch_visibility_repair_fingerprint(&plan);
        assert_eq!(fp.len(), 64);
    }
}
