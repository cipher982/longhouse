//! RPC dispatchers for Slice 2b-W8j-b (6 RPCs):
//! Reader methods (3):
//! - `session.input.activity.read.v2`
//! - `session.console.turn.current.v2`
//! - `session.subagents.list.v2`
//! Writer methods (3):
//! - `session.input.claim.v2`
//! - `session.launch.local.resume.v2`
//! - `session.repair.codex_launch_visibility.v2`

use std::collections::HashSet;
use std::sync::Arc;

use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{is_canonical_uuid, strict_i64};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};
use crate::store::CatalogReadStore;

fn is_bounded_str(val: Option<&Value>, max_len: usize) -> Option<&str> {
    let s = val?.as_str()?;
    if s.is_empty() || s.chars().count() > max_len {
        return None;
    }
    Some(s)
}

fn validate_local_resume_rpc(raw: &Value) -> Result<Map<String, Value>, String> {
    const FIELDS: &[&str] = &[
        "owner_id",
        "session_id",
        "provider",
        "provider_thread_id",
        "device_id",
        "cwd",
        "launch_actor",
        "launch_surface",
        "environment",
        "origin_kind",
        "hidden_from_default_timeline",
        "resume_attempt_id",
        "started_at",
        "expires_at",
    ];
    let Some(obj) = raw.as_object() else {
        return Err("local resume has invalid fields".to_string());
    };
    let expected: HashSet<&str> = FIELDS.iter().copied().collect();
    let actual: HashSet<&str> = obj.keys().map(String::as_str).collect();
    if actual != expected {
        return Err("local resume has invalid fields".to_string());
    }
    let mut result = obj.clone();
    if result.get("owner_id").and_then(strict_i64).filter(|&n| n > 0).is_none() {
        return Err("local resume.owner_id must be a positive integer".to_string());
    }
    for field in ["session_id", "resume_attempt_id"] {
        let ok = result
            .get(field)
            .and_then(Value::as_str)
            .map(is_canonical_uuid)
            .unwrap_or(false);
        if !ok {
            return Err(format!("local resume.{field} must be a canonical UUID"));
        }
    }
    for (field, max_len) in [
        ("provider", 64usize),
        ("provider_thread_id", 512),
        ("device_id", 255),
        ("cwd", 4096),
        ("environment", 32),
    ] {
        if is_bounded_str(result.get(field), max_len).is_none() {
            return Err(format!(
                "local resume.{field} must contain 1 to {max_len} characters"
            ));
        }
    }
    for (field, max_len) in [
        ("launch_actor", 32usize),
        ("launch_surface", 32),
        ("origin_kind", 64),
    ] {
        match result.get(field) {
            Some(Value::Null) => {}
            Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= max_len => {}
            _ => {
                return Err(format!(
                    "local resume.{field} must be null or contain 1 to {max_len} characters"
                ));
            }
        }
    }
    let hidden = result.get("hidden_from_default_timeline").and_then(strict_i64);
    if !matches!(hidden, Some(0 | 1)) {
        return Err("local resume.hidden_from_default_timeline must be 0 or 1".to_string());
    }
    let origin = result.get("origin_kind").and_then(Value::as_str);
    let actor = result.get("launch_actor").and_then(Value::as_str);
    if matches!(origin, Some("hatch_automation" | "test_or_canary")) || actor == Some("automation")
    {
        result.insert("hidden_from_default_timeline".to_string(), Value::from(1));
    }
    let started_at = result
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| "local resume.started_at must be an ISO-8601 timestamp".to_string())?;
    let expires_at = result
        .get("expires_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| "local resume.expires_at must be an ISO-8601 timestamp".to_string())?;
    if expires_at <= started_at {
        return Err("local resume.expires_at must be later than started_at".to_string());
    }
    Ok(result)
}

/// Dispatch the 3 read-only Slice 2b-W8j-b RPCs (runs on both reader and writer).
pub fn try_dispatch_session_views_read(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();
    match request.method.as_str() {
        "session.input.activity.read.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.input.activity.read.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            };
            if !params.contains_key("session_id")
                || !params.contains_key("owner_id")
                || params.len() != 2
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.input.activity.read.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            }
            let Some(owner_id) = params.get("owner_id").and_then(strict_i64).filter(|&n| n > 0) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a positive integer",
                    false,
                    None,
                ));
            };
            let Some(session_id) = params
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            };
            Some(
                match store.read_session_activity(session_id, Some(owner_id), deadline_mono_ns) {
                    Ok(res) => ok_response(id, res),
                    Err(e) => map_read_err(id, e),
                },
            )
        }
        "session.console.turn.current.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.console.turn.current.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            };
            let raw_sid = params.get("session_id");
            let raw_oid = params.get("owner_id");
            if raw_sid.map(Value::is_null).unwrap_or(true)
                || raw_sid
                    .and_then(Value::as_str)
                    .map(str::is_empty)
                    .unwrap_or(false)
                || raw_oid.map(Value::is_null).unwrap_or(true)
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.console.turn.current.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            }
            let sid_str = match raw_sid {
                Some(Value::String(s)) => s.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            };
            let Ok(parsed_uuid) = uuid::Uuid::parse_str(&sid_str) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "console turn current identity is invalid",
                    false,
                    None,
                ));
            };
            let owner_id: Option<i64> = match raw_oid {
                Some(Value::Number(n)) => n.as_i64(),
                Some(Value::String(s)) => s.parse::<i64>().ok(),
                _ => None,
            };
            let Some(oid) = owner_id else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "console turn current identity is invalid",
                    false,
                    None,
                ));
            };
            if oid <= 0 {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "console turn current owner_id must be positive",
                    false,
                    None,
                ));
            }
            let include_parked = params
                .get("include_parked")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(
                match store.read_current_console_turn(
                    &parsed_uuid.to_string(),
                    oid,
                    include_parked,
                    deadline_mono_ns,
                ) {
                    Ok(res) => ok_response(id, res),
                    Err(e) => map_read_err(id, e),
                },
            )
        }
        "session.subagents.list.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.subagents.list.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            };
            if params
                .keys()
                .any(|k| !matches!(k.as_str(), "session_id" | "owner_id" | "limit"))
                || !params.contains_key("session_id")
                || !params.contains_key("owner_id")
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.subagents.list.v2 requires session_id and owner_id",
                    false,
                    None,
                ));
            }
            let Some(session_id) = params
                .get("session_id")
                .and_then(Value::as_str)
                .and_then(|s| uuid::Uuid::parse_str(s).ok())
                .map(|u| u.to_string())
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            };
            let Some(owner_id) = params
                .get("owner_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty() && s.len() <= 64)
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "owner_id must be a non-empty bounded string",
                    false,
                    None,
                ));
            };
            let limit = match params.get("limit") {
                None => 200i64,
                Some(v) => match strict_i64(v).filter(|&n| (1..=500).contains(&n)) {
                    Some(n) => n,
                    None => {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "limit must be between 1 and 500",
                            false,
                            None,
                        ));
                    }
                },
            };
            Some(
                match store.list_session_subagents(&session_id, owner_id, limit, deadline_mono_ns) {
                    Ok(res) => ok_response(id, res),
                    Err(e) => map_read_err(id, e),
                },
            )
        }
        _ => None,
    }
}

/// Dispatch the 3 writer Slice 2b-W8j-b RPCs.
pub async fn try_dispatch_session_views_write(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();
    match request.method.as_str() {
        "session.input.claim.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.input.claim.v2 has invalid parameters",
                    false,
                    None,
                ));
            };
            if !params.contains_key("session_id")
                || !params.contains_key("delivery_request_id")
                || params.len() != 2
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.input.claim.v2 has invalid parameters",
                    false,
                    None,
                ));
            }
            let Some(session_id) = params
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
                .map(str::to_string)
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            };
            let Some(delivery_request_id) =
                is_bounded_str(params.get("delivery_request_id"), 64).map(str::to_string)
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "delivery_request_id must contain 1 to 64 characters",
                    false,
                    None,
                ));
            };
            let res = ctx
                .writer
                .submit(
                    "session.input.claim.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.claim_queued_input(&session_id, &delivery_request_id),
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }
        "session.launch.local.resume.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.launch.local.resume.v2 requires resume",
                    false,
                    None,
                ));
            };
            if !params.contains_key("resume") || params.len() != 1 {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.launch.local.resume.v2 requires resume",
                    false,
                    None,
                ));
            }
            let resume = match validate_local_resume_rpc(&params["resume"]) {
                Ok(r) => r,
                Err(msg) => {
                    return Some(error_response(id, "invalid_request", msg, false, None));
                }
            };
            let res = ctx
                .writer
                .submit(
                    "session.launch.local.resume.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.resume_local_launch(&resume),
                )
                .await;
            Some(match res {
                Ok(v) => {
                    if let Some(conflict) = v
                        .get("conflict")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let message = v
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(conflict);
                        error_response_with_details(
                            id,
                            "conflict",
                            message,
                            false,
                            None,
                            json!({"reason": conflict}),
                        )
                    } else {
                        ok_response(id, v)
                    }
                }
                Err(e) => map_writer_err(id, e),
            })
        }
        "session.repair.codex_launch_visibility.v2" => {
            let Some(params) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.repair.codex_launch_visibility.v2 has invalid parameters",
                    false,
                    None,
                ));
            };
            if !params.contains_key("session_id")
                || !params.contains_key("dry_run")
                || !params.contains_key("expected_fingerprint")
                || params.len() != 3
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.repair.codex_launch_visibility.v2 has invalid parameters",
                    false,
                    None,
                ));
            }
            let Some(session_id) = params
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
                .map(str::to_string)
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            };
            let Some(dry_run) = params.get("dry_run").and_then(Value::as_bool) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "dry_run must be a boolean",
                    false,
                    None,
                ));
            };
            let expected_fingerprint: Option<String> = match params.get("expected_fingerprint") {
                Some(Value::Null) => {
                    if !dry_run {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "apply requires the fingerprint from dry-run",
                            false,
                            None,
                        ));
                    }
                    None
                }
                Some(Value::String(s)) => {
                    if dry_run {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "dry-run must not include expected_fingerprint",
                            false,
                            None,
                        ));
                    }
                    let valid_hex = s.len() == 64
                        && s.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                    if !valid_hex {
                        return Some(error_response(
                            id,
                            "invalid_request",
                            "apply requires the fingerprint from dry-run",
                            false,
                            None,
                        ));
                    }
                    Some(s.clone())
                }
                _ => {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        if dry_run {
                            "dry-run must not include expected_fingerprint"
                        } else {
                            "apply requires the fingerprint from dry-run"
                        },
                        false,
                        None,
                    ));
                }
            };
            let res = ctx
                .writer
                .submit(
                    "session.repair.codex_launch_visibility.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| {
                        store.repair_codex_launch_visibility(
                            &session_id,
                            dry_run,
                            expected_fingerprint.as_deref(),
                        )
                    },
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }
        _ => None,
    }
}
