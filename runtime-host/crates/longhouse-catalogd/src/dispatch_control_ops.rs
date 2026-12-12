//! RPC handlers for control.grant.read.v2, control.command.prepare.v2,
//! control.command_result.apply.v2, and interaction.repair.expire.v2.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};
use crate::store_control_ops::{ControlCommandResultMessage, PrepareControlCommandInput};

fn require_uuid(val: &Value, field: &str) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!("{field} must be a canonical UUID"));
    };
    if !is_canonical_uuid(s) {
        return Err(format!("{field} must be a canonical UUID"));
    }
    Ok(s.to_string())
}

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

pub async fn try_dispatch_control_ops_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "control.grant.read.v2" => handle_read_control_grant(ctx, request, deadline_mono_ns).await,
        "control.command.prepare.v2" => {
            handle_prepare_control_command(ctx, request, deadline_mono_ns).await
        }
        "control.command_result.apply.v2" => {
            handle_apply_control_command_result(ctx, request, deadline_mono_ns).await
        }
        "interaction.repair.expire.v2" => {
            handle_repair_expire_interaction(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_read_control_grant(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["capability", "device_id", "provider", "session_id"],
        "control.grant.read.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(dev_s) = is_bounded_nonempty_str(&params["device_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "device_id must contain 1 to 255 characters",
            false,
            None,
        );
    };
    let device_id = dev_s.to_string();
    let Some(prov_s) = is_bounded_nonempty_str(&params["provider"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "provider must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let provider = prov_s.to_string();
    let Some(cap_s) = params["capability"].as_str() else {
        return error_response(id, "invalid_request", "capability is not recognized", false, None);
    };
    if !matches!(cap_s, "send" | "interrupt" | "terminate") {
        return error_response(id, "invalid_request", "capability is not recognized", false, None);
    }
    let capability = cap_s.to_string();

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c.read_store.read_control_grant(
            &session_id,
            &device_id,
            &provider,
            &capability,
            deadline_mono_ns,
        )
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_prepare_control_command(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "capability",
            "command_id",
            "command_type",
            "device_id",
            "operation_id",
            "owner_id",
            "provider",
            "request_payload",
            "session_id",
            "timeout_secs",
        ],
        "control.command.prepare.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let operation_id = match require_uuid(&params["operation_id"], "operation_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let owner_id = match strict_i64(&params["owner_id"]) {
        Some(v) if v > 0 => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "owner_id must be a positive integer",
                false,
                None,
            );
        }
    };
    let Some(device_id) = is_bounded_nonempty_str(&params["device_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "device_id must contain 1 to 255 characters",
            false,
            None,
        );
    };
    let Some(provider) = is_bounded_nonempty_str(&params["provider"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "provider must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let Some(command_type) = is_bounded_nonempty_str(&params["command_type"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "command_type must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let Some(command_id) = is_bounded_nonempty_str(&params["command_id"], 96) else {
        return error_response(
            id,
            "invalid_request",
            "command_id must contain 1 to 96 characters",
            false,
            None,
        );
    };
    let Some(capability) = params["capability"].as_str() else {
        return error_response(id, "invalid_request", "capability is not recognized", false, None);
    };
    if !matches!(capability, "send" | "interrupt" | "terminate") {
        return error_response(id, "invalid_request", "capability is not recognized", false, None);
    }
    if !params["request_payload"].is_object() {
        return error_response(
            id,
            "invalid_request",
            "request_payload must be an object",
            false,
            None,
        );
    }
    let timeout_secs = match strict_i64(&params["timeout_secs"]) {
        Some(v) if (1..=300).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "timeout_secs must be an integer from 1 through 300",
                false,
                None,
            );
        }
    };

    let input = PrepareControlCommandInput {
        operation_id,
        owner_id,
        session_id,
        device_id: device_id.to_string(),
        provider: provider.to_string(),
        command_type: command_type.to_string(),
        command_id: command_id.to_string(),
        capability: capability.to_string(),
        request_payload: params["request_payload"].clone(),
        timeout_secs,
    };

    match ctx
        .writer
        .submit(
            "prepare_control_command",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| store.prepare_control_command(&input),
        )
        .await
    {
        Ok(r) => {
            if r.get("reason").and_then(|v| v.as_str()) == Some("idempotency_conflict") {
                return error_response(
                    id,
                    "conflict",
                    "command_id was reused with different attributes",
                    false,
                    None,
                );
            }
            ok_response(id, r)
        }
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_apply_control_command_result(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "message", "owner_id"],
        "control.command_result.apply.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match strict_i64(&params["owner_id"]) {
        Some(v) if v >= 0 => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "owner_id must be a non-negative integer",
                false,
                None,
            );
        }
    };
    let Some(dev_s) = is_bounded_nonempty_str(&params["device_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "device_id must contain 1 to 255 characters",
            false,
            None,
        );
    };
    let device_id = dev_s.to_string();

    let Some(msg_obj) = params["message"].as_object() else {
        return error_response(id, "invalid_request", "message must be an object", false, None);
    };
    if !msg_obj
        .keys()
        .all(|k| matches!(k.as_str(), "type" | "command_id" | "ok" | "result" | "error" | "session_id"))
    {
        return error_response(id, "invalid_request", "message has invalid fields", false, None);
    }
    let Some(cmd_id_s) = msg_obj
        .get("command_id")
        .and_then(|v| is_bounded_nonempty_str(v, 96))
    else {
        return error_response(
            id,
            "invalid_request",
            "message.command_id must contain 1 to 96 characters",
            false,
            None,
        );
    };
    let Some(ok_flag) = msg_obj.get("ok").and_then(|v| v.as_bool()) else {
        return error_response(id, "invalid_request", "message.ok must be a boolean", false, None);
    };
    if let Some(t) = msg_obj.get("type") {
        if !t.is_null() && t.as_str() != Some("command_result") {
            return error_response(
                id,
                "invalid_request",
                "message.type must be command_result or null",
                false,
                None,
            );
        }
    }
    let result_val = match msg_obj.get("result") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "message.result must be an object or null",
                false,
                None,
            );
        }
    };
    let error_val = match msg_obj.get("error") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "message.error must be an object or null",
                false,
                None,
            );
        }
    };
    let session_id = match msg_obj.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.len() <= 64 => Some(s.clone()),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "message.session_id must be a string of at most 64 characters or null",
                false,
                None,
            );
        }
    };

    let msg = ControlCommandResultMessage {
        command_id: cmd_id_s.to_string(),
        ok: ok_flag,
        result: result_val,
        error: error_val,
        session_id,
    };

    match ctx
        .writer
        .submit(
            "apply_control_command_result",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.apply_control_command_result(owner_id, &device_id, &msg),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_repair_expire_interaction(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "dry_run",
            "expected_reply_transport",
            "expected_source",
            "expected_updated_at",
            "interaction_id",
            "now",
            "session_id",
        ],
        "interaction.repair.expire.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                id,
                "invalid_request",
                "session_id and interaction_id must be canonical UUIDs",
                false,
                None,
            );
        }
    };
    let interaction_id = match require_uuid(&params["interaction_id"], "interaction_id") {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                id,
                "invalid_request",
                "session_id and interaction_id must be canonical UUIDs",
                false,
                None,
            );
        }
    };
    let Some(src_s) = is_bounded_nonempty_str(&params["expected_source"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "expected_source must be a non-empty string",
            false,
            None,
        );
    };
    let Some(rt_s) = is_bounded_nonempty_str(&params["expected_reply_transport"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "expected_reply_transport must be a non-empty string",
            false,
            None,
        );
    };
    let Some(dry_run) = params["dry_run"].as_bool() else {
        return error_response(id, "invalid_request", "dry_run must be a boolean", false, None);
    };
    let expected_updated_at =
        match parse_dt(&params["expected_updated_at"], "expected_updated_at") {
            Ok(dt) => dt,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let now = match parse_dt(&params["now"], "now") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let expected_source = src_s.to_string();
    let expected_reply_transport = rt_s.to_string();

    match ctx
        .writer
        .submit(
            "repair_expire_interaction",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.repair_expire_interaction(
                    &session_id,
                    &interaction_id,
                    expected_updated_at,
                    &expected_source,
                    &expected_reply_transport,
                    now,
                    dry_run,
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
