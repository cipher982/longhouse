//! RPC dispatcher for all 5 interaction RPCs:
//! - `interaction.register.v2`
//! - `interaction.resolve.v2`
//! - `interaction.list.v2`
//! - `interaction.decision.read.v2`
//! - `interaction.expire_due.v2`

use chrono::{DateTime, Utc};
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

pub async fn try_dispatch_interactions_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();

    match request.method.as_str() {
        "interaction.register.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["interaction"],
                "interaction.register.v2 requires interaction",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            let (interaction, occurred_at, expires_at) =
                match validate_interaction_registration(&params["interaction"]) {
                    Ok(v) => v,
                    Err(msg) => {
                        return Some(error_response(id, "invalid_request", msg, false, None))
                    }
                };
            let res = ctx
                .writer
                .submit(
                    "interaction.register.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.register_interaction(&interaction, occurred_at, expires_at),
                )
                .await;
            Some(match res {
                Ok(v) => {
                    if v.get("found_session").and_then(|b| b.as_bool()) != Some(true) {
                        error_response_with_details(
                            id,
                            "conflict",
                            "interaction session was not found",
                            false,
                            None,
                            json!({"reason": "session_not_found"}),
                        )
                    } else {
                        ok_response(id, v)
                    }
                }
                Err(e) => map_writer_err(id, e),
            })
        }

        "interaction.list.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["session_id", "status", "limit"],
                "interaction.list.v2 requires session_id, status, and limit",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            if !is_uuid_val(&params["session_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            }
            let status_val = if params["status"].is_null() {
                None
            } else if let Some(s) = params["status"].as_str() {
                if !matches!(s, "pending" | "resolved" | "rejected" | "failed" | "expired") {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "status is not recognized",
                        false,
                        None,
                    ));
                }
                Some(s.to_string())
            } else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "status is not recognized",
                    false,
                    None,
                ));
            };
            let Some(limit) = strict_i64(&params["limit"]).filter(|&l| (1..=20).contains(&l))
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "limit must be an integer from 1 through 20",
                    false,
                    None,
                ));
            };
            let sid = params["session_id"].as_str().unwrap_or("").to_string();
            let res = ctx
                .writer
                .submit(
                    "interaction.list.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| {
                        let now = Utc::now();
                        store.expire_due_interactions(now, Some(&sid), false)?;
                        store.list_interactions(&sid, status_val.as_deref(), limit, now)
                    },
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }

        "interaction.resolve.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &[
                    "session_id",
                    "interaction_id",
                    "status",
                    "response_payload",
                    "response_text",
                    "resolved_at",
                ],
                "interaction.resolve.v2 requires session_id, interaction_id, status, response_payload, response_text, and resolved_at",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            if !is_uuid_val(&params["session_id"]) || !is_uuid_val(&params["interaction_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id and interaction_id must be canonical UUIDs",
                    false,
                    None,
                ));
            }
            let status = params["status"].as_str().unwrap_or("");
            if !matches!(status, "resolved" | "rejected" | "failed" | "expired") {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "status must be terminal",
                    false,
                    None,
                ));
            }
            let Some(resp_payload) = params["response_payload"].as_object().cloned() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "response_payload must be an object",
                    false,
                    None,
                ));
            };
            if serde_json::to_string(&Value::Object(resp_payload.clone()))
                .map(|s| s.len() > 512 * 1024)
                .unwrap_or(true)
            {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "response_payload is too large",
                    false,
                    None,
                ));
            }
            let resp_text = if params["response_text"].is_null() {
                None
            } else if let Some(s) = params["response_text"].as_str() {
                if s.len() > 64 * 1024 {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "response_text must be null or at most 64 KiB",
                        false,
                        None,
                    ));
                }
                Some(s.to_string())
            } else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "response_text must be null or at most 64 KiB",
                    false,
                    None,
                ));
            };
            let Some(resolved_at) = params["resolved_at"].as_str().and_then(parse_sqlite_utc)
            else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "resolved_at must be an ISO-8601 timestamp",
                    false,
                    None,
                ));
            };
            let sid = params["session_id"].as_str().unwrap_or("").to_string();
            let iid = params["interaction_id"].as_str().unwrap_or("").to_string();
            let st = status.to_string();
            let res = ctx
                .writer
                .submit(
                    "interaction.resolve.v2",
                    WriterLane::Interactive,
                    deadline_mono_ns,
                    move |store| {
                        store.resolve_interaction(
                            &sid,
                            &iid,
                            &st,
                            &resp_payload,
                            resp_text.as_deref(),
                            resolved_at,
                        )
                    },
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }

        "interaction.expire_due.v2" => {
            let Some(obj) = request.params.as_object() else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "interaction.expire_due.v2 requires now and optional session_id, dry_run",
                    false,
                    None,
                ));
            };
            let allowed: HashSet<&str> = ["now", "session_id", "dry_run"].into_iter().collect();
            if !obj.contains_key("now") || obj.keys().any(|k| !allowed.contains(k.as_str())) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "interaction.expire_due.v2 requires now and optional session_id, dry_run",
                    false,
                    None,
                ));
            }
            let session_id = match obj.get("session_id") {
                None | Some(Value::Null) => None,
                Some(v) if is_uuid_val(v) => v.as_str().map(str::to_string),
                _ => {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "session_id must be a canonical UUID",
                        false,
                        None,
                    ))
                }
            };
            let dry_run = match obj.get("dry_run") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => {
                    return Some(error_response(
                        id,
                        "invalid_request",
                        "dry_run must be a boolean",
                        false,
                        None,
                    ))
                }
            };
            let Some(now) = obj["now"].as_str().and_then(parse_sqlite_utc) else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "now must be an ISO-8601 timestamp",
                    false,
                    None,
                ));
            };
            let res = ctx
                .writer
                .submit(
                    "interaction.expire_due.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| store.expire_due_interactions(now, session_id.as_deref(), dry_run),
                )
                .await;
            Some(match res {
                Ok(v) => ok_response(id, v),
                Err(e) => map_writer_err(id, e),
            })
        }

        "interaction.decision.read.v2" => {
            let params = match require_exact_keys(
                &request.params,
                &["session_id", "interaction_id", "request_key"],
                "interaction.decision.read.v2 requires session_id, interaction_id, and request_key",
            ) {
                Ok(p) => p,
                Err(e) => return Some(error_response(id, "invalid_request", e.message, false, None)),
            };
            if !is_uuid_val(&params["session_id"]) {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "session_id must be a canonical UUID",
                    false,
                    None,
                ));
            }
            let iid_is_null = params["interaction_id"].is_null();
            let rk_is_null = params["request_key"].is_null();
            if iid_is_null == rk_is_null {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "provide exactly one interaction_id or request_key",
                    false,
                    None,
                ));
            }
            let iid = if iid_is_null {
                None
            } else if is_uuid_val(&params["interaction_id"]) {
                params["interaction_id"].as_str().map(str::to_string)
            } else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "interaction_id must be a canonical UUID",
                    false,
                    None,
                ));
            };
            let rk = if rk_is_null {
                None
            } else if let Some(s) = is_bounded_nonempty_str(&params["request_key"], 255) {
                Some(s.to_string())
            } else {
                return Some(error_response(
                    id,
                    "invalid_request",
                    "request_key must contain 1 to 255 characters",
                    false,
                    None,
                ));
            };
            let sid = params["session_id"].as_str().unwrap_or("").to_string();
            let res = ctx
                .writer
                .submit(
                    "interaction.decision.read.v2",
                    WriterLane::Primary,
                    deadline_mono_ns,
                    move |store| {
                        let now = Utc::now();
                        store.expire_due_interactions(now, Some(&sid), false)?;
                        store.read_interaction_decision(&sid, iid.as_deref(), rk.as_deref(), now)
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

fn validate_interaction_registration(
    value: &Value,
) -> Result<(Map<String, Value>, DateTime<Utc>, Option<DateTime<Utc>>), String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "interaction has invalid fields".to_string())?;
    let expected: HashSet<&str> = [
        "session_id",
        "runtime_key",
        "provider",
        "device_id",
        "source",
        "reply_transport",
        "provider_request_id",
        "request_key",
        "kind",
        "tool_name",
        "title",
        "summary",
        "request_payload",
        "can_respond",
        "occurred_at",
        "expires_at",
        "single_active",
    ]
    .into_iter()
    .collect();
    if obj.len() != expected.len() || !expected.iter().all(|k| obj.contains_key(*k)) {
        return Err("interaction has invalid fields".to_string());
    }
    if !is_uuid_val(&obj["session_id"]) {
        return Err("interaction.session_id must be a canonical UUID".to_string());
    }
    for (field, max_len) in [
        ("runtime_key", 255usize),
        ("provider", 64),
        ("request_key", 255),
        ("kind", 64),
    ] {
        if is_bounded_nonempty_str(&obj[field], max_len).is_none() {
            return Err(format!(
                "interaction.{field} must contain 1 to {max_len} characters"
            ));
        }
    }
    for (field, max_len) in [
        ("device_id", 255usize),
        ("source", 64),
        ("reply_transport", 64),
        ("provider_request_id", 255),
        ("tool_name", 128),
        ("title", 160),
        ("summary", 256),
    ] {
        let raw = &obj[field];
        if !raw.is_null() {
            let ok = raw
                .as_str()
                .map(|s| !s.is_empty() && s.len() <= max_len)
                .unwrap_or(false);
            if !ok {
                return Err(format!(
                    "interaction.{field} must be null or contain 1 to {max_len} characters"
                ));
            }
        }
    }
    if !obj["request_payload"].is_object() {
        return Err("interaction.request_payload must be an object".to_string());
    }
    if serde_json::to_string(&obj["request_payload"])
        .map(|s| s.len() > 512 * 1024)
        .unwrap_or(true)
    {
        return Err("interaction.request_payload is too large".to_string());
    }
    for field in ["can_respond", "single_active"] {
        if !obj[field].is_boolean() {
            return Err(format!("interaction.{field} must be a boolean"));
        }
    }
    let occurred_at = obj["occurred_at"]
        .as_str()
        .and_then(parse_sqlite_utc)
        .ok_or_else(|| "interaction.occurred_at must be an ISO-8601 timestamp".to_string())?;
    let expires_at = if obj["expires_at"].is_null() {
        None
    } else {
        Some(
            obj["expires_at"]
                .as_str()
                .and_then(parse_sqlite_utc)
                .ok_or_else(|| "interaction.expires_at must be an ISO-8601 timestamp".to_string())?,
        )
    };
    if obj["kind"].as_str() == Some("permission_prompt") {
        let contract = match obj["provider"].as_str() {
            Some("claude") => Some(("claude_permission_gate", "claude_pretooluse_pull")),
            Some("cursor") => Some(("cursor_permission_gate", "cursor_permission_poll")),
            _ => None,
        };
        let Some((exp_src, exp_rt)) = contract else {
            return Err("permission_prompt provider is unsupported".to_string());
        };
        if obj["source"].as_str() != Some(exp_src)
            || obj["reply_transport"].as_str() != Some(exp_rt)
        {
            return Err("permission_prompt source/transport does not match provider".to_string());
        }
        if expires_at.is_none() {
            return Err("permission_prompt expires_at is required".to_string());
        }
    }
    Ok((obj.clone(), occurred_at, expires_at))
}
