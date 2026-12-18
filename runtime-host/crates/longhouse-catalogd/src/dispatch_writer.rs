//! Writer-mode RPC dispatcher (`longhouse-catalogd --writer`).
//!
//! Handles `ping.v2` (writer shape), `schema.v2`, `writer.stats.v2`, the
//! derived/projector write lane, and delegates all 43 read-only methods to
//! `dispatch_reader_request` on the concurrent read pool.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, is_projector_name, require_exact_keys,
};
use longhouse_catalog_core::writer_policy::{
    is_valid_revision, is_valid_shadow_outcome, WriterLane,
};
use longhouse_catalog_core::{is_reader_method, CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Arc;

use crate::dispatch::{
    dispatch_reader_request, error_response, error_response_with_details, ok_response,
};
use crate::dispatch_accounts::try_dispatch_accounts_request;
use crate::dispatch_console::try_dispatch_console_request;
use crate::dispatch_control_ops::try_dispatch_control_ops_request;
use crate::dispatch_directed_prefs::try_dispatch_directed_prefs_request;
use crate::dispatch_heartbeat::try_dispatch_heartbeat_request;
use crate::dispatch_runtime::try_dispatch_runtime_request;
use crate::dispatch_inputs::try_dispatch_inputs_request;
use crate::dispatch_interactions::try_dispatch_interactions_request;
use crate::dispatch_launch_facts::try_dispatch_launch_facts_request;
use crate::dispatch_ops_admin::try_dispatch_ops_admin_request;
use crate::dispatch_raw_commit::try_dispatch_raw_commit_request;
use crate::dispatch_render_repair::try_dispatch_render_repair_request;
use crate::dispatch_session_views::try_dispatch_session_views_write;
use crate::dispatch_storage_maint::try_dispatch_storage_maint_request;
use crate::dispatch_storage_writes::try_dispatch_storage_writes_request;
use crate::dispatch_timeline::try_dispatch_timeline_writer;
use crate::dispatch_title_dep::try_dispatch_title_dep_request;
use crate::dispatch_visibility_ws::try_dispatch_visibility_ws_request;
use crate::store::{CatalogReadStore, StoreError};
use crate::store_projectors::ShadowEnvelopeRow;
use crate::writer_runtime::{WriterExecError, WriterExecutor};

pub struct WriterContext {
    pub read_store: CatalogReadStore,
    pub writer: WriterExecutor,
    pub events: crate::events::CatalogEventBus,
    pub runtime_boot_id: Option<String>,
    pub embedding_projector_id: String,
    pub e2e_reset_enabled: bool,
}

pub fn env_e2e_reset_enabled() -> bool {
    std::env::var("ENVIRONMENT").unwrap_or_default().trim() == "test:e2e"
        && matches!(
            std::env::var("TESTING")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        )
}

pub(crate) fn map_read_err(id: String, err: StoreError) -> CatalogRpcResponse {
    match err {
        StoreError::DeadlineExceeded => error_response(
            id,
            "deadline_exceeded",
            "catalog read stopped after its deadline",
            true,
            None,
        ),
        StoreError::Busy(msg) => error_response(id, "catalog_unavailable", msg, true, None),
        StoreError::Sqlite(msg) => {
            tracing::error!("catalogd read sqlite error: {msg}");
            error_response(id, "internal", "catalog operation failed", false, None)
        }
    }
}

pub(crate) fn map_writer_err(id: String, err: WriterExecError) -> CatalogRpcResponse {
    match err {
        WriterExecError::Busy { retry_after_ms } => error_response(
            id,
            "resource_exhausted",
            "catalog writer queue is full",
            true,
            Some(retry_after_ms),
        ),
        WriterExecError::Expired => error_response(
            id,
            "deadline_exceeded",
            "request expired before reaching the catalog writer",
            true,
            None,
        ),
        WriterExecError::Shutdown => error_response(
            id,
            "catalog_unavailable",
            "catalog writer is shutting down",
            true,
            None,
        ),
        WriterExecError::Store(StoreError::DeadlineExceeded) => error_response(
            id,
            "deadline_exceeded",
            "catalog operation stopped after its deadline",
            true,
            None,
        ),
        WriterExecError::Store(StoreError::Busy(msg)) => {
            error_response(id, "catalog_unavailable", msg, true, None)
        }
        WriterExecError::Store(StoreError::Sqlite(msg)) => {
            tracing::error!("catalogd writer sqlite error: {msg}");
            error_response(id, "internal", "catalog operation failed", false, None)
        }
    }
}

pub(crate) fn parse_dt(value: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = value
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

fn parse_rfc3339_utc(value: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    parse_dt(value, field)
}

pub(crate) fn require_uuid_val(val: &Value, field: &str) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!("{field} must be a canonical UUID"));
    };
    if !is_canonical_uuid(s) {
        return Err(format!("{field} must be a canonical UUID"));
    }
    Ok(s.to_string())
}

fn require_uuid(params: &Map<String, Value>, field: &str) -> Result<String, String> {
    let val = params
        .get(field)
        .ok_or_else(|| format!("{field} must be a canonical UUID"))?;
    require_uuid_val(val, field)
}

fn require_projector(params: &Map<String, Value>) -> Result<String, String> {
    let s = params
        .get("projector")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "projector must be canonical lowercase ASCII".to_string())?;
    if !is_projector_name(s) {
        return Err("projector must be canonical lowercase ASCII".to_string());
    }
    Ok(s.to_string())
}

fn require_revision(params: &Map<String, Value>, field: &str) -> Result<i64, String> {
    let val = params
        .get(field)
        .and_then(|v| if v.is_i64() { v.as_i64() } else { None })
        .ok_or_else(|| format!("{field} must be a non-negative signed 64-bit integer"))?;
    if !is_valid_revision(val) {
        return Err(format!(
            "{field} must be a non-negative signed 64-bit integer"
        ));
    }
    Ok(val)
}

fn require_bounded_text(
    params: &Map<String, Value>,
    field: &str,
    max_len: usize,
) -> Result<String, String> {
    let val = params
        .get(field)
        .ok_or_else(|| format!("{field} must be a non-empty string"))?;
    let s = is_bounded_nonempty_str(val, max_len)
        .ok_or_else(|| format!("{field} must be a non-empty string up to {max_len} bytes"))?;
    Ok(s.to_string())
}

pub async fn dispatch_writer_request(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    if !ctx.events.has_subscribers()
        || is_reader_method(&request.method)
        || matches!(request.method.as_str(), "ping.v2" | "schema.v2" | "writer.stats.v2")
    {
        return dispatch_writer_request_inner(ctx, request, deadline_mono_ns).await;
    }
    let method = request.method.clone();
    let params = request.params.clone();
    let resp = dispatch_writer_request_inner(Arc::clone(&ctx), request, deadline_mono_ns).await;
    if let Some(ev) = resp
        .result
        .as_ref()
        .and_then(|r| crate::events::classify_mutation(&method, &params, r))
    {
        ctx.events.publish(ev);
    }
    resp
}

async fn dispatch_writer_request_inner(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();

    if request.method == "writer.stats.v2" {
        if let Some(obj) = request.params.as_object() {
            if !obj.is_empty() {
                return error_response(
                    id,
                    "invalid_request",
                    "writer.stats.v2 accepts no parameters",
                    false,
                    None,
                );
            }
        } else if !request.params.is_null() {
            return error_response(
                id,
                "invalid_request",
                "writer.stats.v2 accepts no parameters",
                false,
                None,
            );
        }
        let (writer_snap, histograms) = ctx.writer.writer_stats_snapshot();
        return ok_response(
            id,
            json!({
                "pid": std::process::id(),
                "runtime_boot_id": ctx.runtime_boot_id,
                "writer": Value::Object(writer_snap),
                "histograms": histograms,
            }),
        );
    }

    if request.method == "ping.v2" || request.method == "schema.v2" {
        if let Some(obj) = request.params.as_object() {
            if !obj.is_empty() {
                return error_response(
                    id,
                    "invalid_request",
                    "catalog metadata methods accept empty params",
                    false,
                    None,
                );
            }
        } else if !request.params.is_null() {
            return error_response(
                id,
                "invalid_request",
                "catalog metadata methods accept empty params",
                false,
                None,
            );
        }
        let ctx_read = Arc::clone(&ctx);
        let (catalog_id, schema_version, commit_seq) =
            match tokio::task::spawn_blocking(move || {
                ctx_read.read_store.with_snapshot(deadline_mono_ns, |conn| {
                    conn.query_row(
                        "SELECT catalog_id, schema_version, commit_seq FROM catalog_meta WHERE singleton = 1",
                        [],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                    )
                    .map_err(StoreError::from)
                })
            })
            .await
        {
            Ok(Ok(m)) => m,
            Ok(Err(StoreError::DeadlineExceeded)) => {
                return error_response(
                    id,
                    "deadline_exceeded",
                    "catalog read stopped after its deadline",
                    true,
                    None,
                );
            }
            Ok(Err(StoreError::Busy(msg))) => {
                return error_response(id, "catalog_unavailable", msg, true, None);
            }
            Ok(Err(StoreError::Sqlite(msg))) => {
                tracing::error!("catalogd meta read sqlite error: {msg}");
                return error_response(id, "internal", "catalog operation failed", false, None);
            }
            Err(err) => {
                tracing::error!("catalogd meta read task join error: {err}");
                return error_response(id, "internal", "catalog operation failed", false, None);
            }
        };

        if request.method == "ping.v2" {
            let writer_adm = ctx.writer.ping_writer_admission();
            return ok_response(
                id,
                json!({
                    "catalog_id": catalog_id,
                    "schema_generation": CATALOG_SCHEMA_GENERATION,
                    "schema_version": schema_version,
                    "commit_seq": commit_seq.to_string(),
                    "pid": std::process::id(),
                    "runtime_boot_id": ctx.runtime_boot_id,
                    "ready": true,
                    "writer_admission": writer_adm,
                }),
            );
        }
        return ok_response(
            id,
            json!({
                "catalog_id": catalog_id,
                "schema_generation": CATALOG_SCHEMA_GENERATION,
                "schema_version": schema_version,
                "minimum_reader_schema_version": CATALOG_SCHEMA_VERSION,
                "maximum_reader_schema_version": CATALOG_SCHEMA_VERSION,
                "commit_seq": commit_seq.to_string(),
            }),
        );
    }

    // Read-only methods run concurrently on the WAL read pool without touching the writer.
    if is_reader_method(&request.method) {
        let ctx_read = Arc::clone(&ctx);
        let req_id = id.clone();
        return match tokio::task::spawn_blocking(move || {
            dispatch_reader_request(&ctx_read.read_store, &request, deadline_mono_ns)
        })
        .await
        {
            Ok(resp) => resp,
            Err(err) => error_response(req_id, "internal", err.to_string(), false, None),
        };
    }

    if let Some(resp) =
        try_dispatch_accounts_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_storage_writes_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_directed_prefs_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_title_dep_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_ops_admin_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_inputs_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_storage_maint_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_control_ops_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_visibility_ws_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_console_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_launch_facts_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_interactions_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_session_views_write(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_timeline_writer(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_render_repair_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_raw_commit_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_heartbeat_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }
    if let Some(resp) =
        try_dispatch_runtime_request(Arc::clone(&ctx), &request, deadline_mono_ns).await
    {
        return resp;
    }

    match request.method.as_str() {
        "projector.state.advance.v2" => {
            handle_advance_projector_state(ctx, request, deadline_mono_ns).await
        }
        "projector.state.claim.v2" => {
            handle_claim_projector_lag(ctx, request, deadline_mono_ns).await
        }
        "projector.state.complete.v2" => {
            handle_complete_projector_claim(ctx, request, deadline_mono_ns).await
        }
        "projector.state.fail.v2" => {
            handle_fail_projector_claim(ctx, request, deadline_mono_ns).await
        }
        "projector.state.requeue.v2" => {
            handle_requeue_projector_states(ctx, request, deadline_mono_ns).await
        }
        "projector.store.bind.v2" => {
            handle_bind_projector_store(ctx, request, deadline_mono_ns).await
        }
        "render.shadow.record.v2" => {
            handle_record_render_shadow(ctx, request, deadline_mono_ns).await
        }
        "test.user_data.reset.v2" if ctx.e2e_reset_enabled => {
            handle_reset_e2e_user_data(ctx, request, deadline_mono_ns).await
        }
        _ => error_response(
            id,
            "unknown_method",
            format!("unknown catalog method: {}", request.method),
            false,
            None,
        ),
    }
}

async fn handle_reset_e2e_user_data(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    if let Err(err) = require_exact_keys(
        &request.params,
        &[],
        "test.user_data.reset.v2 accepts no parameters",
    ) {
        return error_response(id, "invalid_request", err.message, false, None);
    }
    match ctx
        .writer
        .submit(
            "reset_e2e_user_data",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.reset_e2e_user_data(),
        )
        .await
    {
        Ok(val) => ok_response(id, val),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_advance_projector_state(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &["desired_revision", "observed_at", "projector", "session_id"],
        "projector.state.advance.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let session_id = match require_uuid(params, "session_id") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let desired_revision = match require_revision(params, "desired_revision") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let observed_at = match parse_rfc3339_utc(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "advance_projector_state",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.advance_projector_state(
                    &projector,
                    &session_id,
                    desired_revision,
                    observed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("session_deleted").and_then(|v| v.as_bool()) == Some(true) {
        let del_rev = result
            .get("deletion_revision")
            .cloned()
            .unwrap_or(Value::Null);
        return error_response_with_details(
            id,
            "session_deleted",
            "session has a durable deletion fence",
            false,
            None,
            json!({ "deletion_revision": del_rev }),
        );
    }
    ok_response(id, result)
}

async fn handle_claim_projector_lag(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &[
            "claim_token",
            "lease_seconds",
            "limit",
            "now",
            "projector",
            "worker_id",
        ],
        "projector.state.claim.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let worker_id = match require_bounded_text(params, "worker_id", 255) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let claim_token = match require_uuid(params, "claim_token") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let now = match parse_rfc3339_utc(&params["now"], "now") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let lease_seconds = match params["lease_seconds"].as_i64() {
        Some(v) if (1..=3_600).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "lease_seconds must be an integer from 1 through 3600",
                false,
                None,
            );
        }
    };
    let limit = match params["limit"].as_i64() {
        Some(v) if (1..=100).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "limit must be an integer from 1 through 100",
                false,
                None,
            );
        }
    };

    // Idle-poll fast path on read connection so idle pollers never touch the single writer.
    let ctx_pre = Arc::clone(&ctx);
    let proj_pre = projector.clone();
    let wid_pre = worker_id.clone();
    let tok_pre = claim_token.clone();
    let preflight = tokio::task::spawn_blocking(move || {
        ctx_pre.read_store.claim_projector_lag_preflight(
            &proj_pre,
            &wid_pre,
            &tok_pre,
            now,
            &ctx_pre.embedding_projector_id,
            deadline_mono_ns,
        )
    })
    .await;

    match preflight {
        Ok(Ok(Some(fast_res))) => {
            if fast_res.get("claim_conflict").and_then(|v| v.as_bool()) == Some(true) {
                return error_response(
                    id,
                    "conflict",
                    "projector claim token conflicts with catalog state",
                    false,
                    None,
                );
            }
            return ok_response(id, fast_res);
        }
        Ok(Ok(None)) => {}
        Ok(Err(StoreError::DeadlineExceeded)) => {
            return error_response(
                id,
                "deadline_exceeded",
                "catalog read stopped after its deadline",
                true,
                None,
            );
        }
        Ok(Err(StoreError::Busy(msg))) => {
            return error_response(id, "catalog_unavailable", msg, true, None);
        }
        Ok(Err(StoreError::Sqlite(msg))) => {
            tracing::error!("claim preflight sqlite error: {msg}");
            return error_response(id, "internal", "catalog operation failed", false, None);
        }
        Err(err) => {
            tracing::error!("claim preflight join error: {err}");
            return error_response(id, "internal", "catalog operation failed", false, None);
        }
    }

    let result = match ctx
        .writer
        .submit(
            "claim_projector_lag",
            WriterLane::Derived,
            deadline_mono_ns,
            move |store| {
                store.claim_projector_lag(
                    &projector,
                    &worker_id,
                    &claim_token,
                    now,
                    lease_seconds,
                    limit,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("claim_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "projector claim token conflicts with catalog state",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_complete_projector_claim(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &[
            "claim_token",
            "completed_at",
            "completed_revision",
            "projector",
            "session_id",
        ],
        "projector.state.complete.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let session_id = match require_uuid(params, "session_id") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let claim_token = match require_uuid(params, "claim_token") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let completed_revision = match require_revision(params, "completed_revision") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let completed_at = match parse_rfc3339_utc(&params["completed_at"], "completed_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "complete_projector_claim",
            WriterLane::Derived,
            deadline_mono_ns,
            move |store| {
                store.complete_projector_claim(
                    &projector,
                    &session_id,
                    &claim_token,
                    completed_revision,
                    completed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("claim_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "projector completion does not match the active claim",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_fail_projector_claim(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &[
            "claim_token",
            "error_code",
            "error_message",
            "failed_at",
            "projector",
            "retry_at",
            "session_id",
        ],
        "projector.state.fail.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let session_id = match require_uuid(params, "session_id") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let claim_token = match require_uuid(params, "claim_token") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let error_code = match require_bounded_text(params, "error_code", 64) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let error_message = if params["error_message"].is_null() {
        None
    } else {
        match require_bounded_text(params, "error_message", 2_048) {
            Ok(v) => Some(v),
            Err(msg) => return error_response(id, "invalid_request", msg, false, None),
        }
    };
    let failed_at = match parse_rfc3339_utc(&params["failed_at"], "failed_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let retry_at = match parse_rfc3339_utc(&params["retry_at"], "retry_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    if retry_at < failed_at {
        return error_response(
            id,
            "invalid_request",
            "retry_at must not precede failed_at",
            false,
            None,
        );
    }

    let result = match ctx
        .writer
        .submit(
            "fail_projector_claim",
            WriterLane::Derived,
            deadline_mono_ns,
            move |store| {
                store.fail_projector_claim(
                    &projector,
                    &session_id,
                    &claim_token,
                    &error_code,
                    error_message.as_deref(),
                    failed_at,
                    retry_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("claim_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "projector failure does not match the active claim",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_requeue_projector_states(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &["observed_at", "projector", "session_ids"],
        "projector.state.requeue.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let Some(raw_ids) = params["session_ids"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "session_ids must contain from 1 through 100 UUIDs",
            false,
            None,
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > 100 {
        return error_response(
            id,
            "invalid_request",
            "session_ids must contain from 1 through 100 UUIDs",
            false,
            None,
        );
    }
    let mut session_ids = Vec::with_capacity(raw_ids.len());
    let mut seen = HashSet::with_capacity(raw_ids.len());
    for item in raw_ids {
        let Some(s) = item.as_str() else {
            return error_response(
                id,
                "invalid_request",
                "session_ids must be canonical UUIDs",
                false,
                None,
            );
        };
        if !is_canonical_uuid(s) {
            return error_response(
                id,
                "invalid_request",
                "session_ids must be canonical UUIDs",
                false,
                None,
            );
        }
        if !seen.insert(s.to_string()) {
            return error_response(
                id,
                "invalid_request",
                "session_ids must be unique",
                false,
                None,
            );
        }
        session_ids.push(s.to_string());
    }
    let observed_at = match parse_rfc3339_utc(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "requeue_projector_states",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.requeue_projector_states(&projector, &session_ids, observed_at),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result
        .get("missing_session_ids")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        return error_response(
            id,
            "not_found",
            "one or more projector states do not exist",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_bind_projector_store(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &["observed_at", "projector", "schema_generation", "store_id"],
        "projector.store.bind.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let projector = match require_projector(params) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let store_id = match require_uuid(params, "store_id") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let schema_generation = match require_bounded_text(params, "schema_generation", 128) {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let observed_at = match parse_rfc3339_utc(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "bind_projector_store",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.bind_projector_store(&projector, &store_id, &schema_generation, observed_at)
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    ok_response(id, result)
}

async fn handle_record_render_shadow(
    ctx: Arc<WriterContext>,
    request: CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id;
    let params = match require_exact_keys(
        &request.params,
        &["results"],
        "render.shadow.record.v2 requires results",
    ) {
        Ok(p) => p,
        Err(err) => return error_response(id, "invalid_request", err.message, false, None),
    };
    let Some(items) = params["results"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "render.shadow.record.v2 results are invalid",
            false,
            None,
        );
    };
    if items.len() > 5_000 {
        return error_response(
            id,
            "invalid_request",
            "render.shadow.record.v2 results are invalid",
            false,
            None,
        );
    }

    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(envelope_id) = obj.get("envelope_id").and_then(|v| v.as_str()) else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(session_id) = obj.get("session_id").and_then(|v| v.as_str()) else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(provider) = obj.get("provider").and_then(|v| v.as_str()) else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(source_epoch) = obj.get("source_epoch").and_then(|v| v.as_str()) else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(range_start) =
            obj.get("range_start")
                .and_then(|v| if v.is_i64() { v.as_i64() } else { None })
        else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let Some(outcome) = obj.get("outcome").and_then(|v| v.as_str()) else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        if !is_valid_shadow_outcome(outcome) {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        }
        let Some(normalizer_revision) = obj.get("normalizer_revision").and_then(|v| v.as_str())
        else {
            return error_response(
                id,
                "invalid_request",
                "render.shadow.record.v2 results are invalid",
                false,
                None,
            );
        };
        let elapsed_us = match obj.get("elapsed_us") {
            None | Some(Value::Null) => None,
            Some(v) if v.is_i64() => v.as_i64(),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "render.shadow.record.v2 results are invalid",
                    false,
                    None,
                )
            }
        };
        let detail = match obj.get("detail") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some(s) => Some(s.to_string()),
                None => {
                    return error_response(
                        id,
                        "invalid_request",
                        "render.shadow.record.v2 results are invalid",
                        false,
                        None,
                    )
                }
            },
        };
        rows.push(ShadowEnvelopeRow {
            envelope_id: envelope_id.to_string(),
            session_id: session_id.to_string(),
            provider: provider.to_string(),
            source_epoch: source_epoch.to_string(),
            range_start,
            outcome: outcome.to_string(),
            detail,
            normalizer_revision: normalizer_revision.to_string(),
            elapsed_us,
        });
    }

    let result = match ctx
        .writer
        .submit(
            "record_render_shadow",
            WriterLane::Derived,
            deadline_mono_ns,
            move |store| store.record_render_shadow(&rows),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}
