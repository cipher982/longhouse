//! RPC handlers for backup.snapshot.create.v2, catalogd.device.automation.set.v2,
//! catalogd.session.reclassify_origin.v2, catalogd.session.reconcile_visibility.v2,
//! and control.operation.finish.v2.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_writer_err, WriterContext};
use crate::store_ops_admin::{publish_restore_point, BackupError};

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

pub async fn try_dispatch_ops_admin_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "backup.snapshot.create.v2" => {
            handle_create_backup_snapshot(ctx, request, deadline_mono_ns).await
        }
        "catalogd.device.automation.set.v2" => {
            handle_set_device_automation(ctx, request, deadline_mono_ns).await
        }
        "catalogd.session.reclassify_origin.v2" => {
            handle_reclassify_session_origin(ctx, request, deadline_mono_ns).await
        }
        "catalogd.session.reconcile_visibility.v2" => {
            handle_reconcile_session_visibility(ctx, request, deadline_mono_ns).await
        }
        "control.operation.finish.v2" => {
            handle_finish_control_operation(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_create_backup_snapshot(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["data_root", "output_dir"],
        "backup.snapshot.create.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };

    let parse_abs = |field: &str| -> Result<PathBuf, String> {
        let Some(s) = params[field].as_str() else {
            return Err(format!("{field} must be an absolute path"));
        };
        if s.is_empty() || s.contains('\0') {
            return Err(format!("{field} must be an absolute path"));
        }
        let p = PathBuf::from(s);
        if !p.is_absolute() {
            return Err(format!("{field} must be an absolute path"));
        }
        Ok(p)
    };
    let output_dir = match parse_abs("output_dir") {
        Ok(p) => p,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let data_root = match parse_abs("data_root") {
        Ok(p) => p,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let snap_res = ctx
        .writer
        .submit(
            "create_catalog_snapshot",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                Ok(store
                    .create_catalog_snapshot(&output_dir)
                    .map_err(|e| match e {
                        BackupError::Proof(m) => m,
                        BackupError::Store(se) => format!("{se:?}"),
                    }))
            },
        )
        .await;

    let snapshot_path = match snap_res {
        Ok(Ok(path)) => path,
        Ok(Err(msg)) => return error_response(id, "backup_incomplete", msg, false, None),
        Err(err) => return map_writer_err(id, err),
    };

    let pub_res = tokio::task::spawn_blocking(move || {
        publish_restore_point(&snapshot_path, &data_root)
    })
    .await;

    match pub_res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(BackupError::Proof(msg))) => {
            error_response(id, "backup_incomplete", msg, false, None)
        }
        Ok(Err(BackupError::Store(se))) => {
            error_response(id, "internal", format!("{se:?}"), false, None)
        }
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_set_device_automation(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["automation", "device_id", "observed_at", "owner_id"],
        "catalogd.device.automation.set.v2 has invalid parameters",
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
    let Some(dev_s) = params["device_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "device_id must be a non-empty string",
            false,
            None,
        );
    };
    if dev_s.trim().is_empty() {
        return error_response(
            id,
            "invalid_request",
            "device_id must be a non-empty string",
            false,
            None,
        );
    }
    let device_id = dev_s.to_string();
    let Some(automation) = params["automation"].as_bool() else {
        return error_response(
            id,
            "invalid_request",
            "automation must be a boolean",
            false,
            None,
        );
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "set_device_automation",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.set_device_automation(owner_id, &device_id, automation, observed_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_reclassify_session_origin(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "catalogd.session.reclassify_origin.v2 has invalid parameters",
            false,
            None,
        );
    };
    let required: HashSet<&str> = ["observed_at", "origin_kind", "session_id"]
        .into_iter()
        .collect();
    let allowed: HashSet<&str> = [
        "observed_at",
        "origin_kind",
        "session_id",
        "subagent_parent_session_id",
        "subagent_run_id",
    ]
    .into_iter()
    .collect();
    let keys: HashSet<&str> = params.keys().map(|k| k.as_str()).collect();
    if !required.is_subset(&keys) || !keys.is_subset(&allowed) {
        return error_response(
            id,
            "invalid_request",
            "catalogd.session.reclassify_origin.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(sid_s) = params["session_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a non-empty string",
            false,
            None,
        );
    };
    if sid_s.is_empty() {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a non-empty string",
            false,
            None,
        );
    }
    let session_id = sid_s.to_string();
    let origin_kind = match params["origin_kind"].as_str() {
        Some(s @ ("hatch_automation" | "test_or_canary")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "origin_kind must be hatch_automation or test_or_canary",
                false,
                None,
            );
        }
    };
    let parent_sid = match params.get("subagent_parent_session_id") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) if is_canonical_uuid(s) => Some(s.to_string()),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "subagent_parent_session_id must be a canonical UUID",
                    false,
                    None,
                );
            }
        },
    };
    let run_id = match params.get("subagent_run_id") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) if s.len() <= 255 => Some(s.to_string()),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "subagent_run_id must be a bounded string",
                    false,
                    None,
                );
            }
        },
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "reclassify_session_origin",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.reclassify_session_origin(
                    &session_id,
                    &origin_kind,
                    observed_at,
                    parent_sid.as_deref(),
                    run_id.as_deref(),
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_reconcile_session_visibility(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["observed_at", "session_id", "system_hidden"],
        "catalogd.session.reconcile_visibility.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(sid_s) = params["session_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a non-empty string",
            false,
            None,
        );
    };
    if sid_s.is_empty() {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a non-empty string",
            false,
            None,
        );
    }
    let session_id = sid_s.to_string();
    let Some(system_hidden) = params["system_hidden"].as_bool() else {
        return error_response(
            id,
            "invalid_request",
            "system_hidden must be a boolean",
            false,
            None,
        );
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "reconcile_session_visibility",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.reconcile_session_visibility(&session_id, system_hidden, observed_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_finish_control_operation(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["error", "operation_id", "result", "status"],
        "control.operation.finish.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(op_s) = params["operation_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "operation_id must be a canonical UUID",
            false,
            None,
        );
    };
    if !is_canonical_uuid(op_s) {
        return error_response(
            id,
            "invalid_request",
            "operation_id must be a canonical UUID",
            false,
            None,
        );
    }
    let operation_id = op_s.to_string();
    let status = match params["status"].as_str() {
        Some(s @ ("succeeded" | "failed" | "timed_out")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "status is not terminal",
                false,
                None,
            );
        }
    };
    let result_payload = match &params["result"] {
        Value::Null => None,
        v if v.is_object() => Some(v.clone()),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "result must be an object or null",
                false,
                None,
            );
        }
    };
    let error_payload = match &params["error"] {
        Value::Null => None,
        v if v.is_object() => Some(v.clone()),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "error must be an object or null",
                false,
                None,
            );
        }
    };

    match ctx
        .writer
        .submit(
            "finish_control_operation",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.finish_control_operation(
                    &operation_id,
                    &status,
                    result_payload.as_ref(),
                    error_payload.as_ref(),
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
