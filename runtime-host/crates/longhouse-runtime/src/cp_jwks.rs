//! Hosted Control-Plane RS256 JWKS verification, CP outage continuation store,
//! and Google Identity Services RS256 ID-token verification.
//!
//! Mirrors:
//! - `server/zerg/auth/cp_jwks.py`
//! - `server/zerg/auth/cp_continuation.py`
//! - `server/zerg/routers/auth_browser.py` (`_verify_google_id_token`)
//!
//! Zero extra crypto crates: uses `ring::signature::RsaPublicKeyComponents`
//! (`RSA_PKCS1_2048_8192_SHA256`) for RS256 and `ring::aead::AES_256_GCM` for
//! sealed CP outage continuation records (byte-for-byte compatible with Python's
//! `cryptography.hazmat.primitives.ciphers.aead.AESGCM`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{DateTime, TimeZone, Utc};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

use crate::env_config::env_nonempty;

// ---------------------------------------------------------------------------
// Constants (exact parity with cp_jwks.py & cp_continuation.py)
// ---------------------------------------------------------------------------

pub const JWKS_CACHE_TTL_SECONDS: f64 = 300.0;
pub const JWKS_STALE_IF_ERROR_SECONDS: f64 = 24.0 * 60.0 * 60.0;
pub const JWKS_PERSIST_FILENAME: &str = "cp-jwks.json";
pub const JWKS_CACHE_MAX_ENTRIES: usize = 8;
pub const JWKS_UNKNOWN_KID_BACKOFF_SECONDS: f64 = 5.0;
pub const JWKS_RETRY_BACKOFF_SECONDS: f64 = 5.0;
pub const JWKS_FETCH_WAIT_SECONDS: f64 = 1.0;

pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const GOOGLE_JWKS_TTL_SECONDS: f64 = 3600.0;
pub const GOOGLE_ISSUERS: &[&str] = &["accounts.google.com", "https://accounts.google.com"];

pub const CONTINUATION_SECONDS: f64 = 24.0 * 60.0 * 60.0;
pub const GRANT_SECONDS: f64 = 10.0 * 60.0;
pub const OUTAGE_GRACE_SECONDS: f64 = 3.0 * 60.0;
pub const OUTAGE_GAP_SECONDS: f64 = GRANT_SECONDS + 5.0 * 60.0;
pub const CONTINUATION_STATE_FILENAME: &str = "cp-session-continuation.json";
pub const CONTINUATION_MAX_SESSIONS: usize = 64;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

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

fn json_strict_i64(v: &Value) -> Option<i64> {
    if v.is_boolean() {
        return None;
    }
    v.as_i64()
}

// ---------------------------------------------------------------------------
// Hosted Control-Plane RS256 JWKS Verifier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpTokenClaims {
    pub cp_user_id: i64,
    pub email: String,
    pub email_verified: bool,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub audience: String,
    pub issuer: String,
    pub expires_at: i64,
    pub token_id: String,
    pub device_session_id: String,
    /// Present only on a token minted at sign-in, never on refresh.
    pub auth_time: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum CpTokenError {
    /// Issuer unreachable, JWKS missing keys, or unknown-kid backoff active.
    AuthorityUnavailable(String),
    /// Signature and all non-exp claims are valid, but `exp <= now`.
    /// Carries the verified claims so callers can consult `CpContinuationStore`.
    Expired(CpTokenClaims),
    /// Malformed token, bad signature, wrong iss/aud/typ, or missing required claim.
    Invalid(String),
}

impl std::fmt::Display for CpTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AuthorityUnavailable(m) => write!(f, "CP authority unavailable: {m}"),
            Self::Expired(_) => write!(f, "CP runtime token has expired"),
            Self::Invalid(m) => write!(f, "Invalid CP runtime token: {m}"),
        }
    }
}

impl std::error::Error for CpTokenError {}

#[derive(Debug, Clone)]
struct CachedJwksEntry {
    expires_at: f64,
    keys: HashMap<String, RsaJwk>,
}

#[derive(Default)]
struct JwksCacheState {
    entries: HashMap<String, CachedJwksEntry>,
    lru_order: VecDeque<String>,
    retry_after: HashMap<String, f64>,
    unknown_kid_retry_after: HashMap<String, f64>,
    inflight: HashMap<String, Arc<Notify>>,
}

impl JwksCacheState {
    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru_order.iter().position(|k| k == key) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(key.to_string());
    }

    fn insert_entry(&mut self, key: String, entry: CachedJwksEntry) {
        self.entries.insert(key.clone(), entry);
        self.touch_lru(&key);
        while self.entries.len() > JWKS_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self.lru_order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedJwksFile {
    issuer: String,
    fetched_at: f64,
    keys: HashMap<String, RsaJwk>,
}

/// Clears this request's JWKS in-flight marker and wakes its waiters when the
/// owning request ends, including when it is cancelled. The success and error
/// branches clear it first, so on the normal path this finds nothing to do.
struct InflightGuard<'a> {
    cache: &'a Mutex<JwksCacheState>,
    base: &'a str,
    marker: Arc<Notify>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let notify = {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            match guard.inflight.get(self.base) {
                Some(current) if Arc::ptr_eq(current, &self.marker) => {
                    guard.inflight.remove(self.base)
                }
                _ => None,
            }
        };
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }
}

enum InflightRole {
    Owner(Arc<Notify>),
    Waiter(Arc<Notify>),
}

pub struct CpJwksVerifier {
    data_dir: PathBuf,
    cache: Mutex<JwksCacheState>,
    pub continuation: Arc<CpContinuationStore>,
}

impl Default for CpJwksVerifier {
    fn default() -> Self {
        Self::new(resolve_data_dir())
    }
}

impl CpJwksVerifier {
    pub fn new(data_dir: PathBuf) -> Self {
        let continuation = Arc::new(CpContinuationStore::new(
            data_dir.join(CONTINUATION_STATE_FILENAME),
        ));
        Self {
            data_dir,
            cache: Mutex::new(JwksCacheState::default()),
            continuation,
        }
    }

    pub fn clear_cache(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.entries.clear();
        guard.lru_order.clear();
        guard.retry_after.clear();
        guard.unknown_kid_retry_after.clear();
    }

    /// Seed keys directly into the cache (useful for deterministic tests).
    #[allow(dead_code)]
    pub fn seed_keys(&self, issuer: &str, keys: HashMap<String, RsaJwk>, ttl_seconds: f64) {
        let base = issuer.trim_end_matches('/').to_string();
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert_entry(
            base,
            CachedJwksEntry {
                expires_at: now_epoch_f64() + ttl_seconds,
                keys,
            },
        );
    }

    fn jwks_persist_path(&self) -> PathBuf {
        self.data_dir.join(JWKS_PERSIST_FILENAME)
    }

    fn persist_jwks(&self, base: &str, keys: &HashMap<String, RsaJwk>) {
        let path = self.jwks_persist_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(
            ".{}.{}.{}.tmp",
            JWKS_PERSIST_FILENAME,
            std::process::id(),
            seq
        ));
        let payload = PersistedJwksFile {
            issuer: base.to_string(),
            fetched_at: now_epoch_f64(),
            keys: keys.clone(),
        };
        match serde_json::to_vec(&payload) {
            Ok(bytes) => {
                if let Err(err) = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, &path)) {
                    let _ = fs::remove_file(&tmp);
                    tracing::warn!(error = %err, "could not persist CP JWKS");
                }
            }
            Err(err) => tracing::warn!(error = %err, "could not serialize CP JWKS"),
        }
    }

    fn load_persisted_jwks(&self, base: &str) -> Option<CachedJwksEntry> {
        let raw = fs::read_to_string(self.jwks_persist_path()).ok()?;
        let parsed: PersistedJwksFile = serde_json::from_str(&raw).ok()?;
        if parsed.issuer != base || parsed.keys.is_empty() {
            return None;
        }
        let mut valid_keys = HashMap::new();
        for (kid, jwk) in parsed.keys {
            if jwk.decode_components().is_ok() {
                valid_keys.insert(kid, jwk);
            }
        }
        if valid_keys.is_empty() {
            return None;
        }
        Some(CachedJwksEntry {
            expires_at: parsed.fetched_at + JWKS_CACHE_TTL_SECONDS,
            keys: valid_keys,
        })
    }

    async fn fetch_jwks(
        &self,
        control_plane_url: &str,
        http: &reqwest::Client,
        mut force: bool,
    ) -> Result<HashMap<String, RsaJwk>, CpTokenError> {
        let base = control_plane_url.trim().trim_end_matches('/').to_string();
        if base.is_empty() {
            return Err(CpTokenError::AuthorityUnavailable(
                "CONTROL_PLANE_URL is not configured".to_string(),
            ));
        }
        let mut allow_stale = !force;

        loop {
            let role = {
                let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let now = now_epoch_f64();
                if !force {
                    if let Some(entry) = guard.entries.get(&base) {
                        if entry.expires_at > now {
                            let keys = entry.keys.clone();
                            guard.touch_lru(&base);
                            return Ok(keys);
                        }
                    }
                }
                let retry_after = guard.retry_after.get(&base).copied().unwrap_or(0.0);
                if retry_after > now {
                    if allow_stale {
                        if let Some(entry) = guard.entries.get(&base) {
                            if entry.expires_at + JWKS_STALE_IF_ERROR_SECONDS > now {
                                let keys = entry.keys.clone();
                                guard.touch_lru(&base);
                                return Ok(keys);
                            }
                        }
                    }
                    return Err(CpTokenError::AuthorityUnavailable(
                        "Unable to refresh CP JWKS".to_string(),
                    ));
                }
                if let Some(notify) = guard.inflight.get(&base) {
                    InflightRole::Waiter(Arc::clone(notify))
                } else {
                    let notify = Arc::new(Notify::new());
                    guard.inflight.insert(base.clone(), Arc::clone(&notify));
                    InflightRole::Owner(notify)
                }
            };

            let marker = match role {
                InflightRole::Owner(marker) => marker,
                InflightRole::Waiter(notify) => {
                    let waited = tokio::time::timeout(
                        Duration::from_secs_f64(JWKS_FETCH_WAIT_SECONDS),
                        notify.notified(),
                    )
                    .await;
                    if waited.is_err() {
                        let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        let now = now_epoch_f64();
                        if allow_stale {
                            if let Some(entry) = guard.entries.get(&base) {
                                if entry.expires_at + JWKS_STALE_IF_ERROR_SECONDS > now {
                                    return Ok(entry.keys.clone());
                                }
                            }
                        }
                        return Err(CpTokenError::AuthorityUnavailable(
                            "CP JWKS refresh is still in progress".to_string(),
                        ));
                    }
                    force = false;
                    allow_stale = true;
                    continue;
                }
            };

            // We own the in-flight fetch for `base`. If this future is dropped mid-fetch
            // (axum drops a handler when its client disconnects), the guard clears the
            // marker; otherwise every later request waits on it and fails closed forever.
            let _inflight_guard = InflightGuard {
                cache: &self.cache,
                base: &base,
                marker,
            };
            let url = format!("{base}/api/identity/jwks.json");
            let fetch_result: Result<HashMap<String, RsaJwk>, String> = async {
                let resp = http
                    .get(&url)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                    .map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    return Err(format!("CP JWKS HTTP {}", resp.status().as_u16()));
                }
                let body: Value = resp.json().await.map_err(|e| e.to_string())?;
                parse_jwks_payload(&body).map_err(|e| e.to_string())
            }
            .await;

            match fetch_result {
                Ok(by_kid) => {
                    let notify = {
                        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        guard.insert_entry(
                            base.clone(),
                            CachedJwksEntry {
                                expires_at: now_epoch_f64() + JWKS_CACHE_TTL_SECONDS,
                                keys: by_kid.clone(),
                            },
                        );
                        guard.retry_after.remove(&base);
                        guard.inflight.remove(&base)
                    };
                    if let Some(n) = notify {
                        n.notify_waiters();
                    }
                    self.persist_jwks(&base, &by_kid);
                    return Ok(by_kid);
                }
                Err(err_msg) => {
                    let stale_keys = {
                        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        let now = now_epoch_f64();
                        guard
                            .retry_after
                            .insert(base.clone(), now + JWKS_RETRY_BACKOFF_SECONDS);
                        let notify = guard.inflight.remove(&base);
                        if !guard.entries.contains_key(&base) && allow_stale {
                            if let Some(persisted) = self.load_persisted_jwks(&base) {
                                guard.insert_entry(base.clone(), persisted);
                            }
                        }
                        let stale = if allow_stale {
                            guard.entries.get(&base).and_then(|entry| {
                                if entry.expires_at + JWKS_STALE_IF_ERROR_SECONDS > now {
                                    Some(entry.keys.clone())
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        };
                        if stale.is_some() {
                            guard.touch_lru(&base);
                        }
                        (stale, notify)
                    };
                    if let Some(n) = stale_keys.1 {
                        n.notify_waiters();
                    }
                    if let Some(keys) = stale_keys.0 {
                        tracing::warn!(
                            error = %err_msg,
                            "using stale CP JWKS while control plane is unavailable"
                        );
                        return Ok(keys);
                    }
                    return Err(CpTokenError::AuthorityUnavailable(format!(
                        "Unable to fetch CP JWKS: {err_msg}"
                    )));
                }
            }
        }
    }

    /// Verify a Control-Plane RS256 runtime token against cached/fetched JWKS.
    pub async fn verify_runtime_token(
        &self,
        token: &str,
        control_plane_url: &str,
        audience: &str,
        http: &reqwest::Client,
    ) -> Result<CpTokenClaims, CpTokenError> {
        let header = parse_unverified_header(token)
            .map_err(|e| CpTokenError::Invalid(format!("Invalid CP token header ({e})")))?;
        if header.alg.as_deref() != Some("RS256") {
            return Err(CpTokenError::Invalid(
                "CP token alg must be RS256".to_string(),
            ));
        }
        let kid = header.kid.unwrap_or_default();
        if kid.is_empty() {
            return Err(CpTokenError::Invalid("CP token missing kid".to_string()));
        }

        let base = control_plane_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(CpTokenError::AuthorityUnavailable(
                "CONTROL_PLANE_URL is not configured".to_string(),
            ));
        }

        let keys = self.fetch_jwks(base, http, false).await?;
        let mut jwk = keys.get(&kid).cloned();
        if jwk.is_none() {
            let now = now_epoch_f64();
            let backoff_active = {
                let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .unknown_kid_retry_after
                    .get(base)
                    .copied()
                    .unwrap_or(0.0)
                    > now
            };
            if backoff_active {
                return Err(CpTokenError::AuthorityUnavailable(
                    "CP JWKS key refresh is temporarily rate-limited".to_string(),
                ));
            }

            // Force-refresh BEFORE setting unknown-kid backoff (exact parity with cp_jwks.py).
            let refreshed = self.fetch_jwks(base, http, true).await?;
            jwk = refreshed.get(&kid).cloned();
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if jwk.is_none() {
                guard
                    .unknown_kid_retry_after
                    .insert(base.to_string(), now + JWKS_UNKNOWN_KID_BACKOFF_SECONDS);
            } else {
                guard.unknown_kid_retry_after.remove(base);
            }
        }

        let Some(jwk) = jwk else {
            return Err(CpTokenError::AuthorityUnavailable(
                "CP JWKS does not yet contain the requested signing key".to_string(),
            ));
        };

        verify_cp_runtime_token_with_jwk(token, &jwk, base, audience, now_epoch_f64())
    }
}

/// Pure cryptographic + claim validation of a CP RS256 runtime token given a JWK and current time.
pub fn verify_cp_runtime_token_with_jwk(
    token: &str,
    jwk: &RsaJwk,
    expected_issuer: &str,
    expected_audience: &str,
    now_epoch: f64,
) -> Result<CpTokenClaims, CpTokenError> {
    let payload = verify_rs256_jwt_payload(token, jwk)
        .map_err(|e| CpTokenError::Invalid(format!("Invalid CP runtime token ({e})")))?;

    // Required claims check (matches cp_jwks.py `require` list).
    for required in [
        "iss",
        "aud",
        "sub",
        "email",
        "email_verified",
        "iat",
        "exp",
        "jti",
        "sid",
        "typ",
    ] {
        if payload.get(required).is_none() {
            return Err(CpTokenError::Invalid(format!(
                "CP token missing required claim {required}"
            )));
        }
    }

    let iss = payload
        .get("iss")
        .and_then(Value::as_str)
        .ok_or_else(|| CpTokenError::Invalid("CP token iss must be a string".to_string()))?;
    if iss != expected_issuer {
        return Err(CpTokenError::Invalid(
            "CP token issuer mismatch".to_string(),
        ));
    }

    // Exact string audience match (not array or substring).
    let aud = payload
        .get("aud")
        .and_then(Value::as_str)
        .ok_or_else(|| CpTokenError::Invalid("CP token audience is not exact".to_string()))?;
    if aud != expected_audience {
        return Err(CpTokenError::Invalid(
            "CP token audience is not exact".to_string(),
        ));
    }

    let typ = payload
        .get("typ")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if typ != "access" {
        return Err(CpTokenError::Invalid(
            "CP token type is not access".to_string(),
        ));
    }

    if payload.get("iat").and_then(json_numeric_f64).is_none() {
        return Err(CpTokenError::Invalid("CP token iat is invalid".to_string()));
    }

    // Validate nbf if present (matches PyJWT default verify_nbf=True).
    if let Some(nbf_val) = payload.get("nbf") {
        let Some(nbf) = json_numeric_f64(nbf_val) else {
            return Err(CpTokenError::Invalid("CP token nbf is invalid".to_string()));
        };
        if nbf > now_epoch {
            return Err(CpTokenError::Invalid(
                "CP token is not yet valid (nbf)".to_string(),
            ));
        }
    }

    let exp = payload
        .get("exp")
        .and_then(json_numeric_f64)
        .ok_or_else(|| CpTokenError::Invalid("CP token exp is invalid".to_string()))?;

    let sub = payload
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if sub.is_empty() || !sub.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CpTokenError::Invalid(
            "CP token sub must be a decimal user id".to_string(),
        ));
    }
    let cp_user_id = sub
        .parse::<i64>()
        .map_err(|_| CpTokenError::Invalid("CP token sub must be a decimal user id".to_string()))?;

    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if email.is_empty() || !email.contains('@') {
        return Err(CpTokenError::Invalid(
            "CP token email is invalid".to_string(),
        ));
    }

    let email_verified = payload
        .get("email_verified")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            CpTokenError::Invalid("CP token email_verified must be boolean".to_string())
        })?;

    let token_id = payload
        .get("jti")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CpTokenError::Invalid("CP token jti is invalid".to_string()))?
        .to_string();

    let device_session_id = payload
        .get("sid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CpTokenError::Invalid("CP token sid is invalid".to_string()))?
        .to_string();

    let auth_time = payload.get("auth_time").and_then(json_strict_i64);
    let display_name = payload
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::to_string);
    let avatar_url = payload
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(str::to_string);

    let claims = CpTokenClaims {
        cp_user_id,
        email,
        email_verified,
        display_name,
        avatar_url,
        audience: aud.to_string(),
        issuer: iss.to_string(),
        expires_at: exp as i64,
        token_id,
        device_session_id,
        auth_time,
    };

    // Expiry checked last so expired tokens carry verified claims to outage continuation.
    if exp <= now_epoch {
        return Err(CpTokenError::Expired(claims));
    }

    Ok(claims)
}

// ---------------------------------------------------------------------------
// Persisted CP Outage Continuation Store (exact parity with cp_continuation.py)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ContinuationStateFile {
    #[serde(default)]
    sessions: HashMap<String, ContinuationSessionEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outage: Option<OutageState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OutageState {
    since: f64,
    last_failure_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ContinuationSessionEntry {
    refresh_hash: String,
    runtime_token_sealed: String,
    token_id: String,
    cp_user_id: i64,
    vouched_at: f64,
    #[serde(default)]
    refresh_expires_at: Option<f64>,
    #[serde(default)]
    grant_until: Option<f64>,
}

pub struct CpContinuationStore {
    state_path: PathBuf,
    inproc_lock: Mutex<()>,
}

impl CpContinuationStore {
    pub fn new(state_path: PathBuf) -> Self {
        Self {
            state_path,
            inproc_lock: Mutex::new(()),
        }
    }

    fn hash_token(token: &str) -> String {
        let mut h = Sha256::new();
        h.update(token.as_bytes());
        format!("{:x}", h.finalize())
    }

    fn seal_key(refresh_token: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(b"longhouse-cp-continuation-seal-v1\0");
        h.update(refresh_token.as_bytes());
        let digest = h.finalize();
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        out
    }

    pub fn seal(
        runtime_token: &str,
        refresh_token: &str,
        session_id: &str,
    ) -> Result<String, &'static str> {
        let rng = SystemRandom::new();
        let mut nonce_bytes = [0u8; 12];
        rng.fill(&mut nonce_bytes)
            .map_err(|_| "random_nonce_failed")?;
        Self::seal_with_nonce(runtime_token, refresh_token, session_id, nonce_bytes)
    }

    fn seal_with_nonce(
        runtime_token: &str,
        refresh_token: &str,
        session_id: &str,
        nonce_bytes: [u8; 12],
    ) -> Result<String, &'static str> {
        let key_bytes = Self::seal_key(refresh_token);
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).map_err(|_| "invalid_aes_key")?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let mut in_out = runtime_token.as_bytes().to_vec();
        key.seal_in_place_append_tag(nonce, Aad::from(session_id.as_bytes()), &mut in_out)
            .map_err(|_| "aes_seal_failed")?;
        let mut combined = Vec::with_capacity(12 + in_out.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&in_out);
        Ok(STANDARD.encode(combined))
    }

    pub fn unseal(sealed: &str, refresh_token: &str, session_id: &str) -> Option<String> {
        let raw = STANDARD.decode(sealed).ok()?;
        if raw.len() < 12 + AES_256_GCM.tag_len() {
            return None;
        }
        let mut nonce_bytes = [0u8; 12];
        nonce_bytes.copy_from_slice(&raw[..12]);
        let mut ciphertext = raw[12..].to_vec();
        let key_bytes = Self::seal_key(refresh_token);
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).ok()?;
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let plain = key
            .open_in_place(nonce, Aad::from(session_id.as_bytes()), &mut ciphertext)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }

    fn with_locked_state<T, F>(&self, write: bool, f: F) -> std::io::Result<T>
    where
        F: FnOnce(&mut ContinuationStateFile) -> T,
    {
        let _guard = self.inproc_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock_path = self.state_path.with_extension("lock");
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        let flock_op = if write { libc::LOCK_EX } else { libc::LOCK_SH };
        // SAFETY: `lock_file` holds a valid open file descriptor for the duration of the call.
        let rc = unsafe { libc::flock(lock_file.as_raw_fd(), flock_op) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }

        let mut state: ContinuationStateFile = fs::read_to_string(&self.state_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let result = f(&mut state);

        let write_res = if write {
            self.atomic_write_state(&state)
        } else {
            Ok(())
        };

        // SAFETY: Unlock the descriptor we locked above before returning.
        unsafe {
            libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
        }
        write_res?;
        Ok(result)
    }

    fn atomic_write_state(&self, state: &ContinuationStateFile) -> std::io::Result<()> {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let fname = self
            .state_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(CONTINUATION_STATE_FILENAME);
        let tmp = self
            .state_path
            .with_file_name(format!(".{fname}.{}.{seq}.tmp", std::process::id()));
        let serialized = serde_json::to_vec(state)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(&serialized)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &self.state_path)?;
        Ok(())
    }

    /// Record what the CP just vouched for. Never panics or errors out the caller.
    #[allow(clippy::too_many_arguments)]
    pub fn remember(
        &self,
        refresh_token: &str,
        runtime_token: &str,
        session_id: &str,
        token_id: &str,
        cp_user_id: i64,
        refresh_expires_at: Option<&str>,
        now: Option<f64>,
    ) {
        let now = now.unwrap_or_else(now_epoch_f64);
        let Ok(sealed) = Self::seal(runtime_token, refresh_token, session_id) else {
            tracing::warn!("cp_continuation_seal_failed");
            return;
        };
        let refresh_hash = Self::hash_token(refresh_token);
        let refresh_expires = refresh_expires_at.and_then(parse_iso_epoch);
        let res = self.with_locked_state(true, |state| {
            // The CP just answered, so any outage being counted is over.
            state.outage = None;
            state.sessions.insert(
                session_id.to_string(),
                ContinuationSessionEntry {
                    refresh_hash,
                    runtime_token_sealed: sealed,
                    token_id: token_id.to_string(),
                    cp_user_id,
                    vouched_at: now,
                    refresh_expires_at: refresh_expires,
                    grant_until: None,
                },
            );
            if state.sessions.len() > CONTINUATION_MAX_SESSIONS {
                let mut by_age: Vec<(String, f64)> = state
                    .sessions
                    .iter()
                    .map(|(k, v)| (k.clone(), v.vouched_at))
                    .collect();
                by_age.sort_by(|a, b| a.1.total_cmp(&b.1));
                let drop_count = state.sessions.len() - CONTINUATION_MAX_SESSIONS;
                for (sid, _) in by_age.into_iter().take(drop_count) {
                    state.sessions.remove(&sid);
                }
            }
        });
        if let Err(err) = res {
            tracing::warn!(error = %err, "cp_continuation_remember_failed");
        }
    }

    /// Forget a session (logout or CP 4xx rejection). Never errors out the caller.
    pub fn forget(&self, refresh_token: Option<&str>, session_id: Option<&str>, cp_answered: bool) {
        if refresh_token.is_none() && session_id.is_none() {
            return;
        }
        let digest = refresh_token.map(Self::hash_token);
        let res = self.with_locked_state(true, |state| {
            if cp_answered {
                state.outage = None;
            }
            if let Some(sid) = session_id {
                state.sessions.remove(sid);
            }
            if let Some(ref d) = digest {
                state.sessions.retain(|_, entry| entry.refresh_hash != *d);
            }
        });
        if let Err(err) = res {
            tracing::warn!(error = %err, "cp_continuation_forget_failed");
        }
    }

    /// Grant the session behind `refresh_token` one more access lifetime during a sustained CP outage.
    pub fn continue_session(&self, refresh_token: &str, now: Option<f64>) -> Option<Value> {
        let now = now.unwrap_or_else(now_epoch_f64);
        let digest = Self::hash_token(refresh_token);
        let res = self.with_locked_state(true, |state| {
            let outage_age = note_outage(state, now);
            if outage_age < OUTAGE_GRACE_SECONDS {
                tracing::warn!(
                    outage_age_s = outage_age as i64,
                    "cp_continuation_refused reason=outage_not_sustained"
                );
                return None;
            }
            let matching_sid = state
                .sessions
                .iter()
                .find(|(_, entry)| entry.refresh_hash == digest)
                .map(|(sid, _)| sid.clone())?;
            let entry = state.sessions.get_mut(&matching_sid)?;
            let mut limit = entry.vouched_at + CONTINUATION_SECONDS;
            if let Some(re) = entry.refresh_expires_at {
                if re > 0.0 {
                    limit = limit.min(re);
                }
            }
            let grant_until = (now + GRANT_SECONDS).min(limit);
            if grant_until <= now {
                tracing::warn!(sid = %matching_sid, "cp_continuation_refused reason=window_spent");
                return None;
            }
            let runtime_token =
                Self::unseal(&entry.runtime_token_sealed, refresh_token, &matching_sid)?;
            entry.grant_until = Some(grant_until);
            let expires_in = ((grant_until - now) as i64).max(1);
            tracing::warn!(
                sid = %matching_sid,
                until = grant_until as i64,
                vouched_age_s = (now - entry.vouched_at) as i64,
                "cp_continuation_granted"
            );
            let mut payload = json!({
                "runtime_token": runtime_token,
                "expires_in": expires_in,
                "refresh_token": refresh_token,
                "device_session_id": matching_sid,
                "continued_without_control_plane": true,
            });
            if let Some(re) = entry.refresh_expires_at {
                if re > 0.0 {
                    if let Some(iso) = format_iso_z(re) {
                        payload["refresh_token_expires_at"] = json!(iso);
                    }
                }
            }
            Some(payload)
        });
        match res {
            Ok(val) => val,
            Err(err) => {
                tracing::warn!(error = %err, "cp_continuation_lookup_failed");
                None
            }
        }
    }

    /// True when an expired CP access token is the live outage grant of its session.
    pub fn grant_allows(
        &self,
        session_id: &str,
        token_id: &str,
        cp_user_id: i64,
        now: Option<f64>,
    ) -> bool {
        let now = now.unwrap_or_else(now_epoch_f64);
        let res = self.with_locked_state(false, |state| {
            let Some(entry) = state.sessions.get(session_id) else {
                return false;
            };
            if entry.token_id != token_id || entry.cp_user_id != cp_user_id {
                return false;
            }
            entry.grant_until.is_some_and(|until| until > now)
        });
        match res {
            Ok(allowed) => allowed,
            Err(err) => {
                tracing::warn!(error = %err, "cp_continuation_read_failed");
                false
            }
        }
    }
}

fn note_outage(state: &mut ContinuationStateFile, now: f64) -> f64 {
    let reset = match state.outage {
        Some(ref o) => now - o.last_failure_at > OUTAGE_GAP_SECONDS,
        None => true,
    };
    if reset {
        state.outage = Some(OutageState {
            since: now,
            last_failure_at: now,
        });
    } else if let Some(ref mut o) = state.outage {
        o.last_failure_at = now;
    }
    let since = state.outage.as_ref().map(|o| o.since).unwrap_or(now);
    now - since
}

fn parse_iso_epoch(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f") {
        let dt = Utc.from_utc_datetime(&naive);
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
    }
    None
}

fn format_iso_z(epoch: f64) -> Option<String> {
    let secs = epoch.trunc() as i64;
    let nanos = ((epoch.fract().abs()) * 1e9) as u32;
    let dt = Utc.timestamp_opt(secs, nanos.min(999_999_999)).single()?;
    Some(dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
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
                    guard.unknown_kid_retry_after = now + JWKS_UNKNOWN_KID_BACKOFF_SECONDS;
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

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{RsaKeyPair, RSA_PKCS1_SHA256};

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
    fn rs256_cp_runtime_token_verifies_and_enforces_exact_claims() {
        let now = 1_750_000_000.0;
        let issuer = "https://control.longhouse.ai";
        let aud = "david010";
        let jwk = test_jwk("cp-key-1");

        let payload = json!({
            "iss": issuer,
            "aud": aud,
            "sub": "42",
            "email": "David@Example.com",
            "email_verified": true,
            "display_name": "David",
            "avatar_url": "https://example.com/a.png",
            "iat": now as i64 - 10,
            "exp": now as i64 + 600,
            "jti": "tok-123",
            "sid": "sess-456",
            "typ": "access",
            "auth_time": now as i64 - 5,
        });
        let token = sign_rs256_jwt("cp-key-1", &payload);

        let claims = verify_cp_runtime_token_with_jwk(&token, &jwk, issuer, aud, now)
            .expect("valid CP token");
        assert_eq!(claims.cp_user_id, 42);
        assert_eq!(claims.email, "david@example.com");
        assert!(claims.email_verified);
        assert_eq!(claims.display_name.as_deref(), Some("David"));
        assert_eq!(claims.token_id, "tok-123");
        assert_eq!(claims.device_session_id, "sess-456");
        assert_eq!(claims.auth_time, Some(now as i64 - 5));

        // Tampered signature must fail closed.
        let tampered = format!("{token}x");
        assert!(matches!(
            verify_cp_runtime_token_with_jwk(&tampered, &jwk, issuer, aud, now),
            Err(CpTokenError::Invalid(_))
        ));

        // Wrong audience (cross-tenant replay) must fail closed.
        assert!(matches!(
            verify_cp_runtime_token_with_jwk(&token, &jwk, issuer, "other-tenant", now),
            Err(CpTokenError::Invalid(_))
        ));

        // Wrong issuer must fail closed.
        assert!(matches!(
            verify_cp_runtime_token_with_jwk(&token, &jwk, "https://evil.example", aud, now),
            Err(CpTokenError::Invalid(_))
        ));

        // Expired token returns CpTokenError::Expired WITH verified claims for continuation check.
        let expired = verify_cp_runtime_token_with_jwk(&token, &jwk, issuer, aud, now + 700.0);
        match expired {
            Err(CpTokenError::Expired(c)) => {
                assert_eq!(c.cp_user_id, 42);
                assert_eq!(c.device_session_id, "sess-456");
                assert_eq!(c.token_id, "tok-123");
            }
            other => panic!("expected Expired(claims), got {other:?}"),
        }

        // Wrong typ must be rejected even if signature is valid.
        let mut bad_typ = payload.clone();
        bad_typ["typ"] = json!("refresh");
        let bad_typ_tok = sign_rs256_jwt("cp-key-1", &bad_typ);
        assert!(matches!(
            verify_cp_runtime_token_with_jwk(&bad_typ_tok, &jwk, issuer, aud, now),
            Err(CpTokenError::Invalid(_))
        ));

        // nbf in the future must be rejected.
        let mut future_nbf = payload.clone();
        future_nbf["nbf"] = json!(now as i64 + 60);
        let future_nbf_tok = sign_rs256_jwt("cp-key-1", &future_nbf);
        assert!(matches!(
            verify_cp_runtime_token_with_jwk(&future_nbf_tok, &jwk, issuer, aud, now),
            Err(CpTokenError::Invalid(_))
        ));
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
    fn continuation_unseals_python_aesgcm_vector_and_enforces_outage_grace() {
        // Cross-language vector generated by Python's cryptography AESGCM in cp_continuation.py.
        let py_sealed =
            "AQIDBAUGBwgJCgsMZaRBmPDl6Z0ldlYWGywSy8L859jYpKtW5DRLMzCKoWMNz17My7zeYouOlfQiIkWY34BTNhSdA78=";
        let unsealed = CpContinuationStore::unseal(py_sealed, "refresh-tok-123", "sess-abc-1")
            .expect("must unseal Python AES-256-GCM vector");
        assert_eq!(unsealed, "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiI3In0.sig");
        // Wrong refresh token or session_id (AAD) must fail authentication tag check.
        assert!(CpContinuationStore::unseal(py_sealed, "wrong-refresh", "sess-abc-1").is_none());
        assert!(CpContinuationStore::unseal(py_sealed, "refresh-tok-123", "wrong-sid").is_none());

        // Full persisted continuation lifecycle.
        let tmp_dir =
            std::env::temp_dir().join(format!("lh-cp-cont-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let store = CpContinuationStore::new(tmp_dir.join(CONTINUATION_STATE_FILENAME));

        let t0 = 1_750_000_000.0;
        store.remember(
            "rt-live-1",
            "jwt-access-1",
            "sid-1",
            "jti-1",
            7,
            Some("2030-01-01T00:00:00Z"),
            Some(t0),
        );
        assert!(!store.grant_allows("sid-1", "jti-1", 7, Some(t0 + 10.0)));

        // First outage failure starts grace timer; must refuse before OUTAGE_GRACE_SECONDS (180s).
        assert!(store
            .continue_session("rt-live-1", Some(t0 + 600.0))
            .is_none());
        assert!(store
            .continue_session("rt-live-1", Some(t0 + 600.0 + 120.0))
            .is_none());

        // After 180s sustained outage, grant succeeds and allows expired access token.
        let granted = store
            .continue_session("rt-live-1", Some(t0 + 600.0 + 181.0))
            .expect("grant should be issued after sustained outage");
        assert_eq!(granted["runtime_token"], "jwt-access-1");
        assert_eq!(granted["refresh_token"], "rt-live-1");
        assert_eq!(granted["continued_without_control_plane"], true);
        assert!(store.grant_allows("sid-1", "jti-1", 7, Some(t0 + 600.0 + 200.0)));
        assert!(!store.grant_allows("sid-1", "wrong-jti", 7, Some(t0 + 600.0 + 200.0)));
        assert!(!store.grant_allows("sid-1", "jti-1", 99, Some(t0 + 600.0 + 200.0)));

        // Logout immediately forgets the session and revokes the grant.
        store.forget(Some("rt-live-1"), None, false);
        assert!(!store.grant_allows("sid-1", "jti-1", 7, Some(t0 + 600.0 + 200.0)));

        let _ = fs::remove_dir_all(&tmp_dir);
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

    #[test]
    fn persisted_jwks_roundtrips_for_cold_start_outage_fallback() {
        let tmp_dir =
            std::env::temp_dir().join(format!("lh-cp-jwks-persist-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let verifier = CpJwksVerifier::new(tmp_dir.clone());
        let mut keys = HashMap::new();
        keys.insert("cp-key-1".to_string(), test_jwk("cp-key-1"));
        verifier.persist_jwks("https://control.longhouse.ai", &keys);

        let loaded = verifier
            .load_persisted_jwks("https://control.longhouse.ai")
            .expect("persisted JWKS must load");
        assert!(loaded.keys.contains_key("cp-key-1"));
        // Mismatched issuer must not reuse another issuer's persisted keys.
        assert!(verifier
            .load_persisted_jwks("https://other.example")
            .is_none());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// A request dropped while it owns the JWKS refresh (client disconnect) must not
    /// wedge every later verification behind an in-flight marker nobody will clear.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropped_jwks_refresh_does_not_wedge_later_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let body = serde_json::json!({"keys": [{"kty":"RSA","kid":"k1","n":TEST_JWK_N,"e":TEST_JWK_E,"alg":"RS256","use":"sig"}]}).to_string();
        tokio::spawn(async move {
            let mut first = true;
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let hang = std::mem::replace(&mut first, false);
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    if hang {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                    let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        let dir = std::env::temp_dir().join(format!("cpjwks-wedge-{}", std::process::id()));
        let verifier = CpJwksVerifier::new(dir);
        let http = reqwest::Client::new();
        // First refresh owner is cancelled mid-fetch, as axum does when the client goes away.
        let dropped = tokio::time::timeout(
            Duration::from_millis(200),
            verifier.fetch_jwks(&base, &http, false),
        )
        .await;
        assert!(dropped.is_err(), "first fetch should have been cancelled");
        // The control plane is healthy now; later requests must recover.
        for attempt in 0..3 {
            let got = verifier.fetch_jwks(&base, &http, false).await;
            assert!(
                got.is_ok(),
                "attempt {attempt} after a dropped refresh: {got:?}"
            );
        }
    }
}
