//! Pure functional domain logic for typed state head projection, storage/live catalog merging,
//! runtime failure facts, and UTF-8 byte truncation.
//!
//! Mirrors:
//! - `zerg.catalogd.state_writer.heads_from_typed_state`
//! - `zerg.catalogd.store_mixins._common.runtime_failure_facts`
//! - `zerg.catalogd.store_mixins._session_facts` (`_storage_catalog_compat_row`,
//!   `_merge_storage_catalog_row`, `_storage_card_compat_row`)

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

use crate::launch::canonical_json_compact;
use crate::time::{format_python_utc_iso, parse_sqlite_utc};
use crate::title::sanitize_timeline_title;
use chrono::{DateTime, SecondsFormat, Utc};

pub const MAX_HEADS_PER_FAMILY: i64 = 2_048;
pub const SHADOW_STATE_HEALTH_SAMPLE_LIMIT: usize = 100;
pub const SHADOW_STATE_HEALTH_WINDOW_SECS: i64 = 15 * 60;
pub const SESSION_CONNECTION_LIMIT: usize = 1;
pub const CONTROL_LEASE_TTL_SECS: i64 = 15 * 60;
/// How long a machine's word that a session is running counts
/// (`live_session_state.activity_asserted_at`). It is withdrawn by the machine
/// or ends with its connection long before this; the limit is for a claim both
/// ends lost track of, and for readers whose stream has died. A report renews
/// one at half of this.
pub const VOUCH_SECS: i64 = 10 * 60;
/// A vague terminal provider error written during a machine sleep, or within
/// this long after its wake, is served as `machine_slept` and stamped when the
/// machine slept rather than when the provider wrote the line (the 2026-12-09
/// line landed seven minutes after the reply was cut).
pub const SLEEP_ERROR_AFTER_WAKE_SECS: i64 = 120;

pub const LATEST_PROVIDER_FACT_LIMITS: &[(&str, i64)] = &[
    ("session.recap", 1),
    ("session.goal", 1),
    ("session.title", 1),
    ("step.usage", 1),
    ("session.cost", 1),
    ("session.permission_mode", 1),
    ("session.worktree", 1),
    ("delegation.waiting", 1),
    ("turn.duration", 1),
    ("turn.end", 1),
    ("turn.pending_background", 1),
    ("step.api_error", 1),
    ("delegation.scheduled", 32),
    ("session.checklist", 64),
    ("delegation.background", 32),
    ("delegation.task_notification", 64),
];

pub const COMPACT_DELEGATION_PROVIDER_FACT_LIMITS: &[(&str, i64)] = &[
    ("session.goal", 1),
    ("delegation.waiting", 1),
    ("turn.duration", 1),
    ("turn.end", 1),
    ("turn.pending_background", 1),
    ("step.usage", 1),
    ("step.api_error", 1),
    ("delegation.background", 32),
    ("delegation.task_notification", 64),
];

const CANONICAL_TIMESTAMP_FIELDS: &[&str] = &[
    "observed_at",
    "valid_until",
    "source_mtime",
    "hook_observed_at",
    "claimed_at",
    "response_at",
];

fn canonicalize_evidence_value(value: &Value, field: Option<&str>) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for k in keys {
                out.insert(
                    k.clone(),
                    canonicalize_evidence_value(&map[k], Some(k.as_str())),
                );
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| canonicalize_evidence_value(v, field))
                .collect(),
        ),
        Value::String(s) if field.map_or(false, |f| CANONICAL_TIMESTAMP_FIELDS.contains(&f)) => {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                Value::String(
                    dt.with_timezone(&Utc)
                        .to_rfc3339_opts(SecondsFormat::Micros, true),
                )
            } else {
                Value::String(s.clone())
            }
        }
        other => other.clone(),
    }
}

pub fn canonical_value_json(value: &Value) -> String {
    let normalized = canonicalize_evidence_value(value, None);
    canonical_json_compact(&normalized)
}

pub fn canonical_evidence_hash(value: &Value) -> String {
    let encoded = canonical_value_json(value);
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn opt_iso_utc(raw: Option<&str>) -> Value {
    match raw.and_then(parse_sqlite_utc) {
        Some(dt) => Value::String(format_python_utc_iso(dt).replace("+00:00", "Z")),
        None => Value::Null,
    }
}

#[derive(Debug, Clone)]
pub struct TypedStateRow {
    pub updated_commit_seq: i64,
    pub activity_run_id: Option<String>,
    pub activity_sources_json: Option<String>,
    pub delegation_run_id: Option<String>,
    pub delegation_sources_json: Option<String>,
    pub delegation_edges_json: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TypedConnectionRow {
    pub run_id: String,
    pub provider: Option<String>,
    pub adapter_connection_id: Option<String>,
    pub lease_generation: Option<String>,
    pub state: Option<String>,
    pub released_at: Option<String>,
    pub control_source: Option<String>,
    pub control_state: Option<String>,
    pub control_observed_at: Option<String>,
    pub control_lease_ttl_ms: Option<i64>,
    pub control_terminal_attached: Option<i64>,
    pub control_granted_ops_json: Option<String>,
    pub control_valid_until: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TypedResumeRow {
    pub contract_state: Option<String>,
    pub provider: Option<String>,
    pub provider_session_id: Option<String>,
    pub cwd: Option<String>,
    pub unavailable_reason: Option<String>,
    pub observed_at: Option<String>,
    pub valid_until: Option<String>,
    pub source: Option<String>,
    pub evidence_hash: Option<String>,
    pub updated_commit_seq: i64,
    pub updated_at: Option<String>,
}

/// Mirrors `zerg.catalogd.state_writer.heads_from_typed_state`.
pub fn heads_from_typed_state(
    session_id: &str,
    state_row: Option<&TypedStateRow>,
    connection_rows: &[TypedConnectionRow],
    resume_row: Option<&TypedResumeRow>,
) -> Vec<Value> {
    let mut heads: Vec<Value> = Vec::new();
    let state_seq = state_row.map(|s| s.updated_commit_seq).unwrap_or(0);

    if let Some(st) = state_row {
        if let Some(ref raw_act) = st.activity_sources_json {
            if let Ok(Value::Object(act_clips)) = serde_json::from_str::<Value>(raw_act) {
                for (source, clip_val) in &act_clips {
                    let Some(clip) = clip_val.as_object() else {
                        continue;
                    };
                    let run_id = clip
                        .get("run_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or(st.activity_run_id.as_deref())
                        .unwrap_or("");
                    let authority_class = clip
                        .get("authority_class")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("provider_runtime");
                    let raw_kind = clip
                        .get("raw_kind")
                        .filter(|v| !v.is_null())
                        .or_else(|| clip.get("kind"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let mut value = json!({
                        "authority_class": authority_class,
                        "provider": clip.get("provider").cloned().unwrap_or(Value::Null),
                        "session_id": session_id,
                        "run_id": run_id,
                        "kind": clip.get("kind").cloned().unwrap_or(Value::Null),
                        "raw_kind": raw_kind,
                        "tool_name": clip.get("tool_name").cloned().unwrap_or(Value::Null),
                        "source": source,
                        "observed_at": clip.get("observed_at").cloned().unwrap_or(Value::Null),
                        "valid_until": clip.get("valid_until").cloned().unwrap_or(Value::Null),
                    });
                    if let Some(live_work) = clip.get("live_work").filter(|v| v.is_object()) {
                        value["live_work"] = live_work.clone();
                    }
                    let ev_hash = clip
                        .get("evidence_hash")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| canonical_evidence_hash(&value));
                    heads.push(json!({
                        "family": "activity",
                        "session_id": session_id,
                        "subject_key": format!("run:{run_id}"),
                        "source": source,
                        "source_epoch": run_id,
                        "evidence_hash": ev_hash,
                        "value": value,
                        "valid_until": clip.get("valid_until").cloned().unwrap_or(Value::Null),
                        "updated_commit_seq": state_seq,
                        "received_at": clip.get("received_at").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }

        let del_clips: Map<String, Value> = st
            .delegation_sources_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        for (source, clip_val) in &del_clips {
            let Some(clip) = clip_val.as_object() else {
                continue;
            };
            let run_id = clip
                .get("run_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .or(st.delegation_run_id.as_deref())
                .unwrap_or("");
            let mut val_map = Map::new();
            for (k, v) in clip {
                if k != "received_at" && k != "evidence_hash" {
                    val_map.insert(k.clone(), v.clone());
                }
            }
            let value = Value::Object(val_map);
            let ev_hash = clip
                .get("evidence_hash")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| canonical_evidence_hash(&value));
            heads.push(json!({
                "family": "delegation",
                "session_id": session_id,
                "subject_key": format!("run:{run_id}"),
                "source": source,
                "source_epoch": run_id,
                "evidence_hash": ev_hash,
                "value": value,
                "valid_until": clip.get("valid_until").cloned().unwrap_or(Value::Null),
                "updated_commit_seq": state_seq,
                "received_at": clip.get("received_at").cloned().unwrap_or(Value::Null),
            }));
        }

        if let Some(ref raw_edges) = st.delegation_edges_json {
            if let Ok(Value::Object(edges_map)) = serde_json::from_str::<Value>(raw_edges) {
                let mut registry_ids: HashSet<String> = HashSet::new();
                let mut registry_tool_ids: HashSet<String> = HashSet::new();
                for clip_val in del_clips.values() {
                    let Some(clip) = clip_val.as_object() else {
                        continue;
                    };
                    for key in ["items", "recent_items"] {
                        if let Some(arr) = clip.get(key).and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Some(obj) = item.as_object() {
                                    if let Some(id) = obj
                                        .get("id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        registry_ids.insert(id.to_string());
                                    }
                                    if let Some(tid) = obj
                                        .get("parent_tool_call_id")
                                        .and_then(|v| v.as_str())
                                        .filter(|s| !s.is_empty())
                                    {
                                        registry_tool_ids.insert(tid.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                for (agent_id, edge_val) in &edges_map {
                    let Some(edge) = edge_val.as_object() else {
                        continue;
                    };
                    if !del_clips.is_empty() {
                        let edge_item = edge.get("item").and_then(|v| v.as_object());
                        let item_id = edge_item.and_then(|m| m.get("id")).and_then(|v| v.as_str());
                        let tool_id = edge_item
                            .and_then(|m| m.get("parent_tool_call_id"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty());
                        let matched = item_id.map_or(false, |id| registry_ids.contains(id))
                            || tool_id.map_or(false, |tid| registry_tool_ids.contains(tid));
                        if !matched {
                            continue;
                        }
                    }
                    let run_id = edge
                        .get("run_id")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .or(st.delegation_run_id.as_deref())
                        .unwrap_or("");
                    let source = edge
                        .get("source")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("claude_hook");
                    let subject_key = edge
                        .get("subject_key")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("run:{run_id}:agent:{agent_id}"));
                    let mut val_map = Map::new();
                    for (k, v) in edge {
                        if k != "received_at" && k != "evidence_hash" && k != "subject_key" {
                            val_map.insert(k.clone(), v.clone());
                        }
                    }
                    let value = Value::Object(val_map);
                    let ev_hash = edge
                        .get("evidence_hash")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| canonical_evidence_hash(&value));
                    heads.push(json!({
                        "family": "delegation_lifecycle",
                        "session_id": session_id,
                        "subject_key": subject_key,
                        "source": source,
                        "source_epoch": run_id,
                        "evidence_hash": ev_hash,
                        "value": value,
                        "valid_until": Value::Null,
                        "updated_commit_seq": state_seq,
                        "received_at": edge.get("received_at").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }

    for conn in connection_rows {
        if conn.control_observed_at.is_none() || conn.released_at.is_some() {
            continue;
        }
        let conn_id = conn.adapter_connection_id.as_deref().unwrap_or("").trim();
        let gen = conn.lease_generation.as_deref().unwrap_or("").trim();
        let run_id = conn.run_id.trim();
        let Some(ttl_ms) = conn.control_lease_ttl_ms.filter(|&t| t > 0) else {
            continue;
        };
        if conn_id.is_empty() || gen.is_empty() || run_id.is_empty() {
            continue;
        }
        let granted_ops: Vec<Value> = conn
            .control_granted_ops_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let ctrl_source = conn
            .control_source
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("provider_control");
        let ctrl_state = conn
            .control_state
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(conn.state.as_deref());
        let obs_iso = opt_iso_utc(conn.control_observed_at.as_deref());
        if obs_iso.is_null() {
            continue;
        }
        let mut val_map = Map::new();
        val_map.insert("authority_class".into(), json!("provider_control"));
        val_map.insert("session_id".into(), json!(session_id));
        val_map.insert("run_id".into(), json!(run_id));
        val_map.insert("provider".into(), json!(conn.provider));
        val_map.insert("connection_id".into(), json!(conn_id));
        val_map.insert("lease_generation".into(), json!(gen));
        val_map.insert("state".into(), json!(ctrl_state));
        val_map.insert("lease_ttl_ms".into(), json!(ttl_ms));
        val_map.insert("granted_operations".into(), Value::Array(granted_ops));
        val_map.insert("observed_at".into(), obs_iso.clone());
        val_map.insert("source".into(), json!(ctrl_source));
        if let Some(term) = conn.control_terminal_attached {
            val_map.insert("terminal_attached".into(), json!(term != 0));
        }
        let value = Value::Object(val_map);
        let ev_hash = canonical_evidence_hash(&value);
        heads.push(json!({
            "family": "control",
            "session_id": session_id,
            "subject_key": format!("connection:{conn_id}:{gen}"),
            "source": ctrl_source,
            "source_epoch": gen,
            "evidence_hash": ev_hash,
            "value": value,
            "valid_until": opt_iso_utc(conn.control_valid_until.as_deref()),
            "updated_commit_seq": state_seq,
            "received_at": obs_iso,
        }));
    }

    if let Some(res) = resume_row {
        let obs_iso = opt_iso_utc(res.observed_at.as_deref());
        let val_until = opt_iso_utc(res.valid_until.as_deref());
        let src = res
            .source
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("managed_resume_contract_scan");
        let value = json!({
            "authority_class": "retained_launch_contract",
            "session_id": session_id,
            "contract_state": res.contract_state,
            "provider": res.provider,
            "provider_session_id": res.provider_session_id,
            "cwd": res.cwd,
            "unavailable_reason": res.unavailable_reason,
            "observed_at": obs_iso,
            "valid_until": val_until,
            "source": res.source,
        });
        let ev_hash = res
            .evidence_hash
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| canonical_evidence_hash(&value));
        heads.push(json!({
            "family": "continuation",
            "session_id": session_id,
            "subject_key": format!("resume:{session_id}"),
            "source": src,
            "source_epoch": "",
            "evidence_hash": ev_hash,
            "value": value,
            "valid_until": val_until,
            "updated_commit_seq": res.updated_commit_seq,
            "received_at": opt_iso_utc(res.updated_at.as_deref()),
        }));
    }

    heads
}

/// Mirrors `zerg.catalogd.store_mixins._common.runtime_failure_facts`.
pub fn runtime_failure_facts(runtime_meta: Option<&Value>) -> Vec<Value> {
    let Some(meta) = runtime_meta.and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let Some(failures) = meta.get("provider_failures").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut facts = Vec::new();
    for item in failures {
        let Some(f) = item.as_object() else { continue };
        let at_val = f
            .get("at")
            .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
        let err_val = f
            .get("error")
            .filter(|v| !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true));
        let (Some(at_v), Some(_)) = (at_val, err_val) else {
            continue;
        };
        let mut payload = Map::new();
        for key in [
            "error",
            "details",
            "error_type",
            "failure_class",
            "status_code",
            "error_id",
            "retry_attempt",
            "max_retries",
            "retry_in_ms",
            "provider",
        ] {
            if let Some(v) = f.get(key) {
                if !v.is_null() && v.as_str().map(|s| !s.is_empty()).unwrap_or(true) {
                    payload.insert(key.to_string(), v.clone());
                }
            }
        }
        let terminal = f.get("terminal").and_then(Value::as_bool).unwrap_or(true);
        payload.insert("terminal".to_string(), Value::Bool(terminal));
        let source = if f.get("source").and_then(Value::as_str) == Some("runtime") {
            "runtime"
        } else {
            "hook"
        };
        if !payload.contains_key("failure_class") {
            let code = f.get("error_type").and_then(Value::as_str);
            if let Some(class) = crate::runtime_events::failure_class_of_code(code) {
                payload.insert("failure_class".to_string(), json!(class));
            }
        }
        payload.insert("source".to_string(), json!(source));
        let at_str = at_v
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| at_v.to_string());
        facts.push(json!({
            "kind": "step.api_error",
            "at": at_str,
            "source_epoch": source,
            "source_position": Value::Null,
            "payload": Value::Object(payload),
            "commit_seq": "0",
        }));
    }
    facts
}

/// Mirrors `_storage_card_compat_row`.
pub fn storage_card_compat_row(
    session_id: &str,
    last_activity_at: Value,
    anchor_title: Option<&str>,
    first_user_message_preview: Option<&str>,
    user_messages: i64,
    assistant_messages: i64,
    tool_calls: i64,
    transcript_revision: i64,
    render_state: Option<&str>,
) -> Value {
    let title = anchor_title
        .and_then(|t| sanitize_timeline_title(Some(t), 6))
        .or_else(|| first_user_message_preview.and_then(|p| sanitize_timeline_title(Some(p), 6)));
    json!({
        "session_id": session_id,
        "last_activity_at": last_activity_at,
        "summary_title": title.map(|s| truncate_utf8(&s, 255)),
        "first_user_message_preview": first_user_message_preview.map(|s| truncate_utf8(s, 384)),
        "user_messages": user_messages,
        "assistant_messages": assistant_messages,
        "tool_calls": tool_calls,
        "transcript_revision": transcript_revision,
        "archive_state": if render_state == Some("ready") { "current" } else { "pending" },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_utf8_respects_char_boundaries() {
        let s = "hello 🚀 world";
        // 'hello ' is 6 bytes, '🚀' is 4 bytes (bytes 6..10)
        assert_eq!(truncate_utf8(s, 8), "hello ");
        assert_eq!(truncate_utf8(s, 10), "hello 🚀");
    }

    #[test]
    fn runtime_failure_facts_emits_api_error_entries() {
        let meta = json!({
            "provider_failures": [
                {"at": "2026-12-12T00:00:00Z", "error": "auth_failed", "details": "401"}
            ]
        });
        let facts = runtime_failure_facts(Some(&meta));
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0]["kind"], "step.api_error");
        assert_eq!(facts[0]["payload"]["terminal"], true);
        assert_eq!(facts[0]["payload"]["source"], "hook");
    }

    #[test]
    fn heads_from_typed_state_builds_activity_and_control_heads() {
        let st = TypedStateRow {
            updated_commit_seq: 42,
            activity_run_id: Some("run-1".into()),
            activity_sources_json: Some(
                json!({
                    "claude_hook": {
                        "provider": "claude",
                        "kind": "working",
                        "observed_at": "2026-12-12T00:00:00Z",
                        "valid_until": "2026-12-12T00:05:00Z",
                        "received_at": "2026-12-12T00:00:01Z"
                    }
                })
                .to_string(),
            ),
            delegation_run_id: None,
            delegation_sources_json: None,
            delegation_edges_json: None,
        };
        let heads = heads_from_typed_state("sid-1", Some(&st), &[], None);
        assert_eq!(heads.len(), 1);
        assert_eq!(heads[0]["family"], "activity");
        assert_eq!(heads[0]["subject_key"], "run:run-1");
        assert_eq!(heads[0]["updated_commit_seq"], 42);
    }
}
