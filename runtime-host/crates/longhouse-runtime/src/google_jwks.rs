//! Google Identity Services RS256 ID-token verification for self-hosted Google
//! sign-in, plus two startup helpers (tenant id grammar, data directory).
//!
//! Uses `ring::signature::RsaPublicKeyComponents` (`RSA_PKCS1_2048_8192_SHA256`).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::Utc;
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::env_config::env_nonempty;

pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const GOOGLE_JWKS_TTL_SECONDS: f64 = 3600.0;
pub const GOOGLE_ISSUERS: &[&str] = &["accounts.google.com", "https://accounts.google.com"];
const UNKNOWN_KID_BACKOFF_SECONDS: f64 = 5.0;

// ---------------------------------------------------------------------------
// Helpers: time, instance id, data dir, RSA JWK verification
// ---------------------------------------------------------------------------

pub fn now_epoch_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs_f64()
}

pub fn now_epoch_i64() -> i64 {
    Utc::now().timestamp()
}

/// Canonical hosted instance identifier (DNS-safe lowercase ASCII, 3..=63 chars),
/// matching `zerg.config.normalize_instance_id`.
pub fn normalize_instance_id(value: Option<&str>) -> Option<String> {
    let raw = value?.trim().to_ascii_lowercase();
    let bytes = raw.as_bytes();
    if !(3..=63).contains(&bytes.len()) {
        return None;
    }
    let first = bytes[0];
    let last = bytes[bytes.len() - 1];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return None;
    }
    if !(last.is_ascii_lowercase() || last.is_ascii_digit()) {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return None;
    }
    Some(raw)
}

/// Resolve persistent tenant data directory once at startup, mirroring `Settings.data_dir`.
pub fn resolve_data_dir() -> PathBuf {
    for key in ["LONGHOUSE_DATA_DIR", "DATA_DIR"] {
        if let Some(trimmed) = env_nonempty(key) {
            let p = PathBuf::from(trimmed);
            let _ = fs::create_dir_all(&p);
            return p;
        }
    }
    let docker_data = PathBuf::from("/data");
    if docker_data.exists() {
        return docker_data;
    }
    let fallback = PathBuf::from("data");
    let _ = fs::create_dir_all(&fallback);
    fallback
}

/// Parsed RSA JWK (`kty == "RSA"`, base64url `n` & `e`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RsaJwk {
    pub kid: String,
    pub kty: String,
    pub n: String,
    pub e: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#use: Option<String>,
}

impl RsaJwk {
    /// Decode and validate RSA public key components (`n`, `e`) for PKCS#1 v1.5 SHA-256.
    pub fn decode_components(&self) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
        if self.kty != "RSA" || self.kid.is_empty() {
            return Err("not_an_rsa_jwk");
        }
        let n_raw = decode_b64url_flexible(&self.n).map_err(|_| "invalid_jwk_n")?;
        let e_raw = decode_b64url_flexible(&self.e).map_err(|_| "invalid_jwk_e")?;
        let n_trimmed = strip_leading_zeros(&n_raw);
        let e_trimmed = strip_leading_zeros(&e_raw);
        // `RSA_PKCS1_2048_8192_SHA256` accepts 2048..=8192-bit moduli (256..=1024 bytes).
        if n_trimmed.len() < 256 || n_trimmed.len() > 1024 || e_trimmed.is_empty() {
            return Err("invalid_rsa_key_size");
        }
        Ok((n_trimmed.to_vec(), e_trimmed.to_vec()))
    }
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_non_zero = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first_non_zero..]
}

fn decode_b64url_flexible(input: &str) -> Result<Vec<u8>, base64::DecodeError> {
    let trimmed = input.trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed)
}

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: Option<String>,
    kid: Option<String>,
}

fn parse_jwks_payload(payload: &Value) -> Result<HashMap<String, RsaJwk>, &'static str> {
    let keys = payload
        .get("keys")
        .and_then(Value::as_array)
        .ok_or("jwks_missing_keys")?;
    let mut by_kid = HashMap::new();
    for raw in keys {
        let Ok(jwk) = serde_json::from_value::<RsaJwk>(raw.clone()) else {
            continue;
        };
        if jwk.kty != "RSA" || jwk.kid.is_empty() {
            continue;
        }
        if jwk.decode_components().is_err() {
            tracing::warn!(kid = %jwk.kid, "ignoring malformed RSA JWKS key");
            continue;
        }
        by_kid.insert(jwk.kid.clone(), jwk);
    }
    if by_kid.is_empty() {
        return Err("jwks_no_usable_keys");
    }
    Ok(by_kid)
}

fn split_jwt(token: &str) -> Result<(&str, &str, &str), &'static str> {
    let mut parts = token.split('.');
    let h = parts.next().ok_or("malformed_jwt")?;
    let p = parts.next().ok_or("malformed_jwt")?;
    let s = parts.next().ok_or("malformed_jwt")?;
    if parts.next().is_some() || h.is_empty() || p.is_empty() || s.is_empty() {
        return Err("malformed_jwt");
    }
    Ok((h, p, s))
}

fn parse_unverified_header(token: &str) -> Result<JwtHeader, &'static str> {
    let (header_b64, _, _) = split_jwt(token)?;
    let bytes = decode_b64url_flexible(header_b64).map_err(|_| "invalid_header_b64")?;
    serde_json::from_slice::<JwtHeader>(&bytes).map_err(|_| "invalid_header_json")
}

/// Verify an RS256 JWT signature against `jwk` and return the decoded JSON payload object.
pub fn verify_rs256_jwt_payload(token: &str, jwk: &RsaJwk) -> Result<Value, &'static str> {
    let (header_b64, payload_b64, sig_b64) = split_jwt(token)?;
    let header_bytes = decode_b64url_flexible(header_b64).map_err(|_| "invalid_header_b64")?;
    let header: JwtHeader =
        serde_json::from_slice(&header_bytes).map_err(|_| "invalid_header_json")?;
    if header.alg.as_deref() != Some("RS256") {
        return Err("unsupported_alg");
    }
    let sig_bytes = decode_b64url_flexible(sig_b64).map_err(|_| "invalid_sig_b64")?;
    let (n_bytes, e_bytes) = jwk.decode_components()?;
    let components = RsaPublicKeyComponents {
        n: n_bytes.as_slice(),
        e: e_bytes.as_slice(),
    };
    let signing_input = format!("{header_b64}.{payload_b64}");
    components
        .verify(
            &RSA_PKCS1_2048_8192_SHA256,
            signing_input.as_bytes(),
            &sig_bytes,
        )
        .map_err(|_| "invalid_signature")?;

    let payload_bytes = decode_b64url_flexible(payload_b64).map_err(|_| "invalid_payload_b64")?;
    let payload: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| "invalid_payload_json")?;
    if !payload.is_object() {
        return Err("invalid_payload_json");
    }
    Ok(payload)
}

fn json_numeric_f64(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    v.as_f64()
}

// ---------------------------------------------------------------------------
// Google Identity Services RS256 ID-Token Verifier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoogleIdClaims {
    pub sub: String,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub exp: i64,
    pub iat: i64,
}

#[derive(Debug, Clone)]
pub enum GoogleTokenError {
    KeysUnavailable(String),
    Invalid(String),
}

impl std::fmt::Display for GoogleTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeysUnavailable(m) => write!(f, "Google signing keys unavailable: {m}"),
            Self::Invalid(m) => write!(f, "Invalid Google token: {m}"),
        }
    }
}

impl std::error::Error for GoogleTokenError {}

#[derive(Default)]
struct GoogleCacheState {
    expires_at: f64,
    keys: HashMap<String, RsaJwk>,
    unknown_kid_retry_after: f64,
}

pub struct GoogleJwksVerifier {
    jwks_url: String,
    cache: Mutex<GoogleCacheState>,
}

impl Default for GoogleJwksVerifier {
    fn default() -> Self {
        Self::new(GOOGLE_JWKS_URL.to_string())
    }
}

impl GoogleJwksVerifier {
    pub fn new(jwks_url: String) -> Self {
        Self {
            jwks_url,
            cache: Mutex::new(GoogleCacheState::default()),
        }
    }

    #[allow(dead_code)]
    pub fn seed_keys(&self, keys: HashMap<String, RsaJwk>, ttl_seconds: f64) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys = keys;
        guard.expires_at = now_epoch_f64() + ttl_seconds;
    }

    async fn fetch_keys(
        &self,
        http: &reqwest::Client,
        force: bool,
    ) -> Result<HashMap<String, RsaJwk>, GoogleTokenError> {
        let now = now_epoch_f64();
        if !force {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.expires_at > now && !guard.keys.is_empty() {
                return Ok(guard.keys.clone());
            }
        }
        let resp = http
            .get(&self.jwks_url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| GoogleTokenError::KeysUnavailable(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(GoogleTokenError::KeysUnavailable(format!(
                "HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| GoogleTokenError::KeysUnavailable(e.to_string()))?;
        let keys = parse_jwks_payload(&body)
            .map_err(|e| GoogleTokenError::KeysUnavailable(e.to_string()))?;
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.keys = keys.clone();
            guard.expires_at = now_epoch_f64() + GOOGLE_JWKS_TTL_SECONDS;
        }
        Ok(keys)
    }

    /// Verify a Google Identity Services RS256 ID token.
    pub async fn verify_id_token(
        &self,
        id_token: &str,
        expected_client_id: &str,
        http: &reqwest::Client,
    ) -> Result<GoogleIdClaims, GoogleTokenError> {
        let header = parse_unverified_header(id_token)
            .map_err(|e| GoogleTokenError::Invalid(format!("malformed header ({e})")))?;
        if header.alg.as_deref() != Some("RS256") {
            return Err(GoogleTokenError::Invalid(
                "unsupported algorithm".to_string(),
            ));
        }
        let kid = header.kid.unwrap_or_default();
        if kid.is_empty() {
            return Err(GoogleTokenError::Invalid("missing kid".to_string()));
        }

        let keys = self.fetch_keys(http, false).await?;
        let mut jwk = keys.get(&kid).cloned();
        if jwk.is_none() {
            let now = now_epoch_f64();
            let backoff_active = {
                let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                guard.unknown_kid_retry_after > now
            };
            if !backoff_active {
                let refreshed = self.fetch_keys(http, true).await?;
                jwk = refreshed.get(&kid).cloned();
                let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if jwk.is_none() {
                    guard.unknown_kid_retry_after = now + UNKNOWN_KID_BACKOFF_SECONDS;
                } else {
                    guard.unknown_kid_retry_after = 0.0;
                }
            }
        }
        let Some(jwk) = jwk else {
            return Err(GoogleTokenError::Invalid(
                "unknown signing key id".to_string(),
            ));
        };

        verify_google_id_token_with_jwk(id_token, &jwk, expected_client_id, now_epoch_f64())
    }
}

/// Pure cryptographic + claim validation of a Google ID token given a JWK and current time.
pub fn verify_google_id_token_with_jwk(
    id_token: &str,
    jwk: &RsaJwk,
    expected_client_id: &str,
    now_epoch: f64,
) -> Result<GoogleIdClaims, GoogleTokenError> {
    let payload = verify_rs256_jwt_payload(id_token, jwk)
        .map_err(|e| GoogleTokenError::Invalid(format!("signature verification failed ({e})")))?;

    for required in ["exp", "iat", "iss", "aud", "sub"] {
        if payload.get(required).is_none() {
            return Err(GoogleTokenError::Invalid(format!(
                "missing required claim {required}"
            )));
        }
    }

    let iss = payload
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !GOOGLE_ISSUERS.contains(&iss) {
        return Err(GoogleTokenError::Invalid("invalid issuer".to_string()));
    }

    // Audience may be a string or an array containing the client ID (RFC 7519).
    let aud_matches = match payload.get("aud") {
        Some(Value::String(s)) => s == expected_client_id,
        Some(Value::Array(arr)) => arr.iter().any(|v| v.as_str() == Some(expected_client_id)),
        _ => false,
    };
    if !aud_matches {
        return Err(GoogleTokenError::Invalid("invalid audience".to_string()));
    }

    let exp = payload
        .get("exp")
        .and_then(json_numeric_f64)
        .ok_or_else(|| GoogleTokenError::Invalid("invalid exp".to_string()))?;
    if exp <= now_epoch {
        return Err(GoogleTokenError::Invalid("token expired".to_string()));
    }

    let iat = payload
        .get("iat")
        .and_then(json_numeric_f64)
        .ok_or_else(|| GoogleTokenError::Invalid("invalid iat".to_string()))?;

    if let Some(nbf_val) = payload.get("nbf") {
        let Some(nbf) = json_numeric_f64(nbf_val) else {
            return Err(GoogleTokenError::Invalid("invalid nbf".to_string()));
        };
        if nbf > now_epoch {
            return Err(GoogleTokenError::Invalid("token not yet valid".to_string()));
        }
    }

    let sub = payload
        .get("sub")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GoogleTokenError::Invalid("invalid sub".to_string()))?
        .to_string();

    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);
    let email_verified = payload.get("email_verified").and_then(Value::as_bool);
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let picture = payload
        .get("picture")
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(GoogleIdClaims {
        sub,
        email,
        email_verified,
        name,
        picture,
        exp: exp as i64,
        iat: iat as i64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use ring::rand::SystemRandom;
    use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};
    use serde_json::json;

    // Deterministic 2048-bit RSA test keypair (PKCS#8 DER + matching JWK n/e).
    const TEST_RSA_PKCS8_B64: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQCkhGwBlvAHYCECnu2zk1xg9wobhi1jcrUNJHAsRJwsVQ7clXa5e9ML9MFAFrYYlQ5H5KjOKJnwZ4idqvFvhQl1H39rCprwEsSoWt9nNlkEZhfVau/o2zt9llvvQtdyXbSm1yOlTFphxF/t7S/sIzBnG2ElNX1anAnzWBB19WjajuWmZzPd7L0xCGqlyaSXfRCu2OtHpxaVQcILrRAkvs+LQdn+Q8ZN+9LAInMouxH+6Zo93O0sDC+16tcdUMTyV8mZen71ZF6GG2GFdJKI2lLWmV0aBsCmNAU2z9bjuUlVBvzGRj2MgLs7ObdMeUIPlQRE+PZfadEWe93WdLnaEo+ZAgMBAAECggEAAZTcTO+cgxWje5j3hABopO37BOS3TvttTiEJiwNl1O9EY050g7fzAWxq5yjQu0/DgWFrVgAB6tOz9oAMLhxDSQLygJ7rel9T0KJ+/0kAdhBdLkoG4GArJDvrylMEKy9Ha0sqJo6jV8lBetIK4eQ8tOEIgAkRmWtilRpFnjyrs14kWBSgF1kyUIN3ecn75LJvj7lfBpjHQnurB/+Yoi60cct4M46qAe2IlgDT1t1W4YO1pmFxkYTMe719/MVuRqKarzs44u/rSCGDb5sZfZs1JBLAGhCG5jklji2zM3JcsVhOU9Nlg/KqxmLgvHiphSsSMj0njj9cTrrXnPuZtMXi+QKBgQDV0bzmrIqZuAVR9/hCtcv28xR3JWEyGk8T6oPvLb9pCo8wpOZoH3b8c2+xaS26mqv9CwkIMDNZLROzOfbEsZZwV4Hchs02YE4ptixwDZe/l4PNaPuUzSdZ8MI09lokVoItRCreL6NCItPXi21NhsVNDRmIbi9e70fGA9yR8fykLwKBgQDE+Ne+KyvTIiRr4Gy8oIrMdk8e0EUjW7A8fL2YhX0dKCYQ9Q0WbHhwFnxeuWJfK+yvCo+mA9Ml9cB+zaUoDGKKFh+YnWZOUv1X3OFKBFKGiRV9eyZpTt8/dX4JfJWJ40s9+0+nJYcIg9CxsdmSRE3xM0KpgyRHCxrCj3W+GqNutwKBgEU1f1x3CuHYw7gVeIE3UQ7c/YnXSo+qHmCG7y+S8jrw1Qpcxct8K8ppHwUg01FsUTE1yjWhTG2X/qFrqKlgBh7U5E7aP0BTidlMgzO94pl8VIg/a/dtNEiTenkkKGdMrRQz1WBXsRNuLH2/PqDyd5iKHfKgH6st7mB0zYdb+Xe3AoGARl1vFOxvN3mW8UK3FZt0eh45nZRhXoQ+rR0Szg3B6EyTbLNd/Yi6bbBatawcTEtwvgdT0cbEA2eLYMEuIuRpv1Kv7uErzwcuodiyUrLAmHcYSj9YNX6Lmivq3pC3Cw87reS9S8TIPG56e0BBrVLhVS0uv0euCgMZiC+frE3v3HkCgYEAlDvtUHvyxHeCMYlzPh3fyAj5MD8MsYCYoY88N6Hi3x7R3CeVUm9sc2UjW0Re3EUQ4w7VYkGVlkIoxHMUffUk4EZPz+j1xJKWzze7iUcQuykI5qOu4FyoWU0KX7rrtr1qfQMMwFC0uP3UVLNTKAI80xQISzQQ/qmPpUEc0qV97T8=";
    const TEST_JWK_N: &str = "pIRsAZbwB2AhAp7ts5NcYPcKG4YtY3K1DSRwLEScLFUO3JV2uXvTC_TBQBa2GJUOR-SoziiZ8GeInarxb4UJdR9_awqa8BLEqFrfZzZZBGYX1Wrv6Ns7fZZb70LXcl20ptcjpUxaYcRf7e0v7CMwZxthJTV9WpwJ81gQdfVo2o7lpmcz3ey9MQhqpcmkl30QrtjrR6cWlUHCC60QJL7Pi0HZ_kPGTfvSwCJzKLsR_umaPdztLAwvterXHVDE8lfJmXp-9WRehhthhXSSiNpS1pldGgbApjQFNs_W47lJVQb8xkY9jIC7Ozm3THlCD5UERPj2X2nRFnvd1nS52hKPmQ";
    const TEST_JWK_E: &str = "AQAB";

    fn test_jwk(kid: &str) -> RsaJwk {
        RsaJwk {
            kid: kid.to_string(),
            kty: "RSA".to_string(),
            n: TEST_JWK_N.to_string(),
            e: TEST_JWK_E.to_string(),
            alg: Some("RS256".to_string()),
            r#use: Some("sig".to_string()),
        }
    }

    fn sign_rs256_jwt(kid: &str, payload: &Value) -> String {
        let pkcs8 = STANDARD
            .decode(TEST_RSA_PKCS8_B64)
            .expect("valid pkcs8 b64");
        let kp = RsaKeyPair::from_pkcs8(&pkcs8).expect("valid rsa pkcs8");
        let header = json!({"alg": "RS256", "typ": "JWT", "kid": kid});
        let h_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header).unwrap());
        let p_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap());
        let signing_input = format!("{h_b64}.{p_b64}");
        let rng = SystemRandom::new();
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(&RSA_PKCS1_SHA256, &rng, signing_input.as_bytes(), &mut sig)
            .expect("rs256 sign");
        let s_b64 = URL_SAFE_NO_PAD.encode(&sig);
        format!("{signing_input}.{s_b64}")
    }

    #[test]
    fn google_id_token_rs256_verifies_and_checks_iss_aud_exp() {
        let now = 1_750_000_000.0;
        let client_id = "123456.apps.googleusercontent.com";
        let jwk = test_jwk("google-key-1");

        let payload = json!({
            "iss": "https://accounts.google.com",
            "aud": client_id,
            "sub": "10987654321",
            "email": "user@gmail.com",
            "email_verified": true,
            "name": "Test User",
            "iat": now as i64 - 30,
            "exp": now as i64 + 3600,
        });
        let tok = sign_rs256_jwt("google-key-1", &payload);
        let claims = verify_google_id_token_with_jwk(&tok, &jwk, client_id, now)
            .expect("valid Google token");
        assert_eq!(claims.sub, "10987654321");
        assert_eq!(claims.email.as_deref(), Some("user@gmail.com"));
        assert_eq!(claims.email_verified, Some(true));

        // Wrong audience fails.
        assert!(matches!(
            verify_google_id_token_with_jwk(&tok, &jwk, "other-client", now),
            Err(GoogleTokenError::Invalid(_))
        ));
        // Expired fails.
        assert!(matches!(
            verify_google_id_token_with_jwk(&tok, &jwk, client_id, now + 4000.0),
            Err(GoogleTokenError::Invalid(_))
        ));
    }

    #[test]
    fn normalize_instance_id_matches_python_grammar() {
        assert_eq!(
            normalize_instance_id(Some("David010")),
            Some("david010".to_string())
        );
        assert_eq!(normalize_instance_id(Some("a-b")), Some("a-b".to_string()));
        assert_eq!(normalize_instance_id(Some("ab")), None); // < 3 chars
        assert_eq!(normalize_instance_id(Some("-abc")), None);
        assert_eq!(normalize_instance_id(Some("abc-")), None);
        assert_eq!(normalize_instance_id(Some("a_b_c")), None);
    }
}
