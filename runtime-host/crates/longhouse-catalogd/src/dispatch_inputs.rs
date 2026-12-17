//! RPC handlers for session input attachments, receipts list/export, cancel, and refused steer withdrawal.

use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    canonical_uuid, is_bounded_nonempty_str, is_lower_sha256, require_exact_keys, strict_i64,
    ValidationError,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::path::{Component, Path};
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{
    map_read_err, map_writer_err, parse_dt, require_uuid_val as require_uuid, WriterContext,
};
use crate::store_inputs::{
    InputAttachmentInput, InputLinkCandidateInput, InputReceiptUpsertInput,
};

fn require_pos_i64(val: &Value, field: &str) -> Result<i64, String> {
    match strict_i64(val) {
        Some(v) if v > 0 => Ok(v),
        _ => Err(format!("{field} must be a positive integer")),
    }
}

pub async fn try_dispatch_inputs_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "session.input.attachment.create.v2" => {
            handle_create_input_attachment(ctx, request, deadline_mono_ns).await
        }
        "session.input.attachment.delete.v2" => {
            handle_delete_input_attachments(ctx, request, deadline_mono_ns).await
        }
        "session.input.attachment.list.v2" => {
            handle_list_input_attachments(ctx, request, deadline_mono_ns).await
        }
        "session.input.attachment.read.v2" => {
            handle_read_input_attachment(ctx, request, deadline_mono_ns).await
        }
        "session.input.receipts.list.v2" => {
            handle_list_session_input_receipts(ctx, request, deadline_mono_ns).await
        }
        "session.input.export.list.v2" => {
            handle_export_session_inputs(ctx, request, deadline_mono_ns).await
        }
        "session.input.cancel.v2" => {
            handle_cancel_input_receipt(ctx, request, deadline_mono_ns).await
        }
        "session.input.steer.withdraw.v2" => {
            handle_withdraw_refused_steer(ctx, request, deadline_mono_ns).await
        }
        "session.input.sweep_stale.v2" => {
            handle_sweep_stale_delivering(ctx, request, deadline_mono_ns).await
        }
        "session.input.finish.v2" => {
            handle_finish_queued_input(ctx, request, deadline_mono_ns).await
        }
        "session.input.receipt.upsert.v2" => {
            handle_upsert_input_receipt(ctx, request, deadline_mono_ns).await
        }
        "session.input.receipt.read.v2" => {
            handle_read_input_receipt(ctx, request, deadline_mono_ns).await
        }
        "session.input.recent.list.v2" => {
            handle_list_recent_input_receipts(ctx, request, deadline_mono_ns).await
        }
        "session.input.origins.list.v2" => {
            handle_list_input_receipts_for_events(ctx, request, deadline_mono_ns).await
        }
        "session.input.link_events.v2" => {
            handle_link_input_receipts(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_create_input_attachment(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["allow_unbound", "attachment"],
        "session.input.attachment.create.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(allow_unbound) = params["allow_unbound"].as_bool() else {
        return error_response(
            id,
            "invalid_request",
            "allow_unbound must be a boolean",
            false,
            None,
        );
    };
    let att_obj = match require_exact_keys(
        &params["attachment"],
        &[
            "blob_path",
            "byte_size",
            "expires_at",
            "id",
            "input_receipt_id",
            "mime_type",
            "original_byte_size",
            "original_filename",
            "owner_id",
            "session_id",
            "sha256",
        ],
        "attachment has invalid fields",
    ) {
        Ok(o) => o,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };

    let att_id = match require_uuid(&att_obj["id"], "attachment.id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let input_receipt_id = match require_uuid(&att_obj["input_receipt_id"], "attachment.input_receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&att_obj["session_id"], "attachment.session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let owner_id = match require_pos_i64(&att_obj["owner_id"], "attachment.owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(mime_s) = is_bounded_nonempty_str(&att_obj["mime_type"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "attachment.mime_type must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let byte_size = match strict_i64(&att_obj["byte_size"]) {
        Some(v) if (1..=2 * 1024 * 1024).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "attachment.byte_size must be between 1 byte and 2 MiB",
                false,
                None,
            );
        }
    };
    let Some(sha_s) = att_obj["sha256"].as_str() else {
        return error_response(id, "invalid_request", "attachment.sha256 must be lowercase hex", false, None);
    };
    if !is_lower_sha256(sha_s) {
        return error_response(id, "invalid_request", "attachment.sha256 must be lowercase hex", false, None);
    }
    let Some(blob_s) = is_bounded_nonempty_str(&att_obj["blob_path"], 1024) else {
        return error_response(id, "invalid_request", "attachment.blob_path must be a safe relative path", false, None);
    };
    let blob_p = Path::new(blob_s);
    if blob_p.is_absolute()
        || blob_s.contains('\\')
        || blob_s.contains('\0')
        || blob_p
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return error_response(id, "invalid_request", "attachment.blob_path must be a safe relative path", false, None);
    }
    let original_filename = match &att_obj["original_filename"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 255) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "attachment.original_filename must be null or contain 1 to 255 characters",
                    false,
                    None,
                );
            }
        },
    };
    let original_byte_size = match &att_obj["original_byte_size"] {
        Value::Null => None,
        v => match strict_i64(v) {
            Some(n) if n >= 0 => Some(n),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "attachment.original_byte_size must be a non-negative integer or null",
                    false,
                    None,
                );
            }
        },
    };
    let expires_at = match parse_dt(&att_obj["expires_at"], "attachment.expires_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let input = InputAttachmentInput {
        id: att_id,
        input_receipt_id,
        owner_id,
        session_id,
        mime_type: mime_s.to_string(),
        byte_size,
        sha256: sha_s.to_string(),
        blob_path: blob_s.to_string(),
        original_filename,
        original_byte_size,
        expires_at,
    };

    match ctx
        .writer
        .submit(
            "create_input_attachment",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_input_attachment(&input, allow_unbound),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_delete_input_attachments(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["input_receipt_id", "owner_id", "session_id"],
        "session.input.attachment.delete.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let input_receipt_id = match require_uuid(&params["input_receipt_id"], "input_receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "delete_input_attachments",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.delete_input_attachments(owner_id, &session_id, &input_receipt_id),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_list_input_attachments(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["input_receipt_id", "owner_id", "session_id"],
        "session.input.attachment.list.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let input_receipt_id = match require_uuid(&params["input_receipt_id"], "input_receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.list_input_attachments(
            owner_id,
            &session_id,
            &input_receipt_id,
            deadline_mono_ns,
        )
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_read_input_attachment(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["attachment_id", "input_receipt_id", "owner_id", "session_id"],
        "session.input.attachment.read.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let input_receipt_id = match require_uuid(&params["input_receipt_id"], "input_receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let attachment_id = match require_uuid(&params["attachment_id"], "attachment_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.read_input_attachment(
            owner_id,
            &session_id,
            &input_receipt_id,
            &attachment_id,
            deadline_mono_ns,
        )
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_list_session_input_receipts(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["session_id"],
        "session.input.receipts.list.v2 requires a canonical session_id",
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
                "session.input.receipts.list.v2 requires a canonical session_id",
                false,
                None,
            );
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .list_session_input_receipts(&session_id, 50, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_export_session_inputs(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["after", "limit", "owner_id", "session_id"],
        "session.input.export.list.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let limit = match strict_i64(&params["limit"]) {
        Some(v) if (1..=500).contains(&v) => v as usize,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be an integer from 1 through 500",
                false,
                None,
            );
        }
    };
    let after = match &params["after"] {
        Value::Null => None,
        Value::Array(arr) if arr.len() == 2 => {
            let Some(ts_s) = is_bounded_nonempty_str(&arr[0], 255) else {
                return error_response(
                    id,
                    "invalid_request",
                    "after must be null or [created_at, id]",
                    false,
                    None,
                );
            };
            let Some(id_s) = is_bounded_nonempty_str(&arr[1], 255) else {
                return error_response(
                    id,
                    "invalid_request",
                    "after must be null or [created_at, id]",
                    false,
                    None,
                );
            };
            let Some(dt) = parse_sqlite_utc(ts_s) else {
                return error_response(
                    id,
                    "invalid_request",
                    "after[0] must be an ISO timestamp",
                    false,
                    None,
                );
            };
            Some((dt, id_s.to_string()))
        }
        _ => {
            return error_response(
                id,
                "invalid_request",
                "after must be null or [created_at, id]",
                false,
                None,
            );
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .export_session_inputs(owner_id, &session_id, after, limit, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_cancel_input_receipt(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["receipt_id", "session_id"],
        "session.input.cancel.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let receipt_id = match require_uuid(&params["receipt_id"], "receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "cancel_input_receipt",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.cancel_input_receipt(&session_id, &receipt_id),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_withdraw_refused_steer(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["delivery_request_id", "receipt_id", "session_id"],
        "session.input.steer.withdraw.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let receipt_id = match require_uuid(&params["receipt_id"], "receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(dr_s) = is_bounded_nonempty_str(&params["delivery_request_id"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "delivery_request_id must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let delivery_request_id = dr_s.to_string();

    match ctx
        .writer
        .submit(
            "withdraw_refused_steer_receipt",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.withdraw_refused_steer_receipt(&session_id, &receipt_id, &delivery_request_id)
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_sweep_stale_delivering(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["limit"],
        "session.input.sweep_stale.v2 requires limit",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let limit = match strict_i64(&params["limit"]) {
        Some(v) if (1..=500).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be an integer from 1 through 500",
                false,
                None,
            );
        }
    };
    match ctx
        .writer
        .submit(
            "sweep_stale_delivering_inputs",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.sweep_stale_delivering_inputs(limit),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_finish_queued_input(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "command",
            "delivery_request_id",
            "durable_event_id",
            "error",
            "receipt_id",
            "status",
        ],
        "session.input.finish.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let receipt_id = match require_uuid(&params["receipt_id"], "receipt_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(dr_s) = is_bounded_nonempty_str(&params["delivery_request_id"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "delivery_request_id must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let delivery_request_id = dr_s.to_string();
    let Some(status_s) = params["status"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "status must be delivered, failed, or queued",
            false,
            None,
        );
    };
    if !matches!(status_s, "delivered" | "failed" | "queued") {
        return error_response(
            id,
            "invalid_request",
            "status must be delivered, failed, or queued",
            false,
            None,
        );
    }
    let status = status_s.to_string();
    let error = match &params["error"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 500) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "error must be null or contain 1 to 500 characters",
                    false,
                    None,
                );
            }
        },
    };
    let durable_event_id = match &params["durable_event_id"] {
        Value::Null => None,
        v => {
            if status != "delivered" {
                return error_response(
                    id,
                    "invalid_request",
                    "durable_event_id must be null or, for a delivered send, contain 1 to 128 characters",
                    false,
                    None,
                );
            }
            match is_bounded_nonempty_str(v, 128) {
                Some(s) => Some(s.to_string()),
                None => {
                    return error_response(
                        id,
                        "invalid_request",
                        "durable_event_id must be null or, for a delivered send, contain 1 to 128 characters",
                        false,
                        None,
                    );
                }
            }
        }
    };
    let command_json = match finish_command_json(&params["command"], &status) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "finish_queued_input",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.finish_queued_input(
                    &receipt_id,
                    &delivery_request_id,
                    &status,
                    error.as_deref(),
                    durable_event_id.as_deref(),
                    command_json.as_deref(),
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

/// The provider's answer to a delivered slash command, stored on its receipt:
/// `{name, ran, turn_started?}`, or null. Only a delivered send carries one.
fn finish_command_json(value: &Value, status: &str) -> Result<Option<String>, &'static str> {
    const SHAPE: &str = "command must be null or, for a delivered send, \
        {name: 1 to 64 characters, ran: boolean, turn_started?: boolean}";
    let Value::Object(obj) = value else {
        return if value.is_null() { Ok(None) } else { Err(SHAPE) };
    };
    let name = obj.get("name").cloned().unwrap_or(Value::Null);
    if status != "delivered"
        || obj.keys().any(|k| !matches!(k.as_str(), "name" | "ran" | "turn_started"))
        || is_bounded_nonempty_str(&name, 64).is_none()
        || !obj.get("ran").is_some_and(Value::is_boolean)
        || obj.get("turn_started").is_some_and(|v| !v.is_boolean())
    {
        return Err(SHAPE);
    }
    serde_json::to_string(value).map(Some).map_err(|_| SHAPE)
}

async fn handle_upsert_input_receipt(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["receipt"],
        "session.input.receipt.upsert.v2 requires receipt",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(raw_obj) = params["receipt"].as_object() else {
        return error_response(id, "invalid_request", "receipt has invalid fields", false, None);
    };
    // Allow payload_digest to be omitted (defaults to null), mirroring _validate_input_receipt.
    let mut rec_map = raw_obj.clone();
    rec_map.entry("payload_digest".to_string()).or_insert(Value::Null);
    let rec_val = Value::Object(rec_map);
    let rec = match require_exact_keys(
        &rec_val,
        &[
            "archive_session_input_id",
            "client_request_id",
            "control_command_id",
            "delivery_request_id",
            "device_id",
            "enqueue_archive_projection",
            "error",
            "expires_at",
            "intent",
            "owner_id",
            "payload_digest",
            "provider",
            "session_id",
            "status",
            "text",
            "thread_id",
        ],
        "receipt has invalid fields",
    ) {
        Ok(o) => o,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };

    let owner_id = match require_pos_i64(&rec["owner_id"], "receipt.owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&rec["session_id"], "receipt.session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(provider_s) = is_bounded_nonempty_str(&rec["provider"], 64) else {
        return error_response(
            id,
            "invalid_request",
            "receipt.provider must contain 1 to 64 characters",
            false,
            None,
        );
    };
    let Some(text_s) = rec["text"].as_str() else {
        return error_response(id, "invalid_request", "receipt.text must be at most 512 KiB", false, None);
    };
    if text_s.len() > 512 * 1024 {
        return error_response(id, "invalid_request", "receipt.text must be at most 512 KiB", false, None);
    }
    let Some(intent_s) = is_bounded_nonempty_str(&rec["intent"], 32) else {
        return error_response(
            id,
            "invalid_request",
            "receipt.intent must contain 1 to 32 characters",
            false,
            None,
        );
    };
    let Some(status_s) = is_bounded_nonempty_str(&rec["status"], 32) else {
        return error_response(
            id,
            "invalid_request",
            "receipt.status must contain 1 to 32 characters",
            false,
            None,
        );
    };
    let client_request_id = match &rec["client_request_id"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 255) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.client_request_id must be null or contain 1 to 255 characters",
                    false,
                    None,
                );
            }
        },
    };
    let device_id = match &rec["device_id"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 255) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.device_id must be null or contain 1 to 255 characters",
                    false,
                    None,
                );
            }
        },
    };
    let control_command_id = match &rec["control_command_id"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 96) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.control_command_id must be null or contain 1 to 96 characters",
                    false,
                    None,
                );
            }
        },
    };
    let delivery_request_id = match &rec["delivery_request_id"] {
        Value::Null => None,
        v => match is_bounded_nonempty_str(v, 64) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.delivery_request_id must be null or contain 1 to 64 characters",
                    false,
                    None,
                );
            }
        },
    };
    let payload_digest = match &rec["payload_digest"] {
        Value::Null => None,
        v => match v.as_str() {
            Some(s) if is_lower_sha256(s) => Some(s.to_string()),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.payload_digest must be null or lowercase sha256",
                    false,
                    None,
                );
            }
        },
    };
    let thread_id = match &rec["thread_id"] {
        Value::Null => None,
        v => match require_uuid(v, "receipt.thread_id") {
            Ok(s) => Some(s),
            Err(_) => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.thread_id must be a canonical UUID or null",
                    false,
                    None,
                );
            }
        },
    };
    let archive_session_input_id = match &rec["archive_session_input_id"] {
        Value::Null => None,
        v => match strict_i64(v) {
            Some(n) if n > 0 => Some(n),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "receipt.archive_session_input_id must be a positive integer or null",
                    false,
                    None,
                );
            }
        },
    };
    if !rec["enqueue_archive_projection"].is_boolean() {
        return error_response(
            id,
            "invalid_request",
            "receipt.enqueue_archive_projection must be a boolean",
            false,
            None,
        );
    }
    let error = match &rec["error"] {
        Value::Null => None,
        Value::Object(_) => Some(rec["error"].clone()),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "receipt.error must be an object or null",
                false,
                None,
            );
        }
    };
    let expires_at = match &rec["expires_at"] {
        Value::Null => None,
        v => match parse_dt(v, "receipt.expires_at") {
            Ok(dt) => Some(dt),
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        },
    };

    let input = InputReceiptUpsertInput {
        owner_id,
        session_id,
        provider: provider_s.to_string(),
        text: text_s.to_string(),
        intent: intent_s.to_string(),
        status: status_s.to_string(),
        client_request_id,
        payload_digest,
        device_id,
        thread_id,
        archive_session_input_id,
        control_command_id,
        delivery_request_id,
        error,
        expires_at,
    };

    match ctx
        .writer
        .submit(
            "upsert_input_receipt",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| store.upsert_input_receipt(&input),
        )
        .await
    {
        Ok(Ok(r)) => ok_response(id, r),
        Ok(Err((code, msg))) => error_response(id, code, msg, false, None),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_read_input_receipt(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["client_request_id", "owner_id", "session_id"],
        "session.input.receipt.read.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(crid_s) = is_bounded_nonempty_str(&params["client_request_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "client_request_id must contain 1 to 255 characters",
            false,
            None,
        );
    };
    let client_request_id = crid_s.to_string();

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c
            .read_store
            .read_input_receipt(owner_id, &session_id, &client_request_id, deadline_mono_ns)
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

/// One transcript page names each of its user rows by up to two event ids.
const MAX_INPUT_ORIGIN_EVENT_IDS: usize = 1000;

/// `session.input.origins.list.v2` takes a canonical session id and the event
/// ids of one transcript page.
pub(crate) fn input_origin_params(
    params: &Value,
) -> Result<(String, Vec<String>), ValidationError> {
    const MESSAGE: &str =
        "session.input.origins.list.v2 requires a canonical session_id and at most 1000 event_ids";
    let map = require_exact_keys(params, &["event_ids", "session_id"], MESSAGE)?;
    let session_id = canonical_uuid(&map["session_id"], "session_id")?;
    map["event_ids"]
        .as_array()
        .filter(|ids| ids.len() <= MAX_INPUT_ORIGIN_EVENT_IDS)
        .and_then(|ids| {
            ids.iter()
                .map(|id| is_bounded_nonempty_str(id, 128).map(str::to_string))
                .collect::<Option<Vec<_>>>()
        })
        .map(|event_ids| (session_id, event_ids))
        .ok_or_else(|| ValidationError::invalid_request(MESSAGE))
}

async fn handle_list_input_receipts_for_events(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let (session_id, event_ids) = match input_origin_params(&request.params) {
        Ok(params) => params,
        Err(e) => return error_response(id, e.code, e.message, false, None),
    };
    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c
            .read_store
            .list_input_receipts_for_events(&session_id, &event_ids, deadline_mono_ns)
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_list_recent_input_receipts(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["session_id"],
        "session.input.recent.list.v2 requires a canonical session_id",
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
                "session.input.recent.list.v2 requires a canonical session_id",
                false,
                None,
            );
        }
    };

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c
            .read_store
            .list_recent_input_receipts(&session_id, deadline_mono_ns)
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_link_input_receipts(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["candidates", "observed_at", "session_id"],
        "session.input.link_events.v2 has invalid parameters",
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
                "session.input.link_events.v2 has invalid parameters",
                false,
                None,
            );
        }
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(raw_list) = params["candidates"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "candidates must be a bounded list",
            false,
            None,
        );
    };
    if raw_list.len() > 1_000 {
        return error_response(
            id,
            "invalid_request",
            "candidates must be a bounded list",
            false,
            None,
        );
    }
    let mut candidates = Vec::with_capacity(raw_list.len());
    for item in raw_list {
        let Some(obj) = item.as_object() else {
            return error_response(
                id,
                "invalid_request",
                "each candidate needs event_id, timestamp, and text, and may name its input_id",
                false,
                None,
            );
        };
        let has_req = obj.contains_key("event_id")
            && obj.contains_key("timestamp")
            && obj.contains_key("text");
        let only_allowed = obj
            .keys()
            .all(|k| matches!(k.as_str(), "event_id" | "timestamp" | "text" | "input_id"));
        if !has_req || !only_allowed {
            return error_response(
                id,
                "invalid_request",
                "each candidate needs event_id, timestamp, and text, and may name its input_id",
                false,
                None,
            );
        }
        let Some(eid) = obj["event_id"].as_str().filter(|s| !s.is_empty()) else {
            return error_response(
                id,
                "invalid_request",
                "candidate event_id must be a non-empty string",
                false,
                None,
            );
        };
        let Some(text) = obj["text"].as_str() else {
            return error_response(
                id,
                "invalid_request",
                "candidate text must be a string",
                false,
                None,
            );
        };
        let ts = match parse_dt(&obj["timestamp"], "timestamp") {
            Ok(dt) => dt,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
        let input_id = match obj.get("input_id") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str().filter(|s| !s.is_empty()) {
                Some(s) => Some(s.to_string()),
                None => {
                    return error_response(
                        id,
                        "invalid_request",
                        "candidate input_id must be a non-empty string",
                        false,
                        None,
                    );
                }
            },
        };
        candidates.push(InputLinkCandidateInput {
            event_id: eid.to_string(),
            timestamp: ts,
            text: text.to_string(),
            input_id,
        });
    }

    match ctx
        .writer
        .submit(
            "link_input_receipts_to_events",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.link_input_receipts_to_events(&session_id, &candidates, observed_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

#[cfg(test)]
mod tests {
    use super::finish_command_json;
    use serde_json::json;

    #[test]
    fn only_a_delivered_send_stores_a_well_formed_command_answer() {
        let ran = json!({"name": "goal", "ran": true, "turn_started": false});
        assert!(finish_command_json(&ran, "delivered").unwrap().is_some());
        let typed = json!({"name": "model", "ran": false});
        assert!(finish_command_json(&typed, "delivered").unwrap().is_some());
        assert_eq!(finish_command_json(&json!(null), "failed").unwrap(), None);
        assert!(finish_command_json(&ran, "failed").is_err());
        assert!(finish_command_json(&json!({"name": "", "ran": true}), "delivered").is_err());
        assert!(finish_command_json(&json!({"name": "goal"}), "delivered").is_err());
        let extra = json!({"name": "goal", "ran": true, "x": 1});
        assert!(finish_command_json(&extra, "delivered").is_err());
        assert!(finish_command_json(&json!("goal"), "delivered").is_err());
    }
}
