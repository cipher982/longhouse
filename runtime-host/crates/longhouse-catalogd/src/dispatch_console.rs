//! RPC handlers for `session.console.create.v2`, `session.console.turn.starting_for_device.v2`,
//! `session.branch.create.v2`, and `session.continuation.fallback_brief.v2`.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::sync::Arc;
use uuid::Uuid;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

pub async fn try_dispatch_console_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "session.console.create.v2" => {
            handle_create_console_session(ctx, request, deadline_mono_ns).await
        }
        "session.console.turn.starting_for_device.v2" => {
            handle_list_starting_console_turns(ctx, request, deadline_mono_ns).await
        }
        "session.branch.create.v2" => {
            handle_create_branch_session(ctx, request, deadline_mono_ns).await
        }
        "session.continuation.fallback_brief.v2" => {
            handle_fallback_continuation_to_brief(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_create_console_session(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["session"],
        "session.console.create.v2 requires session",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["session"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.console.create.v2 requires session",
            false,
            None,
        );
    };
    for req_key in [
        "session_id",
        "thread_id",
        "owner_id",
        "provider",
        "device_id",
        "cwd",
        "started_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "console session is missing required fields",
                false,
                None,
            );
        }
    }
    for uuid_field in ["session_id", "thread_id"] {
        let valid = obj[uuid_field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .is_some();
        if !valid {
            return error_response(
                id,
                "invalid_request",
                "console session ids must be UUIDs",
                false,
                None,
            );
        }
    }
    let started_at = match parse_dt(&obj["started_at"], "console session.started_at") {
        Ok(dt) => dt,
        Err(_) => {
            return error_response(
                id,
                "invalid_request",
                "console session ids must be UUIDs",
                false,
                None,
            );
        }
    };
    if strict_i64(&obj["owner_id"]).map(|v| v <= 0).unwrap_or(true) {
        return error_response(
            id,
            "invalid_request",
            "console session owner_id must be positive",
            false,
            None,
        );
    }
    for field in ["provider", "device_id", "cwd"] {
        if is_bounded_nonempty_str(&obj[field], 1024).is_none() {
            return error_response(
                id,
                "invalid_request",
                format!("console session {field} is invalid"),
                false,
                None,
            );
        }
    }

    let data = obj.clone();
    match ctx
        .writer
        .submit(
            "create_console_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_console_session(&data, started_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_list_starting_console_turns(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "owner_id"],
        "session.console.turn.starting_for_device.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match strict_i64(&params["owner_id"]) {
        Some(v) if v > 0 => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "console turn device identity is invalid",
                false,
                None,
            );
        }
    };
    let Some(dev_s) = is_bounded_nonempty_str(&params["device_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "console turn device identity is invalid",
            false,
            None,
        );
    };
    let device_id = dev_s.to_string();

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c
            .read_store
            .list_starting_console_turns_for_device(owner_id, &device_id, deadline_mono_ns)
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_create_branch_session(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["branch"],
        "session.branch.create.v2 requires branch",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["branch"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.branch.create.v2 requires branch",
            false,
            None,
        );
    };
    for req_key in [
        "parent_session_id",
        "session_id",
        "thread_id",
        "owner_id",
        "message",
        "client_request_id",
        "created_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "branch is missing required fields",
                false,
                None,
            );
        }
    }
    for uuid_field in ["parent_session_id", "session_id", "thread_id"] {
        let valid = obj[uuid_field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .is_some();
        if !valid {
            return error_response(
                id,
                "invalid_request",
                format!("branch.{uuid_field} must be a valid UUID"),
                false,
                None,
            );
        }
    }
    let created_at = match parse_dt(&obj["created_at"], "branch.created_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let data = obj.clone();

    match ctx
        .writer
        .submit(
            "create_branch_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_branch_session(&data, created_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_fallback_continuation_to_brief(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["fallback"],
        "session.continuation.fallback_brief.v2 requires fallback",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["fallback"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.continuation.fallback_brief.v2 requires fallback",
            false,
            None,
        );
    };
    for req_key in [
        "session_id",
        "owner_id",
        "message",
        "provider_prompt_prefix",
        "client_request_id",
        "created_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "fallback is missing required fields",
                false,
                None,
            );
        }
    }
    let Some(owner_id) = strict_i64(&obj["owner_id"]) else {
        return error_response(
            id,
            "invalid_request",
            "fallback.owner_id must be an integer",
            false,
            None,
        );
    };
    let Some(sid) = obj["session_id"].as_str().filter(|s| is_canonical_uuid(s)) else {
        return error_response(
            id,
            "invalid_request",
            "fallback.session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let created_at = match parse_dt(&obj["created_at"], "fallback.created_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = sid.to_string();
    let message = obj["message"].as_str().unwrap_or("").to_string();
    let provider_prompt_prefix = obj["provider_prompt_prefix"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let client_request_id = obj["client_request_id"]
        .as_str()
        .unwrap_or("")
        .to_string();

    match ctx
        .writer
        .submit(
            "fallback_continuation_to_brief",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.fallback_continuation_to_brief(
                    &session_id,
                    owner_id,
                    &message,
                    &provider_prompt_prefix,
                    &client_request_id,
                    created_at,
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
