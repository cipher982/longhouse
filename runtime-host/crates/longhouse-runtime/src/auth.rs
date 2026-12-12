//! Fail-closed HS256 browser-session JWT authentication for `longhouse-runtime`.
//!
//! Mirrors `server/zerg/auth/session_tokens.py` and `server/zerg/auth/strategy.py`:
//! - Browser session cookies: `__Host-lh_session` or `longhouse_session`
//! - Bearer header: `Authorization: Bearer <jwt>`
//! - Required claims: `alg == "HS256"`, `typ == "session"`, `exp > now`, numeric `sub` -> `owner_id`
//! - Requests carrying `X-Agents-Token` defer to Python upstream (engine / CLI device auth)

use axum::http::HeaderMap;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use ring::hmac;
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct AuthConfig {
    pub auth_disabled: bool,
    pub jwt_secret: Option<String>,
    pub default_owner_id: i64,
    /// True on hosted tenants (`CONTROL_PLANE_URL` configured) where browser
    /// session cookies are RS256 Control-Plane JWKS tokens verified by Python's
    /// `HostedAuthStrategy`.
    pub control_plane_auth: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Authenticated { owner_id: i64 },
    DeviceToken(String),
    DelegateToUpstream,
    Unauthorized(&'static str),
}

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: String,
}

#[derive(Debug, Deserialize)]
struct JwtClaims {
    sub: String,
    typ: Option<String>,
    exp: i64,
}

pub fn authenticate_headers(headers: &HeaderMap, cfg: &AuthConfig) -> AuthOutcome {
    if cfg.auth_disabled {
        return AuthOutcome::Authenticated {
            owner_id: cfg.default_owner_id,
        };
    }

    // Machine Agent / CLI device tokens are verified against catalogd's hashed token table
    // in Python until device-token auth moves into Rust.
    if headers.contains_key("x-agents-token") {
        return AuthOutcome::DelegateToUpstream;
    }

    let Some(token) = extract_bearer_or_session_cookie(headers) else {
        return AuthOutcome::Unauthorized("missing_session_token");
    };

    // iOS and CLI authenticate browser/timeline routes with `Authorization: Bearer zdt_...`.
    if token.starts_with("zdt_") {
        return AuthOutcome::DeviceToken(token);
    }

    // Hosted tenants verify RS256 Control-Plane JWKS session cookies (plus CP
    // outage continuation grants) in Python's HostedAuthStrategy until JWKS
    // verification lives in Rust. Defer browser JWTs to upstream so hosted
    // browsers never fail with `unsupported_alg`.
    if cfg.control_plane_auth {
        return AuthOutcome::DelegateToUpstream;
    }

    let Some(secret) = cfg.jwt_secret.as_deref().filter(|s| !s.is_empty()) else {
        return AuthOutcome::Unauthorized("jwt_secret_unconfigured");
    };

    match verify_session_jwt(&token, secret, Utc::now().timestamp()) {
        Ok(owner_id) => AuthOutcome::Authenticated { owner_id },
        Err(reason) => AuthOutcome::Unauthorized(reason),
    }
}

fn extract_bearer_or_session_cookie(headers: &HeaderMap) -> Option<String> {
    // An Authorization header is terminal: malformed or empty bearer
    // credentials must not fall through to a cookie from another auth context.
    if let Some(auth_hdr) = headers.get("authorization") {
        let auth = auth_hdr.to_str().ok()?.trim();
        let rest = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))?;
        let tok = rest.trim();
        return if tok.is_empty() {
            None
        } else {
            Some(tok.to_string())
        };
    }

    for cookie_hdr in headers.get_all("cookie") {
        let Ok(raw) = cookie_hdr.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let name = k.trim();
            if name == "__Host-lh_session" || name == "longhouse_session" {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

pub fn verify_session_jwt(token: &str, secret: &str, now_epoch: i64) -> Result<i64, &'static str> {
    let mut parts = token.split('.');
    let header_b64 = parts.next().ok_or("malformed_jwt")?;
    let payload_b64 = parts.next().ok_or("malformed_jwt")?;
    let sig_b64 = parts.next().ok_or("malformed_jwt")?;
    if parts.next().is_some() {
        return Err("malformed_jwt");
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|_| "invalid_header_b64")?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| "invalid_header_json")?;
    if header.alg != "HS256" {
        return Err("unsupported_alg");
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "invalid_sig_b64")?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    hmac::verify(&key, signing_input.as_bytes(), &sig_bytes).map_err(|_| "invalid_signature")?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| "invalid_payload_b64")?;
    let claims: JwtClaims =
        serde_json::from_slice(&payload_bytes).map_err(|_| "invalid_payload_json")?;
    if claims.typ.as_deref() != Some("session") {
        return Err("invalid_token_type");
    }
    if claims.exp <= now_epoch {
        return Err("token_expired");
    }
    let owner_id = claims
        .sub
        .parse::<i64>()
        .map_err(|_| "invalid_subject_id")?;
    if owner_id <= 0 {
        return Err("invalid_subject_id");
    }
    Ok(owner_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn sign_test_jwt(secret: &str, payload: &serde_json::Value) -> String {
        let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let signing_input = format!("{header_b64}.{payload_b64}");
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let tag = hmac::sign(&key, signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
        format!("{signing_input}.{sig_b64}")
    }

    #[test]
    fn verifies_valid_session_cookie_and_rejects_expired_or_non_session_tokens() {
        let secret = "test-jwt-secret-123";
        let now = Utc::now().timestamp();
        let valid_tok = sign_test_jwt(
            secret,
            &serde_json::json!({"sub": "42", "typ": "session", "exp": now + 300}),
        );
        let cfg = AuthConfig {
            auth_disabled: false,
            jwt_secret: Some(secret.to_string()),
            default_owner_id: 1,
            control_plane_auth: false,
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            "cookie",
            HeaderValue::from_str(&format!("foo=bar; __Host-lh_session={valid_tok}")).unwrap(),
        );
        assert_eq!(
            authenticate_headers(&headers, &cfg),
            AuthOutcome::Authenticated { owner_id: 42 }
        );

        let expired_tok = sign_test_jwt(
            secret,
            &serde_json::json!({"sub": "42", "typ": "session", "exp": now - 10}),
        );
        assert_eq!(
            verify_session_jwt(&expired_tok, secret, now),
            Err("token_expired")
        );

        // Managed-session tokens signed with the same secret must NEVER pass browser auth.
        let non_session_tok = sign_test_jwt(
            secret,
            &serde_json::json!({"sub": "42", "typ": "managed_session", "exp": now + 300}),
        );
        assert_eq!(
            verify_session_jwt(&non_session_tok, secret, now),
            Err("invalid_token_type")
        );
    }

    #[test]
    fn delegates_device_token_requests_and_respects_auth_disabled() {
        let cfg = AuthConfig {
            auth_disabled: false,
            jwt_secret: Some("secret".to_string()),
            default_owner_id: 1,
            control_plane_auth: false,
        };
        let mut headers = HeaderMap::new();
        headers.insert("x-agents-token", HeaderValue::from_static("zdt_abc"));
        assert_eq!(
            authenticate_headers(&headers, &cfg),
            AuthOutcome::DelegateToUpstream
        );

        let mut bearer_zdt = HeaderMap::new();
        bearer_zdt.insert(
            "authorization",
            HeaderValue::from_static("Bearer zdt_ios_123"),
        );
        assert_eq!(
            authenticate_headers(&bearer_zdt, &cfg),
            AuthOutcome::DeviceToken("zdt_ios_123".to_string())
        );

        // Malformed Authorization header must not fall through to a valid session cookie.
        let now = Utc::now().timestamp();
        let valid_tok = sign_test_jwt(
            "secret",
            &serde_json::json!({"sub": "42", "typ": "session", "exp": now + 300}),
        );
        let mut bad_auth_with_cookie = HeaderMap::new();
        bad_auth_with_cookie.insert(
            "authorization",
            HeaderValue::from_static("Basic dXNlcjpwYXNz"),
        );
        bad_auth_with_cookie.insert(
            "cookie",
            HeaderValue::from_str(&format!("__Host-lh_session={valid_tok}")).unwrap(),
        );
        assert_eq!(
            authenticate_headers(&bad_auth_with_cookie, &cfg),
            AuthOutcome::Unauthorized("missing_session_token")
        );

        let dev_cfg = AuthConfig {
            auth_disabled: true,
            jwt_secret: None,
            default_owner_id: 9,
            control_plane_auth: false,
        };
        assert_eq!(
            authenticate_headers(&HeaderMap::new(), &dev_cfg),
            AuthOutcome::Authenticated { owner_id: 9 }
        );
    }

    #[test]
    fn hosted_control_plane_mode_delegates_rs256_browser_cookies_and_keeps_self_hosted_strict() {
        let rs256_header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT","kid":"cp-1"}"#);
        let rs256_payload = URL_SAFE_NO_PAD.encode(br#"{"sub":"cp-user-1","exp":9999999999}"#);
        let rs256_sig = URL_SAFE_NO_PAD.encode(b"fake-rsa-signature");
        let rs256_tok = format!("{rs256_header}.{rs256_payload}.{rs256_sig}");

        let mut cookie_headers = HeaderMap::new();
        cookie_headers.insert(
            "cookie",
            HeaderValue::from_str(&format!("__Host-lh_session={rs256_tok}")).unwrap(),
        );

        let hosted_cfg = AuthConfig {
            auth_disabled: false,
            jwt_secret: Some("tenant-secret".to_string()),
            default_owner_id: 1,
            control_plane_auth: true,
        };
        assert_eq!(
            authenticate_headers(&cookie_headers, &hosted_cfg),
            AuthOutcome::DelegateToUpstream
        );
        // Missing cookie still fails closed with 401 in hosted mode.
        assert_eq!(
            authenticate_headers(&HeaderMap::new(), &hosted_cfg),
            AuthOutcome::Unauthorized("missing_session_token")
        );
        // Device tokens still resolve directly in hosted mode.
        let mut zdt_headers = HeaderMap::new();
        zdt_headers.insert("authorization", HeaderValue::from_static("Bearer zdt_hosted_1"));
        assert_eq!(
            authenticate_headers(&zdt_headers, &hosted_cfg),
            AuthOutcome::DeviceToken("zdt_hosted_1".to_string())
        );

        // Self-hosted mode must stay strictly HS256 and reject RS256.
        let self_hosted_cfg = AuthConfig {
            auth_disabled: false,
            jwt_secret: Some("tenant-secret".to_string()),
            default_owner_id: 1,
            control_plane_auth: false,
        };
        assert_eq!(
            authenticate_headers(&cookie_headers, &self_hosted_cfg),
            AuthOutcome::Unauthorized("unsupported_alg")
        );
    }
}
