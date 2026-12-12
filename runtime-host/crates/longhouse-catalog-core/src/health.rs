//! Pure health and telemetry aggregation rules for `catalogd --reader`.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

use crate::is_active_projector;

pub const UNSERVED_RENDER_AFTER_SECS: i64 = 120;
pub const CHURN_SOURCE_REPLACEMENTS_PER_HOUR: i64 = 10;
pub const CHURN_RETIRED_RAW_BYTES_PER_DAY: i64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ChurnSourceRow {
    pub machine_id: String,
    pub provider: String,
    pub opaque_source_id: String,
    pub replacements: i64,
}

#[derive(Debug, Clone)]
pub struct ChurnDayRow {
    pub provider: String,
    pub replacements: i64,
    pub retired_raw_bytes: i64,
}

pub fn compute_churn_health(per_source: &[ChurnSourceRow], day_rows: &[ChurnDayRow]) -> Value {
    let mut replacements_hour: BTreeMap<String, i64> = BTreeMap::new();
    let mut storms: Vec<Value> = Vec::new();
    for row in per_source {
        *replacements_hour.entry(row.provider.clone()).or_insert(0) += row.replacements;
        if row.replacements > CHURN_SOURCE_REPLACEMENTS_PER_HOUR {
            storms.push(json!({
                "machine_id": row.machine_id,
                "provider": row.provider,
                "opaque_source_id": row.opaque_source_id,
                "replacements": row.replacements,
            }));
        }
    }
    let max_source = per_source.first().map(|r| r.replacements).unwrap_or(0);
    let mut replacements_day = Map::new();
    let mut retired_day = Map::new();
    let mut retired_total: i64 = 0;
    for row in day_rows {
        replacements_day.insert(row.provider.clone(), json!(row.replacements));
        retired_day.insert(row.provider.clone(), json!(row.retired_raw_bytes));
        retired_total += row.retired_raw_bytes;
    }
    let ok = storms.is_empty() && retired_total <= CHURN_RETIRED_RAW_BYTES_PER_DAY;
    storms.truncate(10);
    json!({
        "ok": ok,
        "source_replacements_per_hour_limit": CHURN_SOURCE_REPLACEMENTS_PER_HOUR,
        "retired_raw_bytes_per_day_limit": CHURN_RETIRED_RAW_BYTES_PER_DAY,
        "replacements_last_hour": replacements_hour,
        "max_source_replacements_last_hour": max_source,
        "storming_sources": storms,
        "replacements_last_day": replacements_day,
        "retired_raw_bytes_last_day": retired_day,
        "retired_raw_bytes_last_day_total": retired_total,
    })
}

#[derive(Debug, Clone)]
pub struct UnservedRenderRow {
    pub session_id: String,
    pub objects: i64,
    pub events: i64,
    pub oldest_age_seconds: i64,
}

pub fn compute_unserved_render_health(rows: &[UnservedRenderRow]) -> Value {
    let object_count: i64 = rows.iter().map(|r| r.objects).sum();
    let event_count: i64 = rows.iter().map(|r| r.events).sum();
    let oldest_age_seconds = rows.first().map(|r| r.oldest_age_seconds);
    let session_ids: Vec<&str> = rows
        .iter()
        .take(20)
        .map(|r| r.session_id.as_str())
        .collect();
    json!({
        "after_seconds": UNSERVED_RENDER_AFTER_SECS,
        "session_count": rows.len(),
        "object_count": object_count,
        "event_count": event_count,
        "oldest_age_seconds": oldest_age_seconds,
        "session_ids": session_ids,
    })
}

#[derive(Debug, Clone)]
pub struct TelemetryCounters {
    pub raw_count: i64,
    pub raw_bytes: i64,
    pub raw_source_bytes: i64,
    pub render_count: i64,
    pub render_bytes: i64,
    pub media_count: i64,
    pub media_bytes: i64,
    pub search_projector_rows: i64,
    pub search_projector_lagging: i64,
    pub search_projector_failed: i64,
    pub search_projector_claimed: i64,
}

#[derive(Debug, Clone)]
pub struct StuckProjectorRow {
    pub projector: String,
    pub status: String,
    pub rows: i64,
    pub oldest_updated_at: Option<String>,
}

pub fn compute_telemetry_summary(
    counters: &TelemetryCounters,
    stuck: &[StuckProjectorRow],
    commit_seq: i64,
    observed_at_iso: &str,
) -> Value {
    let mut projectors = Vec::new();
    if counters.search_projector_rows > 0 {
        projectors.push(json!({
            "projector": "search-v2",
            "lagging": counters.search_projector_lagging,
            "failed": counters.search_projector_failed,
            "claimed": counters.search_projector_claimed,
            "oldest_lag_updated_at": Value::Null,
        }));
    }
    let stuck_json: Vec<Value> = stuck
        .iter()
        .map(|row| {
            json!({
                "projector": row.projector,
                "status": row.status,
                "rows": row.rows,
                "oldest_updated_at": row.oldest_updated_at,
                "retired": !is_active_projector(&row.projector),
            })
        })
        .collect();

    json!({
        "stuck_projectors": stuck_json,
        "objects": {
            "raw": {
                "count": counters.raw_count,
                "bytes": counters.raw_bytes,
                "source_bytes": counters.raw_source_bytes,
            },
            "render": {
                "count": counters.render_count,
                "bytes": counters.render_bytes,
            },
            "media": {
                "count": counters.media_count,
                "bytes": counters.media_bytes,
            },
        },
        "projectors": projectors,
        "commit_seq": commit_seq.to_string(),
        "observed_at": observed_at_iso,
    })
}

pub const MACHINE_HEALTH_RAW_MAX_BYTES: usize = 32 * 1024;

pub const MACHINE_HEALTH_RAW_FIELDS: &[&str] = &[
    "archive_backlog",
    "history_import",
    "last_ship_error_kind",
    "last_ship_error_message",
    "managed_launch_recovery",
    "resource_usage",
    "runtime_event_outbox",
    "ship_attempts_10m",
    "ship_connect_errors_10m",
    "ship_rate_limited_10m",
    "ship_retryable_client_errors_10m",
    "ship_server_errors_10m",
    "ship_successes_10m",
    "shipping_progress",
    "storage_v2_outbox",
    "update",
];

/// Project and cap a heartbeat's `raw_json` identically to `_machine_health_heartbeat_dto`.
pub fn project_machine_health_raw_json(raw_json: Option<&str>) -> String {
    let parsed = raw_json
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default();

    let mut projected = serde_json::Map::new();
    for &key in MACHINE_HEALTH_RAW_FIELDS {
        if let Some(val) = parsed.get(key) {
            projected.insert(key.to_string(), val.clone());
        }
    }

    let encode = |map: &serde_json::Map<String, Value>| -> String {
        serde_json::to_string(&Value::Object(map.clone())).unwrap_or_else(|_| "{}".into())
    };

    let mut encoded = encode(&projected);
    if encoded.len() > MACHINE_HEALTH_RAW_MAX_BYTES {
        projected.remove("archive_backlog");
        encoded = encode(&projected);
    }
    if encoded.len() > MACHINE_HEALTH_RAW_MAX_BYTES {
        projected.insert("history_import".into(), json!({"state": "unavailable"}));
        encoded = encode(&projected);
    }
    if encoded.len() > MACHINE_HEALTH_RAW_MAX_BYTES {
        encoded = "{}".into();
    }
    encoded
}

/// Mirrors `zerg.catalogd.store_mixins._common.runtime_failure_facts`:
/// Converts hook-reported `provider_failures` in `runtime_meta_json` into `step.api_error` facts.
pub fn runtime_failure_facts(runtime_meta: Option<&str>) -> Vec<Value> {
    let Some(raw) = runtime_meta else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(failures) = parsed.get("provider_failures").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut facts = Vec::new();
    for failure in failures {
        let Some(obj) = failure.as_object() else {
            continue;
        };
        let Some(at_val) = obj.get("at") else {
            continue;
        };
        if at_val.is_null() || at_val.as_str() == Some("") {
            continue;
        }
        let Some(err_val) = obj.get("error") else {
            continue;
        };
        if err_val.is_null() || err_val.as_str() == Some("") {
            continue;
        }
        let mut payload = serde_json::Map::new();
        for key in ["error", "details", "error_type"] {
            if let Some(v) = obj.get(key) {
                let truthy = match v {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                    Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
                };
                if truthy {
                    payload.insert(key.to_string(), v.clone());
                }
            }
        }
        payload.insert("terminal".to_string(), Value::Bool(true));
        payload.insert("source".to_string(), Value::String("hook".to_string()));
        let at_str = match at_val {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        facts.push(json!({
            "kind": "step.api_error",
            "at": at_str,
            "source_epoch": "hook",
            "source_position": Value::Null,
            "payload": Value::Object(payload),
            "commit_seq": "0",
        }));
    }
    facts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_health_raw_json_projects_and_caps_at_32k() {
        assert_eq!(project_machine_health_raw_json(None), "{}");
        let small = r#"{"update":{"ok":true},"ignored_field":123,"ship_attempts_10m":5}"#;
        assert_eq!(
            project_machine_health_raw_json(Some(small)),
            r#"{"ship_attempts_10m":5,"update":{"ok":true}}"#
        );
        let huge_backlog = format!(
            r#"{{"archive_backlog":"{}","update":{{"v":1}}}}"#,
            "x".repeat(40_000)
        );
        assert_eq!(
            project_machine_health_raw_json(Some(&huge_backlog)),
            r#"{"update":{"v":1}}"#
        );
        let huge_history = format!(
            r#"{{"history_import":"{}","update":{{"v":1}}}}"#,
            "y".repeat(40_000)
        );
        assert_eq!(
            project_machine_health_raw_json(Some(&huge_history)),
            r#"{"history_import":{"state":"unavailable"},"update":{"v":1}}"#
        );
        let huge_other = format!(r#"{{"resource_usage":"{}"}}"#, "z".repeat(40_000));
        assert_eq!(project_machine_health_raw_json(Some(&huge_other)), "{}");
    }

    #[test]
    fn churn_health_flags_storm_and_byte_budget() {
        let ok = compute_churn_health(&[], &[]);
        assert_eq!(ok["ok"], json!(true));
        assert_eq!(ok["max_source_replacements_last_hour"], json!(0));

        let storm = compute_churn_health(
            &[ChurnSourceRow {
                machine_id: "m1".into(),
                provider: "cursor".into(),
                opaque_source_id: "s1".into(),
                replacements: 11,
            }],
            &[],
        );
        assert_eq!(storm["ok"], json!(false));
        assert_eq!(storm["storming_sources"].as_array().unwrap().len(), 1);
    }
}
