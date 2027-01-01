//! RPC dispatcher for Slice 2b-W8k-b2-a (`machine.heartbeat.apply.v2`).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use longhouse_catalog_core::state_reducer::prepare_heartbeat_evidence;
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{is_canonical_uuid, strict_i64};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_writer_err, WriterContext};
use crate::store_heartbeat::{HeartbeatStampInput, ManagedLeaseInput, VouchedSessions};

const HEARTBEAT_FIELDS: &[&str] = &[
    "device_id",
    "received_at",
    "version",
    "last_ship_at",
    "last_ship_attempt_at",
    "last_ship_result",
    "last_ship_latency_ms",
    "last_ship_http_status",
    "spool_pending",
    "spool_dead",
    "parse_errors_1h",
    "ship_attempts_1h",
    "ship_successes_1h",
    "ship_rate_limited_1h",
    "ship_server_errors_1h",
    "ship_payload_rejections_1h",
    "ship_payload_too_large_1h",
    "ship_retryable_client_errors_1h",
    "ship_connect_errors_1h",
    "ship_latency_p50_ms_1h",
    "ship_latency_p95_ms_1h",
    "disk_free_bytes",
    "is_offline",
    "raw_json",
    "sessions_digest",
    "sessions_sequence",
];

const MANAGED_LEASE_FIELDS: &[&str] = &[
    "session_id",
    "provider",
    "machine_id",
    "sequence",
    "state",
    "bridge_status",
    "thread_subscription_status",
    "observed_at",
    "lease_ttl_ms",
];

fn parse_dt(val: Option<&Value>, field: &str) -> Result<DateTime<Utc>, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be an RFC3339 timestamp"));
    };
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be an RFC3339 timestamp"))
}

fn parse_opt_dt(val: Option<&Value>, field: &str) -> Result<Option<DateTime<Utc>>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => Ok(Some(parse_dt(Some(v), field)?)),
    }
}

fn req_nonneg_int(obj: &Map<String, Value>, field: &str) -> Result<i64, String> {
    obj.get(field)
        .and_then(strict_i64)
        .filter(|&n| n >= 0)
        .ok_or_else(|| format!("heartbeat.{field} must be a non-negative integer"))
}

fn opt_nonneg_int(obj: &Map<String, Value>, field: &str) -> Result<Option<i64>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => strict_i64(v)
            .filter(|&n| n >= 0)
            .map(Some)
            .ok_or_else(|| format!("heartbeat.{field} must be a non-negative integer or null")),
    }
}

fn opt_str_max(obj: &Map<String, Value>, field: &str, max_chars: usize) -> Result<Option<String>, String> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= max_chars => {
            Ok(Some(s.clone()))
        }
        _ => Err(format!(
            "heartbeat.{field} must be null or contain 1 to {max_chars} characters"
        )),
    }
}

fn validate_heartbeat_stamp(obj: &Map<String, Value>) -> Result<HeartbeatStampInput, String> {
    if obj.len() != HEARTBEAT_FIELDS.len() || !HEARTBEAT_FIELDS.iter().all(|k| obj.contains_key(*k))
    {
        return Err("heartbeat has invalid fields".to_string());
    }
    let device_id = match obj.get("device_id").and_then(Value::as_str) {
        Some(s) if !s.is_empty() && s.chars().count() <= 255 => s.to_string(),
        _ => return Err("heartbeat.device_id must contain 1 to 255 characters".to_string()),
    };
    let received_at = parse_dt(obj.get("received_at"), "heartbeat.received_at")?;
    let last_ship_at = parse_opt_dt(obj.get("last_ship_at"), "heartbeat.last_ship_at")?;
    let last_ship_attempt_at =
        parse_opt_dt(obj.get("last_ship_attempt_at"), "heartbeat.last_ship_attempt_at")?;
    let is_offline = obj
        .get("is_offline")
        .and_then(strict_i64)
        .filter(|&n| n == 0 || n == 1)
        .ok_or_else(|| "heartbeat.is_offline must be 0 or 1".to_string())?;
    let raw_json = match obj.get("raw_json") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= 512 * 1024 => Some(s.clone()),
        _ => return Err("heartbeat.raw_json must be null or at most 512 KiB".to_string()),
    };

    Ok(HeartbeatStampInput {
        device_id,
        received_at,
        version: opt_str_max(obj, "version", 50)?,
        last_ship_at,
        last_ship_attempt_at,
        last_ship_result: opt_str_max(obj, "last_ship_result", 64)?,
        last_ship_latency_ms: opt_nonneg_int(obj, "last_ship_latency_ms")?,
        last_ship_http_status: opt_nonneg_int(obj, "last_ship_http_status")?,
        spool_pending: req_nonneg_int(obj, "spool_pending")?,
        spool_dead: req_nonneg_int(obj, "spool_dead")?,
        parse_errors_1h: req_nonneg_int(obj, "parse_errors_1h")?,
        ship_attempts_1h: req_nonneg_int(obj, "ship_attempts_1h")?,
        ship_successes_1h: req_nonneg_int(obj, "ship_successes_1h")?,
        ship_rate_limited_1h: req_nonneg_int(obj, "ship_rate_limited_1h")?,
        ship_server_errors_1h: req_nonneg_int(obj, "ship_server_errors_1h")?,
        ship_payload_rejections_1h: req_nonneg_int(obj, "ship_payload_rejections_1h")?,
        ship_payload_too_large_1h: req_nonneg_int(obj, "ship_payload_too_large_1h")?,
        ship_retryable_client_errors_1h: req_nonneg_int(obj, "ship_retryable_client_errors_1h")?,
        ship_connect_errors_1h: req_nonneg_int(obj, "ship_connect_errors_1h")?,
        ship_latency_p50_ms_1h: opt_nonneg_int(obj, "ship_latency_p50_ms_1h")?,
        ship_latency_p95_ms_1h: opt_nonneg_int(obj, "ship_latency_p95_ms_1h")?,
        disk_free_bytes: req_nonneg_int(obj, "disk_free_bytes")?,
        is_offline,
        raw_json,
        sessions_digest: opt_str_max(obj, "sessions_digest", 128)?,
        sessions_sequence: opt_nonneg_int(obj, "sessions_sequence")?,
    })
}

fn validate_managed_lease(val: &Value) -> Result<ManagedLeaseInput, String> {
    let Some(obj) = val.as_object() else {
        return Err("managed lease has invalid fields".to_string());
    };
    if obj.len() != MANAGED_LEASE_FIELDS.len()
        || !MANAGED_LEASE_FIELDS.iter().all(|k| obj.contains_key(*k))
    {
        return Err("managed lease has invalid fields".to_string());
    }
    let session_id = obj
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .ok_or_else(|| "managed lease session_id must be a canonical UUID".to_string())?
        .to_string();

    let check_str = |field: &str, max_chars: usize, nullable: bool| -> Result<Option<String>, String> {
        match obj.get(field) {
            Some(Value::Null) if nullable => Ok(None),
            Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= max_chars => {
                Ok(Some(s.clone()))
            }
            _ => {
                let suffix = if nullable { " or null" } else { "" };
                Err(format!(
                    "managed lease {field} must contain 1 to {max_chars} characters{suffix}"
                ))
            }
        }
    };

    let provider = check_str("provider", 64, false)?.unwrap();
    let machine_id = check_str("machine_id", 255, true)?;
    let state = check_str("state", 32, false)?.unwrap();
    let bridge_status = check_str("bridge_status", 64, true)?;
    let thread_subscription_status = check_str("thread_subscription_status", 64, true)?;
    let sequence = obj
        .get("sequence")
        .and_then(strict_i64)
        .filter(|&n| n >= 0)
        .ok_or_else(|| "managed lease sequence must be a non-negative integer".to_string())?;
    let lease_ttl_ms = obj
        .get("lease_ttl_ms")
        .and_then(strict_i64)
        .filter(|&n| (1..=3_600_000).contains(&n))
        .ok_or_else(|| {
            "managed lease lease_ttl_ms must be an integer from 1 through 3600000".to_string()
        })?;
    let observed_at = parse_opt_dt(obj.get("observed_at"), "managed lease observed_at")?;

    Ok(ManagedLeaseInput {
        session_id,
        provider,
        machine_id,
        sequence,
        state,
        bridge_status,
        thread_subscription_status,
        observed_at,
        lease_ttl_ms,
    })
}

pub async fn try_dispatch_heartbeat_request(
    ctx: Arc<WriterContext>,
    req: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    if req.method != "machine.heartbeat.apply.v2" {
        return None;
    }
    Some(dispatch_apply_machine_heartbeat(ctx, req, deadline_mono_ns).await)
}

fn parse_vouched_sessions(value: &Value) -> Option<VouchedSessions> {
    let text = |row: &Value, key: &str| row.get(key)?.as_str().map(str::to_string);
    Some(VouchedSessions {
        complete: value.get("complete")?.as_bool()?,
        sessions: value
            .get("sessions")?
            .as_array()?
            .iter()
            .map(|row| Some((text(row, "session_id")?, text(row, "run_id")?)))
            .collect::<Option<_>>()?,
    })
}

async fn dispatch_apply_machine_heartbeat(
    ctx: Arc<WriterContext>,
    req: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = req.id.clone();
    let Some(params) = req.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "machine.heartbeat.apply.v2 has invalid parameters",
            false,
            None,
        );
    };
    let required = [
        "heartbeat",
        "managed_leases",
        "managed_leases_present",
        "owner_id",
    ];
    if !required.iter().all(|k| params.contains_key(*k))
        || !params
            .keys()
            .all(|k| required.contains(&k.as_str()) || k == "machine_evidence" || k == "vouched_sessions")
    {
        return error_response(
            id,
            "invalid_request",
            "machine.heartbeat.apply.v2 has invalid parameters",
            false,
            None,
        );
    }

    let Some(hb_obj) = params.get("heartbeat").and_then(Value::as_object) else {
        return error_response(id, "invalid_request", "heartbeat must be an object", false, None);
    };
    let evidence = params.get("machine_evidence");
    if let Some(ev) = evidence {
        if !ev.is_null() && !ev.is_object() {
            return error_response(
                id,
                "invalid_request",
                "machine_evidence must be an object or null",
                false,
                None,
            );
        }
    }
    let Some(leases_arr) = params.get("managed_leases").and_then(Value::as_array) else {
        return error_response(
            id,
            "invalid_request",
            "managed_leases must contain at most 512 rows",
            false,
            None,
        );
    };
    if leases_arr.len() > 512 {
        return error_response(
            id,
            "invalid_request",
            "managed_leases must contain at most 512 rows",
            false,
            None,
        );
    }
    let Some(snapshot_present) = params
        .get("managed_leases_present")
        .and_then(Value::as_bool)
    else {
        return error_response(
            id,
            "invalid_request",
            "managed_leases_present must be a boolean",
            false,
            None,
        );
    };
    let owner_id = match params.get("owner_id") {
        Some(Value::Null) => None,
        Some(v) => match strict_i64(v).filter(|&n| n > 0) {
            Some(n) => Some(n),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer or null",
                    false,
                    None,
                )
            }
        },
        None => None,
    };

    let parsed_hb = match validate_heartbeat_stamp(hb_obj) {
        Ok(h) => h,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let mut parsed_leases = Vec::with_capacity(leases_arr.len());
    for l in leases_arr {
        match validate_managed_lease(l) {
            Ok(pl) => parsed_leases.push(pl),
            Err(msg) => return error_response(id, "invalid_request", msg, false, None),
        }
    }

    let vouched_sessions = match params.get("vouched_sessions") {
        None | Some(Value::Null) => None,
        Some(vouched) => match parse_vouched_sessions(vouched) {
            Some(vouched) => Some(vouched),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "vouched_sessions must be {complete, sessions: [{session_id, run_id}]}",
                    false,
                    None,
                )
            }
        },
    };

    // Prepare evidence off the writer thread (matching Python's asyncio.to_thread).
    let ev_owned = evidence.filter(|v| !v.is_null()).cloned();
    let prepared = match tokio::task::spawn_blocking(move || {
        prepare_heartbeat_evidence(ev_owned.as_ref())
    })
    .await
    {
        Ok(p) => p,
        Err(_) => {
            return error_response(id, "internal", "catalog operation failed", false, None);
        }
    };

    let res = ctx
        .writer
        .submit(
            "machine.heartbeat.apply.v2",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.apply_machine_heartbeat(
                    parsed_hb,
                    parsed_leases,
                    snapshot_present,
                    owner_id,
                    prepared,
                    vouched_sessions,
                )
            },
        )
        .await;

    match res {
        Ok(v) => {
            if v.get("idempotency_conflict").and_then(Value::as_bool) == Some(true) {
                error_response_with_details(
                    id,
                    "conflict",
                    "heartbeat idempotency identity was reused with different content",
                    false,
                    None,
                    json!({"reason": "idempotency_conflict"}),
                )
            } else {
                ok_response(id, v)
            }
        }
        Err(e) => map_writer_err(id, e),
    }
}
