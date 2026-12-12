//! RPC handlers for session input attachments, receipts list/export, cancel, and refused steer withdrawal.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, is_lower_sha256, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::path::{Component, Path};
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};
use crate::store_inputs::InputAttachmentInput;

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
        Some(v) if v > 0 => Ok(v),
        _ => Err(format!("{field} must be a positive integer")),
    }
}

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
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
