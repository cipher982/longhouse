//! Device token management, PKCE connect codes, APNs registration, and
//! `/api/users/me*` self-service profile/notification/presence routes.
//!
//! Parity with:
//! - `server/zerg/routers/device_tokens.py`
//! - `server/zerg/routers/users.py`
//! - `server/zerg/services/notification_policy.py`
//! - `server/zerg/services/avatar_service.py`
//!
//! All durable catalog reads and writes go through `state.catalog.call(...)`
//! (`longhouse-catalogd` v2 RPCs) — zero competing SQLite writers.

use std::fs;
use std::path::Path;

use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::routes_auth::{
    authenticate_user, constant_time_eq, random_urlsafe_token, rate_limited_response,
    refuse_device_credential, require_recent_login, sha256_hex,
    DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS,
};
use crate::AppState;

const MAX_AVATAR_BYTES: usize = 2 * 1024 * 1024;

fn catalog_read_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "code": "catalog_unavailable",
                "message": "Catalog read is temporarily unavailable.",
            }
        })),
    )
        .into_response()
}

fn catalog_mutation_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "code": "catalog_unavailable",
                "message": "Catalog mutation is temporarily unavailable.",
            }
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Device token & PKCE helpers
// ---------------------------------------------------------------------------

pub fn generate_device_token() -> String {
    format!("zdt_{}", random_urlsafe_token(32))
}

pub fn pkce_challenge(verifier: &str) -> String {
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(h.finalize())
}

fn is_valid_pkce_challenge(s: &str) -> bool {
    s.len() == 43
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_valid_pkce_verifier(s: &str) -> bool {
    (43..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
}

fn is_ascii_hex_token(s: &str) -> bool {
    (16..=255).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_canonical_uuid(raw: &str) -> Result<String, Response> {
    let parsed = Uuid::parse_str(raw.trim()).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid UUID format"})),
        )
            .into_response()
    })?;
    Ok(parsed.hyphenated().to_string())
}

async fn mint_device_token(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
) -> Result<Response, Response> {
    let plain_token = generate_device_token();
    let token_hash = sha256_hex(&plain_token);
    let token_id = Uuid::new_v4().hyphenated().to_string();

    let result = state
        .catalog
        .call(
            "auth.device.create.v2",
            json!({
                "owner_id": owner_id,
                "token_id": token_id,
                "device_id": device_id,
                "token_hash": token_hash,
            }),
        )
        .await
        .map_err(|err| {
            if err.code == "resource_exhausted" {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "detail": {
                            "code": "device_token_limit_reached",
                            "message": "Device token limit reached.",
                        }
                    })),
                )
                    .into_response();
            }
            if err.retryable || err.code == "catalog_unavailable" {
                return catalog_mutation_unavailable();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "detail": {
                        "code": "catalog_operation_failed",
                        "message": "Catalog mutation failed.",
                    }
                })),
            )
                .into_response()
        })?;

    let ok = (result.get("created").and_then(Value::as_bool) == Some(true)
        || result.get("exact_replay").and_then(Value::as_bool) == Some(true))
        && result.get("token_id").and_then(Value::as_str) == Some(token_id.as_str());
    if !ok {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "detail": {
                    "code": "catalog_protocol_error",
                    "message": "Catalog returned an invalid create result.",
                }
            })),
        )
            .into_response());
    }
    let Some(created_at) = result.get("created_at").and_then(Value::as_str) else {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "detail": {
                    "code": "catalog_protocol_error",
                    "message": "Catalog returned an invalid creation time.",
                }
            })),
        )
            .into_response());
    };

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": token_id,
            "device_id": device_id,
            "token": plain_token,
            "created_at": created_at,
        })),
    )
        .into_response())
}

async fn load_owner_tokens(
    state: &AppState,
    owner_id: i64,
    include_revoked: bool,
) -> Result<Vec<Value>, Response> {
    let result = state
        .catalog
        .call(
            "auth.device.list.v2",
            json!({
                "owner_id": owner_id,
                "include_revoked": include_revoked,
            }),
        )
        .await
        .map_err(|err| {
            if err.code == "resource_exhausted" {
                return (
                    StatusCode::CONFLICT,
                    Json(json!({
                        "detail": {
                            "code": "device_token_limit_exceeded",
                            "message": "Device token list exceeds its bound.",
                        }
                    })),
                )
                    .into_response();
            }
            if err.retryable || err.code == "catalog_unavailable" {
                return catalog_read_unavailable();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "detail": {
                        "code": "catalog_operation_failed",
                        "message": "Catalog read failed.",
                    }
                })),
            )
                .into_response()
        })?;

    result
        .get("tokens")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "detail": {
                        "code": "catalog_protocol_error",
                        "message": "Catalog returned an invalid token list.",
                    }
                })),
            )
                .into_response()
        })
}

async fn revoke_owned_token(
    state: &AppState,
    owner_id: i64,
    token_id: &str,
) -> Result<bool, Response> {
    let result = state
        .catalog
        .call(
            "auth.device.revoke.v2",
            json!({
                "owner_id": owner_id,
                "token_id": token_id,
            }),
        )
        .await
        .map_err(|err| {
            if err.retryable || err.code == "catalog_unavailable" {
                return catalog_mutation_unavailable();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "detail": {
                        "code": "catalog_operation_failed",
                        "message": "Catalog mutation failed.",
                    }
                })),
            )
                .into_response()
        })?;
    let found = result.get("found").and_then(Value::as_bool) == Some(true);
    if found {
        state.device_token_cache.clear().await;
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Request / Query DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListTokensQuery {
    #[serde(default)]
    pub include_revoked: bool,
}

#[derive(Debug, Deserialize)]
pub struct CreateTokenRequest {
    pub device_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ConnectCodeRequest {
    pub device_id: String,
    pub code_challenge: String,
}

#[derive(Debug, Deserialize)]
pub struct ConnectCodeRedeemRequest {
    pub code: String,
    pub code_verifier: String,
}

#[derive(Debug, Deserialize)]
pub struct ApnsRegisterRequest {
    pub device_token: String,
    #[serde(default = "default_apns_platform")]
    pub platform: String,
    #[serde(default)]
    pub app_build_id: Option<String>,
    #[serde(default = "default_push_env")]
    pub push_environment: String,
}

#[derive(Debug, Deserialize)]
pub struct ApnsLiveActivityRegisterRequest {
    pub session_id: String,
    pub activity_id: String,
    pub push_token: String,
    #[serde(default)]
    pub app_build_id: Option<String>,
    #[serde(default = "default_push_env")]
    pub push_environment: String,
}

#[derive(Debug, Deserialize)]
pub struct ApnsLiveActivityEndRequest {
    pub activity_id: String,
}

#[derive(Debug, Deserialize)]
pub struct ClientPresenceHeartbeatRequest {
    pub client_id: String,
    #[serde(default = "default_client_type")]
    pub client_type: String,
    pub visible: bool,
    #[serde(default)]
    pub route: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

fn default_apns_platform() -> String {
    "ios".to_string()
}

fn default_push_env() -> String {
    "sandbox".to_string()
}

fn default_client_type() -> String {
    "web".to_string()
}

// ---------------------------------------------------------------------------
// Device token & connect-code handlers
// ---------------------------------------------------------------------------

/// `GET /api/devices/tokens`
pub async fn list_device_tokens_handler(
    State(state): State<AppState>,
    Query(query): Query<ListTokensQuery>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "list device tokens") {
        return resp;
    }
    let tokens = match load_owner_tokens(&state, caller.owner_id, query.include_revoked).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let total = tokens.len();
    (
        StatusCode::OK,
        Json(json!({"tokens": tokens, "total": total})),
    )
        .into_response()
}

/// `POST /api/devices/tokens`
pub async fn create_device_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateTokenRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Some(ra) = state.auth_runtime.route_limiter.check(
        &format!("device-token-mint:acct:{}", caller.owner_id),
        10,
        600,
        state.auth.auth_disabled,
    ) {
        return rate_limited_response(ra);
    }
    if let Err(resp) = refuse_device_credential(&caller, "create device tokens") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "create a device token") {
        return resp;
    }
    let dev_len = body.device_id.chars().count();
    if !(1..=255).contains(&dev_len) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "device_id must contain 1 to 255 characters"})),
        )
            .into_response();
    }
    match mint_device_token(&state, caller.owner_id, &body.device_id).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

/// `GET /api/devices/tokens/{token_id}`
pub async fn get_device_token_handler(
    State(state): State<AppState>,
    AxumPath(token_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "read device tokens") {
        return resp;
    }
    let canonical_id = match parse_canonical_uuid(&token_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let tokens = match load_owner_tokens(&state, caller.owner_id, true).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match tokens
        .into_iter()
        .find(|item| item.get("id").and_then(Value::as_str) == Some(canonical_id.as_str()))
    {
        Some(found) => (StatusCode::OK, Json(found)).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Token {canonical_id} not found")})),
        )
            .into_response(),
    }
}

/// `DELETE /api/devices/tokens/{token_id}`
pub async fn revoke_device_token_handler(
    State(state): State<AppState>,
    AxumPath(token_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let canonical_id = match parse_canonical_uuid(&token_id) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Some(ref cred) = caller.device_credential {
        if cred.token_id != canonical_id {
            if let Err(resp) = refuse_device_credential(&caller, "revoke other device tokens") {
                return resp;
            }
        }
    }
    match revoke_owned_token(&state, caller.owner_id, &canonical_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Token {canonical_id} not found")})),
        )
            .into_response(),
        Err(resp) => resp,
    }
}

/// `POST /api/devices/tokens/revoke-all`
pub async fn revoke_all_device_tokens_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "revoke all device tokens") {
        return resp;
    }
    let tokens = match load_owner_tokens(&state, caller.owner_id, false).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let mut revoked = 0usize;
    for tok in tokens {
        if tok.get("is_valid").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(tid) = tok.get("id").and_then(Value::as_str) else {
            continue;
        };
        match revoke_owned_token(&state, caller.owner_id, tid).await {
            Ok(true) => revoked += 1,
            Ok(false) => {}
            Err(resp) => return resp,
        }
    }
    (StatusCode::OK, Json(json!({"revoked": revoked}))).into_response()
}

/// `POST /api/devices/machines/{device_id}/revoke`
pub async fn revoke_machine_handler(
    State(state): State<AppState>,
    AxumPath(device_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "revoke a machine") {
        return resp;
    }
    let tokens = match load_owner_tokens(&state, caller.owner_id, false).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let mut revoked = 0usize;
    for tok in tokens {
        if tok.get("device_id").and_then(Value::as_str) != Some(device_id.as_str()) {
            continue;
        }
        if tok.get("is_valid").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(tid) = tok.get("id").and_then(Value::as_str) else {
            continue;
        };
        match revoke_owned_token(&state, caller.owner_id, tid).await {
            Ok(true) => revoked += 1,
            Ok(false) => {}
            Err(resp) => return resp,
        }
    }
    (
        StatusCode::OK,
        Json(json!({"device_id": device_id, "revoked": revoked})),
    )
        .into_response()
}

/// `DELETE /api/agents/device-token` — self-revoke of the presented `X-Agents-Token` (`zdt_...`).
pub async fn revoke_own_device_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(provided) = headers
        .get("x-agents-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Missing authentication - provide X-Agents-Token header"})),
        )
            .into_response();
    };
    if !provided.starts_with("zdt_") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "A device token is required to revoke a device"})),
        )
            .into_response();
    }
    let resolved = match state
        .catalog
        .call(
            "auth.device.resolve.v2",
            json!({
                "token_hash": sha256_hex(provided),
                "touch_last_used": false,
                "touch_interval_seconds": DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_mutation_unavailable(),
    };
    if resolved.get("valid").and_then(Value::as_bool) != Some(true) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response();
    }
    let Some(token_obj) = resolved.get("token").and_then(Value::as_object) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response();
    };
    let (Some(owner_id), Some(token_id)) = (
        token_obj.get("owner_id").and_then(Value::as_i64),
        token_obj.get("id").and_then(Value::as_str),
    ) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response();
    };
    match revoke_owned_token(&state, owner_id, token_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response(),
        Err(resp) => resp,
    }
}

/// `POST /api/devices/connect-codes`
pub async fn create_connect_code_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ConnectCodeRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Some(ra) = state.auth_runtime.route_limiter.check(
        &format!("connect-code:acct:{}", caller.owner_id),
        10,
        600,
        state.auth.auth_disabled,
    ) {
        return rate_limited_response(ra);
    }
    if let Err(resp) = refuse_device_credential(&caller, "approve a device connection") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "connect a device") {
        return resp;
    }
    let dev_len = body.device_id.chars().count();
    if !(1..=255).contains(&dev_len) || !is_valid_pkce_challenge(&body.code_challenge) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid device_id or code_challenge"})),
        )
            .into_response();
    }
    match state.auth_runtime.connect_codes.insert(
        caller.owner_id,
        body.device_id,
        body.code_challenge,
    ) {
        Ok((code, expires_in)) => (
            StatusCode::CREATED,
            Json(json!({"code": code, "expires_in": expires_in})),
        )
            .into_response(),
        Err(()) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "detail": {
                    "code": "connect_codes_exhausted",
                    "message": "Too many device connections are pending. Try again shortly.",
                }
            })),
        )
            .into_response(),
    }
}

/// `POST /api/devices/connect-codes/redeem` (unauthenticated by design)
pub async fn redeem_connect_code_handler(
    State(state): State<AppState>,
    Json(body): Json<ConnectCodeRedeemRequest>,
) -> Response {
    if body.code.is_empty() || body.code.len() > 128 || !is_valid_pkce_verifier(&body.code_verifier)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid code or code_verifier"})),
        )
            .into_response();
    }
    // Single-use: pop unconditionally on first attempt so codes cannot be brute-forced.
    let pending = state.auth_runtime.connect_codes.take(&body.code);
    let valid = match pending {
        Some(ref p) => {
            p.expires_at > std::time::Instant::now()
                && constant_time_eq(
                    pkce_challenge(&body.code_verifier).as_bytes(),
                    p.code_challenge.as_bytes(),
                )
        }
        None => false,
    };
    if !valid {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "detail": {
                    "code": "invalid_connect_code",
                    "message": "This device connection expired or was already used. Run longhouse auth again.",
                }
            })),
        )
            .into_response();
    }
    let p = pending.unwrap();
    match mint_device_token(&state, p.owner_id, &p.device_id).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// APNs registration handlers
// ---------------------------------------------------------------------------

/// `POST /api/devices/apns-register`
pub async fn register_apns_device_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ApnsRegisterRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "register an APNs push token") {
        return resp;
    }
    if !is_ascii_hex_token(&body.device_token)
        || !matches!(body.platform.as_str(), "ios" | "ios_widget")
        || !matches!(body.push_environment.as_str(), "sandbox" | "production")
        || body
            .app_build_id
            .as_deref()
            .is_some_and(|s| s.chars().count() > 255)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid APNs device registration payload"})),
        )
            .into_response();
    }

    let normalized_token = body.device_token.trim().to_ascii_lowercase();
    let build_id = body
        .app_build_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let now = Utc::now();

    let result = match state
        .catalog
        .call(
            "notification.apns.device.upsert.v2",
            json!({
                "registration_id": Uuid::new_v4().hyphenated().to_string(),
                "owner_id": caller.owner_id,
                "platform": body.platform,
                "device_token": normalized_token,
                "push_environment": body.push_environment,
                "app_build_id": build_id,
                "observed_at": now.to_rfc3339(),
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_mutation_unavailable(),
    };
    let Some(reg) = result.get("registration").and_then(Value::as_object) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog response is invalid"})),
        )
            .into_response();
    };
    let suffix = &normalized_token[normalized_token.len().saturating_sub(12)..];
    (
        StatusCode::OK,
        Json(json!({
            "id": reg.get("id").cloned().unwrap_or(Value::Null),
            "platform": reg.get("platform").cloned().unwrap_or(Value::Null),
            "device_token_suffix": suffix,
            "push_environment": reg.get("push_environment").cloned().unwrap_or(Value::Null),
            "app_build_id": reg.get("app_build_id").cloned().unwrap_or(Value::Null),
            "last_seen_at": reg.get("last_seen_at").cloned().unwrap_or(Value::Null),
        })),
    )
        .into_response()
}

/// `GET /api/agents/app-installs`
///
/// Which build each of the owner's phones last reported running. It is the only
/// proof that a build reached a phone: TestFlight says a build is available,
/// not that anyone has it (`scripts/ops/ios_ship.py`).
pub async fn agents_app_installs_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let principal = match verify_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    match state
        .catalog
        .call(
            "notification.apns.device.list.v2",
            json!({"owner_id": principal.owner_id}),
        )
        .await
    {
        Ok(body) => Json(body).into_response(),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "App installs are unavailable"})),
        )
            .into_response(),
    }
}

/// `POST /api/devices/apns-live-activity/register`
pub async fn register_apns_live_activity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ApnsLiveActivityRegisterRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "register an APNs Live Activity token") {
        return resp;
    }
    let session_id = body.session_id.trim();
    let activity_id = body.activity_id.trim();
    if session_id.is_empty()
        || session_id.len() > 64
        || Uuid::parse_str(session_id).is_err()
        || activity_id.is_empty()
        || activity_id.chars().count() > 255
        || !is_ascii_hex_token(&body.push_token)
        || !matches!(body.push_environment.as_str(), "sandbox" | "production")
        || body
            .app_build_id
            .as_deref()
            .is_some_and(|s| s.chars().count() > 255)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid APNs Live Activity payload"})),
        )
            .into_response();
    }

    let normalized_token = body.push_token.trim().to_ascii_lowercase();
    let build_id = body
        .app_build_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let now = Utc::now();

    let result = match state
        .catalog
        .call(
            "notification.apns.live_activity.upsert.v2",
            json!({
                "registration_id": Uuid::new_v4().hyphenated().to_string(),
                "owner_id": caller.owner_id,
                "session_id": session_id,
                "activity_id": activity_id,
                "push_token": normalized_token,
                "push_environment": body.push_environment,
                "app_build_id": build_id,
                "observed_at": now.to_rfc3339(),
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_mutation_unavailable(),
    };
    let Some(reg) = result.get("registration").and_then(Value::as_object) else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog response is invalid"})),
        )
            .into_response();
    };
    let suffix = &normalized_token[normalized_token.len().saturating_sub(12)..];
    (
        StatusCode::OK,
        Json(json!({
            "id": reg.get("id").cloned().unwrap_or(Value::Null),
            "session_id": reg.get("session_id").cloned().unwrap_or(Value::Null),
            "activity_id": reg.get("activity_id").cloned().unwrap_or(Value::Null),
            "push_token_suffix": suffix,
            "push_environment": reg.get("push_environment").cloned().unwrap_or(Value::Null),
            "app_build_id": reg.get("app_build_id").cloned().unwrap_or(Value::Null),
            "last_seen_at": reg.get("last_seen_at").cloned().unwrap_or(Value::Null),
        })),
    )
        .into_response()
}

/// `POST /api/devices/apns-live-activity/end`
pub async fn end_apns_live_activity_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ApnsLiveActivityEndRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "end an APNs Live Activity token") {
        return resp;
    }
    let activity_id = body.activity_id.trim();
    if activity_id.is_empty() || activity_id.chars().count() > 255 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "activity_id must contain 1 to 255 characters"})),
        )
            .into_response();
    }
    if state
        .catalog
        .call(
            "notification.apns.live_activity.end.v2",
            json!({
                "owner_id": caller.owner_id,
                "activity_id": activity_id,
                "ended_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .is_err()
    {
        return catalog_mutation_unavailable();
    }
    StatusCode::NO_CONTENT.into_response()
}

// ---------------------------------------------------------------------------
// `/api/users/me*` handlers
// ---------------------------------------------------------------------------

fn format_user_out(user: &Value) -> Value {
    json!({
        "id": user.get("id").cloned().unwrap_or(Value::Null),
        "email": user.get("email").cloned().unwrap_or(Value::Null),
        "is_active": user.get("is_active").cloned().unwrap_or(json!(true)),
        "created_at": user.get("created_at").cloned().unwrap_or(Value::Null),
        "display_name": user.get("display_name").cloned().unwrap_or(Value::Null),
        "avatar_url": user.get("avatar_url").cloned().unwrap_or(Value::Null),
        "prefs": user.get("prefs").cloned().unwrap_or(Value::Null),
        "last_login": user.get("last_login").cloned().unwrap_or(Value::Null),
        "role": user.get("role").cloned().unwrap_or(json!("USER")),
    })
}

/// `GET /api/users/me`
pub async fn read_current_user_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    (StatusCode::OK, Json(format_user_out(&caller.user))).into_response()
}

/// `PUT /api/users/me`
pub async fn update_current_user_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(obj) = patch.as_object() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Request body must be a JSON object"})),
        )
            .into_response();
    };

    let mut update_mask: Vec<&'static str> = Vec::new();
    let display_name = match obj.get("display_name") {
        Some(Value::String(s)) => {
            update_mask.push("display_name");
            Value::String(s.clone())
        }
        Some(Value::Null) | None => Value::Null,
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "display_name must be a string or null"})),
            )
                .into_response();
        }
    };
    let avatar_url = match obj.get("avatar_url") {
        Some(Value::String(s)) => {
            update_mask.push("avatar_url");
            Value::String(s.clone())
        }
        Some(Value::Null) | None => Value::Null,
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "avatar_url must be a string or null"})),
            )
                .into_response();
        }
    };
    let prefs = match obj.get("prefs") {
        Some(Value::Object(m)) => {
            update_mask.push("prefs");
            Value::Object(m.clone())
        }
        Some(Value::Null) | None => Value::Null,
        _ => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": "prefs must be an object or null"})),
            )
                .into_response();
        }
    };

    let result = match state
        .catalog
        .call(
            "auth.user.update.v2",
            json!({
                "user_id": caller.owner_id,
                "display_name": display_name,
                "avatar_url": avatar_url,
                "prefs": prefs,
                "update_mask": update_mask,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_mutation_unavailable(),
    };
    if result.get("found").and_then(Value::as_bool) != Some(true) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "User not found"})),
        )
            .into_response();
    }
    let Some(updated) = result.get("user") else {
        return catalog_mutation_unavailable();
    };
    (StatusCode::OK, Json(format_user_out(updated))).into_response()
}

// ---------------------------------------------------------------------------
// Notification preferences helpers (exact parity with notification_policy.py)
// ---------------------------------------------------------------------------

pub fn parse_hhmm(raw: &str) -> Option<String> {
    let text = raw.trim();
    let bytes = text.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let hour: u8 = text[0..2].parse().ok()?;
    let minute: u8 = text[3..5].parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(text.to_string())
}

// Notification preferences are deliberately thin: `apns_enabled` (global kill
// switch), per-session mute, `time_sensitive_blocked` (default off),
// one quiet-hours window and `notify_only_when_away` (default off). Per-channel,
// per-provider or per-project routing and schedules beyond one window were
// rejected for launch: each is a matrix cell to migrate later.
fn load_notification_prefs_json(user: &Value) -> Value {
    let prefs = user.get("prefs").and_then(Value::as_object);
    let apns_enabled = prefs
        .and_then(|p| p.get("apns_enabled"))
        .filter(|v| !v.is_null())
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let notify_only_when_away = prefs
        .and_then(|p| p.get("notify_only_when_away"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let time_sensitive_blocked = prefs
        .and_then(|p| p.get("time_sensitive_blocked"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let quiet_hours_start = prefs
        .and_then(|p| p.get("quiet_hours_start"))
        .and_then(Value::as_str)
        .and_then(parse_hhmm);
    let quiet_hours_end = prefs
        .and_then(|p| p.get("quiet_hours_end"))
        .and_then(Value::as_str)
        .and_then(parse_hhmm);
    json!({
        "apns_enabled": apns_enabled,
        "notify_only_when_away": notify_only_when_away,
        "time_sensitive_blocked": time_sensitive_blocked,
        "quiet_hours_start": quiet_hours_start,
        "quiet_hours_end": quiet_hours_end,
    })
}

/// `GET /api/users/me/notifications`
pub async fn read_current_user_notifications_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    (
        StatusCode::OK,
        Json(load_notification_prefs_json(&caller.user)),
    )
        .into_response()
}

/// `PATCH /api/users/me/notifications`
pub async fn update_current_user_notifications_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(patch): Json<Value>,
) -> Response {
    let mut caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(obj) = patch.as_object() else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Request body must be a JSON object"})),
        )
            .into_response();
    };

    let allowed_keys = [
        "apns_enabled",
        "notify_only_when_away",
        "time_sensitive_blocked",
        "quiet_hours_start",
        "quiet_hours_end",
    ];
    let has_updates = allowed_keys.iter().any(|k| obj.contains_key(*k));
    if !has_updates {
        return (
            StatusCode::OK,
            Json(load_notification_prefs_json(&caller.user)),
        )
            .into_response();
    }

    let mut prefs: Map<String, Value> = caller
        .user
        .get("prefs")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    for key in [
        "apns_enabled",
        "notify_only_when_away",
        "time_sensitive_blocked",
    ] {
        if let Some(val) = obj.get(key) {
            let Some(b) = val.as_bool() else {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": format!("{key} must be a boolean")})),
                )
                    .into_response();
            };
            prefs.insert(key.to_string(), Value::Bool(b));
        }
    }
    for key in ["quiet_hours_start", "quiet_hours_end"] {
        if let Some(val) = obj.get(key) {
            if val.is_null() || val.as_str() == Some("") {
                prefs.remove(key);
            } else if let Some(s) = val.as_str().and_then(parse_hhmm) {
                prefs.insert(key.to_string(), Value::String(s));
            } else {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": format!("invalid {key}")})),
                )
                    .into_response();
            }
        }
    }

    let result = match state
        .catalog
        .call(
            "auth.user.update.v2",
            json!({
                "user_id": caller.owner_id,
                "display_name": Value::Null,
                "avatar_url": Value::Null,
                "prefs": Value::Object(prefs.clone()),
                "update_mask": ["prefs"],
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_mutation_unavailable(),
    };
    if result.get("found").and_then(Value::as_bool) != Some(true) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "User not found"})),
        )
            .into_response();
    }
    if let Some(obj_mut) = caller.user.as_object_mut() {
        obj_mut.insert("prefs".to_string(), Value::Object(prefs));
    }
    (
        StatusCode::OK,
        Json(load_notification_prefs_json(&caller.user)),
    )
        .into_response()
}

/// `POST /api/users/me/client-presence`
pub async fn update_current_user_client_presence_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ClientPresenceHeartbeatRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let cid_len = body.client_id.chars().count();
    if !(8..=128).contains(&cid_len)
        || body.client_type != "web"
        || body
            .route
            .as_deref()
            .is_some_and(|s| s.chars().count() > 512)
        || body
            .session_id
            .as_deref()
            .is_some_and(|s| s.chars().count() > 80)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid client presence heartbeat"})),
        )
            .into_response();
    }

    let result = match state
        .catalog
        .call(
            "notification.presence.upsert.v2",
            json!({
                "owner_id": caller.owner_id,
                "client_id": body.client_id,
                "client_type": body.client_type,
                "visible": body.visible,
                "route": body.route,
                "session_id": body.session_id,
                "observed_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Live notification presence catalog is unavailable"})),
            )
                .into_response();
        }
    };
    let Some(presence) = result.get("presence") else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Live notification presence catalog is unavailable"})),
        )
            .into_response();
    };
    (StatusCode::OK, Json(presence.clone())).into_response()
}

// ---------------------------------------------------------------------------
// Multipart avatar upload (`POST /api/users/me/avatar`)
// ---------------------------------------------------------------------------

struct ParsedMultipartFile {
    content_type: String,
    data: Vec<u8>,
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"');
                if !b.is_empty() {
                    return Some(b.to_string());
                }
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_multipart_file_field(
    content_type: &str,
    body: &[u8],
    field_name: &str,
) -> Option<ParsedMultipartFile> {
    let boundary = extract_multipart_boundary(content_type)?;
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();

    let mut pos = find_bytes(body, delim_bytes)?;
    pos += delim_bytes.len();

    while pos < body.len() {
        // Closing boundary `--`.
        if body[pos..].starts_with(b"--") {
            break;
        }
        // Skip CRLF after boundary.
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }

        // Find next boundary delimiter.
        let next_delim_rel = find_bytes(&body[pos..], delim_bytes)?;
        let part_end = pos + next_delim_rel;
        let part = &body[pos..part_end];
        pos = part_end + delim_bytes.len();

        // Split headers and body of this part (`\r\n\r\n` or `\n\n`).
        let (hdr_bytes, mut data_slice) = if let Some(idx) = find_bytes(part, b"\r\n\r\n") {
            (&part[..idx], &part[idx + 4..])
        } else if let Some(idx) = find_bytes(part, b"\n\n") {
            (&part[..idx], &part[idx + 2..])
        } else {
            continue;
        };

        // Trim trailing CRLF belonging to the next boundary line.
        if data_slice.ends_with(b"\r\n") {
            data_slice = &data_slice[..data_slice.len() - 2];
        } else if data_slice.ends_with(b"\n") {
            data_slice = &data_slice[..data_slice.len() - 1];
        }

        let Ok(hdr_text) = std::str::from_utf8(hdr_bytes) else {
            continue;
        };
        let mut matches_name = false;
        let mut part_ct = String::new();
        for line in hdr_text.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let k_lower = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_lower == "content-disposition" {
                let needle = format!("name=\"{field_name}\"");
                if v_trim.contains(&needle) {
                    matches_name = true;
                }
            } else if k_lower == "content-type" {
                part_ct = v_trim
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
            }
        }
        if matches_name {
            return Some(ParsedMultipartFile {
                content_type: part_ct,
                data: data_slice.to_vec(),
            });
        }
    }
    None
}

fn avatar_magic_matches(content_type: &str, data: &[u8]) -> bool {
    match content_type {
        "image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => data.starts_with(&[0xff, 0xd8, 0xff]),
        "image/webp" => data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP",
        _ => false,
    }
}

fn remove_previous_avatar(avatars_dir: &Path, old_avatar_url: Option<&str>) {
    let Some(old_url) = old_avatar_url else {
        return;
    };
    let Some(name) = old_url.strip_prefix("/static/avatars/") else {
        return;
    };
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return;
    }
    let _ = fs::remove_file(avatars_dir.join(name));
}

fn store_avatar_bytes(
    avatars_dir: &Path,
    content_type: &str,
    data: &[u8],
) -> Result<String, Response> {
    let ext = match content_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "Unsupported image type"})),
            )
                .into_response());
        }
    };
    if data.len() > MAX_AVATAR_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({"detail": "File too large"})),
        )
            .into_response());
    }
    if !avatar_magic_matches(content_type, data) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Invalid image file contents"})),
        )
            .into_response());
    }
    let unique_name = format!("{}.{ext}", Uuid::new_v4().simple());
    let dest = avatars_dir.join(&unique_name);
    if let Err(err) = fs::create_dir_all(avatars_dir).and_then(|_| fs::write(&dest, data)) {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": format!("Failed to store image: {err}")})),
        )
            .into_response());
    }
    Ok(format!("/static/avatars/{unique_name}"))
}

/// `POST /api/users/me/avatar`
pub async fn upload_current_user_avatar_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Missing Content-Type header"})),
        )
            .into_response();
    };
    let body = match axum::body::to_bytes(req.into_body(), MAX_AVATAR_BYTES + 64 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": "File too large"})),
            )
                .into_response();
        }
    };
    let Some(parsed) = parse_multipart_file_field(ct, &body, "file") else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Missing multipart file field"})),
        )
            .into_response();
    };

    let previous_avatar_url = caller
        .user
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(str::to_string);
    let avatars_dir = state.data_dir.join("avatars");
    let avatar_url = match store_avatar_bytes(&avatars_dir, &parsed.content_type, &parsed.data) {
        Ok(url) => url,
        Err(resp) => return resp,
    };

    let result = match state
        .catalog
        .call(
            "auth.user.update.v2",
            json!({
                "user_id": caller.owner_id,
                "display_name": Value::Null,
                "avatar_url": avatar_url,
                "prefs": Value::Null,
                "update_mask": ["avatar_url"],
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            remove_previous_avatar(&avatars_dir, Some(&avatar_url));
            return catalog_mutation_unavailable();
        }
    };
    if result.get("found").and_then(Value::as_bool) != Some(true) {
        remove_previous_avatar(&avatars_dir, Some(&avatar_url));
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "User not found"})),
        )
            .into_response();
    }
    let Some(updated) = result.get("user") else {
        remove_previous_avatar(&avatars_dir, Some(&avatar_url));
        return catalog_mutation_unavailable();
    };
    if previous_avatar_url.as_deref() != Some(avatar_url.as_str()) {
        remove_previous_avatar(&avatars_dir, previous_avatar_url.as_deref());
    }
    (StatusCode::OK, Json(format_user_out(updated))).into_response()
}

/// All `/api/devices/*`, `/api/agents/device-token`, and `/api/users/me*` routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/devices/tokens",
            get(list_device_tokens_handler).post(create_device_token_handler),
        )
        .route(
            "/api/devices/tokens/revoke-all",
            post(revoke_all_device_tokens_handler),
        )
        .route(
            "/api/devices/tokens/{token_id}",
            get(get_device_token_handler).delete(revoke_device_token_handler),
        )
        .route(
            "/api/devices/machines/{device_id}/revoke",
            post(revoke_machine_handler),
        )
        .route(
            "/api/devices/connect-codes",
            post(create_connect_code_handler),
        )
        .route(
            "/api/devices/connect-codes/redeem",
            post(redeem_connect_code_handler).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/api/devices/apns-register",
            post(register_apns_device_handler),
        )
        .route(
            "/api/devices/apns-live-activity/register",
            post(register_apns_live_activity_handler),
        )
        .route(
            "/api/devices/apns-live-activity/end",
            post(end_apns_live_activity_handler),
        )
        .route("/api/agents/app-installs", get(agents_app_installs_handler))
        .route(
            "/api/agents/device-token",
            delete(revoke_own_device_token_handler),
        )
        .route(
            "/api/users/me",
            get(read_current_user_handler).put(update_current_user_handler),
        )
        .route(
            "/api/users/me/avatar",
            post(upload_current_user_avatar_handler)
                .layer(DefaultBodyLimit::max(MAX_AVATAR_BYTES + 64 * 1024)),
        )
        .route(
            "/api/users/me/client-presence",
            post(update_current_user_client_presence_handler),
        )
        .route(
            "/api/users/me/notifications",
            get(read_current_user_notifications_handler)
                .patch(update_current_user_notifications_handler),
        )
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_auth::{PendingConnect, PendingConnectStore};
    use std::time::{Duration, Instant};

    #[test]
    fn pkce_challenge_and_connect_code_store_are_single_use_and_hashed() {
        let verifier = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._~-";
        assert!(is_valid_pkce_verifier(verifier));
        let challenge = pkce_challenge(verifier);
        assert!(is_valid_pkce_challenge(&challenge));
        assert_eq!(challenge.len(), 43);

        let store = PendingConnectStore::default();
        let (code, ttl) = store
            .insert(1, "macbook-pro".to_string(), challenge.clone())
            .expect("insert connect code");
        assert_eq!(ttl, 300);
        // First take succeeds and removes the code.
        let taken = store.take(&code).expect("code present");
        assert_eq!(taken.owner_id, 1);
        assert_eq!(taken.device_id, "macbook-pro");
        assert!(constant_time_eq(
            pkce_challenge(verifier).as_bytes(),
            taken.code_challenge.as_bytes()
        ));
        // Second take returns None (single-use).
        assert!(store.take(&code).is_none());

        // Expired entry is detected.
        store.insert_raw_for_test(
            "expired-code",
            PendingConnect {
                owner_id: 1,
                device_id: "old".into(),
                code_challenge: challenge,
                expires_at: Instant::now() - Duration::from_secs(1),
            },
        );
        let exp = store.take("expired-code").unwrap();
        assert!(exp.expires_at <= Instant::now());
    }

    #[test]
    fn multipart_avatar_parser_extracts_file_and_enforces_mime_and_size() {
        let boundary = "----LonghouseBoundary1234";
        let mut payload = Vec::new();
        payload.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
                 Content-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-body";
        payload.extend_from_slice(png_bytes);
        payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let ct = format!("multipart/form-data; boundary={boundary}");
        let parsed =
            parse_multipart_file_field(&ct, &payload, "file").expect("must parse multipart file");
        assert_eq!(parsed.content_type, "image/png");
        assert_eq!(parsed.data, png_bytes);

        let tmp = std::env::temp_dir().join(format!("lh-avatar-test-{}", Uuid::new_v4()));
        let url = store_avatar_bytes(&tmp, "image/png", &parsed.data).expect("store valid png");
        assert!(url.starts_with("/static/avatars/"));
        assert!(url.ends_with(".png"));

        // Mismatched magic bytes fail with 400.
        let spoofed = store_avatar_bytes(&tmp, "image/png", b"<html>not-a-png</html>").unwrap_err();
        assert_eq!(spoofed.status(), StatusCode::BAD_REQUEST);

        // Previous avatar cleanup removes old file and ignores traversal paths.
        let stored_name = url.strip_prefix("/static/avatars/").unwrap();
        assert!(tmp.join(stored_name).is_file());
        remove_previous_avatar(&tmp, Some("/static/avatars/../escape.png"));
        assert!(tmp.join(stored_name).is_file());
        remove_previous_avatar(&tmp, Some(&url));
        assert!(!tmp.join(stored_name).exists());

        // Unsupported MIME fails with 400.
        let bad_mime = store_avatar_bytes(&tmp, "image/svg+xml", b"<svg/>").unwrap_err();
        assert_eq!(bad_mime.status(), StatusCode::BAD_REQUEST);

        // Oversized file fails with 413.
        let big = vec![0u8; MAX_AVATAR_BYTES + 1];
        let too_big = store_avatar_bytes(&tmp, "image/webp", &big).unwrap_err();
        assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn notification_prefs_parsing_matches_python_defaults_and_hhmm_validation() {
        assert_eq!(parse_hhmm("22:30"), Some("22:30".into()));
        assert_eq!(parse_hhmm("00:00"), Some("00:00".into()));
        assert_eq!(parse_hhmm("23:59"), Some("23:59".into()));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("9:00"), None);

        let user_empty = json!({"id": 1, "prefs": null});
        let defaults = load_notification_prefs_json(&user_empty);
        assert_eq!(defaults["apns_enabled"], true);
        assert_eq!(defaults["notify_only_when_away"], false);
        assert_eq!(defaults["time_sensitive_blocked"], false);
        assert!(defaults["quiet_hours_start"].is_null());
        assert!(defaults["quiet_hours_end"].is_null());

        let user_custom = json!({
            "id": 1,
            "prefs": {
                "apns_enabled": false,
                "notify_only_when_away": true,
                "quiet_hours_start": "22:00",
                "quiet_hours_end": "invalid",
            }
        });
        let custom = load_notification_prefs_json(&user_custom);
        assert_eq!(custom["apns_enabled"], false);
        assert_eq!(custom["notify_only_when_away"], true);
        assert_eq!(custom["quiet_hours_start"], "22:00");
        assert!(custom["quiet_hours_end"].is_null());
    }
}
