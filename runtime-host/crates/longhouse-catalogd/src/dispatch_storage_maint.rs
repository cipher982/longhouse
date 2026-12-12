//! RPC handlers for migration.run.summary.v2, storage.cursor.activity.repair.v2,
//! storage.render.retired.reclaim.v2, storage.session.legacy_twin.retire.v2,
//! and storage.session.relinked_legacy.reconcile.v2.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{is_canonical_uuid, require_exact_keys, strict_i64};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};
use crate::writer_runtime::WriterExecError;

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

pub async fn try_dispatch_storage_maint_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "migration.run.summary.v2" => {
            handle_summarize_migration_run(ctx, request, deadline_mono_ns).await
        }
        "storage.cursor.activity.repair.v2" => {
            handle_repair_cursor_activity(ctx, request, deadline_mono_ns).await
        }
        "storage.render.retired.reclaim.v2" => {
            handle_reclaim_retired_render_objects(ctx, request, deadline_mono_ns).await
        }
        "storage.session.legacy_twin.retire.v2" => {
            handle_retire_legacy_twin(ctx, request, deadline_mono_ns).await
        }
        "storage.session.relinked_legacy.reconcile.v2" => {
            handle_reconcile_relinked_legacy(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_summarize_migration_run(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["run_id"],
        "migration.run.summary.v2 requires run_id",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let run_id = match require_uuid(&params["run_id"], "run_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .summarize_legacy_migration_run(&run_id, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => {
            if val.get("run_missing").and_then(|v| v.as_bool()) == Some(true) {
                return error_response(id, "not_found", "migration run does not exist", false, None);
            }
            ok_response(id, val)
        }
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_repair_cursor_activity(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "dry_run",
            "expected_last_activity_at",
            "expected_started_at",
            "now",
            "session_id",
            "source_last_activity_at",
            "source_started_at",
        ],
        "storage.cursor.activity.repair.v2 has invalid parameters",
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
                "session_id must be a canonical UUID and dry_run a boolean",
                false,
                None,
            );
        }
    };
    let Some(dry_run) = params["dry_run"].as_bool() else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID and dry_run a boolean",
            false,
            None,
        );
    };
    let expected_started_at = match parse_dt(&params["expected_started_at"], "expected_started_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let source_started_at = match parse_dt(&params["source_started_at"], "source_started_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let expected_last_activity_at =
        match parse_dt(&params["expected_last_activity_at"], "expected_last_activity_at") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let source_last_activity_at =
        match parse_dt(&params["source_last_activity_at"], "source_last_activity_at") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let now = match parse_dt(&params["now"], "now") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "repair_cursor_activity",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.repair_cursor_activity(
                    &session_id,
                    expected_started_at,
                    source_started_at,
                    expected_last_activity_at,
                    source_last_activity_at,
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

async fn handle_reclaim_retired_render_objects(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["after_revision", "after_rowid", "limit", "retired_before"],
        "storage.render.retired.reclaim.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let retired_before = match parse_dt(&params["retired_before"], "retired_before") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let limit = match strict_i64(&params["limit"]) {
        Some(v) if (1..=5_000).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be an integer between 1 and 5000",
                false,
                None,
            );
        }
    };
    let rev_null = params["after_revision"].is_null();
    let rid_null = params["after_rowid"].is_null();
    if rev_null != rid_null {
        return error_response(
            id,
            "invalid_cursor",
            "after_revision and after_rowid must both be null or both be set",
            false,
            None,
        );
    }
    let parse_int_or_str = |v: &Value| -> Option<i64> {
        strict_i64(v).or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    };
    let (after_revision, after_rowid) = if rev_null {
        (None, None)
    } else {
        match (
            parse_int_or_str(&params["after_revision"]),
            parse_int_or_str(&params["after_rowid"]),
        ) {
            (Some(r), Some(i)) => (Some(r), Some(i)),
            _ => {
                return error_response(
                    id,
                    "invalid_cursor",
                    "after_revision and after_rowid must be integers",
                    false,
                    None,
                );
            }
        }
    };

    let ctx_read = Arc::clone(&ctx);
    let plan_res = tokio::task::spawn_blocking(move || {
        ctx_read.read_store.plan_retired_render_reclaim(
            retired_before,
            limit,
            after_revision,
            after_rowid,
            deadline_mono_ns,
        )
    })
    .await;
    let (mut plan_meta, candidates) = match plan_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return map_read_err(id, err),
        Err(err) => return error_response(id, "internal", err.to_string(), false, None),
    };

    let deleted = if candidates.is_empty() {
        json!({ "deleted_rows": 0, "kept_on_recheck": 0, "objects": [] })
    } else {
        let mut del_val = None;
        for attempt in 0..=100 {
            let cands_clone = candidates.clone();
            match ctx
                .writer
                .submit(
                    "delete_retired_render_candidates",
                    WriterLane::Derived,
                    deadline_mono_ns,
                    move |store| store.delete_retired_render_candidates(&cands_clone, retired_before),
                )
                .await
            {
                Ok(v) => {
                    del_val = Some(v);
                    break;
                }
                Err(WriterExecError::Busy { .. }) if attempt < 100 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(err) => return map_writer_err(id, err),
            }
        }
        del_val.unwrap()
    };

    if let (Some(pm), Some(dm)) = (plan_meta.as_object_mut(), deleted.as_object()) {
        for (k, v) in dm {
            pm.insert(k.clone(), v.clone());
        }
    }
    ok_response(id, plan_meta)
}

async fn handle_retire_legacy_twin(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["observed_at", "session_id", "twin_session_id", "window_seconds"],
        "storage.session.legacy_twin.retire.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let twin_session_id = match require_uuid(&params["twin_session_id"], "twin_session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let window_seconds = match strict_i64(&params["window_seconds"]) {
        Some(v) if (1..=600).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "window_seconds must be an integer from 1 to 600",
                false,
                None,
            );
        }
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "retire_legacy_twin_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.retire_legacy_twin_session(
                    &session_id,
                    &twin_session_id,
                    window_seconds,
                    observed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    if result.get("session_missing").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(id, "not_found", "storage session does not exist", false, None);
    }
    if let Some(reason) = result.get("proof_conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "session does not satisfy the legacy twin proof",
            false,
            None,
            json!({ "reason": reason }),
        );
    }
    ok_response(id, result)
}

async fn handle_reconcile_relinked_legacy(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["observed_at", "session_id"],
        "storage.session.relinked_legacy.reconcile.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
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
            "reconcile_relinked_legacy_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.reconcile_relinked_legacy_session(&session_id, observed_at),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    if result.get("session_missing").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(id, "not_found", "storage session does not exist", false, None);
    }
    if let Some(reason) = result.get("proof_conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "session does not satisfy relinked legacy duplicate proof",
            false,
            None,
            json!({ "reason": reason }),
        );
    }
    ok_response(id, result)
}
