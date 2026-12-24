//! Machine directory, health, summary, models, and archive-backlog routes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use longhouse_core::state_projector::{format_utc, parse_dt, project_catalog_session_facts};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::control_channel::ConnectedMachine;
use crate::http_util::{bool_field, i64_field, json_err, str_field};
use crate::routes_auth::authenticate_user;
use crate::AppState;

use super::{authorize_browser, normalize_iso_dt, DEFAULT_HEARTBEAT_STALE_SECS};

#[derive(Debug, Deserialize)]
pub struct MachinesSummaryQuery {
    pub days: Option<i64>,
    pub utc_offset_minutes: Option<i64>,
    pub timezone: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MachinesHealthQuery {
    pub device_id: Option<String>,
    pub status: Option<String>,
    pub limit: Option<usize>,
    pub stale_after_seconds: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct MachineModelsQuery {
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RefreshMachineModelsRequest {
    pub provider: Option<String>,
    pub force: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct ProbeMachineModelRequest {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateModelPreferencesRequest {
    pub provider: String,
    pub pinned: Option<Vec<String>>,
    pub last_selected: Option<UpdateLastSelectedModel>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateLastSelectedModel {
    pub device_id: String,
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredLastSelectedModel {
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ParsedModelPrefs {
    pinned: HashMap<String, Vec<String>>,
    last_selected: HashMap<String, StoredLastSelectedModel>,
}

const MAX_PINNED_PER_PROVIDER: usize = 30;
const MAX_LAST_SELECTED_SLOTS: usize = 100;
const NEW_MODEL_BADGE_DAYS: i64 = 14;
const MODEL_REFRESH_TIMEOUT: Duration = Duration::from_secs(20);
const MODEL_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// 13. Machines Directory, Health, Summary, Import-Status, Models & Backlog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DerivedMachineHealth {
    pub device_id: String,
    pub version: Option<String>,
    pub last_heartbeat_at: DateTime<Utc>,
    pub heartbeat_age_seconds: i64,
    pub stale_after_seconds: i64,
    pub is_stale: bool,
    pub is_offline: bool,
    pub status: String,
    pub status_reason: String,
    pub status_summary: String,
    pub reasons: Vec<String>,
    pub suggested_action_ids: Vec<String>,
    pub last_ship_at: Option<String>,
    pub last_ship_attempt_at: Option<String>,
    pub last_ship_result: Option<String>,
    pub last_ship_latency_ms: Option<i64>,
    pub last_ship_http_status: Option<i64>,
    pub last_ship_error_kind: Option<String>,
    pub last_ship_error_message: Option<String>,
    pub ship_attempts_1h: i64,
    pub ship_successes_1h: i64,
    pub ship_success_rate_1h: Option<f64>,
    pub ship_rate_limited_1h: i64,
    pub ship_server_errors_1h: i64,
    pub ship_payload_rejections_1h: i64,
    pub ship_payload_too_large_1h: i64,
    pub ship_retryable_client_errors_1h: i64,
    pub ship_connect_errors_1h: i64,
    pub ship_latency_p50_ms_1h: Option<i64>,
    pub ship_latency_p95_ms_1h: Option<i64>,
    pub ship_attempts_10m: i64,
    pub ship_successes_10m: i64,
    pub ship_rate_limited_10m: i64,
    pub ship_server_errors_10m: i64,
    pub ship_retryable_client_errors_10m: i64,
    pub ship_connect_errors_10m: i64,
    pub spool_pending: i64,
    pub spool_dead: i64,
    pub archive_repair: Value,
    pub runtime_event_outbox: Value,
    pub history_import: Value,
    pub resource_usage: Value,
    pub parse_errors_1h: i64,
    pub disk_free_bytes: Option<i64>,
    pub update_status: Value,
}

fn machine_update_summary(report: Option<&Value>, version: Option<&str>) -> Value {
    let Some(r) = report.filter(|v| v.as_object().is_some_and(|m| !m.is_empty())) else {
        return Value::Null;
    };
    let state = match (
        r["restart_required"].as_bool(),
        r["update_available"].as_bool(),
    ) {
        (Some(true), _) => "restart_pending",
        (_, Some(true)) => "available",
        (_, Some(false)) => "current",
        _ => str_field(r, "state").unwrap_or("unknown"),
    };
    json!({
        "state": state,
        "installed_version": str_field(r, "installed_version").or(version),
        "latest_version": str_field(r, "latest_version"),
        "staged_version": str_field(r, "staged_version"),
        "policy": str_field(r, "policy"),
        "pinned_version": str_field(r, "pinned_version"),
        "blocked_reason": str_field(r, "apply_blocked_reason").or_else(|| str_field(r, "blocked_reason")),
        "last_error": str_field(r, "last_error"),
        "checked_at": normalize_iso_dt(r.get("checked_at")),
    })
}

/// The engine's own report carried by a catalog heartbeat row (`raw_json`).
fn heartbeat_report(row: &Value) -> Value {
    row.get("raw_json")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn derive_machine_health(
    row: &Value,
    stale_after_seconds: i64,
    now: DateTime<Utc>,
) -> DerivedMachineHealth {
    let device_id = str_field(row, "device_id").unwrap_or("unknown").to_string();
    let version = str_field(row, "version").map(String::from);
    let last_hb = row
        .get("received_at")
        .and_then(|v| parse_dt(v, true))
        .unwrap_or(now);
    let age_secs = (now - last_hb).num_seconds().max(0);
    let is_stale = age_secs > stale_after_seconds;
    let is_offline = bool_field(row, "is_offline") || is_stale;

    // A catalog heartbeat row holds the scalar columns; everything else the
    // engine reported rides in `raw_json`, the bounded projection readers use.
    let report = heartbeat_report(row);
    let reported = |key: &str| report.get(key).filter(|v| v.is_object()).cloned();
    let update_status = machine_update_summary(report.get("update"), version.as_deref());
    let spool_pending = i64_field(row, "spool_pending").unwrap_or(0);
    let spool_dead = i64_field(row, "spool_dead").unwrap_or(0);
    let ship_attempts_1h = i64_field(row, "ship_attempts_1h").unwrap_or(0);
    let ship_successes_1h = i64_field(row, "ship_successes_1h").unwrap_or(0);
    let ship_success_rate_1h = if ship_attempts_1h > 0 {
        Some(((ship_successes_1h as f64 / ship_attempts_1h as f64) * 1000.0).round() / 1000.0)
    } else {
        None
    };
    let ship_server_errors_10m = i64_field(&report, "ship_server_errors_10m").unwrap_or(0);
    let ship_connect_errors_10m = i64_field(&report, "ship_connect_errors_10m").unwrap_or(0);
    let ship_rate_limited_10m = i64_field(&report, "ship_rate_limited_10m").unwrap_or(0);
    let parse_errors_1h = i64_field(row, "parse_errors_1h").unwrap_or(0);

    let outbox_error = report
        .pointer("/storage_v2_outbox/error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ship_stalled = report
        .pointer("/shipping_progress/stalled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stalled_secs = report
        .pointer("/shipping_progress/seconds_without_progress")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut reasons = Vec::new();
    let mut actions = Vec::new();
    let (status, status_reason, status_summary) = if is_offline {
        reasons.push("heartbeat_stale".to_string());
        actions.push("check_machine_agent".to_string());
        (
            "offline".to_string(),
            "heartbeat_stale".to_string(),
            format!("No heartbeat in {}s", age_secs),
        )
    } else if let Some(err) = outbox_error {
        reasons.push("storage_v2_outbox_unreadable".to_string());
        actions.push("inspect_storage_outbox".to_string());
        (
            "broken".to_string(),
            "storage_v2_outbox_unreadable".to_string(),
            format!("Durable upload queue unreadable: {err}"),
        )
    } else if spool_dead > 0 {
        reasons.push("spool_dead_letters".to_string());
        actions.push("inspect_spool".to_string());
        (
            "broken".to_string(),
            "spool_dead_letters".to_string(),
            format!("{spool_dead} failed upload(s) in dead-letter queue"),
        )
    } else if ship_stalled {
        reasons.push("ship_stalled".to_string());
        actions.push("inspect_transport".to_string());
        (
            "degraded".to_string(),
            "ship_stalled".to_string(),
            if stalled_secs > 0 {
                format!("No upload progress for {stalled_secs}s")
            } else {
                "Transcript uploads are stalled".to_string()
            },
        )
    } else if ship_server_errors_10m > 0 || ship_connect_errors_10m > 0 {
        reasons.push("recent_ship_errors".to_string());
        actions.push("check_network".to_string());
        (
            "degraded".to_string(),
            "recent_ship_errors".to_string(),
            "Recent transcript upload errors".to_string(),
        )
    } else if ship_rate_limited_10m > 0 {
        reasons.push("rate_limited".to_string());
        (
            "degraded".to_string(),
            "rate_limited".to_string(),
            "Uploads temporarily rate limited".to_string(),
        )
    } else {
        (
            "healthy".to_string(),
            "ok".to_string(),
            "Shipping normally".to_string(),
        )
    };

    DerivedMachineHealth {
        device_id,
        version,
        last_heartbeat_at: last_hb,
        heartbeat_age_seconds: age_secs,
        stale_after_seconds,
        is_stale,
        is_offline,
        status,
        status_reason,
        status_summary,
        reasons,
        suggested_action_ids: actions,
        last_ship_at: normalize_iso_dt(row.get("last_ship_at")),
        last_ship_attempt_at: normalize_iso_dt(row.get("last_ship_attempt_at")),
        last_ship_result: str_field(row, "last_ship_result").map(String::from),
        last_ship_latency_ms: i64_field(row, "last_ship_latency_ms"),
        last_ship_http_status: i64_field(row, "last_ship_http_status"),
        last_ship_error_kind: str_field(&report, "last_ship_error_kind").map(String::from),
        last_ship_error_message: str_field(&report, "last_ship_error_message").map(String::from),
        ship_attempts_1h,
        ship_successes_1h,
        ship_success_rate_1h,
        ship_rate_limited_1h: i64_field(row, "ship_rate_limited_1h").unwrap_or(0),
        ship_server_errors_1h: i64_field(row, "ship_server_errors_1h").unwrap_or(0),
        ship_payload_rejections_1h: i64_field(row, "ship_payload_rejections_1h").unwrap_or(0),
        ship_payload_too_large_1h: i64_field(row, "ship_payload_too_large_1h").unwrap_or(0),
        ship_retryable_client_errors_1h: i64_field(row, "ship_retryable_client_errors_1h")
            .unwrap_or(0),
        ship_connect_errors_1h: i64_field(row, "ship_connect_errors_1h").unwrap_or(0),
        ship_latency_p50_ms_1h: i64_field(row, "ship_latency_p50_ms_1h"),
        ship_latency_p95_ms_1h: i64_field(row, "ship_latency_p95_ms_1h"),
        ship_attempts_10m: i64_field(&report, "ship_attempts_10m").unwrap_or(0),
        ship_successes_10m: i64_field(&report, "ship_successes_10m").unwrap_or(0),
        ship_rate_limited_10m,
        ship_server_errors_10m,
        ship_retryable_client_errors_10m: i64_field(&report, "ship_retryable_client_errors_10m")
            .unwrap_or(0),
        ship_connect_errors_10m,
        spool_pending,
        spool_dead,
        // The engine reports its archive repair queue as `archive_backlog`.
        archive_repair: reported("archive_backlog").unwrap_or_else(|| json!({})),
        // Null, not `{}`, when an engine never measured these: readers tell
        // "not reported" apart from "reported nothing pending".
        runtime_event_outbox: reported("runtime_event_outbox").unwrap_or(Value::Null),
        history_import: reported("history_import").unwrap_or_else(|| json!({})),
        resource_usage: reported("resource_usage").unwrap_or(Value::Null),
        parse_errors_1h,
        disk_free_bytes: i64_field(row, "disk_free_bytes"),
        update_status,
    }
}

impl DerivedMachineHealth {
    fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("device_id".to_string(), json!(self.device_id));
        out.insert("version".to_string(), json!(self.version));
        out.insert(
            "last_heartbeat_at".to_string(),
            json!(format_utc(self.last_heartbeat_at)),
        );
        out.insert(
            "heartbeat_age_seconds".to_string(),
            json!(self.heartbeat_age_seconds),
        );
        out.insert(
            "stale_after_seconds".to_string(),
            json!(self.stale_after_seconds),
        );
        out.insert("is_stale".to_string(), json!(self.is_stale));
        out.insert("status".to_string(), json!(self.status));
        out.insert("status_reason".to_string(), json!(self.status_reason));
        out.insert("status_summary".to_string(), json!(self.status_summary));
        out.insert("reasons".to_string(), json!(self.reasons));
        out.insert(
            "suggested_action_ids".to_string(),
            json!(self.suggested_action_ids),
        );
        out.insert("last_ship_at".to_string(), json!(self.last_ship_at));
        out.insert(
            "last_ship_attempt_at".to_string(),
            json!(self.last_ship_attempt_at),
        );
        out.insert("last_ship_result".to_string(), json!(self.last_ship_result));
        out.insert(
            "last_ship_latency_ms".to_string(),
            json!(self.last_ship_latency_ms),
        );
        out.insert(
            "last_ship_http_status".to_string(),
            json!(self.last_ship_http_status),
        );
        out.insert(
            "last_ship_error_kind".to_string(),
            json!(self.last_ship_error_kind),
        );
        out.insert(
            "last_ship_error_message".to_string(),
            json!(self.last_ship_error_message),
        );
        out.insert("ship_attempts_1h".to_string(), json!(self.ship_attempts_1h));
        out.insert(
            "ship_successes_1h".to_string(),
            json!(self.ship_successes_1h),
        );
        out.insert(
            "ship_success_rate_1h".to_string(),
            json!(self.ship_success_rate_1h),
        );
        out.insert(
            "ship_rate_limited_1h".to_string(),
            json!(self.ship_rate_limited_1h),
        );
        out.insert(
            "ship_server_errors_1h".to_string(),
            json!(self.ship_server_errors_1h),
        );
        out.insert(
            "ship_payload_rejections_1h".to_string(),
            json!(self.ship_payload_rejections_1h),
        );
        out.insert(
            "ship_payload_too_large_1h".to_string(),
            json!(self.ship_payload_too_large_1h),
        );
        out.insert(
            "ship_retryable_client_errors_1h".to_string(),
            json!(self.ship_retryable_client_errors_1h),
        );
        out.insert(
            "ship_connect_errors_1h".to_string(),
            json!(self.ship_connect_errors_1h),
        );
        out.insert(
            "ship_latency_p50_ms_1h".to_string(),
            json!(self.ship_latency_p50_ms_1h),
        );
        out.insert(
            "ship_latency_p95_ms_1h".to_string(),
            json!(self.ship_latency_p95_ms_1h),
        );
        out.insert(
            "ship_attempts_10m".to_string(),
            json!(self.ship_attempts_10m),
        );
        out.insert(
            "ship_successes_10m".to_string(),
            json!(self.ship_successes_10m),
        );
        out.insert(
            "ship_rate_limited_10m".to_string(),
            json!(self.ship_rate_limited_10m),
        );
        out.insert(
            "ship_server_errors_10m".to_string(),
            json!(self.ship_server_errors_10m),
        );
        out.insert(
            "ship_retryable_client_errors_10m".to_string(),
            json!(self.ship_retryable_client_errors_10m),
        );
        out.insert(
            "ship_connect_errors_10m".to_string(),
            json!(self.ship_connect_errors_10m),
        );
        out.insert("spool_pending".to_string(), json!(self.spool_pending));
        out.insert("spool_dead".to_string(), json!(self.spool_dead));
        out.insert("archive_repair".to_string(), self.archive_repair.clone());
        out.insert(
            "runtime_event_outbox".to_string(),
            self.runtime_event_outbox.clone(),
        );
        out.insert("history_import".to_string(), self.history_import.clone());
        out.insert("resource_usage".to_string(), self.resource_usage.clone());
        out.insert("parse_errors_1h".to_string(), json!(self.parse_errors_1h));
        out.insert("disk_free_bytes".to_string(), json!(self.disk_free_bytes));
        out.insert("is_offline".to_string(), json!(self.is_offline));
        Value::Object(out)
    }
}

pub(super) fn derive_operations_by_provider(supports: &[String]) -> BTreeMap<String, Vec<String>> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for cap in supports {
        if let Some((provider, op)) = cap.split_once('.') {
            let p = provider.trim().to_ascii_lowercase();
            let o = op.trim().to_string();
            if !p.is_empty() && !o.is_empty() {
                let entry = map.entry(p).or_default();
                if !entry.contains(&o) {
                    entry.push(o);
                }
            }
        }
    }
    for ops in map.values_mut() {
        ops.sort();
    }
    map
}

/// One directory entry per machine: a device that has an enrollment or a live
/// control connection (a device token that only calls the API, such as a
/// service credential or canary, is not a machine: `include_tokenless=false`).
/// Rules the clients rely on:
/// - `launch` is the only input for launch eligibility and defaults; clients
///   must not re-derive it from `supports` or `control_operations_by_provider`,
///   which stay as raw evidence for diagnostics and scripts. The removed
///   `can_launch_codex`, `launchable_providers` and `launch_blocked_by` fields
///   must not come back. The `blocked_by` vocabulary is `control_down`,
///   `providers_not_ready`, `no_launch_support`, `engine_too_old`,
///   `auth_failed` and `runtime_unreachable`; do not add speculative variants.
///   `blocked_by` is null exactly when `providers` is non-empty, and
///   `default_provider` is Codex when offered, otherwise the first offered
///   provider (product policy, not model judgment).
/// - An offline entry never claims last-known capability or readiness: current
///   capability is live truth, and there is no last-known capability cache.
/// - `device_id` is an opaque routing identity. Clients never humanize or strip
///   it (never infer `studio` from `studio-canary`). An offline entry's
///   `machine_name` falls back to its `device_id`; there is no display-name
///   store, and renaming means enrolling a new machine (the Machine Agent
///   refuses to ship under a different device than the one its local history
///   was built under, `machine_identity_changed`).
/// - Offline is normal and gray (`off` tone), never red; red is only for a
///   fault someone must repair.
/// - Disposable QA, CI, benchmark and smoke identities must revoke their
///   credentials when done (benchmark credentials once leaked as durable
///   machines because their producer skipped revocation).
pub(crate) fn build_machine_directory_entry(
    device_id: &str,
    enrollment: Option<&Value>,
    connected: Option<&ConnectedMachine>,
) -> Value {
    let machine_name = connected
        .map(|c| c.machine_name.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            enrollment
                .and_then(|e| str_field(e, "machine_name").or_else(|| str_field(e, "device_name")))
        })
        .unwrap_or(device_id);
    let last_seen_at = connected.map(|c| c.connected_at.clone()).or_else(|| {
        enrollment
            .and_then(|e| normalize_iso_dt(e.get("last_used_at").or_else(|| e.get("last_seen_at"))))
    });

    if let Some(conn) = connected {
        let mut supports = conn.supports.clone();
        supports.sort();
        supports.dedup();
        let ops_by_provider = derive_operations_by_provider(&supports);
        let mut launch_providers = Vec::new();
        let mut unavailable = Vec::new();
        let mut providers = conn.console_providers();
        // With no launch adapter, say what is missing. On a working machine,
        // avoid listing every CLI the owner never installed.
        let no_adapter = providers.is_empty();
        if let Some(readiness) = conn.provider_readiness.as_object() {
            for provider in readiness.keys() {
                let Some(reason) = conn.launch_blocker(provider) else {
                    continue;
                };
                if (no_adapter || reason == "not_authenticated")
                    && crate::routes_session_chat::provider_supports_console(provider)
                {
                    providers.insert(provider.as_str());
                }
            }
        }
        for provider in providers {
            if let Some(reason) = conn.launch_blocker(provider) {
                unavailable.push(json!({"provider":provider,"reason":reason,
                    "remediation":conn.provider_readiness[provider]["remediation"]}));
            } else {
                launch_providers.push(json!({"provider": provider}));
            }
        }
        let default_provider = launch_providers
            .iter()
            .find(|p| p["provider"] == "codex")
            .or_else(|| launch_providers.first())
            .and_then(|p| p["provider"].as_str());
        let (blocked_by, status_tone, status_label) = if !launch_providers.is_empty() {
            (Value::Null, "live", "Ready")
        } else if !unavailable.is_empty() {
            (
                json!("providers_not_ready"),
                "attention",
                "Providers unavailable",
            )
        } else if supports.is_empty() {
            (
                json!("no_launch_support"),
                "attention",
                "Can't start sessions",
            )
        } else {
            (json!("no_launch_support"), "live", "Online")
        };
        json!({
            "device_id": device_id,
            "machine_name": machine_name,
            "online": true,
            "control_channel_status": "connected",
            "supports": supports,
            "control_operations_by_provider": ops_by_provider,
            "last_seen_at": last_seen_at,
            "engine_build": conn.engine_build,
            "connected_since": conn.connected_at,
            "provider_readiness": conn.provider_readiness,
            "launch": {
                "blocked_by": blocked_by,
                "providers": launch_providers,
                "default_provider": default_provider,
                "unavailable_providers": unavailable,
            },
            "status": {
                "tone": status_tone,
                "label": status_label,
                "hint": Value::Null,
                "quiet": false,
            },
        })
    } else {
        json!({
            "device_id": device_id,
            "machine_name": machine_name,
            "online": false,
            "control_channel_status": "disconnected",
            "supports": [],
            "control_operations_by_provider": {},
            "last_seen_at": last_seen_at,
            "engine_build": Value::Null,
            "connected_since": Value::Null,
            "provider_readiness": {},
            "launch": {
                "blocked_by": "control_down",
                "providers": [],
                "default_provider": Value::Null,
                "unavailable_providers": [],
            },
            "status": {
                "tone": "off",
                "label": "Offline",
                "hint": Value::Null,
                "quiet": false,
            },
        })
    }
}

async fn machines_directory_impl(state: AppState, owner_id: i64) -> Response {
    match fetch_machines_directory_body(&state, owner_id).await {
        Ok((body, _)) => Json(body).into_response(),
        Err(err) => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("catalogd enrolled machines read failed: {err}"),
        ),
    }
}

pub(crate) async fn fetch_machines_directory_body(
    state: &AppState,
    owner_id: i64,
) -> Result<(Value, i64), String> {
    let mut result = state
        .catalog
        .call(
            "machine.enrollment.list.v2",
            json!({"owner_id":owner_id,"include_tokenless":false}),
        )
        .await
        .map_err(|e| e.to_string())?;
    let commit_seq = i64_field(&result, "commit_seq").unwrap_or(0);
    let enrollments = result
        .get_mut("enrollments")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .unwrap_or_default();

    let connected_list = state.control_registry.list_for_owner(owner_id).await;
    let mut connected_by_id: HashMap<String, ConnectedMachine> = HashMap::new();
    for c in connected_list {
        connected_by_id.insert(c.device_id.clone(), c);
    }

    let mut enrolled_by_id: HashMap<String, Value> = HashMap::new();
    let mut all_ids: HashSet<String> = HashSet::new();
    for enr in enrollments {
        if let Some(did) = str_field(&enr, "device_id") {
            all_ids.insert(did.to_string());
            enrolled_by_id.insert(did.to_string(), enr);
        }
    }
    for did in connected_by_id.keys() {
        all_ids.insert(did.clone());
    }

    let mut machines: Vec<Value> = all_ids
        .into_iter()
        .map(|did| {
            build_machine_directory_entry(&did, enrolled_by_id.get(&did), connected_by_id.get(&did))
        })
        .collect();
    // Launchable, then connected but blocked, then offline; within a group by
    // case-insensitive name, then device id. Never by last-seen recency, so a
    // picker does not reshuffle when one machine reconnects. Clients may
    // preselect the last-used ready machine but must not reorder the list.
    machines.sort_by(|a, b| {
        let rank = |entry: &Value| -> u8 {
            let has_launch = entry
                .pointer("/launch/providers")
                .and_then(Value::as_array)
                .is_some_and(|p| !p.is_empty());
            let online = entry
                .get("online")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if has_launch {
                0
            } else if online {
                1
            } else {
                2
            }
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| {
                let an = str_field(a, "machine_name")
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let bn = str_field(b, "machine_name")
                    .unwrap_or("")
                    .to_ascii_lowercase();
                an.cmp(&bn)
            })
            .then_with(|| {
                let ad = str_field(a, "device_id").unwrap_or("");
                let bd = str_field(b, "device_id").unwrap_or("");
                ad.cmp(bd)
            })
    });
    Ok((json!({ "machines": machines }), commit_seq))
}

pub async fn timeline_machines_handler(State(state): State<AppState>, req: Request) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    machines_directory_impl(state, owner_id).await
}

pub async fn agents_machines_handler(State(state): State<AppState>, req: Request) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    machines_directory_impl(state, principal.owner_id).await
}

pub async fn agents_machines_health_handler(
    State(state): State<AppState>,
    Query(query): Query<MachinesHealthQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 100",
        );
    }
    let stale_after = query
        .stale_after_seconds
        .unwrap_or(DEFAULT_HEARTBEAT_STALE_SECS);
    if !(60..=86_400).contains(&stale_after) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "stale_after_seconds must be between 60 and 86400",
        );
    }

    let payload = match state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": principal.owner_id,
                "device_id": query.device_id,
                "recent_after": Value::Null,
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd machine health read failed: {err}"),
            );
        }
    };

    let now = Utc::now();
    let mut derived: Vec<DerivedMachineHealth> = payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| derive_machine_health(row, stale_after, now))
        .filter(|h| {
            query
                .status
                .as_deref()
                .map(|s| s.trim().eq_ignore_ascii_case(&h.status))
                .unwrap_or(true)
        })
        .collect();

    derived.sort_by(|a, b| {
        let rank = |s: &str| match s {
            "broken" => 0,
            "degraded" => 1,
            "offline" => 2,
            "healthy" => 3,
            _ => 4,
        };
        rank(&a.status)
            .cmp(&rank(&b.status))
            .then_with(|| b.last_heartbeat_at.cmp(&a.last_heartbeat_at))
    });

    let total = derived.len();
    let machines: Vec<Value> = derived
        .into_iter()
        .take(limit)
        .map(|h| h.to_json())
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "machines": machines,
            "total": total,
        })),
    )
        .into_response()
}

async fn machines_summary_impl(
    state: AppState,
    owner_id: i64,
    query: MachinesSummaryQuery,
) -> Response {
    let days = query.days.unwrap_or(14);
    if !(1..=30).contains(&days) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "days must be between 1 and 30",
        );
    }
    let timezone = match query
        .timezone
        .as_deref()
        .map(str::parse::<chrono_tz::Tz>)
        .transpose()
    {
        Ok(zone) => zone,
        Err(_) if query.utc_offset_minutes.is_some() => None,
        Err(_) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, "Unknown timezone"),
    };
    let utc_offset_minutes = query.utc_offset_minutes.unwrap_or(0);
    if !(-840..=840).contains(&utc_offset_minutes) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "utc_offset_minutes must be between -840 and 840",
        );
    }

    let enrollments = match state
        .catalog
        .call(
            "machine.enrollment.list.v2",
            json!({"owner_id": owner_id, "include_tokenless": false}),
        )
        .await
    {
        Ok(v) => v
            .get("enrollments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd enrolled machines read failed: {err}"),
            );
        }
    };

    let activity_payload = match state
        .catalog
        .call(
            "machine.activity.summary.v2",
            json!({
                "owner_id": owner_id,
                "days_back": days,
                "utc_offset_minutes": utc_offset_minutes,
                "timezone": timezone.map(|zone| zone.name()),
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd machine activity read failed: {err}"),
            );
        }
    };

    let observed_at = activity_payload
        .get("observed_at")
        .and_then(|v| parse_dt(v, true))
        .unwrap_or_else(Utc::now);
    // A machine is a device that has run a Machine Agent: connected now, or with
    // a heartbeat retained within 30 days. Before 2026-11-29 every unrevoked
    // token was listed, so four service credentials showed as dead machines; an
    // offline machine is last seen at its newest heartbeat, not its token use.
    let recent_after = format_utc(observed_at - ChronoDuration::days(30));

    let heartbeats_payload = state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": owner_id,
                "device_id": Value::Null,
                "recent_after": recent_after,
                "limit": 100,
                "include_tokenless": false,
            }),
        )
        .await
        .unwrap_or_else(|_| json!({"heartbeats": []}));

    let mut sync_by_device: HashMap<String, DerivedMachineHealth> = HashMap::new();
    for row in heartbeats_payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let h = derive_machine_health(row, DEFAULT_HEARTBEAT_STALE_SECS, observed_at);
        sync_by_device.insert(h.device_id.clone(), h);
    }

    let mut activity_by_device: HashMap<String, Value> = HashMap::new();
    for item in activity_payload
        .get("machines")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(did) = str_field(item, "device_id") {
            activity_by_device.insert(did.to_string(), item.clone());
        }
    }

    let local_now = observed_at + ChronoDuration::minutes(utc_offset_minutes);
    let last_day: NaiveDate = timezone.map_or_else(
        || local_now.date_naive(),
        |zone| observed_at.with_timezone(&zone).date_naive(),
    );
    let first_day: NaiveDate = last_day - ChronoDuration::days(days - 1);
    let calendar: Vec<String> = (0..days)
        .map(|off| {
            (first_day + ChronoDuration::days(off))
                .format("%Y-%m-%d")
                .to_string()
        })
        .collect();

    let connected_list = state.control_registry.list_for_owner(owner_id).await;
    let connected_by_id: HashMap<String, ConnectedMachine> = connected_list
        .into_iter()
        .map(|c| (c.device_id.clone(), c))
        .collect();

    let mut summaries = Vec::with_capacity(enrollments.len());
    for enr in &enrollments {
        let enr_did = str_field(enr, "device_id").unwrap_or("unknown");
        let dir = build_machine_directory_entry(enr_did, Some(enr), connected_by_id.get(enr_did));
        let did = str_field(&dir, "device_id").unwrap_or("unknown");
        let raw_act = activity_by_device.get(did);
        let mut by_day: HashMap<String, Map<String, Value>> = HashMap::new();
        if let Some(daily_arr) = raw_act
            .and_then(|a| a.get("daily"))
            .and_then(Value::as_array)
        {
            for entry in daily_arr {
                if let Some(d) = str_field(entry, "date") {
                    let bp = entry
                        .get("by_provider")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    by_day.insert(d.to_string(), bp);
                }
            }
        }
        let daily: Vec<Value> = calendar
            .iter()
            .map(|d| {
                let bp = by_day.get(d).cloned().unwrap_or_default();
                let total: i64 = bp.values().filter_map(Value::as_i64).sum();
                json!({
                    "date": d,
                    "total": total,
                    "by_provider": bp,
                })
            })
            .collect();

        let open_ids: Vec<String> = raw_act
            .and_then(|a| a.get("open_session_ids"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();

        let mut live_sessions: Vec<Value> = Vec::new();
        for chunk in open_ids.chunks(20) {
            let Ok(batch) = state
                .catalog
                .call(
                    "session.read.batch.v2",
                    json!({
                        "session_ids": chunk,
                        "owner_id": owner_id,
                    }),
                )
                .await
            else {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not read live sessions",
                );
            };
            let b_seq = i64_field(&batch, "commit_seq").unwrap_or(0);
            let b_obs = str_field(&batch, "observed_at")
                .map(String::from)
                .unwrap_or_else(|| format_utc(observed_at));
            for row in batch
                .get("sessions")
                .or_else(|| batch.get("rows"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let proj = project_catalog_session_facts(row, b_seq, &b_obs);
                if proj.session_state.working_set == "open" {
                    let cat = row.pointer("/facts/catalog").unwrap_or(&Value::Null);
                    let card = row.pointer("/facts/card").unwrap_or(&Value::Null);
                    let sid = str_field(cat, "session_id").unwrap_or("");
                    let title = str_field(card, "summary_title")
                        .or_else(|| str_field(cat, "anchor_title"))
                        .or_else(|| str_field(cat, "summary_title"))
                        .unwrap_or("");
                    live_sessions.push(json!({
                        "session_id": sid,
                        "title": title,
                        "project": str_field(cat, "project"),
                        "provider": str_field(cat, "provider"),
                        "last_activity_at": proj.last_activity_at,
                        "activity_state": proj.session_state.activity.state,
                    }));
                }
            }
        }
        // Counts come from the same served heads as the Timeline (only
        // `working_set == "open"`; the SQL open flag is a superset), so the two
        // never disagree. Show at most five live briefs.
        let live_count = live_sessions.len();
        live_sessions.truncate(5);

        let latest_session = raw_act
            .and_then(|a| a.get("latest"))
            .filter(|v| v.is_object())
            .map(|l| {
                json!({
                    "session_id": str_field(l, "session_id").unwrap_or(""),
                    "title": str_field(l, "title").unwrap_or(""),
                    "project": str_field(l, "project"),
                    "provider": str_field(l, "provider"),
                    "last_activity_at": normalize_iso_dt(l.get("last_activity_at")),
                    "activity_state": Value::Null,
                })
            });

        let sessions_started = raw_act
            .and_then(|a| i64_field(a, "sessions_started"))
            .unwrap_or(0);
        let top_projects = raw_act
            .and_then(|a| a.get("top_projects"))
            .cloned()
            .unwrap_or_else(|| json!([]));

        let sync_json = sync_by_device.get(did).map(|h| {
            let hist_state = h
                .history_import
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unavailable");
            json!({
                "reported_at": format_utc(h.last_heartbeat_at),
                "report_age_seconds": h.heartbeat_age_seconds,
                "stale": h.is_stale,
                "status": h.status,
                "status_reason": h.status_reason,
                "status_summary": h.status_summary,
                "engine_version": h.version,
                "last_upload_at": h.last_ship_at,
                "upload_p95_ms": h.ship_latency_p95_ms_1h,
                "waiting_uploads": h.spool_pending,
                "failed_uploads": h.spool_dead,
                "history": {
                    "state": hist_state,
                    "source_count": h.history_import.pointer("/inventory/source_count").cloned().unwrap_or(Value::Null),
                    "remaining_bytes": h.history_import.pointer("/progress/remaining_source_bytes").cloned().unwrap_or(Value::Null),
                    "remaining_records": h.history_import.pointer("/progress/remaining_records").cloned().unwrap_or(Value::Null),
                    "acknowledged_records": h.history_import.pointer("/progress/acknowledged_records").cloned().unwrap_or(Value::Null),
                },
                "update": if h.update_status.is_null() { Value::Null } else { h.update_status.clone() },
            })
        });

        // One status word and tone for every client (web, iOS, launch chooser).
        // Live work wins here; otherwise the Machine Agent's sync report decides.
        // Ordinary offline is gray (`off`); red (`fault`) is only for a sync
        // fault someone has to repair.
        let status_json = if live_count > 0 {
            json!({
                "tone": "live",
                "label": format!("{live_count} live"),
                "hint": Value::Null,
                "quiet": false,
            })
        } else if let Some(h) = sync_by_device.get(did) {
            match h.status.as_str() {
                "broken" => json!({
                    "tone": "fault",
                    "label": "Sync broken",
                    "hint": h.status_summary,
                    "quiet": false,
                }),
                "degraded" => json!({
                    "tone": "attention",
                    "label": "Sync degraded",
                    "hint": h.status_summary,
                    "quiet": false,
                }),
                "healthy" => json!({
                    "tone": "idle",
                    "label": "Idle",
                    "hint": Value::Null,
                    "quiet": false,
                }),
                _ => json!({
                    "tone": "off",
                    "label": "Offline",
                    "hint": Value::Null,
                    "quiet": sessions_started == 0,
                }),
            }
        } else {
            json!({
                "tone": "off",
                "label": "Offline",
                "hint": Value::Null,
                "quiet": sessions_started == 0,
            })
        };

        summaries.push(json!({
            "machine": dir,
            "activity": {
                "sessions_started": sessions_started,
                "daily": daily,
                "top_projects": top_projects,
                "latest_session": latest_session,
                "live_count": live_count,
                "live_sessions": live_sessions,
            },
            "sync": sync_json,
            "status": status_json,
        }));
    }

    (
        StatusCode::OK,
        Json(json!({
            "generated_at": format_utc(observed_at),
            "days": days,
            "utc_offset_minutes": utc_offset_minutes,
            "first_day": first_day.format("%Y-%m-%d").to_string(),
            "last_day": last_day.format("%Y-%m-%d").to_string(),
            "runtime_host_version": &state.host.build_info.version,
            "machines": summaries,
        })),
    )
        .into_response()
}

pub async fn timeline_machines_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<MachinesSummaryQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    machines_summary_impl(state, owner_id, query).await
}

pub async fn agents_machines_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<MachinesSummaryQuery>,
    req: Request,
) -> Response {
    if let Some(token) = req
        .headers()
        .get("x-agents-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| s.starts_with("zms_"))
    {
        if req.method() != axum::http::Method::GET {
            return json_err(StatusCode::FORBIDDEN, "summary token requires GET");
        }
        let Some(owner_id) = crate::routes_utility::machine_summary_owner(&state, token) else {
            return json_err(StatusCode::UNAUTHORIZED, "invalid machine summary token");
        };
        return machines_summary_impl(state, owner_id, query).await;
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    machines_summary_impl(state, principal.owner_id, query).await
}

const CANONICAL_EFFORT_ORDER: &[&str] = &[
    "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "auto",
];

fn effort_rank(level: &str) -> usize {
    CANONICAL_EFFORT_ORDER
        .iter()
        .position(|&c| c == level)
        .unwrap_or(CANONICAL_EFFORT_ORDER.len())
}

pub(super) fn is_known_effort(level: &str) -> bool {
    CANONICAL_EFFORT_ORDER.contains(&level)
}

fn is_multi_upstream_harness(harness: &str) -> bool {
    matches!(
        harness.trim().to_ascii_lowercase().as_str(),
        "omp" | "pi" | "opencode"
    )
}

fn is_variant_effort_harness(harness: &str) -> bool {
    matches!(
        harness.trim().to_ascii_lowercase().as_str(),
        "antigravity" | "cursor"
    )
}

fn harness_effort_levels(harness: &str) -> &'static [&'static str] {
    match harness.trim().to_ascii_lowercase().as_str() {
        "claude" => &["low", "medium", "high", "xhigh", "max"],
        "codex" => &[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ],
        "omp" => &[
            "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
        ],
        "pi" => &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
        "opencode" => &[
            "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ],
        _ => &[],
    }
}

fn default_efforts_for_harness(harness: &str) -> Vec<String> {
    if harness.trim().eq_ignore_ascii_case("opencode") {
        return Vec::new();
    }
    harness_effort_levels(harness)
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn sort_efforts(levels: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in levels {
        let lvl = raw.trim().to_ascii_lowercase();
        if !lvl.is_empty() && seen.insert(lvl.clone()) {
            out.push(lvl);
        }
    }
    out.sort_by(|a, b| effort_rank(a).cmp(&effort_rank(b)).then_with(|| a.cmp(b)));
    out
}

fn filter_efforts_for_harness(
    harness: &str,
    levels: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let cleaned = sort_efforts(levels);
    if cleaned.is_empty() {
        return Vec::new();
    }
    if is_variant_effort_harness(harness) {
        return cleaned
            .into_iter()
            .filter(|l| matches!(l.as_str(), "low" | "medium" | "high" | "xhigh"))
            .collect();
    }
    let allowed = harness_effort_levels(harness);
    if allowed.is_empty() {
        return Vec::new();
    }
    cleaned
        .into_iter()
        .filter(|l| allowed.contains(&l.as_str()))
        .collect()
}

fn normalize_route_name(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let mapped = match t.as_str() {
        "amazon-bedrock" | "aws-bedrock" | "bedrock" => "bedrock",
        "google-vertex" | "vertex-ai" | "vertex" => "vertex",
        "google-gemini" | "google-ai-studio" | "google" | "gemini" => "google",
        "github-copilot" => "copilot",
        other => other,
    };
    Some(mapped.to_string())
}

fn is_known_route_prefix(prefix: &str) -> bool {
    matches!(
        prefix,
        "amazon-bedrock"
            | "aws-bedrock"
            | "bedrock"
            | "google-vertex"
            | "vertex-ai"
            | "vertex"
            | "google-gemini"
            | "google-ai-studio"
            | "google"
            | "gemini"
            | "openrouter"
            | "opencode-go"
            | "cursor"
            | "anthropic"
            | "openai"
            | "groq"
            | "xai"
            | "ollama"
            | "github-copilot"
            | "go"
            | "zai"
            | "z-ai"
            | "mistral"
            | "together"
            | "fireworks"
            | "azure"
            | "azure-openai"
            | "deepseek"
            | "cohere"
            | "perplexity"
    )
}

fn visible_route_for_harness(harness: &str, route: Option<&str>) -> Option<String> {
    let canonical = normalize_route_name(route)?;
    let h = harness.trim().to_ascii_lowercase();
    if is_multi_upstream_harness(&h) {
        return Some(canonical);
    }
    match h.as_str() {
        "claude" => matches!(canonical.as_str(), "bedrock" | "vertex").then_some(canonical),
        "codex" => (canonical != "openai").then_some(canonical),
        _ => None,
    }
}

fn strip_colon_effort(raw: &str) -> (&str, Option<String>) {
    if let Some((prefix, suffix)) = raw.rsplit_once(':') {
        let cand = suffix.trim().to_ascii_lowercase();
        let pref = prefix.trim();
        if !pref.is_empty() && is_known_effort(&cand) {
            return (pref, Some(cand));
        }
    }
    (raw, None)
}

fn strip_paren_effort(raw: &str) -> (&str, Option<String>) {
    let trimmed = raw.trim_end();
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(open_idx) = without_close.rfind('(') {
            let cand = without_close[open_idx + 1..].trim().to_ascii_lowercase();
            let base = without_close[..open_idx].trim();
            if !base.is_empty() && is_known_effort(&cand) {
                return (base, Some(cand));
            }
        }
    }
    (raw, None)
}

fn split_variant_effort(raw: &str, harness: &str) -> (String, Option<String>) {
    let text = raw.trim();
    if !is_variant_effort_harness(harness) {
        return (text.to_string(), None);
    }
    if let Some((base, suffix)) = text.rsplit_once('-') {
        let eff = suffix.trim().to_ascii_lowercase();
        let base_trim = base.trim();
        if !base_trim.is_empty() && matches!(eff.as_str(), "low" | "medium" | "high" | "xhigh") {
            return (base_trim.to_string(), Some(eff));
        }
    }
    (text.to_string(), None)
}

pub(super) struct ParsedModelRef {
    pub(super) base_model: String,
    pub(super) display_name: String,
    pub(super) display_route: Option<String>,
    pub(super) effort: Option<String>,
}

pub(super) fn parse_model_ref(
    harness: &str,
    raw_model: Option<&str>,
    raw_upstream: Option<&str>,
    raw_effort: Option<&str>,
) -> ParsedModelRef {
    let h = harness.trim().to_ascii_lowercase();
    let raw = raw_model.unwrap_or("").trim();
    let (s1, colon_effort) = strip_colon_effort(raw);
    let (stripped, paren_effort) = if h == "antigravity" || h.is_empty() {
        strip_paren_effort(s1)
    } else {
        (s1, None)
    };

    let explicit_route = normalize_route_name(raw_upstream);
    let mut extracted_route: Option<String> = None;
    let mut model_without_route = stripped;
    if let Some((first, rest)) = stripped.split_once('/') {
        let first_clean = first.trim().trim_start_matches('~').to_ascii_lowercase();
        let rest_trim = rest.trim();
        if !rest_trim.is_empty() {
            if let Some(ref exp) = explicit_route {
                if normalize_route_name(Some(&first_clean)).as_deref() == Some(exp.as_str()) {
                    extracted_route = Some(first_clean);
                    model_without_route = rest_trim;
                }
            } else if is_multi_upstream_harness(&h) || is_known_route_prefix(&first_clean) {
                extracted_route = Some(first_clean);
                model_without_route = rest_trim;
            }
        }
    }

    let upstream = explicit_route.or_else(|| normalize_route_name(extracted_route.as_deref()));
    let display_route = visible_route_for_harness(&h, upstream.as_deref());

    let explicit_effort = raw_effort
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let (variant_base, variant_effort) = if is_variant_effort_harness(&h)
        && explicit_effort.is_none()
        && colon_effort.is_none()
        && paren_effort.is_none()
    {
        split_variant_effort(model_without_route, &h)
    } else {
        (model_without_route.to_string(), None)
    };
    let effort = explicit_effort
        .or(colon_effort)
        .or(paren_effort)
        .or(variant_effort.clone());

    let visible_model = if display_route.is_some() {
        model_without_route
    } else {
        stripped
    };
    let base_for_name = if variant_effort.is_some() {
        variant_base.as_str()
    } else {
        visible_model
    };
    let (dn1, _) = strip_colon_effort(base_for_name);
    let (dn2, _) = strip_paren_effort(dn1);
    let display_name = if !dn2.trim().is_empty() {
        dn2.trim().to_string()
    } else {
        raw.to_string()
    };

    ParsedModelRef {
        base_model: base_for_name.to_string(),
        display_name,
        display_route,
        effort,
    }
}

fn strip_trailing_effort_from_label(label: &str) -> String {
    let mut cleaned = label.trim().to_string();
    // Strip parenthesized effort suffix like "Gemini Helium (High)" -> "Gemini Helium"
    if let Some((prefix, rest)) = cleaned.rsplit_once('(') {
        if let Some(inner) = rest.strip_suffix(')') {
            let low = inner.trim().to_ascii_lowercase();
            if matches!(
                low.as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "extra" | "max"
            ) {
                cleaned = prefix.trim().to_string();
            }
        }
    }
    // Strip trailing space-separated effort words like "Claude Opus 5.5 1M Extra High"
    for suffix in [" Extra High", " XHigh", " High", " Medium", " Low", " Max"] {
        if cleaned.len() > suffix.len()
            && cleaned[cleaned.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            cleaned = cleaned[..cleaned.len() - suffix.len()].trim().to_string();
            break;
        }
    }
    cleaned
}

fn parse_semver_tuple(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim().trim_start_matches('v');
    let candidate = trimmed
        .rsplit_once('/')
        .map(|(_, right)| right)
        .unwrap_or(trimmed);
    let mut parts = candidate.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch_raw = parts.next()?;
    let patch_digits: String = patch_raw
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let patch = patch_digits.parse::<u64>().ok()?;
    Some((major, minor, patch))
}

pub(super) fn cli_version_below(installed: &str, required: &str) -> bool {
    match (parse_semver_tuple(installed), parse_semver_tuple(required)) {
        (Some(inst), Some(req)) => inst < req,
        _ => false,
    }
}

fn extract_model_prefs(user: &Value) -> ParsedModelPrefs {
    let mut out = ParsedModelPrefs::default();
    let Some(mp) = user
        .get("prefs")
        .and_then(|p| p.get("model_prefs"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    if let Some(pinned_obj) = mp.get("pinned").and_then(Value::as_object) {
        for (prov, arr) in pinned_obj {
            if let Some(items) = arr.as_array() {
                let mut list = Vec::new();
                let mut seen = HashSet::new();
                for item in items {
                    if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if seen.insert(id.to_ascii_lowercase()) {
                            list.push(id.to_string());
                        }
                    }
                }
                if !list.is_empty() {
                    out.pinned.insert(prov.to_ascii_lowercase(), list);
                }
            }
        }
    }
    if let Some(last_obj) = mp.get("last_selected").and_then(Value::as_object) {
        for (key, val) in last_obj {
            if let Ok(parsed) = serde_json::from_value::<StoredLastSelectedModel>(val.clone()) {
                if !parsed.model.trim().is_empty() {
                    out.last_selected.insert(key.clone(), parsed);
                }
            }
        }
    }
    out
}

fn row_matches_pin(row: &Value, pin_lower: &str) -> bool {
    if row
        .get("model")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case(pin_lower))
    {
        return true;
    }
    if row
        .get("label")
        .and_then(Value::as_str)
        .is_some_and(|l| l.eq_ignore_ascii_case(pin_lower))
    {
        return true;
    }
    if let Some(variants) = row.get("effort_variants").and_then(Value::as_object) {
        if variants
            .values()
            .filter_map(Value::as_str)
            .any(|v| v.eq_ignore_ascii_case(pin_lower))
        {
            return true;
        }
    }
    // Match base slug for variant models (e.g. pin "gemini-helium" matches "gemini-helium-high")
    if let Some(model) = row.get("model").and_then(Value::as_str) {
        let lower = model.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix(pin_lower) {
            if matches!(rest, "-low" | "-medium" | "-high" | "-xhigh" | "-max") {
                return true;
            }
        }
    }
    false
}

fn is_new_model(
    first_seen_at: Option<&str>,
    last_used_at: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    if last_used_at.is_some() {
        return false;
    }
    let Some(ts) = first_seen_at else {
        return false;
    };
    let Some(dt) = DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.with_timezone(&Utc))
    else {
        return false;
    };
    dt >= now - ChronoDuration::days(NEW_MODEL_BADGE_DAYS)
}

pub(super) fn group_variant_model_rows(
    harness: &str,
    rows: Vec<Value>,
    preferred_default_effort: Option<&str>,
) -> Vec<Value> {
    if !is_variant_effort_harness(harness) || rows.is_empty() {
        return rows;
    }
    let preferred = preferred_default_effort
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut buckets: HashMap<String, Vec<(usize, String, &Value)>> = HashMap::new();
    for (idx, row) in rows.iter().enumerate() {
        let model = row.get("model").and_then(Value::as_str).unwrap_or("");
        let (base, eff_opt) = split_variant_effort(model, harness);
        if let Some(eff) = eff_opt {
            if !base.is_empty() {
                buckets
                    .entry(base.to_ascii_lowercase())
                    .or_default()
                    .push((idx, eff, row));
            }
        }
    }

    let mut merged_indices: HashSet<usize> = HashSet::new();
    let mut first_index_to_merged: HashMap<usize, Value> = HashMap::new();

    for entries in buckets.values() {
        let first_idx = entries[0].0;
        let first_model = entries[0]
            .2
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (base_slug, _) = split_variant_effort(first_model, harness);
        let mut variants: HashMap<String, String> = HashMap::new();
        let mut latest_used: Option<String> = None;
        let mut latest_used_effort: Option<String> = None;
        let mut source = "history".to_string();
        let mut dev_id = entries[0]
            .2
            .get("device_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut pretty_label: Option<String> = None;
        let mut tier: Option<String> = None;
        let mut description: Option<String> = None;
        let mut min_cli_version: Option<String> = None;
        let mut update_required = false;
        let mut first_seen_at: Option<String> = None;

        for (idx, eff, row) in entries {
            merged_indices.insert(*idx);
            let wire = row.get("model").and_then(Value::as_str).unwrap_or("");
            variants
                .entry(eff.clone())
                .or_insert_with(|| wire.to_string());
            if row.get("source").and_then(Value::as_str) == Some("machine") {
                source = "machine".to_string();
                if let Some(d) = row.get("device_id").and_then(Value::as_str) {
                    dev_id = d.to_string();
                }
            }
            if pretty_label.is_none() {
                if let Some(raw_lbl) = row.get("label").and_then(Value::as_str) {
                    let cleaned = strip_trailing_effort_from_label(raw_lbl);
                    if !cleaned.is_empty() && !cleaned.eq_ignore_ascii_case(wire) {
                        pretty_label = Some(cleaned);
                    }
                }
            }
            if tier.is_none() {
                tier = row.get("tier").and_then(Value::as_str).map(String::from);
            }
            if description.is_none() {
                description = row
                    .get("description")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if min_cli_version.is_none() {
                min_cli_version = row
                    .get("min_cli_version")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            if row
                .get("update_required")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                update_required = true;
            }
            if let Some(fs) = row.get("first_seen_at").and_then(Value::as_str) {
                if first_seen_at.as_deref().is_none_or(|cur| fs < cur) {
                    first_seen_at = Some(fs.to_string());
                }
            }
            if let Some(ts) = row.get("last_used_at").and_then(Value::as_str) {
                if latest_used.as_deref().is_none_or(|cur| ts > cur) {
                    latest_used = Some(ts.to_string());
                    latest_used_effort = Some(eff.clone());
                }
            }
        }

        let ordered_efforts = sort_efforts(variants.keys().cloned());
        let default_effort = if preferred
            .as_ref()
            .is_some_and(|p| ordered_efforts.contains(p))
        {
            preferred.clone().unwrap()
        } else if latest_used_effort
            .as_ref()
            .is_some_and(|p| ordered_efforts.contains(p))
        {
            latest_used_effort.unwrap()
        } else if ordered_efforts.iter().any(|e| e == "high") {
            "high".to_string()
        } else if ordered_efforts.iter().any(|e| e == "medium") {
            "medium".to_string()
        } else {
            ordered_efforts[0].clone()
        };
        let canonical_wire = variants
            .get(&default_effort)
            .cloned()
            .unwrap_or_else(|| first_model.to_string());
        let mut ev_map = Map::new();
        for lvl in &ordered_efforts {
            if let Some(w) = variants.get(lvl) {
                ev_map.insert(lvl.clone(), Value::String(w.clone()));
            }
        }
        first_index_to_merged.insert(
            first_idx,
            json!({
                "model": canonical_wire,
                "label": pretty_label.unwrap_or(base_slug),
                "source": source,
                "device_id": dev_id,
                "last_used_at": latest_used,
                "upstream_provider": Value::Null,
                "efforts": ordered_efforts,
                "default_effort": default_effort,
                "effort_variants": Value::Object(ev_map),
                "tier": tier,
                "description": description,
                "min_cli_version": min_cli_version,
                "update_required": update_required,
                "first_seen_at": first_seen_at,
            }),
        );
    }

    let mut out = Vec::with_capacity(rows.len());
    for (idx, row) in rows.into_iter().enumerate() {
        if let Some(merged) = first_index_to_merged.remove(&idx) {
            out.push(merged);
        } else if !merged_indices.contains(&idx) {
            out.push(row);
        }
    }
    out
}

fn provider_supported_on_machine(
    own_info: Option<&crate::control_channel::ConnectedMachine>,
    provider: &str,
) -> bool {
    let Some(info) = own_info else {
        return false;
    };
    if info.launch_blocker(provider).is_some() {
        return false;
    }
    if info
        .provider_models
        .as_object()
        .is_some_and(|m| m.contains_key(provider))
    {
        return true;
    }
    if !info.supports.is_empty() {
        let prefix = format!("{provider}.");
        if !info.supports.iter().any(|cap| cap.starts_with(&prefix)) {
            return false;
        }
    }
    true
}

async fn build_machine_models_payload(
    state: &AppState,
    owner_id: i64,
    user: &Value,
    device_id: &str,
    limit: i64,
) -> Value {
    // History only ranks and extends live machine models; catalog failure must not hide them.
    let history_providers: Map<String, Value> = state
        .catalog
        .call(
            "machine.models.list.v2",
            json!({
                "owner_id": owner_id,
                "device_id": device_id,
                "limit": limit,
            }),
        )
        .await
        .ok()
        .and_then(|v| v.get("providers").and_then(Value::as_object).cloned())
        .unwrap_or_default();

    let model_prefs = extract_model_prefs(user);
    let now = Utc::now();

    let own_info = state
        .control_registry
        .get_machine(owner_id, device_id)
        .await;
    let supports_refresh = own_info
        .as_ref()
        .is_some_and(|m| m.supports.iter().any(|s| s == "provider.models.refresh"));
    let supports_probe = own_info
        .as_ref()
        .is_some_and(|m| m.supports.iter().any(|s| s == "provider.probe_model"));

    let mut others: Vec<crate::control_channel::ConnectedMachine> = state
        .control_registry
        .list_for_owner(owner_id)
        .await
        .into_iter()
        .filter(|m| m.device_id != device_id)
        .collect();
    others.sort_by(|a, b| {
        let ka = if a.machine_name.is_empty() {
            &a.device_id
        } else {
            &a.machine_name
        };
        let kb = if b.machine_name.is_empty() {
            &b.device_id
        } else {
            &b.machine_name
        };
        ka.to_ascii_lowercase().cmp(&kb.to_ascii_lowercase())
    });

    let mut provider_names: std::collections::BTreeSet<String> =
        history_providers.keys().cloned().collect();
    if let Some(ref own) = own_info {
        if let Some(pm) = own.provider_models.as_object() {
            provider_names.extend(pm.keys().cloned());
        }
    }
    for info in &others {
        if let Some(pm) = info.provider_models.as_object() {
            for prov in pm.keys() {
                if provider_supported_on_machine(own_info.as_ref(), prov) {
                    provider_names.insert(prov.clone());
                }
            }
        }
    }

    let mut providers_out = Vec::new();
    for provider in provider_names {
        let history_rows: Vec<&Value> = history_providers
            .get(&provider)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().collect())
            .unwrap_or_default();
        let mut last_used_map: HashMap<String, &Value> = HashMap::new();
        for row in &history_rows {
            if let Some(m) = str_field(row, "model") {
                last_used_map.insert(m.to_ascii_lowercase(), row);
            }
        }

        let harness_efforts = default_efforts_for_harness(&provider);
        let multi_provider = is_multi_upstream_harness(&provider);
        let is_variant = is_variant_effort_harness(&provider);

        let own_prov = own_info
            .as_ref()
            .and_then(|m| m.provider_models.get(&provider))
            .and_then(Value::as_object);
        let cli_version: Option<String> = own_prov
            .and_then(|p| p.get("cli_version"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let catalog_fetched_at: Option<String> = own_prov
            .and_then(|p| p.get("fetched_at"))
            .and_then(|v| normalize_iso_dt(Some(v)));

        let mut default_val = Value::Null;
        let mut default_effort_opt: Option<String> = None;
        if let Some(raw_default) = own_prov
            .and_then(|p| p.get("default"))
            .and_then(Value::as_object)
        {
            let raw_model = raw_default
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_label = raw_default
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let raw_upstream = raw_default.get("upstream_provider").and_then(Value::as_str);
            let raw_effort = raw_default.get("effort").and_then(Value::as_str);
            let parsed =
                parse_model_ref(&provider, raw_model.or(raw_label), raw_upstream, raw_effort);
            let label = raw_label
                .map(strip_trailing_effort_from_label)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    if !parsed.display_name.is_empty() {
                        Some(parsed.display_name)
                    } else {
                        raw_model.map(String::from)
                    }
                });
            let filtered_def = parsed
                .effort
                .map(|e| filter_efforts_for_harness(&provider, [e]))
                .and_then(|v| v.into_iter().next());
            default_effort_opt = filtered_def.clone();
            if label.is_some() || filtered_def.is_some() {
                default_val = json!({
                    "model": raw_model,
                    "label": label.unwrap_or_else(|| "Default".to_string()),
                    "upstream_provider": parsed.display_route,
                    "effort": filtered_def,
                });
            }
        }

        let (listed_on, listed_rows): (String, Vec<Value>) = if let Some(arr) = own_prov
            .and_then(|p| p.get("models"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            (device_id.to_string(), arr.clone())
        } else {
            let mut borrowed = (device_id.to_string(), Vec::new());
            for info in &others {
                if let Some(arr) = info
                    .provider_models
                    .get(&provider)
                    .and_then(|v| v.get("models"))
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    borrowed = (info.device_id.clone(), arr.clone());
                    break;
                }
            }
            borrowed
        };

        let mut raw_rows: Vec<Value> = Vec::new();
        let mut seen_index: HashMap<(String, String), usize> = HashMap::new();

        let make_key = |wire_model: &str, parsed: &ParsedModelRef| -> (String, String) {
            if is_variant {
                (String::new(), wire_model.to_ascii_lowercase())
            } else {
                let bm = if parsed.base_model.is_empty() {
                    wire_model
                } else {
                    parsed.base_model.as_str()
                };
                (
                    parsed.display_route.clone().unwrap_or_default(),
                    bm.to_ascii_lowercase(),
                )
            }
        };

        let merge_or_append = |raw_rows: &mut Vec<Value>,
                               seen_index: &mut HashMap<(String, String), usize>,
                               entry: Value,
                               key: (String, String)| {
            if let Some(&existing_idx) = seen_index.get(&key) {
                if let Some(existing) = raw_rows[existing_idx].as_object_mut() {
                    let ex_src = existing.get("source").and_then(Value::as_str);
                    let en_src = entry.get("source").and_then(Value::as_str);
                    let ex_mod = existing.get("model").and_then(Value::as_str).unwrap_or("");
                    let en_mod = entry.get("model").and_then(Value::as_str).unwrap_or("");
                    if ex_src == Some("history")
                        && en_src == Some("history")
                        && !ex_mod.contains('/')
                        && en_mod.contains('/')
                    {
                        existing.insert("model".into(), json!(en_mod));
                    }
                    if let Some(cand_ts) = entry.get("last_used_at").and_then(Value::as_str) {
                        let cur_ts = existing.get("last_used_at").and_then(Value::as_str);
                        if cur_ts.is_none_or(|c| cand_ts > c) {
                            existing.insert("last_used_at".into(), json!(cand_ts));
                        }
                    }
                }
            } else {
                seen_index.insert(key, raw_rows.len());
                raw_rows.push(entry);
            }
        };

        for row in &listed_rows {
            let Some(wire_model) = row
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let parsed = parse_model_ref(
                &provider,
                Some(wire_model),
                row.get("upstream_provider").and_then(Value::as_str),
                row.get("default_effort").and_then(Value::as_str),
            );
            let key = make_key(wire_model, &parsed);
            let used = last_used_map.get(&wire_model.to_ascii_lowercase());
            let provider_label = row
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let label = if let Some(lbl) = provider_label {
                if is_variant {
                    lbl.to_string()
                } else {
                    strip_trailing_effort_from_label(lbl)
                }
            } else if !parsed.display_name.is_empty() {
                parsed.display_name.clone()
            } else {
                wire_model.to_string()
            };
            let raw_row_efforts: Vec<String> = row
                .get("efforts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let filtered = filter_efforts_for_harness(&provider, raw_row_efforts);
            let row_efforts = if !filtered.is_empty() {
                filtered
            } else {
                harness_efforts.clone()
            };
            let raw_def_eff = row
                .get("default_effort")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
            let mut row_def_eff = raw_def_eff.or_else(|| default_effort_opt.clone());
            if !row_efforts.is_empty() {
                if let Some(ref d) = row_def_eff {
                    if !row_efforts.contains(d) {
                        row_def_eff = None;
                    }
                }
            } else {
                row_def_eff = None;
            }
            let min_cli_version = row
                .get("min_cli_version")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let update_required = match (cli_version.as_deref(), min_cli_version.as_deref()) {
                (Some(inst), Some(req)) => cli_version_below(inst, req),
                _ => false,
            };
            let entry = json!({
                "model": wire_model,
                "label": label,
                "source": "machine",
                "device_id": &listed_on,
                "last_used_at": used.and_then(|u| normalize_iso_dt(u.get("last_used_at"))),
                "upstream_provider": parsed.display_route,
                "efforts": row_efforts,
                "default_effort": row_def_eff,
                "effort_variants": Value::Null,
                "tier": row.get("tier").cloned().unwrap_or(Value::Null),
                "description": row.get("description").cloned().unwrap_or(Value::Null),
                "min_cli_version": min_cli_version,
                "update_required": update_required,
                "first_seen_at": row.get("first_seen_at").cloned().unwrap_or(Value::Null),
            });
            merge_or_append(&mut raw_rows, &mut seen_index, entry, key);
        }

        for row in &history_rows {
            let Some(wire_model) = str_field(row, "model")
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('~'))
            else {
                continue;
            };
            let parsed = parse_model_ref(&provider, Some(wire_model), None, None);
            let key = make_key(wire_model, &parsed);
            let row_efforts = harness_efforts.clone();
            let mut row_def_eff = parsed.effort.clone().or_else(|| default_effort_opt.clone());
            if !row_efforts.is_empty() {
                if let Some(ref d) = row_def_eff {
                    if !row_efforts.contains(d) {
                        row_def_eff = None;
                    }
                }
            } else {
                row_def_eff = None;
            }
            let label = if !parsed.display_name.is_empty() {
                parsed.display_name.clone()
            } else {
                wire_model.to_string()
            };
            let entry = json!({
                "model": wire_model,
                "label": label,
                "source": "history",
                "device_id": str_field(row, "device_id").unwrap_or(device_id),
                "last_used_at": normalize_iso_dt(row.get("last_used_at")),
                "upstream_provider": parsed.display_route,
                "efforts": row_efforts,
                "default_effort": row_def_eff,
                "effort_variants": Value::Null,
                "tier": Value::Null,
                "description": Value::Null,
                "min_cli_version": Value::Null,
                "update_required": false,
                "first_seen_at": Value::Null,
            });
            merge_or_append(&mut raw_rows, &mut seen_index, entry, key);
        }

        let mut grouped =
            group_variant_model_rows(&provider, raw_rows, default_effort_opt.as_deref());
        let provider_pins: Vec<String> = model_prefs
            .pinned
            .get(&provider.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let pin_lowers: Vec<String> = provider_pins
            .iter()
            .map(|p| p.to_ascii_lowercase())
            .collect();

        for entry in &mut grouped {
            let is_pinned = pin_lowers.iter().any(|p| row_matches_pin(entry, p));
            let new_flag = is_new_model(
                entry.get("first_seen_at").and_then(Value::as_str),
                entry.get("last_used_at").and_then(Value::as_str),
                now,
            );
            if let Some(obj) = entry.as_object_mut() {
                if is_variant {
                    let has_variants = obj
                        .get("effort_variants")
                        .and_then(Value::as_object)
                        .is_some_and(|m| !m.is_empty());
                    let has_efforts = obj
                        .get("efforts")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty());
                    let has_label = obj
                        .get("label")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty());
                    if !has_variants && !has_efforts && !has_label {
                        if let Some(m) = obj.get("model").cloned() {
                            obj.insert("label".into(), m);
                        }
                    }
                }
                obj.remove("first_seen_at");
                obj.insert("pinned".into(), json!(is_pinned));
                obj.insert("is_new".into(), json!(new_flag));
                if !obj.contains_key("update_required") {
                    obj.insert("update_required".into(), json!(false));
                }
            }
        }

        // Compute one authoritative starting model for this (device_id, provider)
        // so both web and iOS open on what the user actually uses instead of
        // snapping back to a stale CLI config default (e.g. Codex config.toml).
        let slot_key = format!("{device_id}:{}", provider.to_ascii_lowercase());
        let (recommended_model, recommended_effort) =
            if let Some(saved) = model_prefs.last_selected.get(&slot_key) {
                (Some(saved.model.clone()), saved.effort.clone())
            } else {
                // Most recently used model that is still on this machine's live list
                // (or newest history row if the machine has no live list yet).
                let latest_live = grouped
                    .iter()
                    .filter(|r| {
                        r.get("source").and_then(Value::as_str) == Some("machine")
                            && r.get("last_used_at").and_then(Value::as_str).is_some()
                    })
                    .max_by(|a, b| {
                        let ta = a.get("last_used_at").and_then(Value::as_str).unwrap_or("");
                        let tb = b.get("last_used_at").and_then(Value::as_str).unwrap_or("");
                        ta.cmp(tb)
                    });
                let first_pinned = grouped.iter().find(|r| {
                    r.get("pinned").and_then(Value::as_bool) == Some(true)
                        && r.get("source").and_then(Value::as_str) == Some("machine")
                });
                let first_primary = grouped.iter().find(|r| {
                    r.get("tier").and_then(Value::as_str) == Some("primary")
                        && r.get("source").and_then(Value::as_str) == Some("machine")
                });
                let latest_any = grouped
                    .iter()
                    .filter(|r| r.get("last_used_at").and_then(Value::as_str).is_some())
                    .max_by(|a, b| {
                        let ta = a.get("last_used_at").and_then(Value::as_str).unwrap_or("");
                        let tb = b.get("last_used_at").and_then(Value::as_str).unwrap_or("");
                        ta.cmp(tb)
                    });
                if let Some(row) = latest_live.or(first_pinned) {
                    (
                        row.get("model").and_then(Value::as_str).map(String::from),
                        None,
                    )
                } else if !default_val.is_null() {
                    // Only prefer CLI config default when it is not retired/deprecated.
                    let def_model = default_val.get("model").and_then(Value::as_str);
                    let def_is_deprecated = def_model.is_some_and(|dm| {
                        grouped.iter().any(|r| {
                            r.get("model")
                                .and_then(Value::as_str)
                                .is_some_and(|m| m.eq_ignore_ascii_case(dm))
                                && r.get("tier").and_then(Value::as_str) == Some("deprecated")
                        })
                    });
                    if def_is_deprecated {
                        (
                            first_primary
                                .or(grouped.first())
                                .and_then(|r| r.get("model"))
                                .and_then(Value::as_str)
                                .map(String::from),
                            None,
                        )
                    } else {
                        (None, None)
                    }
                } else if let Some(row) = latest_any.or(first_primary).or(grouped.first()) {
                    (
                        row.get("model").and_then(Value::as_str).map(String::from),
                        None,
                    )
                } else {
                    (None, None)
                }
            };

        let provider_default_effort = default_effort_opt
            .as_ref()
            .filter(|d| harness_efforts.contains(d))
            .cloned();
        providers_out.push(json!({
            "provider": provider,
            "multi_provider": multi_provider,
            "default": default_val,
            "default_efforts": harness_efforts,
            "default_effort": provider_default_effort,
            "cli_version": cli_version,
            "catalog_fetched_at": catalog_fetched_at,
            "supports_refresh": supports_refresh,
            "supports_probe": supports_probe,
            "recommended_model": recommended_model,
            "recommended_effort": recommended_effort,
            "pinned_models": provider_pins,
            "models": grouped,
        }));
    }

    json!({
        "device_id": device_id,
        "providers": providers_out,
    })
}

pub async fn timeline_machine_models_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Query(query): Query<MachineModelsQuery>,
    req: Request,
) -> Response {
    let caller = match authenticate_user(req.headers(), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=50).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 50",
        );
    }
    let payload =
        build_machine_models_payload(&state, caller.owner_id, &caller.user, &device_id, limit)
            .await;
    (StatusCode::OK, Json(payload)).into_response()
}

/// `POST /api/timeline/machines/{device_id}/models/refresh`
pub async fn timeline_refresh_machine_models_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<RefreshMachineModelsRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(Some(&device_id), "refresh models")
    {
        return resp;
    }
    let provider = body
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let force = body.force.unwrap_or(true);
    let cmd_payload = json!({
        "provider": provider,
        "force": force,
    });
    let reply = match state
        .control_registry
        .send_command(
            caller.owner_id,
            &device_id,
            "provider.models.refresh",
            cmd_payload,
            MODEL_REFRESH_TIMEOUT,
        )
        .await
    {
        Ok(val) => val,
        Err("machine_offline") => {
            return json_err(
                StatusCode::CONFLICT,
                format!("Machine {device_id} is offline"),
            );
        }
        Err("command_timeout") => {
            return json_err(
                StatusCode::GATEWAY_TIMEOUT,
                format!("Timed out refreshing models on {device_id}"),
            );
        }
        Err(reason) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("Model refresh failed on {device_id}: {reason}"),
            );
        }
    };

    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = reply
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Machine Agent does not support live model refresh yet (update engine)");
        return json_err(StatusCode::BAD_GATEWAY, msg);
    }

    let result = reply.get("result").cloned().unwrap_or(Value::Null);
    if let Some(pm) = result.get("provider_models").filter(|v| v.is_object()) {
        state
            .control_registry
            .update_provider_models(caller.owner_id, &device_id, pm.clone())
            .await;
    }

    let mut merged =
        build_machine_models_payload(&state, caller.owner_id, &caller.user, &device_id, 20).await;
    if let Some(obj) = merged.as_object_mut() {
        obj.insert(
            "refreshed_providers".into(),
            result
                .get("refreshed_providers")
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        obj.insert(
            "newly_discovered".into(),
            result
                .get("newly_discovered")
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        obj.insert(
            "errors".into(),
            result.get("errors").cloned().unwrap_or_else(|| json!([])),
        );
    }
    (StatusCode::OK, Json(merged)).into_response()
}

/// `POST /api/timeline/machines/{device_id}/models/probe`
pub async fn timeline_probe_machine_model_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<ProbeMachineModelRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = caller
        .machine_scope()
        .allow(Some(&device_id), "test a model")
    {
        return resp;
    }
    let provider = body.provider.trim();
    let model = body.model.trim();
    if provider.is_empty() || model.is_empty() {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "provider and model are required",
        );
    }
    let effort = body
        .effort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cmd_payload = json!({
        "provider": provider,
        "model": model,
        "effort": effort,
    });
    let reply = match state
        .control_registry
        .send_command(
            caller.owner_id,
            &device_id,
            "provider.probe_model",
            cmd_payload,
            MODEL_PROBE_TIMEOUT,
        )
        .await
    {
        Ok(val) => val,
        Err("machine_offline") => {
            return json_err(
                StatusCode::CONFLICT,
                format!("Machine {device_id} is offline"),
            );
        }
        Err("command_timeout") => {
            return json_err(
                StatusCode::GATEWAY_TIMEOUT,
                format!("Model test timed out on {device_id}"),
            );
        }
        Err(reason) => {
            return json_err(
                StatusCode::BAD_GATEWAY,
                format!("Model test failed on {device_id}: {reason}"),
            );
        }
    };

    if reply.get("ok").and_then(Value::as_bool) != Some(true) {
        let msg = reply
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("Machine Agent does not support model testing yet");
        return json_err(StatusCode::BAD_GATEWAY, msg);
    }

    let mut result = reply.get("result").cloned().unwrap_or(Value::Null);
    if let Some(pm) = result.get("provider_models").filter(|v| v.is_object()) {
        state
            .control_registry
            .update_provider_models(caller.owner_id, &device_id, pm.clone())
            .await;
    }
    if let Some(obj) = result.as_object_mut() {
        obj.remove("provider_models");
    }
    (StatusCode::OK, Json(result)).into_response()
}

/// `PUT /api/timeline/model-preferences`
pub async fn timeline_update_model_preferences_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<UpdateModelPreferencesRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let provider = body.provider.trim().to_ascii_lowercase();
    if provider.is_empty() || provider.len() > 40 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "provider is required");
    }

    let mut prefs: Map<String, Value> = caller
        .user
        .get("prefs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut model_prefs: Map<String, Value> = prefs
        .get("model_prefs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut pinned_map: Map<String, Value> = model_prefs
        .get("pinned")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(raw_pins) = body.pinned {
        let mut deduped = Vec::new();
        let mut seen = HashSet::new();
        for item in raw_pins {
            let trimmed = item.trim();
            if trimmed.is_empty() || trimmed.len() > 200 {
                continue;
            }
            if seen.insert(trimmed.to_ascii_lowercase()) {
                deduped.push(Value::String(trimmed.to_string()));
                if deduped.len() >= MAX_PINNED_PER_PROVIDER {
                    break;
                }
            }
        }
        pinned_map.insert(provider.clone(), Value::Array(deduped));
    }

    let mut last_map: Map<String, Value> = model_prefs
        .get("last_selected")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(sel) = body.last_selected {
        let dev = sel.device_id.trim();
        let model = sel.model.trim();
        if !dev.is_empty() {
            let slot_key = format!("{dev}:{provider}");
            if model.is_empty() {
                last_map.remove(&slot_key);
            } else {
                let effort = sel
                    .effort
                    .as_deref()
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| !e.is_empty());
                last_map.insert(
                    slot_key,
                    json!({
                        "model": model,
                        "effort": effort,
                        "updated_at": Utc::now().to_rfc3339(),
                    }),
                );
                // Keep bounded by trimming oldest entries if > MAX_LAST_SELECTED_SLOTS.
                if last_map.len() > MAX_LAST_SELECTED_SLOTS {
                    let mut entries: Vec<(String, String)> = last_map
                        .iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                v.get("updated_at")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            )
                        })
                        .collect();
                    entries.sort_by(|a, b| a.1.cmp(&b.1));
                    let remove_count = last_map.len() - MAX_LAST_SELECTED_SLOTS;
                    for (old_k, _) in entries.into_iter().take(remove_count) {
                        last_map.remove(&old_k);
                    }
                }
            }
        }
    }

    model_prefs.insert("pinned".into(), Value::Object(pinned_map.clone()));
    model_prefs.insert("last_selected".into(), Value::Object(last_map.clone()));
    prefs.insert("model_prefs".into(), Value::Object(model_prefs));

    let result = match state
        .catalog
        .call(
            "auth.user.update.v2",
            json!({
                "user_id": caller.owner_id,
                "display_name": Value::Null,
                "avatar_url": Value::Null,
                "prefs": Value::Object(prefs),
                "update_mask": ["prefs"],
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Failed to save model preferences: {err}"),
            );
        }
    };
    if result.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "User not found");
    }

    let pinned_out = pinned_map
        .get(&provider)
        .cloned()
        .unwrap_or_else(|| json!([]));
    (
        StatusCode::OK,
        Json(json!({
            "provider": provider,
            "pinned": pinned_out,
        })),
    )
        .into_response()
}

pub async fn agents_machine_archive_backlog_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let payload = match state
        .catalog
        .call(
            "machine.health.list.v2",
            json!({
                "owner_id": principal.owner_id,
                "device_id": &device_id,
                "recent_after": Value::Null,
                "limit": 1,
                "include_tokenless": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("catalogd machine health read failed: {err}"),
            );
        }
    };

    let Some(row) = payload
        .get("heartbeats")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("No heartbeat found for machine {device_id}"),
        );
    };

    let archive_repair =
        derive_machine_health(row, DEFAULT_HEARTBEAT_STALE_SECS, Utc::now()).archive_repair;

    (
        StatusCode::OK,
        Json(json!({
            "device_id": device_id,
            "archive_repair": archive_repair,
        })),
    )
        .into_response()
}
