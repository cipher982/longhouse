//! Pure machine-evidence validation, state-writer scalar materialization, and
//! heartbeat lease/idempotency rules.
//!
//! A machine sends facts and nothing about them: what each is about and its hash
//! are derived once here, at ingest. The projector re-hashes only
//! control heads on read, because they grant authority. Axis rules (control
//! cannot change activity, ended runs never reopen, TTL expiry never produces a
//! negative fact) are in `schemas/session_state_contract.yml`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::envelope::hex_lower;
use crate::heads::canonical_value_json;
use crate::launch::canonical_json_compact;
use crate::time::{format_python_utc_iso, parse_sqlite_utc};

pub const MAX_MACHINE_EVIDENCE_BYTES: usize = 4 * 1024 * 1024;
/// Facts in one report. The Machine Agent sends the rest in its next one.
pub const MAX_REDUCER_FACTS: usize = 256;
/// The fact families of a report, each a list in `machine_evidence`.
const REPORTED_FAMILIES: [&str; 4] = ["run", "activity", "control", "continuation"];
pub const MAX_RAW_LOCATOR_BYTES: usize = 2_048;
pub const MAX_VALUE_JSON_BYTES: usize = 16 * 1024;
// A delegation registry is a list of named tasks, so it gets a larger budget than
// scalar facts. A 20-task
// registry once overflowed a shared 4 KiB cap and turned the whole parent runtime
// batch into an HTTP 500.
pub const MAX_DELEGATION_VALUE_JSON_BYTES: usize = 256 * 1024;
/// How long a control attachment stamp counts as a live claim on a provider
/// thread. Age says when a claim expires; it never proves an execution ended
/// (`ended_at` needs terminal evidence or an explicit owner replacement).
/// Resume and "is it running" read this horizon, not `ended_at IS NULL`: a
/// bare run row once refused two Helm resumes for a day with a 409 and left
/// thousands of open runs on machines silent for days.
pub const DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS: i64 = 15 * 60 * 1000;

pub const ACTIVITY_RUNNING_KINDS: &[&str] = &[
    "thinking",
    "running",
    "working",
    "tool_running",
    "waiting_tool",
    "streaming",
    "starting",
];

pub const SERVED_HEARTBEAT_FACT_FAMILIES: &[&str] = &["activity", "control", "continuation"];

pub const GRANTED_OPERATIONS: &[&str] = &[
    "interrupt",
    "resume",
    "send_input",
    "tail_output",
    "terminate",
];

const CONTROL_READY_BRIDGE_STATUSES: &[&str] = &["ready", "healthy", ""];

#[derive(Debug, Clone)]
pub struct ReducerFact {
    pub family: String,
    pub subject_key: String,
    pub source: String,
    pub source_epoch: String,
    pub evidence_hash: String,
    pub value: Map<String, Value>,
    pub observed_at: Option<DateTime<Utc>>,
    pub session_id: Option<String>,
    pub valid_until: Option<DateTime<Utc>>,
    pub value_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreparedHeartbeatEvidence {
    pub status: String,
    pub facts: Vec<ReducerFact>,
    /// Why the first unusable fact was left out. The others still count.
    pub error: Option<String>,
}

fn authority_class(family: &str) -> Option<&'static str> {
    match family {
        "run" => Some("exact_process_exit"),
        "activity" => Some("provider_runtime"),
        "control" => Some("provider_control"),
        "continuation" => Some("retained_launch_contract"),
        _ => None,
    }
}

fn run_exit_authority(provider: &str) -> Option<(&'static str, &'static str)> {
    match provider {
        "antigravity" => Some(("provider", "antigravity_hook_state")),
        "claude" => Some(("provider", "claude_channel_scan")),
        "codex" => Some(("app_server", "codex_bridge_scan")),
        "cursor" => Some(("launcher", "cursor_helm_scan")),
        "omp" => Some(("provider", "omp_helm_scan")),
        "opencode" => Some(("provider", "opencode_server_scan")),
        "pi" => Some(("provider", "pi_helm_scan")),
        _ => None,
    }
}

fn required_component<'a>(
    value: &'a Map<String, Value>,
    field: &str,
    allow_colon: bool,
) -> Result<&'a str, String> {
    let Some(s) = value.get(field).and_then(Value::as_str) else {
        return Err(format!("machine evidence reducer identity requires {field}"));
    };
    if s.trim().is_empty() {
        return Err(format!("machine evidence reducer identity requires {field}"));
    }
    if !allow_colon && s.contains(':') {
        return Err(format!(
            "machine evidence reducer identity {field} cannot contain ':'"
        ));
    }
    Ok(s)
}

fn stable_component(value: &str) -> String {
    hex_lower(&Sha256::digest(value.as_bytes()))
}

fn validate_no_floats(val: &Value) -> Result<(), String> {
    match val {
        Value::Number(n) if n.is_f64() && !n.is_i64() && !n.is_u64() => {
            Err("floating-point machine evidence is not canonical".to_string())
        }
        Value::Array(arr) => {
            for v in arr {
                validate_no_floats(v)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for v in map.values() {
                validate_no_floats(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_v3_authority(family: &str, value: &Map<String, Value>) -> Result<(), String> {
    let expected = authority_class(family)
        .ok_or_else(|| format!("unsupported machine evidence family {family}"))?;
    if value.get("authority_class").and_then(Value::as_str) != Some(expected) {
        return Err(format!(
            "machine evidence {family} authority_class must be {expected}"
        ));
    }
    match family {
        "run" => {
            required_component(value, "session_id", false)?;
            required_component(value, "run_id", false)?;
            if value.get("state").and_then(Value::as_str) != Some("ended")
                || value.get("end_reason").and_then(Value::as_str) != Some("process_gone")
            {
                return Err("machine evidence run must be an exact process_gone terminal".into());
            }
            let provider = required_component(value, "provider", false)?;
            let process_role = required_component(value, "process_role", false)?;
            let source = required_component(value, "source", false)?;
            if run_exit_authority(provider) != Some((process_role, source)) {
                return Err(
                    "machine evidence run source is not the provider execution-owner authority"
                        .into(),
                );
            }
            required_component(value, "process_start_time", true)?;
            required_component(value, "boot_id", true)?;
            let pid_ok = value
                .get("pid")
                .filter(|v| !v.is_boolean())
                .and_then(Value::as_i64)
                .is_some_and(|p| p > 0);
            if !pid_ok {
                return Err("machine evidence run requires a positive pid".into());
            }
        }
        "continuation" => {
            required_component(value, "session_id", false)?;
            let cstate = value.get("contract_state").and_then(Value::as_str);
            if !matches!(cstate, Some("valid" | "invalid")) {
                return Err(
                    "machine evidence continuation requires a valid contract state".into(),
                );
            }
            if cstate == Some("valid") {
                required_component(value, "provider_session_id", true)?;
                required_component(value, "cwd", true)?;
                if value.get("unavailable_reason").is_some_and(|v| !v.is_null()) {
                    return Err(
                        "valid continuation evidence cannot carry an unavailable reason".into(),
                    );
                }
            } else if !value
                .get("unavailable_reason")
                .is_some_and(Value::is_string)
            {
                return Err(
                    "invalid continuation evidence requires an unavailable reason".into(),
                );
            }
        }
        "control" => {
            required_component(value, "run_id", false)?;
            let Some(ops) = value.get("granted_operations").and_then(Value::as_array) else {
                return Err(
                    "machine evidence control granted_operations must be a string list".into(),
                );
            };
            let mut op_strs: Vec<&str> = Vec::with_capacity(ops.len());
            for op in ops {
                let Some(s) = op.as_str() else {
                    return Err(
                        "machine evidence control granted_operations must be a string list".into(),
                    );
                };
                if !GRANTED_OPERATIONS.contains(&s) {
                    return Err(
                        "machine evidence control granted_operations must be sorted, unique, and supported".into(),
                    );
                }
                op_strs.push(s);
            }
            if !op_strs.windows(2).all(|w| w[0] < w[1]) {
                return Err(
                    "machine evidence control granted_operations must be sorted, unique, and supported".into(),
                );
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_run_snapshot_scope(
    evidence: &Map<String, Value>,
    value: &Map<String, Value>,
) -> Result<(), String> {
    let boot_id = required_component(value, "boot_id", true)?;
    let ok = evidence
        .get("process_snapshot_scopes")
        .and_then(Value::as_array)
        .is_some_and(|scopes| {
            scopes.iter().any(|s| {
                s.as_object().is_some_and(|m| {
                    m.get("scope").and_then(Value::as_str) == Some("managed_state_files")
                        && m.get("source").and_then(Value::as_str) == Some("managed_provider_scan")
                        && m.get("complete").and_then(Value::as_bool) == Some(true)
                        && m.get("machine_boot_id").and_then(Value::as_str) == Some(boot_id)
                })
            })
        });
    if !ok {
        return Err(
            "machine evidence run requires a complete managed-process snapshot on the same boot"
                .into(),
        );
    }
    Ok(())
}

/// What a fact is about, and the run or lease its observations are ordered in.
fn subject_and_epoch(family: &str, value: &Map<String, Value>) -> Result<(String, String), String> {
    Ok(match family {
        "control" => {
            let connection = required_component(value, "connection_id", false)?;
            let generation = required_component(value, "lease_generation", false)?;
            (format!("connection:{connection}:{generation}"), generation.to_string())
        }
        "continuation" => (
            format!("resume:{}", required_component(value, "session_id", false)?),
            stable_component(required_component(value, "raw_locator", true)?),
        ),
        _ => {
            let run_id = required_component(value, "run_id", false)?;
            (format!("run:{run_id}"), run_id.to_string())
        }
    })
}

pub fn prepare_heartbeat_evidence(evidence: Option<&Value>) -> PreparedHeartbeatEvidence {
    let refused = |status: &str| PreparedHeartbeatEvidence {
        status: status.into(),
        facts: Vec::new(),
        error: None,
    };
    let Some(evidence) = evidence.and_then(Value::as_object) else {
        return refused("no_evidence");
    };
    let encoded_len = serde_json::to_string(evidence).map_or(0, |s| s.len());
    if encoded_len > MAX_MACHINE_EVIDENCE_BYTES {
        return refused("oversize_evidence");
    }
    if evidence.get("schema_version").and_then(Value::as_i64) != Some(3) {
        return refused("unsupported_schema");
    }
    let reported: Vec<(&str, &Value)> = REPORTED_FAMILIES
        .into_iter()
        .filter_map(|family| Some((family, evidence.get(family)?.as_array()?)))
        .flat_map(|(family, rows)| rows.iter().map(move |row| (family, row)))
        .collect();
    if reported.len() > MAX_REDUCER_FACTS {
        return refused("oversize_evidence");
    }
    let mut prepared = refused("ready");
    for (family, fact) in reported {
        match reducer_fact(evidence, family, fact) {
            Ok(fact) => prepared.facts.push(fact),
            Err(error) => {
                prepared.error.get_or_insert(error);
            }
        }
    }
    prepared
}

fn reducer_fact(
    evidence: &Map<String, Value>,
    family: &str,
    fact: &Value,
) -> Result<ReducerFact, String> {
    let value = fact.as_object().ok_or("machine evidence fact must be an object")?;
    validate_v3_authority(family, value)?;
    if family == "run" {
        validate_run_snapshot_scope(evidence, value)?;
    }
    validate_no_floats(fact)?;
    let value_json = canonical_value_json(fact);
    if value_json.len() > MAX_VALUE_JSON_BYTES {
        return Err("fact value exceeds bound".into());
    }
    let (subject_key, source_epoch) = subject_and_epoch(family, value)?;
    let source = required_component(value, "source", true)?.to_string();
    let evidence_hash = stable_component(&value_json);
    let time = |field: &str| match value.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(time) => time
            .as_str()
            .and_then(parse_sqlite_utc)
            .map(Some)
            .ok_or_else(|| format!("{field} must be a valid RFC3339 timestamp")),
    };
    let raw_locator = value.get("raw_locator").and_then(Value::as_str);
    if raw_locator.is_some_and(|locator| locator.len() > MAX_RAW_LOCATOR_BYTES) {
        return Err("fact raw_locator exceeds bound".into());
    }
    Ok(ReducerFact {
        family: family.to_string(),
        subject_key,
        source,
        source_epoch,
        evidence_hash,
        value: value.clone(),
        observed_at: Some(time("observed_at")?.ok_or("a fact needs observed_at")?),
        session_id: value.get("session_id").and_then(Value::as_str).map(str::to_string),
        valid_until: time("valid_until")?,
        value_json: Some(value_json),
    })
}

#[derive(Debug, Clone, Default)]
pub struct ActivityScalars {
    pub kind: Option<String>,
    pub raw_kind: Option<String>,
    pub tool_name: Option<String>,
    pub source: Option<String>,
    pub observed_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    pub valid_until: Option<DateTime<Utc>>,
}

/// Mirrors `_materialize_activity_scalars` in `state_writer.py`.
pub fn materialize_activity_scalars(clips: &BTreeMap<String, Value>) -> ActivityScalars {
    let mut best_key: Option<(DateTime<Utc>, String)> = None;
    let mut best_clip: Option<&Map<String, Value>> = None;
    let mut max_running_valid_until: Option<DateTime<Utc>> = None;

    for (source, clip_val) in clips {
        let Some(clip) = clip_val.as_object() else {
            continue;
        };
        let Some(obs) = clip
            .get("observed_at")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc)
        else {
            continue;
        };
        let kind_lower = clip
            .get("kind")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let val_until = clip
            .get("valid_until")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc);
        if ACTIVITY_RUNNING_KINDS.contains(&kind_lower.as_str()) {
            if let Some(vu) = val_until {
                if max_running_valid_until.is_none_or(|cur| vu > cur) {
                    max_running_valid_until = Some(vu);
                }
            }
        }
        let key = (obs, source.clone());
        if best_key.as_ref().is_none_or(|cur| key > *cur) {
            best_key = Some(key);
            best_clip = Some(clip);
        }
    }

    let Some(bc) = best_clip else {
        return ActivityScalars::default();
    };
    let winner_valid = bc
        .get("valid_until")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc);
    let effective_valid = match (winner_valid, max_running_valid_until) {
        (Some(w), Some(r)) => Some(w.max(r)),
        (None, Some(r)) => Some(r),
        (w, None) => w,
    };
    let non_empty = |k: &str| {
        bc.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    ActivityScalars {
        kind: non_empty("kind"),
        raw_kind: non_empty("raw_kind").or_else(|| non_empty("kind")),
        tool_name: non_empty("tool_name"),
        source: non_empty("source"),
        observed_at: bc
            .get("observed_at")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc),
        received_at: bc
            .get("received_at")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc),
        valid_until: effective_valid,
    }
}

/// Mirrors `_materialize_delegation_scalars` in `state_writer.py`.
pub fn materialize_delegation_scalars(clips: &BTreeMap<String, Value>) -> (i64, Option<DateTime<Utc>>) {
    let mut max_count: i64 = 0;
    let mut max_valid_until: Option<DateTime<Utc>> = None;

    for clip_val in clips.values() {
        let Some(clip) = clip_val.as_object() else {
            continue;
        };
        let count = clip
            .get("count")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .filter(|&c| c >= 0)
            .unwrap_or(0);
        let val_until = clip
            .get("valid_until")
            .and_then(Value::as_str)
            .and_then(parse_sqlite_utc);
        if count > max_count {
            max_count = count;
        }
        if count > 0 {
            if let Some(vu) = val_until {
                if max_valid_until.is_none_or(|cur| vu > cur) {
                    max_valid_until = Some(vu);
                }
            }
        }
    }
    if max_valid_until.is_none() {
        for clip_val in clips.values() {
            let Some(clip) = clip_val.as_object() else {
                continue;
            };
            if let Some(vu) = clip
                .get("valid_until")
                .and_then(Value::as_str)
                .and_then(parse_sqlite_utc)
            {
                if max_valid_until.is_none_or(|cur| vu > cur) {
                    max_valid_until = Some(vu);
                }
            }
        }
    }
    (max_count, max_valid_until)
}

/// Mirrors `_lease_control_state` in `managed_control_state.py`.
pub fn lease_control_state(
    lease_state: &str,
    bridge_status: Option<&str>,
    thread_subscription_status: Option<&str>,
) -> (&'static str, Option<&'static str>) {
    let state = lease_state.trim().to_ascii_lowercase();
    let bridge = bridge_status
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let thread = thread_subscription_status
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match state.as_str() {
        "attached" => {
            if !CONTROL_READY_BRIDGE_STATUSES.contains(&bridge.as_str()) {
                ("degraded", Some("bridge_unavailable"))
            } else if thread == "provider_thread_switched" {
                ("offline", Some("provider_thread_switched"))
            } else if thread == "failed" {
                ("degraded", Some("thread_subscription_failed"))
            } else {
                ("online", None)
            }
        }
        "degraded" => {
            if thread == "provider_thread_switched" {
                ("offline", Some("provider_thread_switched"))
            } else {
                ("degraded", Some("degraded"))
            }
        }
        "detached" => ("offline", Some("detached")),
        "missing" => ("offline", Some("missing_from_snapshot")),
        _ => ("unknown", Some("unknown_lease_state")),
    }
}

pub fn payload_for_live_lease(
    bridge_status: Option<&str>,
    thread_subscription_status: Option<&str>,
    observed_at: Option<DateTime<Utc>>,
    control_state: &str,
    reason: Option<&str>,
    ttl_ms: i64,
) -> Value {
    json!({
        "bridge_status": bridge_status.map(str::trim).filter(|s| !s.is_empty()),
        "control_state": control_state,
        "lease_ttl_ms": ttl_ms,
        "observed_at": observed_at.map(format_python_utc_iso),
        "reason": reason,
        "thread_subscription_status": thread_subscription_status.map(str::trim).filter(|s| !s.is_empty()),
    })
}

pub fn lease_evidence_signature(
    state: &str,
    machine_id: Option<&str>,
    payload: &Value,
) -> Value {
    json!([
        state,
        machine_id,
        payload.get("control_state").cloned().unwrap_or(Value::Null),
        payload.get("reason").cloned().unwrap_or(Value::Null),
        payload.get("bridge_status").cloned().unwrap_or(Value::Null),
        payload.get("thread_subscription_status").cloned().unwrap_or(Value::Null),
        payload.get("lease_ttl_ms").cloned().unwrap_or(Value::Null),
    ])
}

/// Mirrors `_heartbeat_request_sha256` in `_session_facts.py`.
pub fn heartbeat_request_sha256(
    heartbeat_jsonable: &Value,
    managed_leases_jsonable: &[Value],
    managed_leases_present: bool,
    owner_id: Option<i64>,
) -> String {
    let payload = json!({
        "heartbeat": heartbeat_jsonable,
        "managed_leases": managed_leases_jsonable,
        "managed_leases_present": managed_leases_present,
        "owner_id": owner_id,
    });
    let encoded = canonical_json_compact(&payload);
    hex_lower(&Sha256::digest(encoded.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lease_control_state_matrix() {
        assert_eq!(lease_control_state("attached", Some("ready"), None), ("online", None));
        assert_eq!(
            lease_control_state("attached", Some("down"), None),
            ("degraded", Some("bridge_unavailable"))
        );
        assert_eq!(
            lease_control_state("attached", Some("healthy"), Some("provider_thread_switched")),
            ("offline", Some("provider_thread_switched"))
        );
        assert_eq!(
            lease_control_state("missing", None, None),
            ("offline", Some("missing_from_snapshot"))
        );
    }

    #[test]
    fn test_materialize_activity_and_delegation_scalars() {
        let mut clips = BTreeMap::new();
        clips.insert(
            "claude_hook".to_string(),
            json!({
                "kind": "running",
                "raw_kind": "tool_running",
                "tool_name": "Bash",
                "source": "claude_hook",
                "observed_at": "2026-12-12T04:00:00Z",
                "valid_until": "2026-12-12T04:05:00Z",
                "received_at": "2026-12-12T04:00:01Z",
            }),
        );
        let s = materialize_activity_scalars(&clips);
        assert_eq!(s.kind.as_deref(), Some("running"));
        assert_eq!(s.tool_name.as_deref(), Some("Bash"));

        let mut dclips = BTreeMap::new();
        dclips.insert(
            "claude_hook".to_string(),
            json!({"count": 2, "valid_until": "2026-12-12T04:10:00Z"}),
        );
        let (cnt, vu) = materialize_delegation_scalars(&dclips);
        assert_eq!(cnt, 2);
        assert!(vu.is_some());
    }

    fn exit(run: &str) -> Value {
        json!({
            "authority_class": "exact_process_exit", "provider": "omp", "session_id": "s1", "run_id": run,
            "state": "ended", "end_reason": "process_gone", "process_role": "provider", "pid": 7,
            "process_start_time": "t", "boot_id": "b", "source": "omp_helm_scan",
            "observed_at": "2027-01-01T00:00:00Z",
        })
    }

    fn report(runs: &[Value]) -> PreparedHeartbeatEvidence {
        prepare_heartbeat_evidence(Some(&json!({
            "schema_version": 3,
            "run": runs,
            "process_snapshot_scopes": [{
                "scope": "managed_state_files", "source": "managed_provider_scan", "complete": true,
                "machine_boot_id": "b",
            }],
        })))
    }

    #[test]
    fn a_fact_needs_nothing_but_itself() {
        let prepared = report(&[exit("r1")]);
        assert_eq!(prepared.error, None);
        let [fact] = &prepared.facts[..] else { panic!("{prepared:?}") };
        assert_eq!((fact.subject_key.as_str(), fact.source_epoch.as_str()), ("run:r1", "r1"));
        assert_eq!(fact.evidence_hash, crate::heads::canonical_evidence_hash(&exit("r1")));
    }

    #[test]
    fn one_unusable_fact_does_not_cost_the_others() {
        let mut alive = exit("r1");
        alive["state"] = json!("running");
        let prepared = report(&[alive, exit("r2")]);
        assert!(prepared.error.is_some());
        assert_eq!(prepared.facts.len(), 1);
        assert_eq!(prepared.facts[0].subject_key, "run:r2");
    }

    #[test]
    fn an_exit_counts_only_with_a_complete_scan_of_the_same_boot() {
        let mut other_boot = exit("r1");
        other_boot["boot_id"] = json!("before the restart");
        assert!(report(&[other_boot]).facts.is_empty());
    }

    #[test]
    fn a_report_with_too_many_facts_is_refused_whole() {
        let runs: Vec<Value> = (0..=MAX_REDUCER_FACTS).map(|n| exit(&n.to_string())).collect();
        assert_eq!(report(&runs).status, "oversize_evidence");
    }
}
