//! RPC handlers for `machine.workspace.list.v2`, `session.continuation.lookup.v2`,
//! and `catalogd.session.reconcile_visibility_all.v2`.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

pub async fn try_dispatch_visibility_ws_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "machine.workspace.list.v2" => {
            handle_list_machine_workspaces(ctx, request, deadline_mono_ns).await
        }
        "session.continuation.lookup.v2" => {
            handle_lookup_continuation(ctx, request, deadline_mono_ns).await
        }
        "catalogd.session.reconcile_visibility_all.v2" => {
            handle_reconcile_all_visibility(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_list_machine_workspaces(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["days_back", "device_id", "limit", "owner_id"],
        "machine.workspace.list.v2 has invalid parameters",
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
                "owner_id must be a positive integer",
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
    let limit = match strict_i64(&params["limit"]) {
        Some(v) if (1..=50).contains(&v) => v as usize,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be an integer from 1 through 50",
                false,
                None,
            );
        }
    };
    let days_back = match strict_i64(&params["days_back"]) {
        Some(v) if (1..=180).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "days_back must be an integer from 1 through 180",
                false,
                None,
            );
        }
    };

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c
            .read_store
            .list_machine_workspaces(owner_id, &device_id, limit, days_back, deadline_mono_ns)
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_lookup_continuation(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["lookup"],
        "session.continuation.lookup.v2 requires lookup",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["lookup"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.continuation.lookup.v2 requires lookup",
            false,
            None,
        );
    };
    for req_key in [
        "parent_session_id",
        "owner_id",
        "client_request_id",
        "target_device_id",
        "message",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "lookup is missing required fields",
                false,
                None,
            );
        }
    }
    let Some(owner_id) = strict_i64(&obj["owner_id"]) else {
        return error_response(
            id,
            "invalid_request",
            "lookup.owner_id must be an integer",
            false,
            None,
        );
    };
    let Some(parent_sid) = obj["parent_session_id"].as_str().filter(|s| is_canonical_uuid(s)) else {
        return error_response(
            id,
            "invalid_request",
            "lookup.parent_session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let parent_session_id = parent_sid.to_string();
    let client_request_id = obj["client_request_id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| obj["client_request_id"].to_string());
    let target_device_id = obj["target_device_id"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let explicit_cwd = obj
        .get("target_cwd")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let message = obj["message"].as_str().unwrap_or("").to_string();

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c.read_store.lookup_continuation_by_request_id(
            &parent_session_id,
            owner_id,
            &client_request_id,
            &target_device_id,
            explicit_cwd.as_deref(),
            &message,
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

async fn handle_reconcile_all_visibility(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["apply", "observed_at"],
        "catalogd.session.reconcile_visibility_all.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(apply) = params["apply"].as_bool() else {
        return error_response(id, "invalid_request", "apply must be a boolean", false, None);
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "reconcile_all_session_visibility",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.reconcile_all_session_visibility(apply, observed_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
