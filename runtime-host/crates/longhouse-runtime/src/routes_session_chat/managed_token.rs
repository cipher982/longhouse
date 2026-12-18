//! Managed-session scoped JWT (`zst_...`) issuance and verification.
//!
//! Single source of truth shared between `routes_session_chat` (permission-gate
//! hooks, directed inputs, managed-local launch) and `control_dispatch`
//! (`session.token.mint`, device-token fallback).

use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use ring::hmac;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::http_util::json_err;
use crate::AppState;

use super::{
    extract_agents_token_header, load_owned_session, parse_current_session_header, LoadedSession,
};

pub const MANAGED_SESSION_TOKEN_KIND: &str = "managed_session";
pub const MANAGED_SESSION_TOKEN_PREFIX: &str = "zst_";
pub const MANAGED_SESSION_TOKEN_ISSUER: &str = "longhouse-runtime-host";
pub const MANAGED_SESSION_SELF_HOST_AUDIENCE: &str = "self-host";
pub const MANAGED_SESSION_TOKEN_LIFETIME_SECS: i64 = 72 * 3600;
pub const MANAGED_SESSION_SCOPE_HOOK: &str = "hook";
pub const MANAGED_SESSION_SCOPE_COORDINATION: &str = "coordination";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedSessionToken {
    pub owner_id: i64,
    pub session_id: String,
    pub scope: String,
    pub project: Option<String>,
    pub device_id: Option<String>,
    pub expires_at: Option<i64>,
}

/// Resolve the tenant audience for `zst_` managed-session tokens without reading env vars.
/// Fails closed in hosted (`control_plane_auth`) mode if `tenant_id` is empty or `"local"`.
pub fn managed_session_audience_strict(state: &AppState) -> Result<String, &'static str> {
    let tid = state.lifecycle.tenant_id.trim();
    if state.auth.control_plane_auth {
        if tid.is_empty() || tid == "local" {
            return Err("Hosted auth requires a valid tenant_id");
        }
        Ok(tid.to_string())
    } else if !tid.is_empty() && tid != "local" {
        Ok(tid.to_string())
    } else {
        Ok(MANAGED_SESSION_SELF_HOST_AUDIENCE.to_string())
    }
}

pub(super) fn managed_session_audience(state: &AppState) -> String {
    let tid = state.lifecycle.tenant_id.trim();
    if state.auth.control_plane_auth {
        return tid.to_string();
    }
    if !tid.is_empty() && tid != "local" {
        return tid.to_string();
    }
    MANAGED_SESSION_SELF_HOST_AUDIENCE.to_string()
}

/// Mint a signed `zst_` HS256 managed-session token with explicit lifetime and timestamp,
/// matching `issue_managed_session_token` in `server/zerg/auth/managed_session_tokens.py`.
#[allow(clippy::too_many_arguments)]
pub fn issue_managed_session_token_with_lifetime(
    jwt_secret: &str,
    audience: &str,
    owner_id: i64,
    session_id: &str,
    project: Option<&str>,
    device_id: Option<&str>,
    scope: &str,
    lifetime_secs: i64,
    now_epoch: i64,
) -> Result<String, &'static str> {
    if jwt_secret.trim().is_empty() {
        return Err("jwt_secret_unconfigured");
    }
    if audience.trim().is_empty() {
        return Err("invalid_audience");
    }
    let sid = Uuid::parse_str(session_id.trim())
        .map_err(|_| "invalid_session_id")?
        .hyphenated()
        .to_string();
    let scp = scope.trim();
    if scp != MANAGED_SESSION_SCOPE_HOOK && scp != MANAGED_SESSION_SCOPE_COORDINATION {
        return Err("unsupported_scope");
    }
    let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let mut claims = Map::new();
    claims.insert("sub".to_string(), json!(owner_id.to_string()));
    claims.insert("sid".to_string(), json!(sid));
    claims.insert("typ".to_string(), json!(MANAGED_SESSION_TOKEN_KIND));
    claims.insert("scp".to_string(), json!(scp));
    claims.insert("iss".to_string(), json!(MANAGED_SESSION_TOKEN_ISSUER));
    claims.insert("aud".to_string(), json!(audience.trim()));
    claims.insert("exp".to_string(), json!(now_epoch + lifetime_secs));
    if let Some(p) = project.map(str::trim).filter(|s| !s.is_empty()) {
        claims.insert("prj".to_string(), json!(p));
    }
    if let Some(d) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
        claims.insert("did".to_string(), json!(d));
    }
    let payload_bytes = serde_json::to_vec(&Value::Object(claims)).map_err(|_| "encode_failed")?;
    let payload_b64 = URL_SAFE_NO_PAD.encode(payload_bytes);
    let signing_input = format!("{header_b64}.{payload_b64}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, jwt_secret.as_bytes());
    let tag = hmac::sign(&key, signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
    Ok(format!(
        "{MANAGED_SESSION_TOKEN_PREFIX}{signing_input}.{sig_b64}"
    ))
}

/// Validate a signed `zst_` HS256 managed-session token, returning typed error reasons
/// and optionally allowing expired tokens (for active-session grace checks).
pub fn validate_managed_session_token_checked(
    token: &str,
    jwt_secret: &str,
    expected_audience: &str,
    now_epoch: i64,
    verify_exp: bool,
) -> Result<ManagedSessionToken, &'static str> {
    if jwt_secret.trim().is_empty() {
        return Err("jwt_secret_unconfigured");
    }
    let raw = token.trim();
    let encoded = raw
        .strip_prefix(MANAGED_SESSION_TOKEN_PREFIX)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing_prefix")?;

    let mut parts = encoded.split('.');
    let header_b64 = parts.next().ok_or("malformed_jwt")?;
    let payload_b64 = parts.next().ok_or("malformed_jwt")?;
    let sig_b64 = parts.next().ok_or("malformed_jwt")?;
    if parts.next().is_some() {
        return Err("malformed_jwt");
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| "invalid_header_b64")?;
    let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| "invalid_header_json")?;
    if header.get("alg").and_then(Value::as_str) != Some("HS256") {
        return Err("unsupported_alg");
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "invalid_sig_b64")?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, jwt_secret.as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    hmac::verify(&key, signing_input.as_bytes(), &sig_bytes).map_err(|_| "invalid_signature")?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "invalid_payload_b64")?;
    let claims: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| "invalid_payload_json")?;

    if claims.get("typ").and_then(Value::as_str) != Some(MANAGED_SESSION_TOKEN_KIND) {
        return Err("invalid_token_type");
    }
    if claims.get("iss").and_then(Value::as_str) != Some(MANAGED_SESSION_TOKEN_ISSUER) {
        return Err("invalid_issuer");
    }
    let aud_ok = match claims.get("aud") {
        Some(Value::String(s)) => s == expected_audience,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected_audience)),
        _ => false,
    };
    if !aud_ok {
        return Err("invalid_audience");
    }
    let scope = claims
        .get("scp")
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or("invalid_scope")?;
    if scope != MANAGED_SESSION_SCOPE_HOOK && scope != MANAGED_SESSION_SCOPE_COORDINATION {
        return Err("invalid_scope");
    }
    let exp = claims.get("exp").and_then(Value::as_i64);
    if verify_exp {
        let Some(exp_ts) = exp else {
            return Err("missing_exp");
        };
        if exp_ts <= now_epoch {
            return Err("token_expired");
        }
    }
    let owner_id = match claims.get("sub") {
        Some(Value::String(s)) => s.parse::<i64>().map_err(|_| "invalid_subject_id")?,
        Some(Value::Number(n)) => n.as_i64().ok_or("invalid_subject_id")?,
        _ => return Err("invalid_subject_id"),
    };
    let sid = claims
        .get("sid")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or("invalid_session_id")?
        .hyphenated()
        .to_string();
    let project = claims
        .get("prj")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let device_id = claims
        .get("did")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    Ok(ManagedSessionToken {
        owner_id,
        session_id: sid,
        scope: scope.to_string(),
        project,
        device_id,
        expires_at: exp,
    })
}

pub fn issue_managed_session_token(
    owner_id: i64,
    session_id: &str,
    project: Option<&str>,
    device_id: Option<&str>,
    scope: &str,
    audience: &str,
    jwt_secret: &str,
) -> Option<String> {
    issue_managed_session_token_with_lifetime(
        jwt_secret,
        audience,
        owner_id,
        session_id,
        project,
        device_id,
        scope,
        MANAGED_SESSION_TOKEN_LIFETIME_SECS,
        Utc::now().timestamp(),
    )
    .ok()
}

pub fn validate_managed_session_token(
    raw_token: &str,
    expected_audience: &str,
    jwt_secret: &str,
    now_epoch: i64,
) -> Option<ManagedSessionToken> {
    validate_managed_session_token_checked(
        raw_token,
        jwt_secret,
        expected_audience,
        now_epoch,
        true,
    )
    .ok()
    .filter(|tok| tok.owner_id > 0)
}

/// Authenticate a permission-gate hook request (requires `zst_` with `scp == "hook"`
/// bound to `session_id`, or `auth_disabled` dev mode).
pub(super) fn verify_permission_gate_caller(
    headers: &HeaderMap,
    state: &AppState,
    target_session_id: &str,
) -> Result<i64, Response> {
    let target_canonical = Uuid::parse_str(target_session_id.trim())
        .map(|u| u.hyphenated().to_string())
        .unwrap_or_else(|_| target_session_id.trim().to_string());

    if let Some(raw_token) = extract_agents_token_header(headers) {
        if raw_token.starts_with(MANAGED_SESSION_TOKEN_PREFIX) {
            let secret = state.auth.jwt_secret.as_deref().unwrap_or("");
            let aud = managed_session_audience(state);
            let Some(tok) =
                validate_managed_session_token(raw_token, &aud, secret, Utc::now().timestamp())
            else {
                return Err(json_err(
                    StatusCode::UNAUTHORIZED,
                    "Invalid or expired managed-session token",
                ));
            };
            if tok.scope != MANAGED_SESSION_SCOPE_HOOK {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "Permission-gate endpoints require a session-scoped hook token",
                ));
            }
            if tok.session_id != target_canonical {
                return Err(json_err(
                    StatusCode::FORBIDDEN,
                    "Managed-session hook scope does not match session",
                ));
            }
            return Ok(tok.owner_id);
        }
        if !state.auth.auth_disabled {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "Permission-gate endpoints require a session-scoped hook token",
            ));
        }
        return Ok(state.auth.default_owner_id);
    }

    if state.auth.auth_disabled {
        return Ok(state.auth.default_owner_id);
    }

    Err(json_err(StatusCode::UNAUTHORIZED, "Missing X-Agents-Token"))
}

/// Machine clients send `X-Agents-Token`: a device token (`zdt_*`) normally, or
/// for a managed launch a signed session credential (`zst_*`) with one narrow
/// scope (`hook` or `coordination`) that binds owner, device and session.
/// `X-Longhouse-Session-Id` is context, never authority: when present it must
/// match the session in the credential or the request is refused (403).
/// Directed input requires the coordination scope; a device token alone cannot
/// send, read an inbox or reply.
///
/// Authenticate a directed-input coordination caller (requires `zst_` with
/// `scp == "coordination"`, verified against optional `X-Longhouse-Session-Id` header
/// and matching the actor session's owner and device_id).
pub(super) async fn verify_directed_input_actor(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<(i64, LoadedSession), Response> {
    let header_sid = parse_current_session_header(headers)?;
    let Some(raw_token) = extract_agents_token_header(headers) else {
        return Err(json_err(StatusCode::UNAUTHORIZED, "Missing X-Agents-Token"));
    };
    if !raw_token.starts_with(MANAGED_SESSION_TOKEN_PREFIX) {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "Directed input requires session-scoped coordination authority",
        ));
    }
    let secret = state.auth.jwt_secret.as_deref().unwrap_or("");
    let aud = managed_session_audience(state);
    let Some(tok) = validate_managed_session_token(raw_token, &aud, secret, Utc::now().timestamp())
    else {
        return Err(json_err(
            StatusCode::UNAUTHORIZED,
            "Invalid or expired managed-session token",
        ));
    };
    if tok.scope != MANAGED_SESSION_SCOPE_COORDINATION {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "Directed input requires session-scoped coordination authority",
        ));
    }
    let tok_uuid = Uuid::parse_str(&tok.session_id).map_err(|_| {
        json_err(
            StatusCode::FORBIDDEN,
            "Authenticated session context is invalid",
        )
    })?;
    if let Some(h_sid) = header_sid {
        if h_sid != tok_uuid {
            return Err(json_err(
                StatusCode::FORBIDDEN,
                "Authenticated session context does not match request header",
            ));
        }
    }
    let actor_session = load_owned_session(state, &tok.session_id, tok.owner_id).await?;
    let tok_device = tok.device_id.as_deref().unwrap_or("").trim();
    let sess_device = actor_session.device_id.as_deref().unwrap_or("").trim();
    if tok_device.is_empty() || sess_device.is_empty() || tok_device != sess_device {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            "Authenticated session does not belong to token device",
        ));
    }
    Ok((tok.owner_id, actor_session))
}
