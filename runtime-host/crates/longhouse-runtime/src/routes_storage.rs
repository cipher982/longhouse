//! Phase 3e in-process Machine Agent storage-v2 & presence HTTP route handlers:
//! - `GET  /api/agents/storage/v2/capabilities`
//! - `POST /api/agents/storage/v2/sources/resume`
//! - `GET  /api/agents/storage/v2/source-epochs/{source_epoch}/manifest`
//! - `GET  /api/agents/machine-presence/policy`
//! - `POST /api/agents/machine-presence`
//! - `POST /api/agents/machine-sleeps`

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_auth::{
    verify_agents_caller, verify_agents_caller_without_rate_limit, AgentAuthError, AgentPrincipal,
};
use crate::env_config::{env_is_truthy_or, env_nonempty};
use crate::AppState;

/// Typed startup configuration for Machine Agent storage-v2 capability routes.
///
/// Resolved once at process startup via [`StorageConfig::from_env`] so handlers never
/// call `std::env::var` or stat the normalizer binary on every request.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub archive_tenant_id: String,
    pub host_render_enabled: bool,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            archive_tenant_id: "default".to_string(),
            host_render_enabled: false,
        }
    }
}

impl StorageConfig {
    /// Resolve storage-v2 capability settings once at process startup.
    pub fn from_env() -> Self {
        let archive_tenant_id = env_nonempty("INSTANCE_ID")
            .filter(|s| s.len() <= 255)
            .or_else(|| env_nonempty("LONGHOUSE_TENANT_ID").filter(|s| s.len() <= 255))
            .unwrap_or_else(|| "default".to_string());

        let testing = env_is_truthy_or("TESTING", false);
        let host_render_enabled = if !env_is_truthy_or("LONGHOUSE_HOST_RENDER", !testing) {
            false
        } else {
            let bin_path = env_nonempty("LONGHOUSE_NORMALIZER_BIN")
                .unwrap_or_else(|| "/usr/local/bin/longhouse-normalizer".to_string());
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(&bin_path)
                    .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
                    .unwrap_or(false)
            };
            #[cfg(not(unix))]
            let executable = std::path::Path::new(&bin_path).is_file();
            executable && env_is_truthy_or("LONGHOUSE_RENDER_SHADOW", true)
        };

        Self {
            archive_tenant_id,
            host_render_enabled,
        }
    }
}

const MAX_WIRE_BODY_BYTES: usize = 48 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECORDS: usize = 10_000;
const SOURCE_RESUME_MAX_SOURCES: usize = 64;
const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;
const MAX_MEDIA_CLAIMS: usize = 512;

fn storage_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = Json(json!({"detail": {"code": code, "message": message, "details": {}}}));
    if status == StatusCode::SERVICE_UNAVAILABLE
        && (code == "catalog_unavailable" || code == "storage_lane_busy")
    {
        return (status, [("Retry-After", "1")], body).into_response();
    }
    (status, body).into_response()
}

fn canonical_machine_id(raw: Option<&str>) -> Result<String, &'static str> {
    let Some(s) = raw else {
        return Err("machine_id is required");
    };
    if s.is_empty() || s.len() > 255 {
        return Err("machine_id must be 1..=255 UTF-8 bytes");
    }
    if s.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return Err("machine_id contains control characters");
    }
    Ok(s.to_string())
}

fn resolve_storage_machine_id(
    principal: &AgentPrincipal,
    headers: &HeaderMap,
    query_machine_id: Option<&str>,
) -> Result<String, &'static str> {
    if let Some(ref dev) = principal.device_id {
        return canonical_machine_id(Some(dev.as_str()));
    }
    let header_val = headers
        .get("x-longhouse-machine-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty());
    let query_val = query_machine_id.filter(|s| !s.is_empty());
    canonical_machine_id(header_val.or(query_val))
}

fn resolve_presence_machine_id(
    principal: &AgentPrincipal,
    headers: &HeaderMap,
) -> Result<String, &'static str> {
    if let Some(ref dev) = principal.device_id {
        return canonical_machine_id(Some(dev.as_str()));
    }
    if principal.token_hash.is_some() {
        return Err("Device token is missing device_id");
    }
    let header_val = headers
        .get("x-longhouse-machine-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty());
    canonical_machine_id(header_val.or(Some("auth-disabled-local")))
}

async fn check_token_rate_limit(
    state: &AppState,
    principal: &AgentPrincipal,
    lane: &str,
) -> Option<Response> {
    let th = principal.token_hash.as_deref()?;
    let key = format!("tok:{th}:{lane}");
    match state.rate_limiter.check(&key).await {
        Ok(()) => None,
        Err(retry_after) => Some(
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                Json(json!({"detail": "Rate limit exceeded for agents API token."})),
            )
                .into_response(),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct CapabilitiesQuery {
    pub machine_id: Option<String>,
}

pub async fn storage_v2_capabilities_handler(
    State(state): State<AppState>,
    Query(query): Query<CapabilitiesQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller_without_rate_limit(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if let Some(resp) = check_token_rate_limit(&state, &principal, "read").await {
        return resp;
    }
    let machine_id =
        match resolve_storage_machine_id(&principal, req.headers(), query.machine_id.as_deref()) {
            Ok(m) => m,
            Err(msg) => {
                return storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_machine", msg);
            }
        };
    let host_render = state.storage.host_render_enabled;
    (
        StatusCode::OK,
        Json(json!({
            "protocol_version": 2,
            "cutover": true,
            "tenant_id": &state.storage.archive_tenant_id,
            "machine_id": machine_id,
            "ingest_path": "/api/agents/storage/v2/envelopes",
            "max_wire_body_bytes": MAX_WIRE_BODY_BYTES,
            "envelope_content_encodings": ["zstd", "identity"],
            "envelope_record_encodings": ["utf8", "base64"],
            "max_raw_record_bytes": MAX_RECORD_BYTES,
            "max_records": MAX_RECORDS,
            "media_claim_path": "/api/agents/storage/v2/media/claims",
            "media_upload_path_template": "/api/agents/storage/v2/media/{sha256}",
            "source_resume_path": "/api/agents/storage/v2/sources/resume",
            "max_source_resume_sources": SOURCE_RESUME_MAX_SOURCES,
            "max_media_bytes": MAX_MEDIA_BYTES,
            "max_media_claims": MAX_MEDIA_CLAIMS,
            "range_kinds": ["byte_offset", "record_ordinal"],
            "lanes": ["live", "repair"],
            "lane_header": "X-Longhouse-Storage-Lane",
            "host_render": host_render,
            "render_item_facts": true,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceResumeSource {
    provider: String,
    opaque_source_id: String,
    range_kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceResumeRequest {
    sources: Vec<SourceResumeSource>,
}

pub async fn storage_v2_source_resume_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let machine_id = match resolve_storage_machine_id(&principal, req.headers(), None) {
        Ok(m) => m,
        Err(msg) => {
            return storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_machine", msg);
        }
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return storage_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                "Source resume request body is too large.",
            );
        }
    };
    let body: SourceResumeRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": format!("invalid source resume payload: {err}")})),
            )
                .into_response();
        }
    };
    if body.sources.is_empty() || body.sources.len() > SOURCE_RESUME_MAX_SOURCES {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": format!("sources must contain 1..={SOURCE_RESUME_MAX_SOURCES} items")})),
        )
            .into_response();
    }
    for src in &body.sources {
        if src.provider.is_empty() || src.provider.len() > 32 {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "provider must be 1..=32 characters"})),
            )
                .into_response();
        }
        if src.opaque_source_id.is_empty() || src.opaque_source_id.len() > 4_096 {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "opaque_source_id must be 1..=4096 characters"})),
            )
                .into_response();
        }
        if src.range_kind != "byte_offset" && src.range_kind != "record_ordinal" {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "range_kind must be byte_offset or record_ordinal"})),
            )
                .into_response();
        }
    }

    let result = match state
        .catalog
        .call(
            "storage.source_resume.read.v2",
            json!({
                "tenant_id": &state.storage.archive_tenant_id,
                "machine_id": machine_id,
                "sources": body.sources,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let status = match err.code.as_str() {
                "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
                "conflict" => StatusCode::CONFLICT,
                "not_found" => StatusCode::NOT_FOUND,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            return storage_error(status, &err.code, &err.message);
        }
    };
    let Some(sources) = result.get("sources").and_then(Value::as_array) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Source resume answer is invalid.",
        );
    };
    if sources.len() != body.sources.len() {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Source resume answer is invalid.",
        );
    }
    for item in sources {
        if let Some(epoch) = item.get("source_epoch").and_then(Value::as_object) {
            if epoch.get("machine_id").and_then(Value::as_str) != Some(machine_id.as_str()) {
                return storage_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "catalog_unavailable",
                    "Source resume answer is invalid.",
                );
            }
        }
    }
    (
        StatusCode::OK,
        Json(json!({
            "v": 1,
            "sources": sources,
            "commit_seq": result.get("commit_seq"),
            "observed_at": result.get("observed_at"),
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct SourceEpochManifestQuery {
    pub after_position: Option<i64>,
    pub limit: Option<i64>,
}

pub async fn storage_v2_source_epoch_manifest_handler(
    State(state): State<AppState>,
    Path(source_epoch): Path<String>,
    Query(query): Query<SourceEpochManifestQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !longhouse_catalog_core::validation::is_canonical_uuid(&source_epoch) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "source_epoch must be a valid UUID"})),
        )
            .into_response();
    }
    if let Some(ap) = query.after_position {
        if ap < 0 {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "after_position must be >= 0"})),
            )
                .into_response();
        }
    }
    let limit = query.limit.unwrap_or(1000);
    if !(1..=1000).contains(&limit) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be between 1 and 1000"})),
        )
            .into_response();
    }
    let machine_id = match resolve_storage_machine_id(&principal, req.headers(), None) {
        Ok(m) => m,
        Err(msg) => {
            return storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_machine", msg);
        }
    };
    let result = match state
        .catalog
        .call(
            "storage.source_epoch.manifest.v2",
            json!({
                "source_epoch": source_epoch,
                "after_position": query.after_position,
                "limit": limit,
                "owner_id": principal.owner_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let status = match err.code.as_str() {
                "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
                "conflict" => StatusCode::CONFLICT,
                "not_found" => StatusCode::NOT_FOUND,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            return storage_error(status, &err.code, &err.message);
        }
    };
    let epoch = result.get("source_epoch").and_then(Value::as_object);
    if result.get("found").and_then(Value::as_bool) != Some(true) || epoch.is_none() {
        tracing::info!(
            source_epoch = %source_epoch,
            machine_id = %machine_id,
            "storage-v2 manifest miss: no epoch row"
        );
        return storage_error(
            StatusCode::NOT_FOUND,
            "source_epoch_not_found",
            "Source epoch was not found.",
        );
    }
    let epoch_obj = epoch.unwrap();
    if epoch_obj.get("machine_id").and_then(Value::as_str) != Some(machine_id.as_str()) {
        tracing::warn!(
            source_epoch = %source_epoch,
            requested_by = %machine_id,
            owned_by = ?epoch_obj.get("machine_id"),
            "storage-v2 manifest miss: epoch belongs to another machine"
        );
        return storage_error(
            StatusCode::NOT_FOUND,
            "source_epoch_not_found",
            "Source epoch was not found.",
        );
    }
    let Some(objects) = result.get("objects").and_then(Value::as_array) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Source epoch manifest is invalid.",
        );
    };
    let valid_objects = objects.iter().all(|item| {
        item.get("machine_id").and_then(Value::as_str) == Some(machine_id.as_str())
            && item.get("source_epoch").and_then(Value::as_str) == Some(source_epoch.as_str())
    });
    if !valid_objects {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Source epoch manifest is invalid.",
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "v": 2,
            "source_epoch": epoch_obj,
            "objects": objects,
            "commit_seq": result.get("commit_seq"),
            "observed_at": result.get("observed_at"),
        })),
    )
        .into_response()
}

pub async fn machine_presence_policy_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if let Err(msg) = resolve_presence_machine_id(&principal, req.headers()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"detail": msg}))).into_response();
    }
    match state
        .catalog
        .call(
            "machine.presence.policy.v2",
            json!({"owner_id": principal.owner_id}),
        )
        .await
    {
        Ok(result) => {
            let enabled = result.get("enabled").and_then(Value::as_bool) != Some(false);
            (
                StatusCode::OK,
                Json(json!({
                    "enabled": enabled,
                    "min_interval_seconds": 60,
                })),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog is unavailable"})),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct MachinePresenceIn {
    state: String,
    source: Option<String>,
    idle_seconds: Option<i64>,
    measured_at: Option<DateTime<Utc>>,
}

fn bucket_state_from_idle_seconds(idle_seconds: i64) -> &'static str {
    if idle_seconds >= 10 * 60 {
        "idle_10m"
    } else if idle_seconds >= 5 * 60 {
        "idle_5m"
    } else {
        "active"
    }
}

fn coarse_idle_seconds(state: &str) -> Option<i64> {
    match state {
        "active" => Some(0),
        "idle_5m" => Some(5 * 60),
        "idle_10m" => Some(10 * 60),
        _ => None,
    }
}

pub async fn machine_presence_update_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller_without_rate_limit(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if let Some(resp) = check_token_rate_limit(&state, &principal, "lifecycle").await {
        return resp;
    }
    let device_id = match resolve_presence_machine_id(&principal, req.headers()) {
        Ok(d) => d,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({"detail": msg}))).into_response(),
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": "Request body too large"})),
            )
                .into_response();
        }
    };
    let payload: MachinePresenceIn = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": format!("invalid presence payload: {err}")})),
            )
                .into_response();
        }
    };
    if !matches!(
        payload.state.as_str(),
        "active" | "idle_5m" | "idle_10m" | "locked" | "unknown"
    ) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "invalid machine presence state"})),
        )
            .into_response();
    }
    if let Some(idle) = payload.idle_seconds {
        if !(0..=86_400).contains(&idle) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "idle_seconds must be between 0 and 86400"})),
            )
                .into_response();
        }
    }
    let policy = match state
        .catalog
        .call(
            "machine.presence.policy.v2",
            json!({"owner_id": principal.owner_id}),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Catalog is unavailable"})),
            )
                .into_response();
        }
    };
    if policy.get("enabled").and_then(Value::as_bool) == Some(false) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Machine presence collection is disabled"})),
        )
            .into_response();
    }

    let now = Utc::now();
    let measured_at = payload.measured_at.unwrap_or(now);
    let eff_state = match payload.idle_seconds {
        Some(idle) if payload.state != "locked" => bucket_state_from_idle_seconds(idle),
        _ => payload.state.as_str(),
    };
    let coarse_idle = coarse_idle_seconds(eff_state);
    let source_raw = match payload.source.as_deref() {
        Some(s) if s.chars().count() > 64 => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "source must be at most 64 characters"})),
            )
                .into_response();
        }
        Some(s) => s.trim(),
        None => "unknown",
    };
    let source: String = if source_raw.is_empty() {
        "unknown".to_string()
    } else {
        source_raw.to_string()
    };

    match state
        .catalog
        .call(
            "machine.presence.upsert.v2",
            json!({
                "owner_id": principal.owner_id,
                "device_id": device_id,
                "state": eff_state,
                "source": source,
                "idle_seconds": coarse_idle,
                "measured_at": measured_at.to_rfc3339(),
                "received_at": now.to_rfc3339(),
            }),
        )
        .await
    {
        Ok(res) => match res.get("presence").and_then(Value::as_object) {
            Some(presence) => {
                let norm_dt = |k: &str| {
                    presence
                        .get(k)
                        .and_then(Value::as_str)
                        .and_then(longhouse_catalog_core::time::parse_sqlite_utc)
                        .map(|dt| {
                            let s = longhouse_catalog_core::turn_index::format_timestamp_us(
                                dt.timestamp_micros(),
                            );
                            s.strip_suffix("+00:00")
                                .map(|p| format!("{p}Z"))
                                .unwrap_or(s)
                        })
                };
                let (Some(m_at), Some(r_at)) = (norm_dt("measured_at"), norm_dt("received_at"))
                else {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"detail": "Catalog presence response is invalid"})),
                    )
                        .into_response();
                };
                (
                    StatusCode::OK,
                    Json(json!({
                        "owner_id": presence.get("owner_id").and_then(Value::as_i64).unwrap_or(principal.owner_id),
                        "device_id": presence.get("device_id").and_then(Value::as_str).unwrap_or(&device_id),
                        "state": presence.get("state").and_then(Value::as_str).unwrap_or(eff_state),
                        "source": presence.get("source").and_then(Value::as_str).unwrap_or(&source),
                        "idle_seconds": presence.get("idle_seconds").cloned().unwrap_or(Value::Null),
                        "measured_at": m_at,
                        "received_at": r_at,
                    })),
                )
                    .into_response()
            }
            None => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Catalog presence response is invalid"})),
            )
                .into_response(),
        },
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog is unavailable"})),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
struct MachineSleepIn {
    slept_at: DateTime<Utc>,
    woke_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct MachineSleepsIn {
    sleeps: Vec<MachineSleepIn>,
}

pub async fn machine_sleeps_handler(State(state): State<AppState>, req: Request) -> Response {
    let principal = match verify_agents_caller_without_rate_limit(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if let Some(resp) = check_token_rate_limit(&state, &principal, "lifecycle").await {
        return resp;
    }
    let device_id = match resolve_presence_machine_id(&principal, req.headers()) {
        Ok(d) => d,
        Err(msg) => return (StatusCode::BAD_REQUEST, Json(json!({"detail": msg}))).into_response(),
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 256 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": "Request body too large"})),
            )
                .into_response();
        }
    };
    let payload: MachineSleepsIn = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": format!("invalid sleeps payload: {err}")})),
            )
                .into_response();
        }
    };
    if payload.sleeps.is_empty() || payload.sleeps.len() > 100 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "sleeps must contain 1..=100 items"})),
        )
            .into_response();
    }
    let valid_sleeps: Vec<Value> = payload
        .sleeps
        .iter()
        .filter(|s| s.woke_at > s.slept_at)
        .map(|s| {
            json!({
                "slept_at": s.slept_at.to_rfc3339(),
                "woke_at": s.woke_at.to_rfc3339(),
            })
        })
        .collect();
    if valid_sleeps.is_empty() {
        return (StatusCode::OK, Json(json!({"recorded": 0}))).into_response();
    }
    let now = Utc::now();
    match state
        .catalog
        .call(
            "machine.sleeps.record.v2",
            json!({
                "owner_id": principal.owner_id,
                "device_id": device_id,
                "sleeps": valid_sleeps,
                "received_at": now.to_rfc3339(),
            }),
        )
        .await
    {
        Ok(res) => {
            let recorded = res.get("recorded").and_then(Value::as_i64).unwrap_or(0);
            (StatusCode::OK, Json(json!({"recorded": recorded}))).into_response()
        }
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog is unavailable"})),
        )
            .into_response(),
    }
}
