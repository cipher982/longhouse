//! RPC handlers for title dependency circuit breaker, tenant funnel facts, and machine models.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{Map, Value};
use std::sync::Arc;

use crate::dispatch::{error_response, ok_response};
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

fn parse_dep_identity(params: &Map<String, Value>) -> Result<(String, String, String, String), String> {
    let provider = is_bounded_nonempty_str(&params["provider"], 64)
        .ok_or_else(|| "provider must be a bounded non-empty string".to_string())?
        .to_string();
    let model = is_bounded_nonempty_str(&params["model"], 255)
        .ok_or_else(|| "model must be a bounded non-empty string".to_string())?
        .to_string();
    let binding = is_bounded_nonempty_str(&params["credential_binding"], 128)
        .ok_or_else(|| "credential_binding must be a bounded non-empty string".to_string())?
        .to_string();
    let generation = is_bounded_nonempty_str(&params["credential_generation"], 64)
        .ok_or_else(|| "credential_generation must be a bounded non-empty string".to_string())?
        .to_string();
    Ok((provider, model, binding, generation))
}

pub async fn try_dispatch_title_dep_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "storage.session.title.dependency.reconcile.v2" => {
            handle_reconcile(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.dependency.acquire.v2" => {
            handle_acquire(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.dependency.fail.v2" => {
            handle_fail(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.dependency.recover.v2" => {
            handle_recover(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.dependency.health.v2" => {
            handle_health(ctx, request, deadline_mono_ns).await
        }
        "tenant.funnel.facts.read.v2" => {
            handle_tenant_funnel_facts(ctx, request, deadline_mono_ns).await
        }
        "machine.models.list.v2" => {
            handle_list_machine_models(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_reconcile(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "credential_binding",
            "credential_generation",
            "model",
            "observed_at",
            "provider",
        ],
        "title dependency reconcile has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let (provider, model, binding, generation) = match parse_dep_identity(params) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "reconcile_storage_title_dependency",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.reconcile_storage_title_dependency(
                    &provider,
                    &model,
                    &binding,
                    &generation,
                    observed_at,
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_acquire(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "credential_binding",
            "credential_generation",
            "lease_seconds",
            "model",
            "observed_at",
            "probe_token",
            "provider",
            "session_id",
        ],
        "title dependency acquire has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let (provider, model, binding, generation) = match parse_dep_identity(params) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let probe_token = match require_uuid(&params["probe_token"], "probe_token") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let lease_seconds = match strict_i64(&params["lease_seconds"]) {
        Some(v) if (10..=300).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "lease_seconds must be an integer from 10 through 300",
                false,
                None,
            );
        }
    };

    let result = match ctx
        .writer
        .submit(
            "acquire_storage_title_dependency",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.acquire_storage_title_dependency(
                    &session_id,
                    &provider,
                    &model,
                    &binding,
                    &generation,
                    &probe_token,
                    observed_at,
                    lease_seconds,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("dependency_missing").and_then(|v| v.as_bool()) == Some(true)
        || result.get("session_missing").and_then(|v| v.as_bool()) == Some(true)
    {
        return error_response(
            id,
            "not_found",
            "title dependency or session does not exist",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_fail(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "credential_binding",
            "credential_generation",
            "failed_at",
            "failure_class",
            "model",
            "probe_token",
            "provider",
            "reason",
            "session_id",
        ],
        "title dependency failure has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let (provider, model, binding, generation) = match parse_dep_identity(params) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let probe_token = match require_uuid(&params["probe_token"], "probe_token") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let failure_class = match params["failure_class"].as_str() {
        Some(s @ ("authentication" | "availability")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "failure_class must be authentication or availability",
                false,
                None,
            );
        }
    };
    let Some(reason_s) = is_bounded_nonempty_str(&params["reason"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "reason must be a bounded non-empty string",
            false,
            None,
        );
    };
    let reason = reason_s.to_string();
    let failed_at = match parse_dt(&params["failed_at"], "failed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "fail_storage_title_dependency",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.fail_storage_title_dependency(
                    &session_id,
                    &provider,
                    &model,
                    &binding,
                    &generation,
                    &probe_token,
                    &failure_class,
                    &reason,
                    failed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("dependency_missing").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "not_found",
            "title dependency does not exist",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_recover(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "credential_binding",
            "credential_generation",
            "incident_id",
            "model",
            "probe_token",
            "provider",
            "recovered_at",
        ],
        "title dependency recovery has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let (provider, model, binding, generation) = match parse_dep_identity(params) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let incident_id = match require_uuid(&params["incident_id"], "incident_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let probe_token = match require_uuid(&params["probe_token"], "probe_token") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let recovered_at = match parse_dt(&params["recovered_at"], "recovered_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "recover_storage_title_dependency",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.recover_storage_title_dependency(
                    &provider,
                    &model,
                    &binding,
                    &generation,
                    &incident_id,
                    &probe_token,
                    recovered_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("dependency_missing").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "not_found",
            "title dependency does not exist",
            false,
            None,
        );
    }
    if result.get("claim_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "title dependency recovery does not own the active probe",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_health(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    if let Err(e) = require_exact_keys(&request.params, &[], "title dependency health takes no parameters") {
        return error_response(id, "invalid_request", e.message, false, None);
    }
    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.read_storage_title_dependency_health(deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_tenant_funnel_facts(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["owner_id"],
        "tenant.funnel.facts.read.v2 requires a numeric owner_id",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(owner_s) = params["owner_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "tenant.funnel.facts.read.v2 requires a numeric owner_id",
            false,
            None,
        );
    };
    if owner_s.is_empty()
        || owner_s.len() > 18
        || !owner_s.bytes().all(|b| b.is_ascii_digit())
    {
        return error_response(
            id,
            "invalid_request",
            "tenant.funnel.facts.read.v2 requires a numeric owner_id",
            false,
            None,
        );
    }
    let owner_id = owner_s.to_string();

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.read_tenant_funnel_facts(&owner_id, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_list_machine_models(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "limit", "owner_id"],
        "machine.models.list.v2 has invalid parameters",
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
            "device_id must contain 1 to 255 characters",
            false,
            None,
        );
    };
    if dev_s.is_empty() || dev_s.len() > 255 {
        return error_response(
            id,
            "invalid_request",
            "device_id must contain 1 to 255 characters",
            false,
            None,
        );
    }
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

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .list_machine_models(owner_id, &device_id, limit, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}
