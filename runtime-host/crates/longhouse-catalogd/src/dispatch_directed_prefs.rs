//! RPC handlers for session preferences and directed inputs (INTERACTIVE lane writes + reads).

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

fn require_uuid(val: &Value, field: &str) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!("{field} must be a canonical UUID"));
    };
    if !is_canonical_uuid(s) {
        return Err(format!("{field} must be a canonical UUID"));
    }
    Ok(s.to_string())
}

fn require_pos_i64(val: &Value, field: &str) -> Result<i64, String> {
    match strict_i64(val) {
        Some(n) if n > 0 => Ok(n),
        _ => Err(format!("{field} must be a positive integer")),
    }
}

pub async fn try_dispatch_directed_prefs_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "session.preferences.update.v2" => {
            handle_update_session_preferences(ctx, request, deadline_mono_ns).await
        }
        "directed_input.create.v2" => {
            handle_create_directed_input(ctx, request, deadline_mono_ns).await
        }
        "directed_input.link_receipt.v2" => {
            handle_link_directed_input_receipt(ctx, request, deadline_mono_ns).await
        }
        "directed_input.list.v2" => {
            handle_list_directed_inputs(ctx, request, deadline_mono_ns).await
        }
        "directed_input.read.v2" => {
            handle_read_directed_input(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_update_session_preferences(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.preferences.update.v2 has invalid parameters",
            false,
            None,
        );
    };
    let required: HashSet<&str> = ["session_id", "owner_id", "observed_at"]
        .into_iter()
        .collect();
    let allowed: HashSet<&str> = [
        "session_id",
        "owner_id",
        "observed_at",
        "done",
        "done_through",
        "notification_muted",
        "user_hidden_from_timeline",
        "last_read_at",
        "last_user_input_at",
    ]
    .into_iter()
    .collect();
    let present: HashSet<&str> = params.keys().map(|k| k.as_str()).collect();
    if !required.is_subset(&present) || !present.is_subset(&allowed) {
        return error_response(
            id,
            "invalid_request",
            "session.preferences.update.v2 has invalid parameters",
            false,
            None,
        );
    }

    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let parse_opt_bool = |key: &str| -> Result<Option<bool>, String> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_bool()
                .map(Some)
                .ok_or_else(|| format!("{key} must be a boolean or null")),
        }
    };
    let done = match parse_opt_bool("done") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let notification_muted = match parse_opt_bool("notification_muted") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let user_hidden_from_timeline = match parse_opt_bool("user_hidden_from_timeline") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let has_done_through = params
        .get("done_through")
        .map(|v| !v.is_null())
        .unwrap_or(false);
    if has_done_through && done != Some(true) {
        return error_response(
            id,
            "invalid_request",
            "done_through requires done=true",
            false,
            None,
        );
    }

    let parse_opt_dt = |key: &str| -> Result<Option<DateTime<Utc>>, String> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => parse_dt(v, key).map(Some),
        }
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let done_through = match parse_opt_dt("done_through") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let last_read_at = match parse_opt_dt("last_read_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let last_user_input_at = match parse_opt_dt("last_user_input_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    if done.is_none()
        && notification_muted.is_none()
        && user_hidden_from_timeline.is_none()
        && last_read_at.is_none()
        && last_user_input_at.is_none()
    {
        return error_response(
            id,
            "invalid_request",
            "at least one preference must be provided",
            false,
            None,
        );
    }

    let result = match ctx
        .writer
        .submit(
            "update_session_preferences",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| {
                store.update_session_preferences(
                    &session_id,
                    owner_id,
                    done,
                    done_through,
                    notification_muted,
                    user_hidden_from_timeline,
                    observed_at,
                    last_read_at,
                    last_user_input_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}

async fn handle_create_directed_input(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "client_request_id",
            "created_at",
            "owner_id",
            "reply_to_id",
            "source_session_id",
            "target_session_id",
            "text",
        ],
        "directed_input.create.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };

    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let reply_to_id = if params["reply_to_id"].is_null() {
        None
    } else {
        match require_pos_i64(&params["reply_to_id"], "reply_to_id") {
            Ok(v) => Some(v),
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        }
    };
    let source_session_id = match require_uuid(&params["source_session_id"], "source_session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let target_session_id = match require_uuid(&params["target_session_id"], "target_session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(text_s) = is_bounded_nonempty_str(&params["text"], 4_000) else {
        return error_response(
            id,
            "invalid_request",
            "text must be a bounded non-empty string",
            false,
            None,
        );
    };
    let text = text_s.to_string();
    let Some(req_id_s) = is_bounded_nonempty_str(&params["client_request_id"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "client_request_id must be a bounded non-empty string",
            false,
            None,
        );
    };
    let client_request_id = req_id_s.to_string();
    let created_at = match parse_dt(&params["created_at"], "created_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "create_directed_input",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| {
                store.create_directed_input(
                    owner_id,
                    &source_session_id,
                    &target_session_id,
                    &text,
                    reply_to_id,
                    &client_request_id,
                    created_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result
        .get("idempotency_conflict")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return error_response(
            id,
            "conflict",
            "client_request_id was reused with different content",
            false,
            None,
        );
    }
    if let Some(reason) = result.get("invalid").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "invalid_request",
            "directed input is invalid",
            false,
            None,
            json!({ "reason": reason }),
        );
    }
    if let Some(missing) = result.get("not_found").and_then(|v| v.as_str()) {
        return error_response(
            id,
            "not_found",
            format!("{missing} not found for owner"),
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_link_directed_input_receipt(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "directed_input_id",
            "input_receipt_id",
            "observed_at",
            "owner_id",
        ],
        "directed_input.link_receipt.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let directed_input_id =
        match require_pos_i64(&params["directed_input_id"], "directed_input_id") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let input_receipt_id = match require_uuid(&params["input_receipt_id"], "input_receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "link_directed_input_receipt",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| {
                store.link_directed_input_receipt(
                    owner_id,
                    directed_input_id,
                    &input_receipt_id,
                    observed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(missing) = result.get("not_found").and_then(|v| v.as_str()) {
        return error_response(
            id,
            "not_found",
            format!("{missing} not found for owner"),
            false,
            None,
        );
    }
    if result.get("conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "directed input already linked to a different receipt",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_list_directed_inputs(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["after_id", "direction", "limit", "owner_id", "session_id"],
        "directed_input.list.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let after_id = match strict_i64(&params["after_id"]) {
        Some(n) if n >= 0 => n,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "after_id must be a non-negative integer",
                false,
                None,
            );
        }
    };
    let direction = match params["direction"].as_str() {
        Some(d @ ("inbound" | "outbound" | "all")) => d.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "direction must be inbound, outbound, or all",
                false,
                None,
            );
        }
    };
    let limit = match strict_i64(&params["limit"]) {
        Some(n) if (1..=200).contains(&n) => n,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be between 1 and 200",
                false,
                None,
            );
        }
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.list_directed_inputs(
            owner_id,
            &session_id,
            &direction,
            after_id,
            limit,
            deadline_mono_ns,
        )
    })
    .await;
    match res {
        Ok(Ok(val)) => {
            if val.get("found").and_then(|v| v.as_bool()) != Some(true) {
                return error_response(id, "not_found", "session not found for owner", false, None);
            }
            ok_response(id, val)
        }
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_read_directed_input(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["directed_input_id", "owner_id"],
        "directed_input.read.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let directed_input_id =
        match require_pos_i64(&params["directed_input_id"], "directed_input_id") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .read_directed_input(owner_id, directed_input_id, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => {
            if val.get("found").and_then(|v| v.as_bool()) != Some(true) {
                return error_response(
                    id,
                    "not_found",
                    "directed input not found for owner",
                    false,
                    None,
                );
            }
            ok_response(id, val)
        }
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}
