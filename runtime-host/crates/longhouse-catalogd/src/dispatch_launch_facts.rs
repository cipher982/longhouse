//! RPC dispatcher for continuation create, provider facts insert, and managed-local launch create/finish:
//! - `session.continuation.create.v2`
//! - `session.provider_facts.insert.v2`
//! - `session.launch.local.create.v2`
//! - `session.launch.local.finish.v2`

use chrono::{DateTime, Utc};
use longhouse_catalog_core::provider_facts::{partition_provider_facts, validate_provider_facts};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Arc;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_writer_err, WriterContext};

fn is_uuid_val(v: &Value) -> bool {
    v.as_str().map(is_canonical_uuid).unwrap_or(false)
}

pub async fn try_dispatch_launch_facts_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();

    match request.method.as_str() {
        "session.continuation.create.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["continuation"],
                "session.continuation.create.v2 requires continuation",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let Some(data) = params["continuation"].as_object().cloned() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.continuation.create.v2 requires continuation",
                    false,
                    None,
                ));
            };
            let required = [
                "parent_session_id",
                "session_id",
                "thread_id",
                "owner_id",
                "target_device_id",
                "target_cwd",
                "message",
                "client_request_id",
                "created_at",
            ];
            if !required.iter().all(|k| data.contains_key(*k)) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation is missing required fields",
                    false,
                    None,
                ));
            }
            if strict_i64(&data["owner_id"]).is_none() {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation owner_id must be an integer",
                    false,
                    None,
                ));
            }
            if is_bounded_nonempty_str(&data["message"], 200_000).is_none() {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation message is invalid",
                    false,
                    None,
                ));
            }
            if is_bounded_nonempty_str(&data["client_request_id"], 255).is_none() {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation client_request_id is invalid",
                    false,
                    None,
                ));
            }
            for field in ["target_device_id", "target_cwd"] {
                if is_bounded_nonempty_str(&data[field], 1024).is_none() {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        format!("continuation {field} is invalid"),
                        false,
                        None,
                    ));
                }
            }
            let mechanism = data
                .get("mechanism")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("handoff_brief");
            if mechanism != "native_fork" && mechanism != "handoff_brief" {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation mechanism must be native_fork or handoff_brief",
                    false,
                    None,
                ));
            }
            for field in ["parent_session_id", "session_id", "thread_id"] {
                if !is_uuid_val(&data[field]) {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        format!("continuation {field} must be a canonical UUID"),
                        false,
                        None,
                    ));
                }
            }
            let Some(created_at) = data["created_at"].as_str().and_then(parse_sqlite_utc) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "continuation.created_at must be an ISO-8601 timestamp",
                    false,
                    None,
                ));
            };
            let res = ctx
                .writer
                .submit(
                    "session.continuation.create.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.create_continuation_session(&data, created_at),
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }

        "session.provider_facts.insert.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["session_id", "source_epoch", "provider_facts"],
                "session.provider_facts.insert.v2 has invalid parameters",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            if !is_uuid_val(&params["session_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.provider_facts.insert.v2 has invalid parameters",
                    false,
                    None,
                ));
            }
            if !is_uuid_val(&params["source_epoch"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session.provider_facts.insert.v2 requires a canonical source_epoch",
                    false,
                    None,
                ));
            }
            let Some(raw_facts) = params["provider_facts"].as_array() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "provider_facts must contain at most 1000 facts",
                    false,
                    None,
                ));
            };
            let mut capture = Vec::new();
            let mut provider = Vec::new();
            for item in raw_facts {
                let is_cap = item
                    .as_object()
                    .and_then(|o| o.get("kind"))
                    .and_then(|v| v.as_str())
                    .map(|k| k.starts_with("capture."))
                    .unwrap_or(false);
                if is_cap {
                    capture.push(item.clone());
                } else {
                    provider.push(item.clone());
                }
            }
            let mut facts = match validate_provider_facts(&provider, None, None) {
                Ok(f) => f,
                Err(msg) => return Some(error_response(id, "invalid_request", msg, false, None)),
            };
            let (kept_capture, dropped_capture) = partition_provider_facts(&capture, None, None);
            if !dropped_capture.is_empty() {
                tracing::warn!(
                    "session.provider_facts.insert.v2 dropped {} capture fact(s) for session {}: {}",
                    dropped_capture.len(),
                    params["session_id"].as_str().unwrap_or(""),
                    dropped_capture.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
                );
            }
            facts.extend(kept_capture);
            let sid = params["session_id"].as_str().unwrap_or("").to_string();
            let epoch = params["source_epoch"].as_str().unwrap_or("").to_string();
            let now = Utc::now();
            let res = ctx
                .writer
                .submit(
                    "session.provider_facts.insert.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.insert_session_provider_facts(&sid, &epoch, &facts, now),
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }

        "session.launch.local.create.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["launch"],
                "session.launch.local.create.v2 requires launch",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let (launch, started_at, expires_at) = match validate_local_launch(&params["launch"]) {
                Ok(v) => v,
                Err(msg) => return Some(error_response(id, "invalid_request", msg, false, None)),
            };
            let res = ctx
                .writer
                .submit(
                    "session.launch.local.create.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.create_local_launch(&launch, started_at, expires_at),
                )
                .await;
            Some(match res {
                Ok(v) => {
                    if let Some(conflict) = v
                        .get("conflict")
                        .and_then(|c| c.as_str())
                        .filter(|s| !s.trim().is_empty())
                    {
                        let msg = v
                            .get("message")
                            .and_then(|m| m.as_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(conflict);
                        error_response_with_details(
                            id,
                            "conflict",
                            msg.trim(),
                            false,
                            None,
                            json!({"reason": conflict.trim()}),
                        )
                    } else if v.get("idempotency_conflict").and_then(|b| b.as_bool()) == Some(true)
                    {
                        error_response(
                            id,
                            "conflict",
                            "local launch identity was reused with different attributes",
                            false,
                            None,
                        )
                    } else {
                        ok_response(id, v)
                    }
                }
                Err(e) => map_writer_err(id, e),
            })
        }

        "session.launch.local.finish.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["outcome"],
                "session.launch.local.finish.v2 requires outcome",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let (outcome, observed_at) = match validate_local_launch_outcome(&params["outcome"]) {
                Ok(v) => v,
                Err(msg) => return Some(error_response(id, "invalid_request", msg, false, None)),
            };
            let res = ctx
                .writer
                .submit(
                    "session.launch.local.finish.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.finish_local_launch(&outcome, observed_at),
                )
                .await;
            Some(match res {
                Ok(v) => {
                    if v.get("found").and_then(|b| b.as_bool()) != Some(true) {
                        error_response(id, "not_found", "local launch was not found", false, None)
                    } else if v.get("idempotency_conflict").and_then(|b| b.as_bool()) == Some(true)
                    {
                        error_response(
                            id,
                            "conflict",
                            "local launch outcome conflicts with durable launch state",
                            false,
                            None,
                        )
                    } else {
                        ok_response(id, v)
                    }
                }
                Err(e) => map_writer_err(id, e),
            })
        }

        _ => None,
    }
}

fn validate_local_launch(
    value: &Value,
) -> Result<(Map<String, Value>, DateTime<Utc>, DateTime<Utc>), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "local launch has invalid fields".to_string())?;
    let expected: HashSet<&str> = [
        "owner_id",
        "git_repo",
        "git_branch",
        "started_at",
        "expires_at",
        "plan",
    ]
    .into_iter()
    .collect();
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err("local launch has invalid fields".to_string());
    }
    if strict_i64(&obj["owner_id"]).filter(|&n| n > 0).is_none() {
        return Err("local launch.owner_id must be a positive integer".to_string());
    }
    for (field, max_len) in [("git_repo", 500usize), ("git_branch", 255)] {
        let raw = &obj[field];
        if !raw.is_null() {
            let ok = raw
                .as_str()
                .map(|s| !s.is_empty() && s.len() <= max_len)
                .unwrap_or(false);
            if !ok {
                return Err(format!(
                    "local launch.{field} must be null or contain 1 to {max_len} characters"
                ));
            }
        }
    }
    let started_at = obj["started_at"]
        .as_str()
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| "local launch.started_at must be an ISO-8601 timestamp".to_string())?;
    let expires_at = obj["expires_at"]
        .as_str()
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| "local launch.expires_at must be an ISO-8601 timestamp".to_string())?;
    if expires_at <= started_at {
        return Err("local launch.expires_at must be later than started_at".to_string());
    }

    let raw_plan = obj["plan"]
        .as_object()
        .ok_or_else(|| "local launch.plan has invalid fields".to_string())?;
    let required_plan: HashSet<&str> = [
        "session_id",
        "provider",
        "provider_session_id",
        "device_id",
        "cwd",
        "project",
        "display_name",
        "managed_session_name",
        "permission_mode",
        "launch_actor",
        "launch_surface",
        "managed_transport",
        "attach_command",
        "provider_config",
    ]
    .into_iter()
    .collect();
    let allowed_plan: HashSet<&str> = required_plan
        .iter()
        .copied()
        .chain(["environment", "origin_kind", "hidden_from_default_timeline"])
        .collect();
    if !required_plan.iter().all(|k| raw_plan.contains_key(*k))
        || raw_plan.keys().any(|k| !allowed_plan.contains(k.as_str()))
    {
        return Err("local launch.plan has invalid fields".to_string());
    }
    let mut plan = raw_plan.clone();
    plan.entry("environment".to_string())
        .or_insert_with(|| Value::String("development".to_string()));
    plan.entry("origin_kind".to_string()).or_insert(Value::Null);
    let ok_str = plan.get("origin_kind").and_then(|v| v.as_str()).map(str::to_string);
    let la_str = plan.get("launch_actor").and_then(|v| v.as_str()).map(str::to_string);
    let default_hidden = if matches!(ok_str.as_deref(), Some("hatch_automation" | "test_or_canary")) {
        1
    } else {
        0
    };
    plan.entry("hidden_from_default_timeline".to_string())
        .or_insert_with(|| json!(default_hidden));
    if matches!(ok_str.as_deref(), Some("hatch_automation" | "test_or_canary"))
        || la_str.as_deref() == Some("automation")
    {
        plan.insert("hidden_from_default_timeline".to_string(), json!(1));
    }

    if !is_uuid_val(&plan["session_id"]) {
        return Err("local launch.plan.session_id must be a canonical UUID".to_string());
    }
    for (field, max_len) in [
        ("provider", 64usize),
        ("device_id", 255),
        ("cwd", 4096),
        ("project", 255),
        ("display_name", 255),
        ("managed_session_name", 255),
        ("permission_mode", 32),
        ("environment", 32),
        ("managed_transport", 64),
    ] {
        if is_bounded_nonempty_str(&plan[field], max_len).is_none() {
            return Err(format!(
                "local launch.plan.{field} must contain 1 to {max_len} characters"
            ));
        }
    }
    let attach_ok = plan["attach_command"]
        .as_str()
        .map(|s| s.len() <= 4096)
        .unwrap_or(false);
    if !attach_ok {
        return Err(
            "local launch.plan.attach_command must be a string of at most 4096 characters"
                .to_string(),
        );
    }
    for (field, max_len) in [
        ("provider_session_id", 512usize),
        ("launch_actor", 32),
        ("launch_surface", 32),
        ("origin_kind", 64),
    ] {
        let raw = &plan[field];
        if !raw.is_null() {
            let ok = raw
                .as_str()
                .map(|s| !s.is_empty() && s.len() <= max_len)
                .unwrap_or(false);
            if !ok {
                return Err(format!(
                    "local launch.plan.{field} must be null or contain 1 to {max_len} characters"
                ));
            }
        }
    }
    let hidden_ok = strict_i64(&plan["hidden_from_default_timeline"])
        .map(|n| n == 0 || n == 1)
        .unwrap_or(false);
    if !hidden_ok {
        return Err("local launch.plan.hidden_from_default_timeline must be 0 or 1".to_string());
    }
    if !plan["provider_config"].is_null() && !plan["provider_config"].is_object() {
        return Err("local launch.plan.provider_config must be an object or null".to_string());
    }

    let mut out = obj.clone();
    out.insert("plan".to_string(), Value::Object(plan));
    Ok((out, started_at, expires_at))
}

fn validate_local_launch_outcome(
    value: &Value,
) -> Result<(Map<String, Value>, DateTime<Utc>), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "local launch outcome has invalid fields".to_string())?;
    let expected: HashSet<&str> = [
        "session_id",
        "run_id",
        "owner_id",
        "device_id",
        "state",
        "error_code",
        "error_message",
        "observed_at",
    ]
    .into_iter()
    .collect();
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err("local launch outcome has invalid fields".to_string());
    }
    for field in ["session_id", "run_id"] {
        if !is_uuid_val(&obj[field]) {
            return Err(format!(
                "local launch outcome.{field} must be a canonical UUID"
            ));
        }
    }
    if strict_i64(&obj["owner_id"]).filter(|&n| n > 0).is_none() {
        return Err("local launch outcome.owner_id must be a positive integer".to_string());
    }
    if is_bounded_nonempty_str(&obj["device_id"], 255).is_none() {
        return Err("local launch outcome.device_id must contain 1 to 255 characters".to_string());
    }
    let state = obj["state"].as_str().unwrap_or("");
    if state != "adopted" && state != "failed" {
        return Err("local launch outcome.state must be adopted or failed".to_string());
    }
    for (field, max_len) in [("error_code", 64usize), ("error_message", 2000)] {
        let raw = &obj[field];
        if !raw.is_null() {
            let ok = raw
                .as_str()
                .map(|s| !s.trim().is_empty() && s.len() <= max_len)
                .unwrap_or(false);
            if !ok {
                return Err(format!(
                    "local launch outcome.{field} must be null or contain 1 to {max_len} characters"
                ));
            }
        }
    }
    if state == "adopted" && (!obj["error_code"].is_null() || !obj["error_message"].is_null()) {
        return Err("adopted local launch outcome cannot carry an error".to_string());
    }
    let observed_at = obj["observed_at"]
        .as_str()
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| {
            "local launch outcome.observed_at must be an ISO-8601 timestamp".to_string()
        })?;
    Ok((obj.clone(), observed_at))
}
