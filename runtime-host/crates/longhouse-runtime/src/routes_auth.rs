//! Browser, CLI, service, and hosted SSO authentication routes (`/api/auth/*`)
//! plus shared authentication, cookie, rate-limit, and origin-guard primitives.
//!
//! Parity with:
//! - `server/zerg/routers/auth_browser.py`
//! - `server/zerg/routers/auth_sso.py`
//! - `server/zerg/auth/session_tokens.py`
//! - `server/zerg/auth/hosted.py`
//! - `server/zerg/auth/refresh_tokens.py`
//! - `server/zerg/auth/recent_login.py`
//! - `server/zerg/auth/device_scope.py`
//! - `server/zerg/auth/redirects.py`
//! - `server/zerg/dependencies/browser_auth.py`
//! - `server/zerg/dependencies/form_post_origin.py`
//! - `server/zerg/dependencies/rate_limit.py`

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use ring::hmac;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::AuthConfig;
use crate::cp_jwks::{
    normalize_instance_id, now_epoch_f64, now_epoch_i64, resolve_data_dir, CpJwksVerifier,
    CpTokenClaims, CpTokenError, GoogleJwksVerifier, GoogleTokenError,
};
use crate::env_config::{lookup_is_falsey, lookup_is_truthy, lookup_nonempty, lookup_parse};
use crate::http_util::peer_from_extensions;
use crate::AppState;

// ---------------------------------------------------------------------------
// Constants (exact parity with Python auth modules)
// ---------------------------------------------------------------------------

pub const SESSION_TOKEN_KIND: &str = "session";
pub const ACCESS_TOKEN_LIFETIME_SECS: i64 = 10 * 60;
pub const CLI_TOKEN_LIFETIME_SECS: i64 = 5 * 60;
pub const LOCAL_REFRESH_COOKIE_MAX_AGE: i64 = 90 * 24 * 60 * 60;
pub const HOSTED_REFRESH_COOKIE_MAX_AGE: i64 = 30 * 24 * 60 * 60;
pub const REFRESH_ABSOLUTE_LIFETIME_DAYS: i64 = 90;
pub const REFRESH_IDLE_LIFETIME_DAYS: i64 = 30;
pub const REFRESH_REUSE_GRACE_SECONDS: i64 = 10;
pub const RECENT_LOGIN_MAX_AGE_SECONDS: i64 = 600;
pub const DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS: i64 = 3600;

pub const LEGACY_SESSION_COOKIE_NAME: &str = "longhouse_session";
pub const LEGACY_REFRESH_COOKIE_NAME: &str = "longhouse_refresh";
pub const LEGACY_ZERG_SESSION_COOKIE_NAME: &str = "zerg_session";

pub const TENANT_LOGIN_STATE_MAX_AGE: i64 = 10 * 60;
pub const MAX_TENANT_LOGIN_ATTEMPTS: usize = 4;
pub const MAX_TENANT_LOGIN_STATE_LENGTH: usize = 128;
const ATTEMPT_ID_LENGTH: usize = 26;
const HANDOFF_ATTEMPT_MAX_AGE: f64 = 60.0;
const HANDOFF_ATTEMPT_MAX_COUNT: u32 = 4;
const MAX_NATIVE_REFRESH_TOKEN_LENGTH: usize = 512;

pub const OSS_DEFAULT_EMAIL: &str = "local@zerg";
pub const PASSWORD_AUTH_DEFAULT_EMAIL: &str = "owner@longhouse.local";

pub const CONNECT_CODE_TTL_SECONDS: u64 = 300;
pub const CONNECT_CODE_LIMIT: usize = 256;

const PASSWORD_RATE_LIMIT_MAX_ATTEMPTS: usize = 5;
const PASSWORD_RATE_LIMIT_WINDOW_SECS: u64 = 60;
const PASSWORD_RATE_LIMIT_MAX_KEYS: usize = 1024;

const HANDOFF_RATE_WINDOW_SECS: u64 = 60;
const HANDOFF_RATE_MAX_ATTEMPTS: usize = 20;
const WEB_HANDOFF_IP_MAX_ATTEMPTS: usize = 60;
const WEB_HANDOFF_TENANT_MAX_ATTEMPTS: usize = 300;
const NATIVE_HANDOFF_IP_MAX_ATTEMPTS: usize = 60;
const NATIVE_HANDOFF_TENANT_MAX_ATTEMPTS: usize = 300;
const NATIVE_REFRESH_IP_MAX_ATTEMPTS: usize = 120;
const NATIVE_REVOKE_IP_MAX_ATTEMPTS: usize = 300;
const HANDOFF_RATE_MAX_KEYS: usize = 2048;

const ROUTE_RATE_MAX_KEYS: usize = 4096;

// ---------------------------------------------------------------------------
// AuthRuntimeConfig & AuthRuntimeState (embedded into AppState by coordinator)
// ---------------------------------------------------------------------------

/// Typed startup configuration for auth & device routes.
///
/// Resolved once at process startup via [`AuthRuntimeConfig::from_env`] (or passed
/// explicitly in tests) so request handlers never call `std::env::var`.
#[derive(Debug, Clone)]
pub struct AuthRuntimeConfig {
    pub control_plane_url: Option<String>,
    pub single_tenant: bool,
    pub testing: bool,
    pub dev_admin: bool,
    pub longhouse_password: String,
    pub longhouse_password_hash: String,
    pub owner_email: Option<String>,
    pub instance_id: Option<String>,
    pub public_site_url: Option<String>,
    pub app_public_url: Option<String>,
    pub allowed_cors_origins: Option<String>,
    pub trusted_proxy_hops: usize,
    pub cookie_secure_override: bool,
    pub google_client_id: Option<String>,
    pub admin_emails: Vec<String>,
    pub max_users: i64,
    pub smoke_test_secret: String,
}

impl Default for AuthRuntimeConfig {
    fn default() -> Self {
        Self {
            control_plane_url: None,
            single_tenant: true,
            testing: false,
            dev_admin: false,
            longhouse_password: String::new(),
            longhouse_password_hash: String::new(),
            owner_email: None,
            instance_id: None,
            public_site_url: None,
            app_public_url: None,
            allowed_cors_origins: None,
            trusted_proxy_hops: 0,
            cookie_secure_override: false,
            google_client_id: None,
            admin_emails: Vec::new(),
            max_users: 20,
            smoke_test_secret: String::new(),
        }
    }
}

impl AuthRuntimeConfig {
    /// Resolve auth configuration from a custom env lookup closure (for unit tests).
    pub fn from_lookup<F>(mut lookup: F) -> Self
    where
        F: FnMut(&str) -> Option<String>,
    {
        let control_plane_url = lookup_nonempty(&mut lookup, "CONTROL_PLANE_URL")
            .map(|s| s.trim_end_matches('/').to_string());
        let single_tenant = !lookup_is_falsey(&mut lookup, "SINGLE_TENANT");
        let testing = lookup_is_truthy(&mut lookup, "TESTING");
        let dev_admin = lookup_is_truthy(&mut lookup, "DEV_ADMIN");
        let longhouse_password = lookup("LONGHOUSE_PASSWORD").unwrap_or_default();
        let longhouse_password_hash = lookup("LONGHOUSE_PASSWORD_HASH").unwrap_or_default();
        let owner_email = lookup_nonempty(&mut lookup, "OWNER_EMAIL");
        let instance_id = normalize_instance_id(lookup("INSTANCE_ID").as_deref());
        let public_site_url = lookup_nonempty(&mut lookup, "PUBLIC_SITE_URL");
        let app_public_url = lookup_nonempty(&mut lookup, "APP_PUBLIC_URL");
        let allowed_cors_origins = lookup_nonempty(&mut lookup, "ALLOWED_CORS_ORIGINS");
        let trusted_proxy_hops = lookup_parse::<_, isize>(&mut lookup, "TRUSTED_PROXY_HOPS")
            .map(|n| n.max(0) as usize)
            .unwrap_or(0);
        let cookie_secure_override = lookup_is_truthy(&mut lookup, "LONGHOUSE_COOKIE_SECURE");
        let google_client_id = lookup_nonempty(&mut lookup, "GOOGLE_CLIENT_ID");
        let admin_emails_raw = lookup("ADMIN_EMAILS")
            .or_else(|| lookup("ADMIN_EMAIL"))
            .unwrap_or_default();
        let admin_emails = admin_emails_raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let max_users = lookup_parse::<_, i64>(&mut lookup, "MAX_USERS").unwrap_or(20);
        let smoke_test_secret = lookup("SMOKE_TEST_SECRET").unwrap_or_default();

        Self {
            control_plane_url,
            single_tenant,
            testing,
            dev_admin,
            longhouse_password,
            longhouse_password_hash,
            owner_email,
            instance_id,
            public_site_url,
            app_public_url,
            allowed_cors_origins,
            trusted_proxy_hops,
            cookie_secure_override,
            google_client_id,
            admin_emails,
            max_users,
            smoke_test_secret,
        }
    }

    /// Resolve auth configuration once at process startup from `std::env::var`.
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn password_auth_configured(&self) -> bool {
        !self.longhouse_password.is_empty() || !self.longhouse_password_hash.is_empty()
    }
}

/// Runtime state owned by auth & device routes. Embed in `AppState` as
/// `pub auth_runtime: Arc<routes_auth::AuthRuntimeState>`.
pub struct AuthRuntimeState {
    pub config: AuthRuntimeConfig,
    pub cp_jwks: Arc<CpJwksVerifier>,
    pub google_jwks: Arc<GoogleJwksVerifier>,
    pub password_limiter: Arc<PasswordRateLimiter>,
    pub handoff_limiter: Arc<HandoffRateLimiter>,
    pub route_limiter: Arc<RouteRateLimiter>,
    pub connect_codes: Arc<PendingConnectStore>,
}

impl Default for AuthRuntimeState {
    fn default() -> Self {
        Self::with_data_dir(resolve_data_dir())
    }
}

impl AuthRuntimeState {
    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self::with_config(
            data_dir,
            Arc::new(GoogleJwksVerifier::default()),
            AuthRuntimeConfig::default(),
        )
    }

    #[allow(dead_code)]
    pub fn with_shared_verifiers(data_dir: PathBuf, google_jwks: Arc<GoogleJwksVerifier>) -> Self {
        Self::with_config(data_dir, google_jwks, AuthRuntimeConfig::default())
    }

    pub fn with_config(
        data_dir: PathBuf,
        google_jwks: Arc<GoogleJwksVerifier>,
        config: AuthRuntimeConfig,
    ) -> Self {
        Self {
            config,
            cp_jwks: Arc::new(CpJwksVerifier::new(data_dir)),
            google_jwks,
            password_limiter: Arc::new(PasswordRateLimiter::default()),
            handoff_limiter: Arc::new(HandoffRateLimiter::default()),
            route_limiter: Arc::new(RouteRateLimiter::default()),
            connect_codes: Arc::new(PendingConnectStore::default()),
        }
    }
}

// ---------------------------------------------------------------------------
// Pending connect codes store (used by routes_devices.rs)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PendingConnect {
    pub owner_id: i64,
    pub device_id: String,
    pub code_challenge: String,
    pub expires_at: Instant,
}

#[derive(Default)]
pub struct PendingConnectStore {
    entries: Mutex<HashMap<String, PendingConnect>>,
}

impl PendingConnectStore {
    pub fn insert(
        &self,
        owner_id: i64,
        device_id: String,
        code_challenge: String,
    ) -> Result<(String, u64), ()> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, v| v.expires_at > now);
        if guard.len() >= CONNECT_CODE_LIMIT {
            return Err(());
        }
        let code = random_urlsafe_token(32);
        let hash = sha256_hex(&code);
        guard.insert(
            hash,
            PendingConnect {
                owner_id,
                device_id,
                code_challenge,
                expires_at: now + Duration::from_secs(CONNECT_CODE_TTL_SECONDS),
            },
        );
        Ok((code, CONNECT_CODE_TTL_SECONDS))
    }

    pub fn take(&self, code: &str) -> Option<PendingConnect> {
        let hash = sha256_hex(code);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&hash)
    }

    #[cfg(test)]
    pub fn insert_raw_for_test(&self, code: &str, entry: PendingConnect) {
        let hash = sha256_hex(code);
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(hash, entry);
    }
}

// ---------------------------------------------------------------------------
// Rate limiters (exact parity with auth_browser.py, auth_sso.py, rate_limit.py)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PasswordLimiterInner {
    buckets: HashMap<String, VecDeque<Instant>>,
    lru: VecDeque<String>,
    active: HashMap<String, usize>,
}

#[derive(Default)]
pub struct PasswordRateLimiter {
    inner: Mutex<PasswordLimiterInner>,
}

impl PasswordRateLimiter {
    /// Atomically admit one verification attempt or return `Retry-After` seconds.
    pub fn check_and_reserve(&self, key: &str) -> Option<u64> {
        let now = Instant::now();
        let window = Duration::from_secs(PASSWORD_RATE_LIMIT_WINDOW_SECS);
        let cutoff = now.checked_sub(window).unwrap_or(now);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = g.buckets.get_mut(key) {
            while bucket.front().is_some_and(|&t| t < cutoff) {
                bucket.pop_front();
            }
            if bucket.is_empty() {
                g.buckets.remove(key);
            }
        }
        let active = g.active.get(key).copied().unwrap_or(0);
        if g.active.len() >= PASSWORD_RATE_LIMIT_MAX_KEYS && !g.active.contains_key(key) {
            return Some(PASSWORD_RATE_LIMIT_WINDOW_SECS + 1);
        }
        if let Some(bucket) = g.buckets.get(key) {
            if bucket.len() + active >= PASSWORD_RATE_LIMIT_MAX_ATTEMPTS {
                let oldest = bucket.front().copied().unwrap_or(now);
                let elapsed = now.saturating_duration_since(oldest).as_secs();
                let retry = PASSWORD_RATE_LIMIT_WINDOW_SECS.saturating_sub(elapsed) + 1;
                return Some(retry.max(1));
            }
        } else if active >= PASSWORD_RATE_LIMIT_MAX_ATTEMPTS {
            return Some(PASSWORD_RATE_LIMIT_WINDOW_SECS + 1);
        }
        *g.active.entry(key.to_string()).or_insert(0) += 1;
        None
    }

    pub fn record_failure(&self, key: &str) {
        let now = Instant::now();
        let window = Duration::from_secs(PASSWORD_RATE_LIMIT_WINDOW_SECS);
        let cutoff = now.checked_sub(window).unwrap_or(now);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::decrement_active(&mut g.active, key);
        g.buckets
            .retain(|_, b| b.back().is_some_and(|&t| t >= cutoff));
        g.buckets.entry(key.to_string()).or_default().push_back(now);
        if let Some(pos) = g.lru.iter().position(|k| k == key) {
            g.lru.remove(pos);
        }
        g.lru.push_back(key.to_string());
        while g.buckets.len() > PASSWORD_RATE_LIMIT_MAX_KEYS {
            if let Some(oldest) = g.lru.pop_front() {
                g.buckets.remove(&oldest);
            } else {
                break;
            }
        }
    }

    pub fn release_attempt(&self, key: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::decrement_active(&mut g.active, key);
    }

    pub fn clear_failures(&self, key: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.buckets.remove(key);
    }

    fn decrement_active(active: &mut HashMap<String, usize>, key: &str) {
        if let Some(cnt) = active.get_mut(key) {
            if *cnt <= 1 {
                active.remove(key);
            } else {
                *cnt -= 1;
            }
        }
    }
}

#[derive(Default)]
struct SlidingWindowTable {
    buckets: HashMap<String, VecDeque<Instant>>,
    lru: VecDeque<String>,
}

impl SlidingWindowTable {
    fn touch_lru(&mut self, key: &str) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.to_string());
    }

    fn enforce_cap(&mut self, max_keys: usize) {
        while self.buckets.len() > max_keys {
            if let Some(oldest) = self.lru.pop_front() {
                self.buckets.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

#[derive(Default)]
pub struct HandoffRateLimiter {
    inner: Mutex<SlidingWindowTable>,
}

impl HandoffRateLimiter {
    pub fn enforce(
        &self,
        tenant: &str,
        surface: &str,
        attempt_id: Option<&str>,
        client_ip: Option<&str>,
    ) -> Result<(), u64> {
        let mut checks: Vec<(String, usize)> = Vec::new();
        if let Some(aid) = attempt_id.filter(|s| !s.is_empty()) {
            checks.push((
                format!("{surface}:{tenant}:{}", rate_limit_digest(aid)),
                HANDOFF_RATE_MAX_ATTEMPTS,
            ));
        }
        let ip_key = client_ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        match surface {
            "web" => {
                checks.push((
                    format!("web-ip:{tenant}:{}", rate_limit_digest(ip_key)),
                    WEB_HANDOFF_IP_MAX_ATTEMPTS,
                ));
                checks.push((
                    format!("web-tenant:{tenant}"),
                    WEB_HANDOFF_TENANT_MAX_ATTEMPTS,
                ));
            }
            "native" => {
                checks.push((
                    format!("native-ip:{tenant}:{}", rate_limit_digest(ip_key)),
                    NATIVE_HANDOFF_IP_MAX_ATTEMPTS,
                ));
                checks.push((
                    format!("native-tenant:{tenant}"),
                    NATIVE_HANDOFF_TENANT_MAX_ATTEMPTS,
                ));
            }
            "native-refresh" => {
                checks.push((
                    format!("native-refresh-ip:{tenant}:{}", rate_limit_digest(ip_key)),
                    NATIVE_REFRESH_IP_MAX_ATTEMPTS,
                ));
            }
            "native-revoke" => {
                checks.push((
                    format!("native-revoke-ip:{tenant}:{}", rate_limit_digest(ip_key)),
                    NATIVE_REVOKE_IP_MAX_ATTEMPTS,
                ));
            }
            _ => {}
        }

        let now = Instant::now();
        let window = Duration::from_secs(HANDOFF_RATE_WINDOW_SECS);
        let cutoff = now.checked_sub(window).unwrap_or(now);
        let mut table = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Prune stale entries.
        table.buckets.retain(|_, b| {
            while b.front().is_some_and(|&t| t < cutoff) {
                b.pop_front();
            }
            !b.is_empty()
        });

        for (key, max_attempts) in &checks {
            if let Some(bucket) = table.buckets.get(key) {
                if bucket.len() >= *max_attempts {
                    let oldest = bucket.front().copied().unwrap_or(now);
                    let elapsed = now.saturating_duration_since(oldest).as_secs();
                    let retry = HANDOFF_RATE_WINDOW_SECS.saturating_sub(elapsed) + 1;
                    return Err(retry.max(1));
                }
            }
        }

        for (key, _) in checks {
            table.buckets.entry(key.clone()).or_default().push_back(now);
            table.touch_lru(&key);
        }
        table.enforce_cap(HANDOFF_RATE_MAX_KEYS);
        Ok(())
    }
}

#[derive(Default)]
pub struct RouteRateLimiter {
    account: Mutex<SlidingWindowTable>,
    client: Mutex<SlidingWindowTable>,
}

impl RouteRateLimiter {
    pub fn check(
        &self,
        key: &str,
        limit: usize,
        window_secs: u64,
        auth_disabled: bool,
    ) -> Option<u64> {
        if auth_disabled {
            return None;
        }
        let now = Instant::now();
        let window = Duration::from_secs(window_secs);
        let cutoff = now.checked_sub(window).unwrap_or(now);
        let mutex = if key.contains(":acct:") {
            &self.account
        } else {
            &self.client
        };
        let mut table = mutex.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = table.buckets.entry(key.to_string()).or_default();
        while bucket.front().is_some_and(|&t| t <= cutoff) {
            bucket.pop_front();
        }
        if bucket.len() >= limit {
            let oldest = bucket.front().copied().unwrap_or(now);
            let elapsed = now.saturating_duration_since(oldest).as_secs_f64();
            let remaining = (window_secs as f64 - elapsed).ceil().max(1.0) as u64;
            table.touch_lru(key);
            return Some(remaining);
        }
        bucket.push_back(now);
        table.touch_lru(key);
        table.enforce_cap(ROUTE_RATE_MAX_KEYS);
        None
    }
}

pub fn rate_limited_response(retry_after: u64) -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "detail": {
                "code": "rate_limited",
                "message": "Too many requests. Try again shortly.",
            }
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

// ---------------------------------------------------------------------------
// Crypto & encoding helpers
// ---------------------------------------------------------------------------

pub fn sha256_hex(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("{:x}", h.finalize())
}

fn rate_limit_digest(value: &str) -> String {
    let full = sha256_hex(value);
    full[..32].to_string()
}

/// Length-independent constant-time byte comparison using SHA-256 digests so
/// mismatched input lengths do not return early or leak secret length via timing.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let da = Sha256::digest(a);
    let db = Sha256::digest(b);
    let mut diff: u8 = 0;
    for (&x, &y) in da.iter().zip(db.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0 && a.len() == b.len()
}

pub fn random_urlsafe_token(num_bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; num_bytes];
    rng.fill(&mut buf).expect("OS CSPRNG unavailable");
    URL_SAFE_NO_PAD.encode(&buf)
}

fn random_hex(num_bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; num_bytes];
    rng.fill(&mut buf).expect("OS CSPRNG unavailable");
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// HS256 JWT issuance matching `server/zerg/auth/session_tokens.py::_issue_access_token`.
pub fn issue_access_token(
    secret: &str,
    user_id: i64,
    email: &str,
    display_name: Option<&str>,
    avatar_url: Option<&str>,
    expires_secs: i64,
    login: bool,
) -> String {
    let now = now_epoch_i64();
    let mut payload = serde_json::Map::new();
    payload.insert("sub".into(), json!(user_id.to_string()));
    payload.insert("email".into(), json!(email));
    payload.insert("typ".into(), json!(SESSION_TOKEN_KIND));
    payload.insert("exp".into(), json!(now + expires_secs));
    if login {
        payload.insert("auth_time".into(), json!(now));
    }
    if let Some(dn) = display_name {
        payload.insert("display_name".into(), json!(dn));
    }
    if let Some(av) = avatar_url {
        payload.insert("avatar_url".into(), json!(av));
    }
    encode_hs256_jwt(&Value::Object(payload), secret)
}

pub fn encode_hs256_jwt(payload: &Value, secret: &str) -> String {
    let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(tag.as_ref());
    format!("{signing_input}.{sig_b64}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionJwtClaims {
    pub owner_id: i64,
    pub exp: i64,
    pub auth_time: Option<i64>,
}

/// Verify an HS256 browser session JWT and extract `owner_id`, `exp`, and optional `auth_time`.
pub fn verify_session_jwt_full(
    token: &str,
    secret: &str,
    now_epoch: i64,
) -> Result<SessionJwtClaims, &'static str> {
    let mut parts = token.split('.');
    let header_b64 = parts.next().ok_or("malformed_jwt")?;
    let payload_b64 = parts.next().ok_or("malformed_jwt")?;
    let sig_b64 = parts.next().ok_or("malformed_jwt")?;
    if parts.next().is_some() {
        return Err("malformed_jwt");
    }

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64.trim_end_matches('='))
        .map_err(|_| "invalid_header_b64")?;
    let header: Value = serde_json::from_slice(&header_bytes).map_err(|_| "invalid_header_json")?;
    if header.get("alg").and_then(Value::as_str) != Some("HS256") {
        return Err("unsupported_alg");
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64.trim_end_matches('='))
        .map_err(|_| "invalid_sig_b64")?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    hmac::verify(&key, signing_input.as_bytes(), &sig_bytes).map_err(|_| "invalid_signature")?;

    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .map_err(|_| "invalid_payload_b64")?;
    let claims: Value =
        serde_json::from_slice(&payload_bytes).map_err(|_| "invalid_payload_json")?;
    if claims.get("typ").and_then(Value::as_str) != Some(SESSION_TOKEN_KIND) {
        return Err("invalid_token_type");
    }
    let exp = claims
        .get("exp")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64)
        .ok_or("invalid_exp")?;
    if exp <= now_epoch {
        return Err("token_expired");
    }
    let sub_str = claims
        .get("sub")
        .and_then(Value::as_str)
        .ok_or("invalid_subject_id")?;
    let owner_id = sub_str.parse::<i64>().map_err(|_| "invalid_subject_id")?;
    if owner_id <= 0 {
        return Err("invalid_subject_id");
    }
    let auth_time = claims
        .get("auth_time")
        .filter(|v| !v.is_boolean())
        .and_then(Value::as_i64);

    Ok(SessionJwtClaims {
        owner_id,
        exp,
        auth_time,
    })
}

/// Unverified `exp` extraction for `GET /api/auth/status` timer hint (matches `unverified_token_expiry`).
pub fn unverified_token_expiry(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    let exp_val = payload.get("exp")?;
    if exp_val.is_boolean() {
        return None;
    }
    exp_val
        .as_i64()
        .or_else(|| exp_val.as_f64().map(|f| f as i64))
}

/// Deterministic HMAC refresh-rotation successor matching `refresh_tokens._derive_rotation_token`.
pub fn derive_rotation_token(jwt_secret: &str, raw_token: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, jwt_secret.as_bytes());
    let mut msg = Vec::with_capacity("refresh-rotation:".len() + raw_token.len());
    msg.extend_from_slice(b"refresh-rotation:");
    msg.extend_from_slice(raw_token.as_bytes());
    let tag = hmac::sign(&key, &msg);
    format!("lhr_{}", URL_SAFE_NO_PAD.encode(tag.as_ref()))
}

/// Default PBKDF2-HMAC-SHA256 iteration count (matches `server/zerg/cli/server_service.py`).
pub(crate) const DEFAULT_PBKDF2_ITERATIONS: u32 = 600_000;

/// Hash a plaintext password using PBKDF2-HMAC-SHA256 in the canonical
/// `pbkdf2_sha256$<iterations>$<salt_b64>$<hash_b64>` format compatible with
/// [`verify_pbkdf2_sha256`] and Python's `hashlib.pbkdf2_hmac("sha256", ...)`.
pub(crate) fn hash_pbkdf2_sha256(password: &str, iterations: u32) -> Result<String, &'static str> {
    let iters_nz = NonZeroU32::new(iterations).ok_or("invalid_pbkdf2_iterations")?;
    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| "csprng_unavailable")?;
    let mut derived = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters_nz,
        &salt,
        password.as_bytes(),
        &mut derived,
    );
    Ok(format!(
        "pbkdf2_sha256${iterations}${}${}",
        STANDARD.encode(salt),
        STANDARD.encode(derived),
    ))
}

/// Verify a `pbkdf2_sha256$<iterations>$<salt_b64>$<hash_b64>` password hash using `ring::pbkdf2`.
/// Byte-for-byte compatible with Python's `hashlib.pbkdf2_hmac("sha256", ...)`.
pub fn verify_pbkdf2_sha256(password: &str, stored: &str) -> Result<bool, &'static str> {
    let parts: Vec<&str> = stored.splitn(4, '$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" {
        return Err("invalid_pbkdf2_format");
    }
    let iterations: u32 = parts[1].parse().map_err(|_| "invalid_pbkdf2_iterations")?;
    let iters_nz = NonZeroU32::new(iterations).ok_or("invalid_pbkdf2_iterations")?;
    let salt = decode_b64_standard_flexible(parts[2]).map_err(|_| "invalid_pbkdf2_salt")?;
    let expected = decode_b64_standard_flexible(parts[3]).map_err(|_| "invalid_pbkdf2_hash")?;
    if expected.is_empty() {
        return Err("invalid_pbkdf2_hash");
    }
    Ok(pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters_nz,
        &salt,
        password.as_bytes(),
        &expected,
    )
    .is_ok())
}

fn decode_b64_standard_flexible(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    STANDARD.decode(s).or_else(|_| {
        base64::engine::general_purpose::STANDARD_NO_PAD.decode(s.trim_end_matches('='))
    })
}

// ---------------------------------------------------------------------------
// Config-backed auth settings helpers (zero handler-time std::env::var reads)
// ---------------------------------------------------------------------------

fn is_hosted(auth: &AuthConfig, cfg: &AuthRuntimeConfig) -> bool {
    auth.control_plane_auth || cfg.control_plane_url.is_some()
}

fn internal_api_secret(state: &AppState) -> Option<&str> {
    state
        .internal_api_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn get_owner_email(auth: &AuthConfig, cfg: &AuthRuntimeConfig) -> Result<String, Response> {
    if let Some(ref owner) = cfg.owner_email {
        return Ok(owner.clone());
    }
    if auth.auth_disabled || cfg.testing {
        return Ok(OSS_DEFAULT_EMAIL.to_string());
    }
    if cfg.password_auth_configured() {
        return Ok(PASSWORD_AUTH_DEFAULT_EMAIL.to_string());
    }
    Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": "OWNER_EMAIL is required when auth is enabled for single-tenant instances."})),
    )
        .into_response())
}

fn hosted_instance_id(cfg: &AuthRuntimeConfig) -> Result<String, Response> {
    cfg.instance_id.clone().ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "INSTANCE_ID is not configured"})),
        )
            .into_response()
    })
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        return true;
    }
    let stripped = normalized
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(&normalized);
    stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn parse_url_scheme_and_host(raw_url: &str) -> Option<(String, String, Option<u16>)> {
    let (scheme, rest) = raw_url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return None;
    }
    if let Some(rest_v6) = host_port.strip_prefix('[') {
        let (addr, after) = rest_v6.split_once(']')?;
        let port = after.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        Some((scheme.to_ascii_lowercase(), addr.to_ascii_lowercase(), port))
    } else if let Some((h, p)) = host_port.rsplit_once(':') {
        Some((
            scheme.to_ascii_lowercase(),
            h.to_ascii_lowercase(),
            p.parse::<u16>().ok(),
        ))
    } else {
        Some((
            scheme.to_ascii_lowercase(),
            host_port.to_ascii_lowercase(),
            None,
        ))
    }
}

fn origin_from_url(raw_url: &str) -> Option<String> {
    let (scheme, host, port) = parse_url_scheme_and_host(raw_url)?;
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let host_fmt = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    match port {
        Some(p) if p != default_port => Some(format!("{scheme}://{host_fmt}:{p}")),
        _ => Some(format!("{scheme}://{host_fmt}")),
    }
}

pub fn hosted_cookie_origin_is_secure(auth: &AuthConfig, cfg: &AuthRuntimeConfig) -> bool {
    if !is_hosted(auth, cfg) {
        return true;
    }
    let public_url = cfg
        .public_site_url
        .as_deref()
        .or(cfg.app_public_url.as_deref());
    let Some(url) = public_url else {
        tracing::error!("hosted_auth_public_origin_missing");
        return false;
    };
    match parse_url_scheme_and_host(url) {
        Some((scheme, host, _)) => scheme == "https" || is_loopback_host(&host),
        None => false,
    }
}

/// Allow only local absolute paths like `/timeline` or `/loop/card/123` (matches `redirects.py`).
pub fn normalize_local_return_to(return_to: Option<&str>) -> Option<String> {
    let raw = return_to?;
    if raw.is_empty() {
        return None;
    }
    if !raw.starts_with('/') || raw.starts_with("//") || raw.contains('\\') {
        return None;
    }
    // Reject anything containing scheme prefix or control characters.
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(raw.to_string())
}

// ---------------------------------------------------------------------------
// Client IP & Origin / CSRF guards
// ---------------------------------------------------------------------------

pub fn get_client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trusted_proxy_hops: usize,
) -> String {
    let hops = trusted_proxy_hops;
    if hops > 0 {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            let chain: Vec<&str> = xff
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if chain.len() >= hops {
                return chain[chain.len() - hops].to_string();
            }
        }
    }
    if let Some(addr) = peer {
        return addr.ip().to_string();
    }
    "unknown".to_string()
}

fn request_host_only(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::HOST)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        rest.split_once(']')
            .map(|(addr, _)| addr.to_ascii_lowercase())
    } else {
        Some(raw.split(':').next().unwrap_or(raw).to_ascii_lowercase())
    }
}

fn effective_request_scheme(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trusted_proxy_hops: usize,
) -> &'static str {
    // Mirror uvicorn's FORWARDED_ALLOW_IPS default (loopback) or explicit TRUSTED_PROXY_HOPS.
    let trust_forwarded =
        trusted_proxy_hops > 0 || peer.is_some_and(|p| p.ip().is_loopback()) || peer.is_none();
    if trust_forwarded {
        if let Some(proto) = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
        {
            let first = proto.split(',').next().unwrap_or("").trim();
            if first.eq_ignore_ascii_case("https") || first.eq_ignore_ascii_case("wss") {
                return "https";
            }
        }
    }
    "http"
}

fn resolve_cors_origins(auth: &AuthConfig, cfg: &AuthRuntimeConfig) -> Vec<String> {
    let mut public_origins = Vec::new();
    for maybe_url in [
        cfg.public_site_url.as_deref(),
        cfg.app_public_url.as_deref(),
    ] {
        if let Some(val) = maybe_url {
            if let Some(orig) = origin_from_url(val) {
                if !public_origins.contains(&orig) {
                    public_origins.push(orig);
                }
            }
        }
    }

    if let Some(ref cors_env) = cfg.allowed_cors_origins {
        let configured: Vec<String> = cors_env
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if is_hosted(auth, cfg) {
            if public_origins.is_empty() {
                return Vec::new();
            }
            return configured
                .into_iter()
                .filter_map(|item| origin_from_url(&item))
                .filter(|orig| public_origins.contains(orig))
                .collect();
        }
        return configured;
    }

    if !public_origins.is_empty() {
        return public_origins;
    }

    if auth.auth_disabled {
        return vec![
            "http://localhost:30080".to_string(),
            "http://localhost:8080".to_string(),
            "http://localhost:5173".to_string(),
            "https://localhost:30080".to_string(),
            "http://127.0.0.1:30080".to_string(),
            "http://127.0.0.1:8080".to_string(),
        ];
    }

    Vec::new()
}

fn origin_same_host(origin: &str, headers: &HeaderMap) -> bool {
    let Some((_, orig_host, _)) = parse_url_scheme_and_host(origin) else {
        return false;
    };
    let Some(req_host) = request_host_only(headers) else {
        return false;
    };
    orig_host == req_host
}

fn is_trusted_origin(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    auth: &AuthConfig,
    cfg: &AuthRuntimeConfig,
    origin: &str,
) -> bool {
    let scheme = effective_request_scheme(headers, peer, cfg.trusted_proxy_hops);
    if let Some(host_hdr) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        if origin == format!("{scheme}://{}", host_hdr.trim()) {
            return true;
        }
    }
    let allowed = resolve_cors_origins(auth, cfg);
    if !allowed.iter().any(|c| c != "*" && c == origin) {
        return false;
    }
    !is_hosted(auth, cfg) || origin_same_host(origin, headers)
}

/// Mirror `zerg.dependencies.form_post_origin.reject_cross_origin_form_post`.
pub fn reject_cross_origin_form_post(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    auth: &AuthConfig,
    cfg: &AuthRuntimeConfig,
) -> Result<(), Response> {
    let fetch_site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    if let Some(fs) = fetch_site {
        if fs != "same-origin" && fs != "none" {
            let trusted = origin.is_some_and(|o| is_trusted_origin(headers, peer, auth, cfg, o));
            if !trusted {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": "cross-origin request rejected"})),
                )
                    .into_response());
            }
            return Ok(());
        }
    }
    let Some(orig) = origin else {
        return Ok(());
    };
    if !is_trusted_origin(headers, peer, auth, cfg, orig) {
        let same_host_proxy_origin =
            fetch_site == Some("same-origin") && origin_same_host(orig, headers);
        if !same_host_proxy_origin {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({"detail": "cross-origin request rejected"})),
            )
                .into_response());
        }
    }
    Ok(())
}

/// Mirror `zerg.dependencies.form_post_origin.require_browser_auth_header`.
pub fn require_browser_auth_header(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    auth: &AuthConfig,
    cfg: &AuthRuntimeConfig,
) -> Result<(), Response> {
    reject_cross_origin_form_post(headers, peer, auth, cfg)?;
    let is_browser = [
        "origin",
        "sec-fetch-site",
        "sec-fetch-mode",
        "sec-fetch-dest",
    ]
    .iter()
    .any(|h| {
        headers
            .get(*h)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| !s.is_empty())
    });
    if is_browser {
        let marker = headers
            .get("x-longhouse-auth")
            .and_then(|v| v.to_str().ok())
            .map(str::trim);
        if marker != Some("1") {
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({"detail": "browser auth marker required"})),
            )
                .into_response());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Cookies (exact parity with session_tokens.py & hosted.py)
// ---------------------------------------------------------------------------

pub fn request_cookie_secure(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    auth: &AuthConfig,
    cfg: &AuthRuntimeConfig,
) -> bool {
    if is_hosted(auth, cfg) {
        return true;
    }
    if cfg.cookie_secure_override {
        return true;
    }
    effective_request_scheme(headers, peer, cfg.trusted_proxy_hops) == "https"
}

pub fn session_cookie_name(secure: bool) -> &'static str {
    if secure {
        "__Host-lh_session"
    } else {
        LEGACY_SESSION_COOKIE_NAME
    }
}

pub fn refresh_cookie_name(secure: bool) -> &'static str {
    if secure {
        "__Host-lh_refresh"
    } else {
        LEGACY_REFRESH_COOKIE_NAME
    }
}

pub fn refresh_cookie_path(secure: bool) -> &'static str {
    if secure {
        "/"
    } else {
        "/api/auth"
    }
}

pub fn tenant_login_cookie_prefix(secure: bool) -> &'static str {
    if secure {
        "__Host-lh_login_"
    } else {
        "lh_login_"
    }
}

pub fn tenant_handoff_attempt_cookie_name(secure: bool) -> &'static str {
    if secure {
        "__Host-lh_handoff_attempt"
    } else {
        "lh_handoff_attempt"
    }
}

pub fn extract_cookie(headers: &HeaderMap, target_name: &str) -> Option<String> {
    for hdr in headers.get_all(header::COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        for pair in raw.split(';') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            if k.trim() == target_name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn all_cookie_names(headers: &HeaderMap) -> Vec<String> {
    let mut names = Vec::new();
    for hdr in headers.get_all(header::COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        for pair in raw.split(';') {
            if let Some((k, _)) = pair.split_once('=') {
                let name = k.trim();
                if !name.is_empty() {
                    names.push(name.to_string());
                }
            }
        }
    }
    names
}

pub fn format_set_cookie(
    name: &str,
    value: &str,
    max_age: i64,
    path: &str,
    httponly: bool,
    secure: bool,
) -> String {
    let mut parts = vec![
        format!("{name}={value}"),
        format!("Max-Age={max_age}"),
        format!("Path={path}"),
        "SameSite=Lax".to_string(),
    ];
    if httponly {
        parts.push("HttpOnly".to_string());
    }
    if secure {
        parts.push("Secure".to_string());
    }
    parts.join("; ")
}

pub fn format_delete_cookie(name: &str, path: &str, httponly: bool, secure: bool) -> String {
    let mut parts = vec![
        format!("{name}="),
        "Expires=Thu, 01 Jan 1970 00:00:00 GMT".to_string(),
        "Max-Age=0".to_string(),
        format!("Path={path}"),
        "SameSite=Lax".to_string(),
    ];
    if httponly {
        parts.push("HttpOnly".to_string());
    }
    if secure {
        parts.push("Secure".to_string());
    }
    parts.join("; ")
}

fn append_cookie_header(headers: &mut HeaderMap, cookie_str: String) {
    if let Ok(val) = HeaderValue::from_str(&cookie_str) {
        headers.append(header::SET_COOKIE, val);
    }
}

fn append_clear_legacy_cookies(headers: &mut HeaderMap, secure: bool) {
    if !secure {
        return;
    }
    append_cookie_header(
        headers,
        format_delete_cookie(LEGACY_SESSION_COOKIE_NAME, "/", true, true),
    );
    append_cookie_header(
        headers,
        format_delete_cookie(LEGACY_REFRESH_COOKIE_NAME, "/api/auth", true, true),
    );
}

pub fn append_set_session_cookie(headers: &mut HeaderMap, token: &str, max_age: i64, secure: bool) {
    append_cookie_header(
        headers,
        format_set_cookie(
            session_cookie_name(secure),
            token,
            max_age,
            "/",
            true,
            secure,
        ),
    );
    append_clear_legacy_cookies(headers, secure);
}

pub fn append_clear_session_cookie(headers: &mut HeaderMap, secure: bool) {
    append_cookie_header(
        headers,
        format_delete_cookie(session_cookie_name(secure), "/", true, secure),
    );
    append_clear_legacy_cookies(headers, secure);
}

pub fn append_set_refresh_cookie(headers: &mut HeaderMap, token: &str, max_age: i64, secure: bool) {
    append_cookie_header(
        headers,
        format_set_cookie(
            refresh_cookie_name(secure),
            token,
            max_age,
            refresh_cookie_path(secure),
            true,
            secure,
        ),
    );
    append_clear_legacy_cookies(headers, secure);
}

pub fn append_clear_refresh_cookie(headers: &mut HeaderMap, secure: bool) {
    append_cookie_header(
        headers,
        format_delete_cookie(
            refresh_cookie_name(secure),
            refresh_cookie_path(secure),
            true,
            secure,
        ),
    );
    append_clear_legacy_cookies(headers, secure);
}

pub fn set_no_store_headers(headers: &mut HeaderMap, include_vary_cookie: bool) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    if include_vary_cookie {
        headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
    }
}

// ---------------------------------------------------------------------------
// Hosted login-state helpers (exact parity with hosted.py)
// ---------------------------------------------------------------------------

fn is_valid_attempt_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == ATTEMPT_ID_LENGTH
        && b[13] == b'_'
        && b[..13].iter().all(u8::is_ascii_digit)
        && b[14..]
            .iter()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_state_secret(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

pub fn is_tenant_login_cookie_name(name: &str, secure: bool) -> bool {
    let prefix = tenant_login_cookie_prefix(secure);
    name.strip_prefix(prefix).is_some_and(is_valid_attempt_id)
}

fn split_tenant_login_state(state: &str) -> Option<(&str, &str)> {
    if state.len() > MAX_TENANT_LOGIN_STATE_LENGTH || state.len() <= ATTEMPT_ID_LENGTH {
        return None;
    }
    let sep = state.as_bytes()[ATTEMPT_ID_LENGTH];
    if sep != b'-' && sep != b'.' {
        return None;
    }
    let attempt_id = &state[..ATTEMPT_ID_LENGTH];
    let nonce = &state[ATTEMPT_ID_LENGTH + 1..];
    if !is_valid_attempt_id(attempt_id) || !is_valid_state_secret(nonce) {
        return None;
    }
    Some((attempt_id, nonce))
}

fn tenant_login_cookie_name(state: &str, secure: bool) -> Option<String> {
    let (attempt_id, _) = split_tenant_login_state(state)?;
    Some(format!(
        "{}{}",
        tenant_login_cookie_prefix(secure),
        attempt_id
    ))
}

fn tenant_login_state_has_expired(state: &str) -> bool {
    let Some((attempt_id, _)) = split_tenant_login_state(state) else {
        return false;
    };
    let Ok(started_ms) = attempt_id[..13].parse::<u64>() else {
        return false;
    };
    let now_s = now_epoch_f64();
    now_s - (started_ms as f64) / 1000.0 > TENANT_LOGIN_STATE_MAX_AGE as f64
}

fn tenant_login_cookie_secret(
    binding_secret: Option<&str>,
    state: &str,
) -> Result<Option<String>, &'static str> {
    let Some((attempt_id, nonce)) = split_tenant_login_state(state) else {
        return Ok(None);
    };
    let Some(binding_secret) = binding_secret.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("INTERNAL_API_SECRET is required for hosted login state");
    };
    let canonical_state = format!("{attempt_id}-{nonce}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, binding_secret.as_bytes());
    let tag = hmac::sign(&key, canonical_state.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in tag.as_ref() {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok(Some(hex))
}

fn new_tenant_login_state(
    binding_secret: Option<&str>,
    secure: bool,
) -> Result<(String, String, String), &'static str> {
    let now_ms = (now_epoch_f64() * 1000.0) as u64;
    let attempt_id = format!("{now_ms:013}_{}", random_hex(6));
    let nonce = random_urlsafe_token(32);
    let state = format!("{attempt_id}-{nonce}");
    let secret = tenant_login_cookie_secret(binding_secret, &state)?
        .ok_or("Unable to derive tenant login cookie binding")?;
    let cookie_name = format!("{}{}", tenant_login_cookie_prefix(secure), attempt_id);
    Ok((state, cookie_name, secret))
}

fn handoff_attempt_count(raw: Option<&str>) -> u32 {
    let Some(val) = raw else { return 0 };
    let Some((count_s, started_s)) = val.split_once(':') else {
        return 0;
    };
    let Ok(count) = count_s.parse::<u32>() else {
        return 0;
    };
    let Ok(started_at) = started_s.parse::<f64>() else {
        return 0;
    };
    if now_epoch_f64() - started_at > HANDOFF_ATTEMPT_MAX_AGE {
        return 0;
    }
    count.min(HANDOFF_ATTEMPT_MAX_COUNT)
}

fn handoff_transaction_id(tenant_state: Option<&str>) -> String {
    match tenant_state.filter(|s| !s.is_empty()) {
        Some(s) => sha256_hex(s),
        None => uuid::Uuid::new_v4().simple().to_string(),
    }
}

// ---------------------------------------------------------------------------
// Shared AuthenticatedCaller + Strategy Resolution (used by auth & devices)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCredential {
    pub device_id: String,
    pub token_id: String,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedCaller {
    pub user: Value,
    pub owner_id: i64,
    pub auth_time: Option<i64>,
    pub device_credential: Option<DeviceCredential>,
    pub auth_disabled: bool,
}

/// Reject a device token for actions that require the owner signed in (`device_scope.py`).
pub fn refuse_device_credential(
    caller: &AuthenticatedCaller,
    action: &str,
) -> Result<(), Response> {
    if caller.device_credential.is_none() {
        return Ok(());
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "detail": {
                "code": "device_token_not_allowed",
                "message": format!("A device token cannot {action}. Sign in to Longhouse to do this."),
            }
        })),
    )
        .into_response())
}

/// Require a recent interactive login (`recent_login.py`).
pub fn require_recent_login(caller: &AuthenticatedCaller, action: &str) -> Result<(), Response> {
    if caller.auth_disabled {
        return Ok(());
    }
    let now = now_epoch_i64();
    if let Some(at) = caller.auth_time {
        let age = now - at;
        if (0..=RECENT_LOGIN_MAX_AGE_SECONDS).contains(&age) {
            return Ok(());
        }
    }
    Err((
        StatusCode::FORBIDDEN,
        Json(json!({
            "detail": {
                "code": "reauth_required",
                "message": format!("Sign in again to {action}. This keeps a stolen browser session from creating a permanent credential."),
            }
        })),
    )
        .into_response())
}

fn extract_bearer_header(headers: &HeaderMap) -> Option<Option<String>> {
    let raw = headers.get(header::AUTHORIZATION)?;
    let Ok(text) = raw.to_str() else {
        return Some(None);
    };
    let (scheme, rest) = text.split_once(' ').unwrap_or((text, ""));
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Some(None);
    }
    let tok = rest.trim();
    if tok.is_empty() {
        Some(None)
    } else {
        Some(Some(tok.to_string()))
    }
}

async fn resolve_dev_user(state: &AppState) -> Result<AuthenticatedCaller, Response> {
    let cfg = &state.auth_runtime.config;
    let role = if cfg.dev_admin { "ADMIN" } else { "USER" };
    let params = if cfg.single_tenant {
        let owner_email = get_owner_email(&state.auth, cfg)?;
        let is_oss = owner_email == OSS_DEFAULT_EMAIL;
        json!({
            "email": owner_email,
            "provider": if is_oss { "local" } else { "dev" },
            "provider_user_id": if is_oss { Value::String("local-user-1".into()) } else { Value::Null },
            "role": role,
            "adopt_existing": true,
            "require_email_match": false,
            "max_users": Value::Null,
            "promote_role": true,
        })
    } else {
        json!({
            "email": "dev@local",
            "provider": "dev",
            "provider_user_id": "test-user-1",
            "role": role,
            "adopt_existing": false,
            "require_email_match": false,
            "max_users": Value::Null,
            "promote_role": true,
        })
    };
    let res = state
        .catalog
        .call("auth.user.resolve_local.v2", params)
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    let user = res
        .get("user")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(catalog_auth_unavailable)?;
    let owner_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)?;
    Ok(AuthenticatedCaller {
        user,
        owner_id,
        auth_time: None,
        device_credential: None,
        auth_disabled: true,
    })
}

async fn resolve_device_caller(
    raw_token: &str,
    state: &AppState,
    touch: bool,
) -> Result<AuthenticatedCaller, Response> {
    let token_hash = sha256_hex(raw_token);
    let res = state
        .catalog
        .call(
            "auth.device.resolve.v2",
            json!({
                "token_hash": token_hash,
                "touch_last_used": touch,
                "touch_interval_seconds": DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS,
            }),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;

    if res.get("valid").and_then(Value::as_bool) != Some(true) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response());
    }
    let user = res
        .get("user")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(catalog_auth_unavailable)?;
    if user.get("is_active").and_then(Value::as_bool) == Some(false) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or revoked device token"})),
        )
            .into_response());
    }
    let owner_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)?;
    let token_obj = res
        .get("token")
        .and_then(Value::as_object)
        .ok_or_else(catalog_auth_unavailable)?;
    let token_id = token_obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(catalog_auth_unavailable)?
        .to_string();
    let device_id = token_obj
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    Ok(AuthenticatedCaller {
        user,
        owner_id,
        auth_time: None,
        device_credential: Some(DeviceCredential {
            device_id,
            token_id,
        }),
        auth_disabled: false,
    })
}

async fn resolve_cp_claims_user(
    claims: &CpTokenClaims,
    state: &AppState,
) -> Result<AuthenticatedCaller, Response> {
    let params = json!({
        "cp_user_id": claims.cp_user_id,
        "email": claims.email,
        "email_verified": claims.email_verified,
        "display_name": claims.display_name,
        "avatar_url": claims.avatar_url,
    });
    // Fast-path read check (`auth.user.get_cp.v2`).
    let fast = state
        .catalog
        .call("auth.user.get_cp.v2", params.clone())
        .await;
    if let Ok(ref res) = fast {
        if res.get("found").and_then(Value::as_bool) == Some(true)
            && res.get("sync_due").and_then(Value::as_bool) != Some(true)
        {
            if let Some(user) = res.get("user").cloned().filter(|v| v.is_object()) {
                if let Some(owner_id) = user.get("id").and_then(Value::as_i64) {
                    return Ok(AuthenticatedCaller {
                        user,
                        owner_id,
                        auth_time: claims.auth_time,
                        device_credential: None,
                        auth_disabled: false,
                    });
                }
            }
        }
    }

    let resolved = state
        .catalog
        .call("auth.user.resolve_cp.v2", params)
        .await
        .map_err(|err| {
            if err.code == "conflict" {
                let reason = err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str);
                let msg = if reason == Some("email_unverified_link") {
                    "Email must be verified"
                } else {
                    "Account link conflict"
                };
                return (StatusCode::FORBIDDEN, Json(json!({"detail": msg}))).into_response();
            }
            catalog_auth_unavailable()
        })?;

    let user = resolved
        .get("user")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(catalog_auth_unavailable)?;
    let owner_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)?;
    Ok(AuthenticatedCaller {
        user,
        owner_id,
        auth_time: claims.auth_time,
        device_credential: None,
        auth_disabled: false,
    })
}

async fn authenticate_token_value(
    token: &str,
    state: &AppState,
    touch_last_login: bool,
) -> Result<AuthenticatedCaller, Response> {
    if token.starts_with("zdt_") {
        return resolve_device_caller(token, state, touch_last_login).await;
    }

    let cfg = &state.auth_runtime.config;
    if is_hosted(&state.auth, cfg) {
        let cp_url = cfg.control_plane_url.as_deref().ok_or_else(|| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "cp_unavailable",
                        "message": "Control plane authentication is temporarily unavailable.",
                    }
                })),
            )
                .into_response()
        })?;
        let audience = hosted_instance_id(cfg)?;
        let claims = match state
            .auth_runtime
            .cp_jwks
            .verify_runtime_token(token, cp_url, &audience, &state.http)
            .await
        {
            Ok(c) => c,
            Err(CpTokenError::AuthorityUnavailable(_)) => {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "detail": {
                            "code": "cp_unavailable",
                            "message": "Control plane authentication is temporarily unavailable.",
                        }
                    })),
                )
                    .into_response());
            }
            Err(CpTokenError::Expired(c)) => {
                if !state.auth_runtime.cp_jwks.continuation.grant_allows(
                    &c.device_session_id,
                    &c.token_id,
                    c.cp_user_id,
                    None,
                ) {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"detail": "Invalid or expired token"})),
                    )
                        .into_response());
                }
                c
            }
            Err(CpTokenError::Invalid(_)) => {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"detail": "Invalid or expired token"})),
                )
                    .into_response());
            }
        };
        return resolve_cp_claims_user(&claims, state).await;
    }

    let Some(secret) = state.auth.jwt_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or expired token"})),
        )
            .into_response());
    };
    let jwt_claims = verify_session_jwt_full(token, secret, now_epoch_i64()).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid or expired token"})),
        )
            .into_response()
    })?;

    let res = state
        .catalog
        .call(
            "auth.user.get.v2",
            json!({
                "user_id": jwt_claims.owner_id,
                "touch_last_login": touch_last_login,
            }),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    if res.get("found").and_then(Value::as_bool) != Some(true) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "User not found or inactive"})),
        )
            .into_response());
    }
    let user = res
        .get("user")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(catalog_auth_unavailable)?;
    if user.get("is_active").and_then(Value::as_bool) == Some(false) {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "User not found or inactive"})),
        )
            .into_response());
    }
    Ok(AuthenticatedCaller {
        user,
        owner_id: jwt_claims.owner_id,
        auth_time: jwt_claims.auth_time,
        device_credential: None,
        auth_disabled: false,
    })
}

/// Full user authentication matching FastAPI `get_current_user` (accepts Bearer JWT,
/// `Bearer zdt_...`, browser session cookie, or `AUTH_DISABLED`).
pub async fn authenticate_user(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
    touch_last_login: bool,
) -> Result<AuthenticatedCaller, Response> {
    if state.auth.auth_disabled {
        return resolve_dev_user(state).await;
    }
    let token = match extract_bearer_header(headers) {
        Some(Some(tok)) => tok,
        Some(None) => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Missing bearer token or session cookie"})),
            )
                .into_response());
        }
        None => {
            let secure =
                request_cookie_secure(headers, peer, &state.auth, &state.auth_runtime.config);
            extract_cookie(headers, session_cookie_name(secure)).ok_or_else(|| {
                (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"detail": "Missing bearer token or session cookie"})),
                )
                    .into_response()
            })?
        }
    };
    let caller = authenticate_token_value(&token, state, touch_last_login).await?;
    if caller.device_credential.is_none() {
        crate::funnel::authenticated();
    }
    Ok(caller)
}

/// Browser-session authentication matching `get_optional_browser_user` in `browser_auth.py`.
///
/// Key subtle behavior mirrored from `browser_auth.py`:
/// - `Authorization` header is terminal (no fallback to cookies).
/// - In self-hosted mode, `Authorization: Bearer <hs256>` is NOT accepted on `/api/auth/verify`
///   and `/api/auth/status` (only `zdt_` device tokens or the session cookie); in hosted mode
///   CP RS256 bearer tokens ARE accepted.
/// - Propagates 503 (`cp_unavailable` / `catalog_unavailable`) rather than swallowing into unauth.
async fn authenticate_browser_optional(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
) -> Result<Option<AuthenticatedCaller>, Response> {
    if state.auth.auth_disabled {
        return resolve_dev_user(state).await.map(Some);
    }

    if let Some(maybe_bearer) = extract_bearer_header(headers) {
        let Some(bearer) = maybe_bearer else {
            return Ok(None);
        };
        if !bearer.starts_with("zdt_") && !is_hosted(&state.auth, &state.auth_runtime.config) {
            return Ok(None);
        }
        return match authenticate_token_value(&bearer, state, false).await {
            Ok(caller) => Ok(Some(caller)),
            Err(resp) if resp.status() == StatusCode::SERVICE_UNAVAILABLE => Err(resp),
            Err(_) => Ok(None),
        };
    }

    let secure = request_cookie_secure(headers, peer, &state.auth, &state.auth_runtime.config);
    let Some(session_cookie) = extract_cookie(headers, session_cookie_name(secure)) else {
        return Ok(None);
    };
    match authenticate_token_value(&session_cookie, state, false).await {
        Ok(caller) => Ok(Some(caller)),
        Err(resp) if resp.status() == StatusCode::SERVICE_UNAVAILABLE => Err(resp),
        Err(_) => Ok(None),
    }
}

fn catalog_auth_unavailable() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "detail": {
                "code": "catalog_unavailable",
                "message": "Catalog authentication is temporarily unavailable.",
            }
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Local session issuance (access + refresh cookies + TokenOut)
// ---------------------------------------------------------------------------

async fn issue_local_session(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
    user: &Value,
    display_name_override: Option<&str>,
    avatar_url_override: Option<&str>,
) -> Result<Response, Response> {
    let secret = state
        .auth
        .jwt_secret
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "JWT_SECRET is not configured"})),
            )
                .into_response()
        })?;
    let user_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)?;
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let display_name =
        display_name_override.or_else(|| user.get("display_name").and_then(Value::as_str));
    let avatar_url = avatar_url_override.or_else(|| user.get("avatar_url").and_then(Value::as_str));

    let access_token = issue_access_token(
        secret,
        user_id,
        email,
        display_name,
        avatar_url,
        ACCESS_TOKEN_LIFETIME_SECS,
        true,
    );

    let raw_rt = random_urlsafe_token(32);
    let now = Utc::now();
    let family_id = uuid::Uuid::new_v4().simple().to_string();
    let abs_exp = now + ChronoDuration::days(REFRESH_ABSOLUTE_LIFETIME_DAYS);
    let idle_exp = now + ChronoDuration::days(REFRESH_IDLE_LIFETIME_DAYS);

    let created = state
        .catalog
        .call(
            "auth.refresh.create.v2",
            json!({
                "user_id": user_id,
                "token_hash": sha256_hex(&raw_rt),
                "family_id": family_id,
                "parent_id": Value::Null,
                "created_at": now.to_rfc3339(),
                "absolute_expires_at": abs_exp.to_rfc3339(),
                "idle_expires_at": idle_exp.to_rfc3339(),
            }),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;

    let ok = created.get("created").and_then(Value::as_bool) == Some(true)
        || created.get("exact_replay").and_then(Value::as_bool) == Some(true);
    if !ok {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Catalog refresh issuance failed"})),
        )
            .into_response());
    }

    let secure = request_cookie_secure(headers, peer, &state.auth, &state.auth_runtime.config);
    let mut resp = (
        StatusCode::OK,
        Json(json!({
            "access_token": access_token,
            "token_type": "bearer",
            "expires_in": ACCESS_TOKEN_LIFETIME_SECS,
        })),
    )
        .into_response();
    append_set_session_cookie(
        resp.headers_mut(),
        &access_token,
        ACCESS_TOKEN_LIFETIME_SECS,
        secure,
    );
    append_set_refresh_cookie(
        resp.headers_mut(),
        &raw_rt,
        LOCAL_REFRESH_COOKIE_MAX_AGE,
        secure,
    );
    set_no_store_headers(resp.headers_mut(), true);
    Ok(resp)
}

// ---------------------------------------------------------------------------
// Password verification & local password user resolution
// ---------------------------------------------------------------------------

async fn verify_password_attempt(
    password: String,
    plain_password: String,
    password_hash: String,
) -> Result<bool, Response> {
    if password_hash.is_empty() {
        return Ok(constant_time_eq(
            password.as_bytes(),
            plain_password.as_bytes(),
        ));
    }
    if password_hash.starts_with("pbkdf2_sha256$") {
        let res =
            tokio::task::spawn_blocking(move || verify_pbkdf2_sha256(&password, &password_hash))
                .await
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"detail": "Password verification worker failed"})),
                    )
                        .into_response()
                })?;
        return res.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Invalid LONGHOUSE_PASSWORD_HASH format"})),
            )
                .into_response()
        });
    }
    if password_hash.starts_with("$argon2") {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "argon2 is not supported in Rust runtime; use pbkdf2_sha256$"})),
        )
            .into_response());
    }
    if password_hash.starts_with("$2") {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "bcrypt is not supported in Rust runtime; use pbkdf2_sha256$"})),
        )
            .into_response());
    }
    Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": "Unsupported LONGHOUSE_PASSWORD_HASH format"})),
    )
        .into_response())
}

async fn resolve_password_user(state: &AppState) -> Result<Value, Response> {
    let cfg = &state.auth_runtime.config;
    if cfg.single_tenant && !cfg.testing {
        let owner_email = get_owner_email(&state.auth, cfg)?.trim().to_ascii_lowercase();
        let owner_email_explicit = cfg.owner_email.is_some();
        let res = state
            .catalog
            .call(
                "auth.user.resolve_local.v2",
                json!({
                    "email": owner_email,
                    "provider": "password",
                    "provider_user_id": Value::Null,
                    "role": "ADMIN",
                    "adopt_existing": !owner_email_explicit,
                    "require_email_match": owner_email_explicit,
                    "max_users": Value::Null,
                    "promote_role": false,
                }),
            )
            .await
            .map_err(|err| {
                if err.code == "conflict" {
                    let msg = if owner_email_explicit {
                        "Password auth is bound to the configured owner. Existing user does not match OWNER_EMAIL."
                    } else {
                        "Single-tenant owner email does not match"
                    };
                    return (StatusCode::CONFLICT, Json(json!({"detail": msg}))).into_response();
                }
                catalog_auth_unavailable()
            })?;
        return res
            .get("user")
            .cloned()
            .filter(|v| v.is_object())
            .ok_or_else(catalog_auth_unavailable);
    }

    let res = state
        .catalog
        .call(
            "auth.user.resolve_local.v2",
            json!({
                "email": "local@longhouse",
                "provider": "password",
                "provider_user_id": Value::Null,
                "role": "USER",
                "adopt_existing": false,
                "require_email_match": false,
                "max_users": Value::Null,
                "promote_role": false,
            }),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    res.get("user")
        .cloned()
        .filter(|v| v.is_object())
        .ok_or_else(catalog_auth_unavailable)
}

// ---------------------------------------------------------------------------
// Hosted Control-Plane HTTP relay helpers (exact parity with auth_sso.py)
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct CpCallError {
    status: StatusCode,
    detail: Value,
    retry_after: Option<String>,
}

impl CpCallError {
    fn contract(msg: &str) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: json!({"code": "cp_contract_invalid", "message": msg}),
            retry_after: None,
        }
    }

    fn unavailable(msg: &str) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: json!({"code": "cp_unavailable", "message": msg}),
            retry_after: None,
        }
    }

    fn code(&self) -> Option<&str> {
        self.detail.get("code").and_then(Value::as_str)
    }

    fn is_transient_handoff(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
            || matches!(
                self.code(),
                Some("cp_unavailable" | "cp_contract_invalid" | "tenant_internal_auth_failed")
            )
    }

    fn is_cp_outage(&self) -> bool {
        if self.code() == Some("cp_contract_invalid") {
            return false;
        }
        self.status.as_u16() >= 500 || self.code() == Some("cp_unavailable")
    }

    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(json!({"detail": self.detail}))).into_response();
        if let Some(ra) = self.retry_after {
            if let Ok(v) = HeaderValue::from_str(&ra) {
                resp.headers_mut().insert(header::RETRY_AFTER, v);
            }
        }
        resp
    }
}

fn parse_rfc3339_utc(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S") {
        return Some(Utc.from_utc_datetime(&naive));
    }
    None
}

fn hosted_refresh_cookie_max_age(payload: &Value) -> Result<i64, CpCallError> {
    let raw_expiry = payload
        .get("refresh_token_expires_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CpCallError::contract("Control plane returned no refresh expiry."))?;
    let expires_at = parse_rfc3339_utc(raw_expiry).ok_or_else(|| {
        CpCallError::contract("Control plane returned an invalid refresh expiry.")
    })?;
    let remaining = (expires_at - Utc::now()).num_seconds();
    if remaining <= 0 {
        return Err(CpCallError::contract(
            "Control plane returned an elapsed refresh expiry.",
        ));
    }
    Ok(remaining.min(HOSTED_REFRESH_COOKIE_MAX_AGE))
}

fn normalize_runtime_payload(data: &Value) -> Result<Value, CpCallError> {
    let obj = data
        .as_object()
        .ok_or_else(|| CpCallError::contract("Control plane response was not a JSON object"))?;
    let raw_exp = obj
        .get("expires_in")
        .filter(|v| !v.is_boolean() && !v.is_null())
        .ok_or_else(|| CpCallError::contract("Control plane response missing expiry"))?;
    let expires_in = raw_exp
        .as_i64()
        .or_else(|| raw_exp.as_f64().map(|f| f as i64))
        .or_else(|| raw_exp.as_str().and_then(|s| s.parse::<i64>().ok()))
        .ok_or_else(|| CpCallError::contract("Control plane response has an invalid expiry"))?;
    if expires_in <= 0 {
        return Err(CpCallError::contract(
            "Control plane response has an invalid expiry",
        ));
    }
    let runtime_token = obj
        .get("runtime_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 16_384)
        .ok_or_else(|| CpCallError::contract("Control plane response missing token"))?;
    let refresh_token = obj
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= MAX_NATIVE_REFRESH_TOKEN_LENGTH)
        .ok_or_else(|| CpCallError::contract("Control plane response missing refresh token"))?;
    let refresh_expires_at = obj
        .get("refresh_token_expires_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 128)
        .ok_or_else(|| CpCallError::contract("Control plane response missing refresh expiry"))?;
    let parsed_refresh = parse_rfc3339_utc(refresh_expires_at).ok_or_else(|| {
        CpCallError::contract("Control plane response has an invalid refresh expiry")
    })?;
    if parsed_refresh <= Utc::now() {
        return Err(CpCallError::contract(
            "Control plane response has an elapsed refresh expiry",
        ));
    }
    let token_type = obj
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("bearer");
    if !token_type.eq_ignore_ascii_case("bearer") {
        return Err(CpCallError::contract(
            "Control plane response has an invalid token type",
        ));
    }
    let mut out = json!({
        "runtime_token": runtime_token,
        "expires_in": expires_in,
        "refresh_token": refresh_token,
        "refresh_token_expires_at": refresh_expires_at,
    });
    if let Some(dsid) = obj
        .get("device_session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out["device_session_id"] = json!(dsid);
    }
    Ok(out)
}

async fn validate_runtime_payload(
    mut payload: Value,
    cp_url: &str,
    audience: &str,
    state: &AppState,
) -> Result<Value, CpCallError> {
    let runtime_token = payload
        .get("runtime_token")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let claims = state
        .auth_runtime
        .cp_jwks
        .verify_runtime_token(&runtime_token, cp_url, audience, &state.http)
        .await
        .map_err(|err| match err {
            CpTokenError::AuthorityUnavailable(_) => {
                CpCallError::unavailable("Control plane authentication is temporarily unavailable.")
            }
            CpTokenError::Expired(_) | CpTokenError::Invalid(_) => {
                CpCallError::contract("Control plane returned an invalid runtime token.")
            }
        })?;

    if let Some(expected_sid) = payload.get("device_session_id").and_then(Value::as_str) {
        if expected_sid != claims.device_session_id {
            return Err(CpCallError::contract(
                "Control plane runtime session binding changed.",
            ));
        }
    }
    let remaining = claims.expires_at - now_epoch_i64();
    let payload_exp = payload
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if remaining <= 0 || payload_exp <= 0 {
        return Err(CpCallError::contract(
            "Control plane returned an expired runtime token.",
        ));
    }
    payload["expires_in"] = json!(payload_exp.min(remaining));
    payload["device_session_id"] = json!(claims.device_session_id);

    if let Some(rt) = payload.get("refresh_token").and_then(Value::as_str) {
        let rt_exp = payload
            .get("refresh_token_expires_at")
            .and_then(Value::as_str);
        state.auth_runtime.cp_jwks.continuation.remember(
            rt,
            &runtime_token,
            &claims.device_session_id,
            &claims.token_id,
            claims.cp_user_id,
            rt_exp,
            None,
        );
    }
    Ok(payload)
}

async fn map_cp_error_response(resp: reqwest::Response, default_msg: &str) -> CpCallError {
    let raw_status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = resp.json::<Value>().await.ok();
    let detail = body.as_ref().and_then(|b| b.get("detail")).cloned();
    if detail
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        == Some("tenant_internal_auth_failed")
    {
        return CpCallError::unavailable("Control plane authentication is unavailable.");
    }
    let mapped_status = match raw_status {
        502 | 504 => StatusCode::SERVICE_UNAVAILABLE,
        other => StatusCode::from_u16(other).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
    };
    CpCallError {
        status: mapped_status,
        detail: detail.unwrap_or_else(|| json!(default_msg)),
        retry_after,
    }
}

#[allow(clippy::too_many_arguments)]
async fn exchange_handoff_code(
    state: &AppState,
    cp_url: &str,
    code: &str,
    tenant: &str,
    tenant_state: Option<&str>,
    code_verifier: Option<&str>,
    client: Option<&str>,
    transaction_id: Option<&str>,
) -> Result<Value, CpCallError> {
    if code.is_empty()
        || code.len() > 256
        || !code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(CpCallError {
            status: StatusCode::BAD_REQUEST,
            detail: json!("Invalid handoff code"),
            retry_after: None,
        });
    }
    let mut body = json!({"code": code, "tenant": tenant});
    if let Some(ts) = tenant_state.filter(|s| !s.is_empty()) {
        body["tenant_state"] = json!(ts);
    }
    if let Some(cv) = code_verifier.filter(|s| !s.is_empty()) {
        body["code_verifier"] = json!(cv);
    }
    if let Some(c) = client.filter(|s| !s.is_empty()) {
        body["client"] = json!(c);
    }

    let Some(secret) = internal_api_secret(state) else {
        return Err(CpCallError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: json!("INTERNAL_API_SECRET is not configured"),
            retry_after: None,
        });
    };
    let url = format!(
        "{}/api/identity/exchange-handoff",
        cp_url.trim_end_matches('/')
    );
    let mut req = state
        .http
        .post(&url)
        .header("X-Internal-Token", secret)
        .json(&body)
        .timeout(Duration::from_secs(10));
    if let Some(tx) = transaction_id {
        req = req.header("X-Longhouse-Auth-Transaction", tx);
    }
    let resp = req.send().await.map_err(|_| CpCallError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        detail: json!("Control plane handoff exchange failed"),
        retry_after: None,
    })?;
    if resp.status().as_u16() >= 400 {
        return Err(map_cp_error_response(resp, "Control plane rejected handoff").await);
    }
    let raw_json: Value = resp
        .json()
        .await
        .map_err(|_| CpCallError::contract("Control plane response was not valid JSON"))?;
    let normalized = normalize_runtime_payload(&raw_json)?;
    validate_runtime_payload(normalized, cp_url, tenant, state).await
}

#[allow(clippy::too_many_arguments)]
async fn exchange_handoff_with_retry(
    state: &AppState,
    cp_url: &str,
    code: &str,
    tenant: &str,
    tenant_state: Option<&str>,
    code_verifier: Option<&str>,
    client: Option<&str>,
    transaction_id: Option<&str>,
) -> Result<Value, CpCallError> {
    for attempt in 0..2 {
        match exchange_handoff_code(
            state,
            cp_url,
            code,
            tenant,
            tenant_state,
            code_verifier,
            client,
            transaction_id,
        )
        .await
        {
            Ok(v) => return Ok(v),
            Err(err) if attempt == 0 && err.is_transient_handoff() => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(err) => return Err(err),
        }
    }
    Err(CpCallError::unavailable("handoff exchange retry exhausted"))
}

async fn refresh_through_control_plane(
    state: &AppState,
    cp_url: &str,
    tenant: &str,
    refresh_token: &str,
) -> Result<Value, CpCallError> {
    let tx_id = uuid::Uuid::new_v4().simple().to_string();
    let url = format!(
        "{}/api/identity/refresh-native-session",
        cp_url.trim_end_matches('/')
    );
    let Some(secret) = internal_api_secret(state) else {
        return Err(CpCallError::unavailable(
            "INTERNAL_API_SECRET is not configured",
        ));
    };
    let resp = state
        .http
        .post(&url)
        .header("X-Internal-Token", secret)
        .header("X-Longhouse-Auth-Transaction", &tx_id)
        .json(&json!({"refresh_token": refresh_token, "tenant": tenant}))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| CpCallError::unavailable("Control plane native session refresh failed."))?;
    if resp.status().as_u16() >= 400 {
        return Err(map_cp_error_response(resp, "Control plane rejected native refresh").await);
    }
    let raw_json: Value = resp
        .json()
        .await
        .map_err(|_| CpCallError::contract("Control plane response was not valid JSON"))?;
    let normalized = normalize_runtime_payload(&raw_json)?;
    validate_runtime_payload(normalized, cp_url, tenant, state).await
}

async fn refresh_native_session_payload(
    state: &AppState,
    cp_url: &str,
    tenant: &str,
    refresh_token: &str,
) -> Result<Value, CpCallError> {
    match refresh_through_control_plane(state, cp_url, tenant, refresh_token).await {
        Ok(v) => Ok(v),
        Err(err) => {
            if err.is_cp_outage() {
                if let Some(continued) = state
                    .auth_runtime
                    .cp_jwks
                    .continuation
                    .continue_session(refresh_token, None)
                {
                    return Ok(continued);
                }
            } else if (400..500).contains(&err.status.as_u16())
                && err.status != StatusCode::NOT_FOUND
            {
                state
                    .auth_runtime
                    .cp_jwks
                    .continuation
                    .forget(Some(refresh_token), None, true);
            }
            Err(err)
        }
    }
}

async fn revoke_native_session_payload(
    state: &AppState,
    cp_url: Option<&str>,
    tenant: &str,
    refresh_token: Option<&str>,
    revoke_authority: bool,
    orphan_cleanup: bool,
    strict: bool,
) -> Result<bool, CpCallError> {
    if let Some(rt) = refresh_token.filter(|s| !s.is_empty()) {
        // Logout ends outage continuation immediately, even while CP is down.
        state
            .auth_runtime
            .cp_jwks
            .continuation
            .forget(Some(rt), None, false);
    }
    let (Some(cp_url), Some(rt)) = (cp_url, refresh_token.filter(|s| !s.is_empty())) else {
        if strict && cp_url.is_none() {
            return Err(CpCallError {
                status: StatusCode::NOT_FOUND,
                detail: json!({"code": "cp_unavailable"}),
                retry_after: None,
            });
        }
        return Ok(false);
    };
    let tx_id = uuid::Uuid::new_v4().simple().to_string();
    let mut payload = json!({"tenant": tenant, "refresh_token": rt});
    if orphan_cleanup {
        payload["orphan_cleanup"] = json!(true);
    }
    if revoke_authority {
        payload["revoke_authority"] = json!(true);
    }
    let url = format!(
        "{}/api/identity/revoke-native-session",
        cp_url.trim_end_matches('/')
    );
    let Some(secret) = internal_api_secret(state) else {
        if strict {
            return Err(CpCallError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!({"code": "auth_misconfigured"}),
                retry_after: None,
            });
        }
        return Ok(false);
    };
    let resp = match state
        .http
        .post(&url)
        .header("X-Internal-Token", secret)
        .header("X-Longhouse-Auth-Transaction", &tx_id)
        .json(&payload)
        .timeout(Duration::from_secs(5))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => {
            if strict {
                return Err(CpCallError {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    detail: json!({"code": "cp_unavailable"}),
                    retry_after: None,
                });
            }
            return Ok(false);
        }
    };

    if resp.status() != StatusCode::OK {
        if strict && resp.status() == StatusCode::CONFLICT {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(detail) = body.get("detail") {
                    if detail.get("code").and_then(Value::as_str)
                        == Some("revocation_not_authorized")
                    {
                        return Err(CpCallError {
                            status: StatusCode::CONFLICT,
                            detail: detail.clone(),
                            retry_after: None,
                        });
                    }
                }
            }
        }
        if strict {
            return Err(CpCallError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!({"code": "cp_unavailable"}),
                retry_after: None,
            });
        }
        return Ok(false);
    }

    let ok = resp
        .json::<Value>()
        .await
        .ok()
        .and_then(|b| b.get("status").and_then(Value::as_str).map(|s| s == "ok"))
        .unwrap_or(false);
    if !ok {
        if strict {
            return Err(CpCallError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!({"code": "cp_unavailable"}),
                retry_after: None,
            });
        }
        return Ok(false);
    }
    Ok(true)
}

async fn best_effort_revoke_handoff(
    state: &AppState,
    cp_url: &str,
    tenant: &str,
    refresh_token: Option<&str>,
    orphan_cleanup: bool,
    transaction_id: Option<&str>,
) {
    let revoked = revoke_native_session_payload(
        state,
        Some(cp_url),
        tenant,
        refresh_token,
        false,
        orphan_cleanup,
        false,
    )
    .await
    .unwrap_or(false);
    if revoked {
        return;
    }
    let Some(tx) = transaction_id.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let url = format!(
        "{}/api/identity/revoke-handoff-session",
        cp_url.trim_end_matches('/')
    );
    let Some(secret) = internal_api_secret(state) else {
        return;
    };
    let _ = state
        .http
        .post(&url)
        .header("X-Internal-Token", secret)
        .header("X-Longhouse-Auth-Transaction", tx)
        .json(&json!({"tenant": tenant, "transaction_id": tx}))
        .timeout(Duration::from_secs(5))
        .send()
        .await;
}

fn redirect_response(location: &str, status: StatusCode) -> Response {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = status;
    if let Ok(val) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, val);
    }
    resp
}

fn handoff_failure_redirect(
    return_to: Option<&str>,
    error: &str,
    clear_login_state: bool,
    tenant_state: Option<&str>,
    retry_after: Option<&str>,
) -> Response {
    let safe_return = normalize_local_return_to(return_to).unwrap_or_else(|| "/timeline".into());
    let loc = format!(
        "/login?return_to={}&auth_error={}",
        percent_encode(&safe_return),
        percent_encode(error)
    );
    let mut resp = redirect_response(&loc, StatusCode::SEE_OTHER);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    if let Some(ra) = retry_after {
        if let Ok(v) = HeaderValue::from_str(ra) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    if clear_login_state {
        if let Some(ts) = tenant_state {
            if let Some(cookie_name) = tenant_login_cookie_name(ts, true) {
                append_cookie_header(
                    resp.headers_mut(),
                    format_delete_cookie(&cookie_name, "/", true, true),
                );
            }
        }
    }
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(tenant_handoff_attempt_cookie_name(true), "/", true, true),
    );
    resp
}

fn refresh_failure_response(secure: bool, status: StatusCode, detail: Value) -> Response {
    let mut resp = (status, Json(json!({"detail": detail}))).into_response();
    append_clear_session_cookie(resp.headers_mut(), secure);
    append_clear_refresh_cookie(resp.headers_mut(), secure);
    set_no_store_headers(resp.headers_mut(), true);
    resp
}

// ---------------------------------------------------------------------------
// Request / Query DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct PasswordLoginRequest {
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct GoogleLoginRequest {
    pub id_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LogoutQuery {
    #[serde(default)]
    pub everywhere: bool,
}

#[derive(Debug, Deserialize)]
pub struct StartHandoffQuery {
    pub tenant: Option<String>,
    pub return_to: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AcceptHandoffQuery {
    pub code: Option<String>,
    pub return_to: Option<String>,
    pub tenant_state: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct NativeHandoffRequest {
    pub code: String,
    pub tenant_state: String,
    pub code_verifier: String,
}

#[derive(Debug, Deserialize)]
pub struct NativeRefreshRequest {
    pub refresh_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeRevokeRequest {
    pub refresh_token: String,
    #[serde(default)]
    pub revoke_authority: bool,
}

// ---------------------------------------------------------------------------
// Route handlers
// ---------------------------------------------------------------------------

/// `GET /api/auth/methods`
pub async fn get_auth_methods_handler(State(state): State<AppState>) -> Response {
    let cfg = &state.auth_runtime.config;
    let cp_url = cfg.control_plane_url.as_deref();
    let hosted = cp_url.is_some() || state.auth.control_plane_auth;
    let sso_login_url = if let Some(base) = cp_url {
        let tenant = match hosted_instance_id(cfg) {
            Ok(t) => t,
            Err(resp) => return resp,
        };
        Some(format!(
            "{base}/auth/start?tenant={}",
            percent_encode(&tenant)
        ))
    } else {
        None
    };

    let body = json!({
        "google": cfg.google_client_id.is_some() && !hosted,
        "password": cfg.password_auth_configured() && !hosted,
        "sso": hosted,
        "sso_url": cp_url,
        "sso_login_url": sso_login_url,
    });
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    set_no_store_headers(resp.headers_mut(), true);
    resp
}

/// `GET /api/auth/status`
pub async fn auth_status_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let caller = match authenticate_browser_optional(&headers, peer, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let body = match caller {
        None => json!({"authenticated": false, "user": Value::Null}),
        Some(c) => {
            let access_expires_in = if headers.contains_key(header::AUTHORIZATION) {
                Value::Null
            } else {
                let secure =
                    request_cookie_secure(&headers, peer, &state.auth, &state.auth_runtime.config);
                extract_cookie(&headers, session_cookie_name(secure))
                    .and_then(|tok| unverified_token_expiry(&tok))
                    .map(|exp| json!((exp - now_epoch_i64()).max(0)))
                    .unwrap_or(Value::Null)
            };
            json!({
                "authenticated": true,
                "access_expires_in": access_expires_in,
                "user": {
                    "id": c.user.get("id").cloned().unwrap_or(Value::Null),
                    "email": c.user.get("email").cloned().unwrap_or(Value::Null),
                    "display_name": c.user.get("display_name").cloned().unwrap_or(Value::Null),
                    "avatar_url": c.user.get("avatar_url").cloned().unwrap_or(Value::Null),
                    "is_active": c.user.get("is_active").cloned().unwrap_or(json!(true)),
                    "email_verified": c.user.get("email_verified").cloned().unwrap_or(json!(true)),
                    "created_at": c.user.get("created_at").cloned().unwrap_or(Value::Null),
                    "last_login": c.user.get("last_login").cloned().unwrap_or(Value::Null),
                    "prefs": c.user.get("prefs").cloned().unwrap_or(Value::Null),
                    "role": c.user.get("role").cloned().unwrap_or(json!("USER")),
                }
            })
        }
    };
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    set_no_store_headers(resp.headers_mut(), true);
    resp
}

/// `GET /api/auth/verify`
pub async fn verify_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let has_auth_hdr = headers.contains_key(header::AUTHORIZATION);
    match authenticate_browser_optional(&headers, peer, &state).await {
        Ok(Some(_)) => {
            let mut resp = StatusCode::NO_CONTENT.into_response();
            set_no_store_headers(resp.headers_mut(), true);
            resp
        }
        Ok(None) => {
            let detail = if !state.auth.auth_disabled && has_auth_hdr {
                "Invalid or expired authorization credential"
            } else {
                "Not authenticated"
            };
            (StatusCode::UNAUTHORIZED, Json(json!({"detail": detail}))).into_response()
        }
        Err(resp) => resp,
    }
}

/// `POST /api/auth/password`
pub async fn password_login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<PasswordLoginRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth, cfg) {
        return resp;
    }
    if is_hosted(&state.auth, cfg) {
        return (
            StatusCode::GONE,
            Json(json!({"detail": "Hosted local password login is disabled"})),
        )
            .into_response();
    }
    let plain = cfg.longhouse_password.clone();
    let hash = cfg.longhouse_password_hash.clone();
    if plain.is_empty() && hash.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password auth not configured"})),
        )
            .into_response();
    }

    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Some(retry_after) = state
        .auth_runtime
        .password_limiter
        .check_and_reserve(&client_ip)
    {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many password attempts. Try again later."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let password_ok = match verify_password_attempt(body.password, plain, hash).await {
        Ok(ok) => ok,
        Err(resp) => {
            state
                .auth_runtime
                .password_limiter
                .release_attempt(&client_ip);
            return resp;
        }
    };
    if !password_ok {
        state
            .auth_runtime
            .password_limiter
            .record_failure(&client_ip);
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid password"})),
        )
            .into_response();
    }
    state
        .auth_runtime
        .password_limiter
        .release_attempt(&client_ip);
    state
        .auth_runtime
        .password_limiter
        .clear_failures(&client_ip);

    let user = match resolve_password_user(&state).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let dn = user
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Local User");
    match issue_local_session(&headers, peer, &state, &user, Some(dn), None).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

/// `POST /api/auth/cli-login`
pub async fn cli_login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<PasswordLoginRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if is_hosted(&state.auth, cfg) {
        return (
            StatusCode::GONE,
            Json(json!({"detail": "Hosted local CLI login is disabled"})),
        )
            .into_response();
    }
    let plain = cfg.longhouse_password.clone();
    let hash = cfg.longhouse_password_hash.clone();
    if plain.is_empty() && hash.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Password auth not configured"})),
        )
            .into_response();
    }

    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Some(retry_after) = state
        .auth_runtime
        .password_limiter
        .check_and_reserve(&client_ip)
    {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many password attempts. Try again later."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let password_ok = match verify_password_attempt(body.password, plain, hash).await {
        Ok(ok) => ok,
        Err(resp) => {
            state
                .auth_runtime
                .password_limiter
                .release_attempt(&client_ip);
            return resp;
        }
    };
    if !password_ok {
        state
            .auth_runtime
            .password_limiter
            .record_failure(&client_ip);
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Invalid password"})),
        )
            .into_response();
    }
    state
        .auth_runtime
        .password_limiter
        .release_attempt(&client_ip);
    state
        .auth_runtime
        .password_limiter
        .clear_failures(&client_ip);

    let user = match resolve_password_user(&state).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let Some(secret) = state.auth.jwt_secret.as_deref().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "JWT_SECRET is not configured"})),
        )
            .into_response();
    };
    let user_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let token = issue_access_token(
        secret,
        user_id,
        email,
        None,
        None,
        CLI_TOKEN_LIFETIME_SECS,
        true,
    );
    (StatusCode::OK, Json(json!({"token": token}))).into_response()
}

/// `POST /api/auth/google`
pub async fn google_sign_in_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<GoogleLoginRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    let ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Some(ra) = state.auth_runtime.route_limiter.check(
        &format!("auth-google:ip:{ip}"),
        20,
        60,
        state.auth.auth_disabled,
    ) {
        return rate_limited_response(ra);
    }
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth, cfg) {
        return resp;
    }
    if is_hosted(&state.auth, cfg) {
        return (
            StatusCode::GONE,
            Json(json!({"detail": "Hosted local Google login is disabled"})),
        )
            .into_response();
    }
    let Some(raw_token) = body.id_token.as_deref().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "id_token must be provided"})),
        )
            .into_response();
    };
    let Some(client_id) = cfg.google_client_id.as_deref() else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "GOOGLE_CLIENT_ID not set"})),
        )
            .into_response();
    };

    let claims = match state
        .auth_runtime
        .google_jwks
        .verify_id_token(raw_token, client_id, &state.http)
        .await
    {
        Ok(c) => c,
        Err(GoogleTokenError::KeysUnavailable(_)) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "Google signing keys are temporarily unavailable"})),
            )
                .into_response();
        }
        Err(GoogleTokenError::Invalid(msg)) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": format!("Invalid Google token: {msg}")})),
            )
                .into_response();
        }
    };
    if claims.email_verified != Some(true) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Google email not verified"})),
        )
            .into_response();
    }
    let Some(email) = claims.email.as_deref().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Google token missing email claim"})),
        )
            .into_response();
    };

    let st = cfg.single_tenant;
    let testing = cfg.testing;
    if st && !testing {
        let owner_email = match get_owner_email(&state.auth, cfg) {
            Ok(e) => e,
            Err(resp) => return resp,
        };
        if !email.trim().eq_ignore_ascii_case(owner_email.trim()) {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({"detail": "This Zerg instance is configured for a specific owner. Sign-in with the owner email."})),
            )
                .into_response();
        }
    }

    let email_lc = email.to_ascii_lowercase();
    let is_admin = cfg.admin_emails.iter().any(|a| a == &email_lc);
    let max_users: Option<i64> = if !testing && !is_admin && !st {
        Some(cfg.max_users)
    } else {
        None
    };

    let resolved = match state
        .catalog
        .call(
            "auth.user.resolve_local.v2",
            json!({
                "email": email,
                "provider": "google",
                "provider_user_id": claims.sub,
                "role": if is_admin { "ADMIN" } else { "USER" },
                "adopt_existing": false,
                "require_email_match": st && !testing,
                "max_users": max_users,
                "promote_role": is_admin,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) if err.code == "conflict" => {
            return if st {
                (
                    StatusCode::CONFLICT,
                    Json(json!({"detail": "Single-tenant mode: instance already has an owner. Cannot create additional users."})),
                )
                    .into_response()
            } else {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({"detail": "Sign-ups disabled: user limit reached"})),
                )
                    .into_response()
            };
        }
        Err(_) => return catalog_auth_unavailable(),
    };
    let Some(user) = resolved.get("user").filter(|v| v.is_object()) else {
        return catalog_auth_unavailable();
    };
    match issue_local_session(&headers, peer, &state, user, None, None).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

/// `POST /api/auth/dev-login`
pub async fn dev_login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    if !state.auth.auth_disabled {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Dev login only available when AUTH_DISABLED=1"})),
        )
            .into_response();
    }
    let resolved = match state
        .catalog
        .call(
            "auth.user.resolve_local.v2",
            json!({
                "email": "dev@local",
                "provider": "dev",
                "provider_user_id": "dev-user-1",
                "role": "ADMIN",
                "adopt_existing": false,
                "require_email_match": false,
                "max_users": Value::Null,
                "promote_role": true,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_auth_unavailable(),
    };
    let Some(user) = resolved.get("user").filter(|v| v.is_object()) else {
        return catalog_auth_unavailable();
    };
    let dn = user
        .get("display_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Dev User");
    match issue_local_session(&headers, peer, &state, user, Some(dn), None).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

/// `POST /api/auth/service-login`
pub async fn service_login_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if is_hosted(&state.auth, cfg) {
        return (
            StatusCode::GONE,
            Json(json!({"detail": "Hosted local service login is disabled"})),
        )
            .into_response();
    }
    let provided = headers
        .get("x-service-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected = cfg.smoke_test_secret.as_str();
    if expected.is_empty() || !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return (StatusCode::FORBIDDEN, Json(json!({"detail": "Forbidden"}))).into_response();
    }
    let run_id = headers
        .get("x-smoke-run-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let display_name = if run_id.is_empty() {
        "Smoke Test".to_string()
    } else {
        let truncated: String = run_id.chars().take(20).collect();
        format!("Smoke Test ({truncated})")
    };

    let resolved = match state
        .catalog
        .call(
            "auth.user.resolve_local.v2",
            json!({
                "email": "smoke@service.local",
                "provider": "service",
                "provider_user_id": "smoke-test",
                "role": "USER",
                "adopt_existing": false,
                "require_email_match": false,
                "max_users": Value::Null,
                "promote_role": false,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_auth_unavailable(),
    };
    let Some(user) = resolved.get("user").filter(|v| v.is_object()) else {
        return catalog_auth_unavailable();
    };
    match issue_local_session(&headers, peer, &state, user, Some(&display_name), None).await {
        Ok(resp) => resp,
        Err(resp) => resp,
    }
}

/// `POST /api/auth/refresh`
pub async fn refresh_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    // Per-cookie rate limit matching `limit_per_cookie("auth-refresh", 120, 60)`.
    let cookie_key = extract_cookie(&headers, "__Host-lh_refresh")
        .or_else(|| extract_cookie(&headers, LEGACY_REFRESH_COOKIE_NAME))
        .map(|v| format!("auth-refresh:cookie:{}", &sha256_hex(&v)[..24]))
        .unwrap_or_else(|| "auth-refresh:cookie:none".to_string());
    if let Some(ra) =
        state
            .auth_runtime
            .route_limiter
            .check(&cookie_key, 120, 60, state.auth.auth_disabled)
    {
        return rate_limited_response(ra);
    }
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = require_browser_auth_header(&headers, peer, &state.auth, cfg) {
        return resp;
    }

    let secure = request_cookie_secure(&headers, peer, &state.auth, cfg);
    let raw_rt = extract_cookie(&headers, refresh_cookie_name(secure));

    if let Some(cp_url) = cfg.control_plane_url.as_deref() {
        let Some(raw_rt) = raw_rt else {
            return refresh_failure_response(
                secure,
                StatusCode::UNAUTHORIZED,
                json!("No refresh token"),
            );
        };
        let tenant = match hosted_instance_id(cfg) {
            Ok(t) => t,
            Err(resp) => return resp,
        };
        let payload = match refresh_native_session_payload(&state, cp_url, &tenant, &raw_rt).await
        {
            Ok(p) => p,
            Err(err) => {
                if err.code() == Some("cp_contract_invalid") {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({
                            "detail": {
                                "code": "cp_contract_invalid",
                                "message": "The control plane sent an unreadable sign-in reply. Try again shortly.",
                            }
                        })),
                    )
                        .into_response();
                }
                if matches!(
                    err.code(),
                    Some("cp_unavailable" | "tenant_internal_auth_failed")
                ) || err.status.as_u16() >= 500
                {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"detail": {"code": "cp_unavailable"}})),
                    )
                        .into_response();
                }
                if matches!(err.status.as_u16(), 400 | 401 | 403 | 410 | 422) {
                    return refresh_failure_response(
                        secure,
                        StatusCode::UNAUTHORIZED,
                        json!("Refresh token expired or revoked"),
                    );
                }
                return err.into_response();
            }
        };

        let Some(next_raw) = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": "cp_unavailable"}})),
            )
                .into_response();
        };
        let Some(runtime_token) = payload.get("runtime_token").and_then(Value::as_str) else {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": "cp_unavailable"}})),
            )
                .into_response();
        };
        let at_seconds = payload
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(ACCESS_TOKEN_LIFETIME_SECS);
        let refresh_max_age = match hosted_refresh_cookie_max_age(&payload) {
            Ok(ma) => ma,
            Err(err) => return err.into_response(),
        };

        let mut resp = (
            StatusCode::OK,
            Json(json!({"expires_in": at_seconds, "token_type": "bearer"})),
        )
            .into_response();
        append_set_session_cookie(resp.headers_mut(), runtime_token, at_seconds, secure);
        append_set_refresh_cookie(resp.headers_mut(), next_raw, refresh_max_age, secure);
        set_no_store_headers(resp.headers_mut(), true);
        return resp;
    }

    // Local self-hosted catalog refresh rotation.
    let Some(raw_rt) = raw_rt else {
        return refresh_failure_response(
            secure,
            StatusCode::UNAUTHORIZED,
            json!("No refresh token"),
        );
    };
    let Some(secret) = state.auth.jwt_secret.as_deref().filter(|s| !s.is_empty()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "JWT_SECRET is not configured"})),
        )
            .into_response();
    };

    let mut next_raw = derive_rotation_token(secret, &raw_rt);
    let now = Utc::now();
    let idle_exp = now + ChronoDuration::days(REFRESH_IDLE_LIFETIME_DAYS);
    let result = match state
        .catalog
        .call(
            "auth.refresh.rotate.v2",
            json!({
                "token_hash": sha256_hex(&raw_rt),
                "next_token_hash": sha256_hex(&next_raw),
                "now": now.to_rfc3339(),
                "idle_expires_at": idle_exp.to_rfc3339(),
                "reuse_grace_seconds": REFRESH_REUSE_GRACE_SECONDS,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => return catalog_auth_unavailable(),
    };

    let result_status = result.get("status").and_then(Value::as_str).unwrap_or("");
    if result_status == "stale_replay" {
        let current_hash = result
            .get("current_token_hash")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut candidate = raw_rt.clone();
        let mut found = false;
        for _ in 0..32 {
            candidate = derive_rotation_token(secret, &candidate);
            if !current_hash.is_empty()
                && constant_time_eq(sha256_hex(&candidate).as_bytes(), current_hash.as_bytes())
            {
                next_raw = candidate;
                found = true;
                break;
            }
        }
        if !found {
            let mut resp = (
                StatusCode::CONFLICT,
                Json(json!({"detail": "Refresh retry superseded"})),
            )
                .into_response();
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            resp.headers_mut()
                .insert(header::VARY, HeaderValue::from_static("Cookie"));
            return resp;
        }
    } else if result_status != "rotated" && result_status != "exact_replay" {
        return refresh_failure_response(
            secure,
            StatusCode::UNAUTHORIZED,
            json!("Refresh token expired or revoked"),
        );
    }

    let Some(user) = result.get("user").filter(|v| v.is_object()) else {
        return catalog_auth_unavailable();
    };
    let user_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let display_name = user.get("display_name").and_then(Value::as_str);
    let avatar_url = user.get("avatar_url").and_then(Value::as_str);

    let access_token = issue_access_token(
        secret,
        user_id,
        email,
        display_name,
        avatar_url,
        ACCESS_TOKEN_LIFETIME_SECS,
        false,
    );
    let mut resp = (
        StatusCode::OK,
        Json(json!({"expires_in": ACCESS_TOKEN_LIFETIME_SECS, "token_type": "bearer"})),
    )
        .into_response();
    append_set_session_cookie(
        resp.headers_mut(),
        &access_token,
        ACCESS_TOKEN_LIFETIME_SECS,
        secure,
    );
    append_set_refresh_cookie(
        resp.headers_mut(),
        &next_raw,
        LOCAL_REFRESH_COOKIE_MAX_AGE,
        secure,
    );
    set_no_store_headers(resp.headers_mut(), true);
    resp
}

/// `POST /api/auth/logout`
pub async fn logout_handler(
    State(state): State<AppState>,
    Query(query): Query<LogoutQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = require_browser_auth_header(&headers, peer, &state.auth, cfg) {
        return resp;
    }

    let secure = request_cookie_secure(&headers, peer, &state.auth, cfg);
    let raw_rt = extract_cookie(&headers, refresh_cookie_name(secure));
    let mut revocation_failed = false;
    let mut revocation_rejected = false;
    let mut authority_missing = false;

    if let Some(ref rt) = raw_rt {
        if let Some(cp_url) = cfg.control_plane_url.as_deref() {
            match hosted_instance_id(cfg) {
                Ok(tenant) => {
                    if let Err(err) = revoke_native_session_payload(
                        &state,
                        Some(cp_url),
                        &tenant,
                        Some(rt),
                        query.everywhere,
                        false,
                        true,
                    )
                    .await
                    {
                        if query.everywhere && err.status == StatusCode::CONFLICT {
                            revocation_rejected = true;
                        } else {
                            revocation_failed = true;
                        }
                    }
                }
                Err(_) => revocation_failed = true,
            }
        } else if state
            .catalog
            .call(
                "auth.refresh.revoke_family.v2",
                json!({
                    "token_hash": sha256_hex(rt),
                    "now": Utc::now().to_rfc3339(),
                }),
            )
            .await
            .is_err()
        {
            revocation_failed = true;
        }
    } else if query.everywhere {
        authority_missing = true;
    }

    let mut resp = StatusCode::NO_CONTENT.into_response();
    if authority_missing {
        *resp.status_mut() = StatusCode::UNAUTHORIZED;
        resp.headers_mut().insert(
            HeaderName::from_static("x-longhouse-error-code"),
            HeaderValue::from_static("missing_authority"),
        );
    } else if revocation_rejected {
        *resp.status_mut() = StatusCode::CONFLICT;
        resp.headers_mut().insert(
            HeaderName::from_static("x-longhouse-error-code"),
            HeaderValue::from_static("revocation_not_authorized"),
        );
    } else if revocation_failed {
        *resp.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    }

    append_clear_session_cookie(resp.headers_mut(), secure);
    append_clear_refresh_cookie(resp.headers_mut(), secure);
    // Also clear legacy `zerg_session` cookie if present.
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(LEGACY_ZERG_SESSION_COOKIE_NAME, "/", true, secure),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-longhouse-signed-out"),
        HeaderValue::from_static("1"),
    );

    let attempt_cookie = tenant_handoff_attempt_cookie_name(secure);
    for name in all_cookie_names(&headers) {
        if is_tenant_login_cookie_name(&name, secure) || name == attempt_cookie {
            append_cookie_header(
                resp.headers_mut(),
                format_delete_cookie(&name, "/", false, secure),
            );
        }
    }
    set_no_store_headers(resp.headers_mut(), true);
    resp
}

/// `GET /api/auth/start-handoff`
pub async fn start_handoff_handler(
    State(state): State<AppState>,
    Query(query): Query<StartHandoffQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    let safe_return =
        normalize_local_return_to(query.return_to.as_deref()).unwrap_or_else(|| "/timeline".into());

    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        let loc = format!("/login?return_to={}", percent_encode(&safe_return));
        let mut resp = redirect_response(&loc, StatusCode::FOUND);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        return resp;
    };

    if !hosted_cookie_origin_is_secure(&state.auth, cfg) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "detail": {
                    "code": "auth_misconfigured",
                    "message": "Hosted authentication requires an HTTPS public origin.",
                }
            })),
        )
            .into_response();
    }

    let cookie_secure = true;
    let attempt_cookie_name = tenant_handoff_attempt_cookie_name(cookie_secure);
    let attempt_count =
        handoff_attempt_count(extract_cookie(&headers, attempt_cookie_name).as_deref());
    if attempt_count >= HANDOFF_ATTEMPT_MAX_COUNT {
        let loc = format!(
            "/login?return_to={}&auth_error=cookie_loop",
            percent_encode(&safe_return)
        );
        let mut resp = redirect_response(&loc, StatusCode::SEE_OTHER);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        append_cookie_header(
            resp.headers_mut(),
            format_delete_cookie(attempt_cookie_name, "/", true, cookie_secure),
        );
        return resp;
    }
    let next_attempt = format!("{}:{}", attempt_count + 1, now_epoch_f64());

    let canonical_tenant = match hosted_instance_id(cfg) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if let Some(req_tenant) = query
        .tenant
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !req_tenant.eq_ignore_ascii_case(&canonical_tenant) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": "Tenant does not match this runtime"})),
            )
                .into_response();
        }
    }

    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) =
        state
            .auth_runtime
            .handoff_limiter
            .enforce(&canonical_tenant, "web", None, Some(&client_ip))
    {
        let loc = format!(
            "/login?return_to={}&auth_error=rate_limited",
            percent_encode(&safe_return)
        );
        let mut resp = redirect_response(&loc, StatusCode::SEE_OTHER);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let mut existing_login_cookies: Vec<String> = all_cookie_names(&headers)
        .into_iter()
        .filter(|n| is_tenant_login_cookie_name(n, cookie_secure))
        .collect();
    existing_login_cookies.sort();

    let Ok((tenant_state, login_cookie_name, login_cookie_secret)) =
        new_tenant_login_state(internal_api_secret(&state), cookie_secure)
    else {
        let loc = format!(
            "/login?return_to={}&auth_error=auth_misconfigured",
            percent_encode(&safe_return)
        );
        let mut resp = redirect_response(&loc, StatusCode::SEE_OTHER);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        return resp;
    };

    let target = format!(
        "{}/auth/start?return_to={}&tenant_state={}&tenant={}",
        cp_url.trim_end_matches('/'),
        percent_encode(&safe_return),
        percent_encode(&tenant_state),
        percent_encode(&canonical_tenant),
    );
    let mut resp = redirect_response(&target, StatusCode::FOUND);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );

    let stale_count = existing_login_cookies
        .len()
        .saturating_sub(MAX_TENANT_LOGIN_ATTEMPTS - 1);
    for stale in existing_login_cookies.iter().take(stale_count) {
        append_cookie_header(
            resp.headers_mut(),
            format_delete_cookie(stale, "/", true, cookie_secure),
        );
    }
    append_cookie_header(
        resp.headers_mut(),
        format_set_cookie(
            &login_cookie_name,
            &login_cookie_secret,
            TENANT_LOGIN_STATE_MAX_AGE,
            "/",
            true,
            cookie_secure,
        ),
    );
    append_cookie_header(
        resp.headers_mut(),
        format_set_cookie(
            attempt_cookie_name,
            &next_attempt,
            HANDOFF_ATTEMPT_MAX_AGE as i64,
            "/",
            true,
            cookie_secure,
        ),
    );
    resp
}

/// `GET /api/auth/accept-handoff`
pub async fn accept_handoff_handler(
    State(state): State<AppState>,
    Query(query): Query<AcceptHandoffQuery>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Hosted handoff is not configured"})),
        )
            .into_response();
    };
    let return_to = query.return_to.as_deref();
    let transaction_id = handoff_transaction_id(query.tenant_state.as_deref());

    let Some(code) = query.code.as_deref().filter(|s| !s.is_empty()) else {
        return handoff_failure_redirect(return_to, "handoff_missing", false, None, None);
    };
    if !hosted_cookie_origin_is_secure(&state.auth, cfg) {
        return handoff_failure_redirect(return_to, "auth_misconfigured", false, None, None);
    }

    // Ignore browser prefetchers so they never spend a one-use handoff code.
    let purpose = format!(
        "{},{}",
        headers
            .get("purpose")
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        headers
            .get("sec-purpose")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    let fetch_dest = headers
        .get("sec-fetch-dest")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if purpose.contains("prefetch") || (!fetch_dest.is_empty() && fetch_dest != "document") {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        return resp;
    }

    let cookie_secure = true;
    let Some(tenant_state) = query.tenant_state.as_deref().filter(|s| !s.is_empty()) else {
        return handoff_failure_redirect(return_to, "login_state_not_returned", false, None, None);
    };
    let login_cookie_name = tenant_login_cookie_name(tenant_state, cookie_secure);
    let expected_secret =
        match tenant_login_cookie_secret(internal_api_secret(&state), tenant_state) {
            Ok(s) => s,
            Err(_) => {
                return handoff_failure_redirect(
                    return_to,
                    "auth_misconfigured",
                    false,
                    None,
                    None,
                );
            }
        };
    let (Some(login_cookie_name), Some(expected_secret)) = (login_cookie_name, expected_secret)
    else {
        return handoff_failure_redirect(return_to, "login_state_malformed", false, None, None);
    };

    let actual_secret = extract_cookie(&headers, &login_cookie_name);
    if actual_secret.is_none() && tenant_login_state_has_expired(tenant_state) {
        let safe_return =
            normalize_local_return_to(return_to).unwrap_or_else(|| "/timeline".into());
        let loc = format!(
            "/api/auth/start-handoff?return_to={}",
            percent_encode(&safe_return)
        );
        let mut resp = redirect_response(&loc, StatusCode::SEE_OTHER);
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        resp.headers_mut().insert(
            HeaderName::from_static("referrer-policy"),
            HeaderValue::from_static("no-referrer"),
        );
        return resp;
    }
    let Some(actual_secret) = actual_secret else {
        return handoff_failure_redirect(
            return_to,
            "login_cookie_absent",
            true,
            Some(tenant_state),
            None,
        );
    };
    if !constant_time_eq(expected_secret.as_bytes(), actual_secret.as_bytes()) {
        return handoff_failure_redirect(
            return_to,
            "login_cookie_mismatch",
            true,
            Some(tenant_state),
            None,
        );
    }

    let tenant = match hosted_instance_id(cfg) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) = state.auth_runtime.handoff_limiter.enforce(
        &tenant,
        "web",
        Some(tenant_state),
        Some(&client_ip),
    ) {
        let ra = retry_after.to_string();
        return handoff_failure_redirect(return_to, "rate_limited", false, None, Some(&ra));
    }

    let payload = match exchange_handoff_with_retry(
        &state,
        cp_url,
        code,
        &tenant,
        Some(tenant_state),
        None,
        Some("web"),
        Some(&transaction_id),
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            if err.code() == Some("cp_contract_invalid") {
                best_effort_revoke_handoff(
                    &state,
                    &cp_url,
                    &tenant,
                    None,
                    true,
                    Some(&transaction_id),
                )
                .await;
            }
            let error_code = match err.status.as_u16() {
                404 | 410 => "handoff_expired",
                403 => "login_state_mismatch",
                _ if err.code() == Some("cp_contract_invalid") => "auth_misconfigured",
                s if s >= 500 => "cp_unavailable",
                _ => "handoff_failed",
            };
            let preserve_state = matches!(error_code, "cp_unavailable" | "auth_misconfigured");
            return handoff_failure_redirect(
                return_to,
                error_code,
                !preserve_state,
                Some(tenant_state),
                err.retry_after.as_deref(),
            );
        }
    };

    let runtime_token = payload
        .get("runtime_token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(ACCESS_TOKEN_LIFETIME_SECS);
    let Some(refresh_token) = payload
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        best_effort_revoke_handoff(&state, &cp_url, &tenant, None, true, Some(&transaction_id))
            .await;
        return handoff_failure_redirect(
            return_to,
            "auth_misconfigured",
            false,
            Some(tenant_state),
            None,
        );
    };

    let refresh_max_age = match hosted_refresh_cookie_max_age(&payload) {
        Ok(ma) => ma,
        Err(err) => {
            best_effort_revoke_handoff(
                &state,
                &cp_url,
                &tenant,
                Some(refresh_token),
                true,
                Some(&transaction_id),
            )
            .await;
            let e = if err.code() == Some("cp_contract_invalid") {
                "auth_misconfigured"
            } else {
                "cp_unavailable"
            };
            return handoff_failure_redirect(return_to, e, false, Some(tenant_state), None);
        }
    };

    // Validate runtime token resolves to an active catalog user.
    if let Err(err_resp) = authenticate_token_value(runtime_token, &state, false).await {
        let is_5xx = err_resp.status().as_u16() >= 500;
        let validation_error = if is_5xx {
            "catalog_unavailable"
        } else {
            "handoff_failed"
        };
        if !is_5xx {
            best_effort_revoke_handoff(
                &state,
                &cp_url,
                &tenant,
                Some(refresh_token),
                true,
                Some(&transaction_id),
            )
            .await;
        }
        return handoff_failure_redirect(
            return_to,
            validation_error,
            !is_5xx,
            Some(tenant_state),
            None,
        );
    }

    let safe_return = normalize_local_return_to(return_to).unwrap_or_else(|| "/timeline".into());
    let mut resp = redirect_response(&safe_return, StatusCode::SEE_OTHER);
    append_set_session_cookie(resp.headers_mut(), runtime_token, expires_in, cookie_secure);
    append_set_refresh_cookie(
        resp.headers_mut(),
        refresh_token,
        refresh_max_age,
        cookie_secure,
    );
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(&login_cookie_name, "/", true, cookie_secure),
    );
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(
            tenant_handoff_attempt_cookie_name(cookie_secure),
            "/",
            true,
            cookie_secure,
        ),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// `POST /api/auth/accept-native-handoff`
pub async fn accept_native_handoff_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<NativeHandoffRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth, cfg) {
        return resp;
    }
    if body.code.is_empty()
        || body.code.len() > 256
        || body.tenant_state.is_empty()
        || body.tenant_state.len() > MAX_TENANT_LOGIN_STATE_LENGTH
        || !(43..=128).contains(&body.code_verifier.len())
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid native handoff parameters"})),
        )
            .into_response();
    }
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Hosted handoff is not configured"})),
        )
            .into_response();
    };
    let tenant = match hosted_instance_id(cfg) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let transaction_id = handoff_transaction_id(Some(&body.tenant_state));
    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) = state.auth_runtime.handoff_limiter.enforce(
        &tenant,
        "native",
        Some(&body.tenant_state),
        Some(&client_ip),
    ) {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many handoff attempts. Try again later."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    let payload = match exchange_handoff_with_retry(
        &state,
        &cp_url,
        &body.code,
        &tenant,
        Some(&body.tenant_state),
        Some(&body.code_verifier),
        Some("ios"),
        Some(&transaction_id),
    )
    .await
    {
        Ok(p) => p,
        Err(err) => {
            if err.code() == Some("cp_contract_invalid") {
                best_effort_revoke_handoff(
                    &state,
                    &cp_url,
                    &tenant,
                    None,
                    true,
                    Some(&transaction_id),
                )
                .await;
            }
            return err.into_response();
        }
    };

    let normalized = match normalize_runtime_payload(&payload) {
        Ok(p) => p,
        Err(err) => {
            best_effort_revoke_handoff(&state, &cp_url, &tenant, None, true, Some(&transaction_id))
                .await;
            return err.into_response();
        }
    };
    let runtime_token = normalized
        .get("runtime_token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(refresh_token) = normalized
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        best_effort_revoke_handoff(&state, &cp_url, &tenant, None, true, Some(&transaction_id))
            .await;
        return CpCallError::contract("Control plane response missing native refresh token.")
            .into_response();
    };

    if let Err(err_resp) = authenticate_token_value(runtime_token, &state, false).await {
        if err_resp.status().as_u16() < 500 {
            best_effort_revoke_handoff(&state, &cp_url, &tenant, Some(refresh_token), false, None)
                .await;
        }
        return err_resp;
    }

    let mut resp = (StatusCode::OK, Json(normalized)).into_response();
    set_no_store_headers(resp.headers_mut(), false);
    resp
}

/// `POST /api/auth/refresh-native-session`
pub async fn refresh_native_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<NativeRefreshRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth, cfg) {
        return resp;
    }
    if body.refresh_token.len() > MAX_NATIVE_REFRESH_TOKEN_LENGTH {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid refresh token length"})),
        )
            .into_response();
    }
    let refresh_token = body.refresh_token.trim();
    if refresh_token.is_empty() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Missing refresh token"})),
        )
            .into_response();
    }
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Hosted native session refresh is not configured"})),
        )
            .into_response();
    };
    let tenant = match hosted_instance_id(cfg) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) = state.auth_runtime.handoff_limiter.enforce(
        &tenant,
        "native-refresh",
        Some(refresh_token),
        Some(&client_ip),
    ) {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many handoff attempts. Try again later."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    match refresh_native_session_payload(&state, &cp_url, &tenant, refresh_token).await {
        Ok(payload) => {
            let mut resp = (StatusCode::OK, Json(payload)).into_response();
            set_no_store_headers(resp.headers_mut(), false);
            resp
        }
        Err(err) => err.into_response(),
    }
}

/// `POST /api/auth/revoke-native-session`
pub async fn revoke_native_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    ext: Extensions,
    Json(body): Json<NativeRevokeRequest>,
) -> Response {
    let peer = peer_from_extensions(&ext);
    let cfg = &state.auth_runtime.config;
    if let Err(resp) = reject_cross_origin_form_post(&headers, peer, &state.auth, cfg) {
        return resp;
    }
    if body.refresh_token.len() > MAX_NATIVE_REFRESH_TOKEN_LENGTH {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "Invalid refresh token length"})),
        )
            .into_response();
    }
    let refresh_token = body.refresh_token.trim();
    if refresh_token.is_empty() {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Missing refresh token"})),
        )
            .into_response();
    }
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": "Hosted native session revoke is not configured"})),
        )
            .into_response();
    };
    let tenant = match hosted_instance_id(cfg) {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) = state.auth_runtime.handoff_limiter.enforce(
        &tenant,
        "native-revoke",
        Some(refresh_token),
        Some(&client_ip),
    ) {
        let mut resp = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"detail": "Too many handoff attempts. Try again later."})),
        )
            .into_response();
        if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return resp;
    }

    match revoke_native_session_payload(
        &state,
        Some(&cp_url),
        &tenant,
        Some(refresh_token),
        body.revoke_authority,
        false,
        true,
    )
    .await
    {
        Ok(_) => {
            let mut resp = (StatusCode::OK, Json(json!({"status": "ok"}))).into_response();
            set_no_store_headers(resp.headers_mut(), false);
            resp
        }
        Err(err) => err.into_response(),
    }
}

/// All 15 `/api/auth/*` endpoints ready to merge into `main.rs`.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/auth/methods", get(get_auth_methods_handler))
        .route("/api/auth/status", get(auth_status_handler))
        .route("/api/auth/verify", get(verify_session_handler))
        .route("/api/auth/password", post(password_login_handler))
        .route("/api/auth/google", post(google_sign_in_handler))
        .route("/api/auth/dev-login", post(dev_login_handler))
        .route("/api/auth/cli-login", post(cli_login_handler))
        .route("/api/auth/service-login", post(service_login_handler))
        .route("/api/auth/refresh", post(refresh_session_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/start-handoff", get(start_handoff_handler))
        .route("/api/auth/accept-handoff", get(accept_handoff_handler))
        .route(
            "/api/auth/accept-native-handoff",
            post(accept_native_handoff_handler),
        )
        .route(
            "/api/auth/refresh-native-session",
            post(refresh_native_session_handler),
        )
        .route(
            "/api/auth/revoke-native-session",
            post(revoke_native_session_handler),
        )
        .layer(axum::extract::DefaultBodyLimit::max(64 * 1024))
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_handles_equal_and_different_lengths() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"secret-token", b"secret-token"));
        assert!(!constant_time_eq(b"secret-token", b"secret-tokeN"));
        assert!(!constant_time_eq(b"short", b"longer-value"));
    }

    #[test]
    fn pbkdf2_sha256_matches_python_hashlib_vector() {
        // Generated by Python:
        // hashlib.pbkdf2_hmac("sha256", b"correct-horse-battery-staple", b"0123456789abcdef", 1000)
        let stored = "pbkdf2_sha256$1000$MDEyMzQ1Njc4OWFiY2RlZg==$gff6enT02WhDy8XBzzq9PD0EjTJTwfNOEuHn+h0exgA=";
        assert_eq!(
            verify_pbkdf2_sha256("correct-horse-battery-staple", stored),
            Ok(true)
        );
        assert_eq!(verify_pbkdf2_sha256("wrong-password", stored), Ok(false));
        assert!(verify_pbkdf2_sha256("pw", "pbkdf2_sha256$0$abc$def").is_err());
        assert!(verify_pbkdf2_sha256("pw", "not-pbkdf2").is_err());
    }

    #[test]
    fn hs256_access_token_issuance_and_verification_roundtrip() {
        let secret = "super-secret-jwt-key-for-tests";
        let now = now_epoch_i64();
        let login_tok = issue_access_token(
            secret,
            7,
            "alice@example.com",
            Some("Alice"),
            Some("/static/avatars/a.png"),
            600,
            true,
        );
        let claims = verify_session_jwt_full(&login_tok, secret, now).expect("valid login JWT");
        assert_eq!(claims.owner_id, 7);
        assert!(claims.auth_time.is_some());
        assert!(unverified_token_expiry(&login_tok).is_some_and(|e| e >= now + 590));

        // Refresh tokens do NOT carry auth_time.
        let refresh_tok =
            issue_access_token(secret, 7, "alice@example.com", None, None, 600, false);
        let r_claims =
            verify_session_jwt_full(&refresh_tok, secret, now).expect("valid refresh JWT");
        assert_eq!(r_claims.owner_id, 7);
        assert_eq!(r_claims.auth_time, None);

        // Wrong secret and expired timestamps fail closed.
        assert_eq!(
            verify_session_jwt_full(&login_tok, "wrong-secret", now),
            Err("invalid_signature")
        );
        assert_eq!(
            verify_session_jwt_full(&login_tok, secret, now + 601),
            Err("token_expired")
        );

        // Managed-session token signed with same secret must be rejected.
        let zst = encode_hs256_jwt(
            &json!({"sub": "7", "typ": "managed_session", "exp": now + 600}),
            secret,
        );
        assert_eq!(
            verify_session_jwt_full(&zst, secret, now),
            Err("invalid_token_type")
        );
    }

    #[test]
    fn cookie_formatting_and_secure_names_match_python() {
        let mut h_http = HeaderMap::new();
        append_set_session_cookie(&mut h_http, "tok1", 600, false);
        append_set_refresh_cookie(&mut h_http, "rt1", 3600, false);
        let cookies_http: Vec<String> = h_http
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        assert_eq!(cookies_http.len(), 2);
        assert!(cookies_http[0].starts_with("longhouse_session=tok1;"));
        assert!(cookies_http[0].contains("HttpOnly"));
        assert!(cookies_http[0].contains("SameSite=Lax"));
        assert!(!cookies_http[0].contains("Secure"));
        assert!(cookies_http[1].starts_with("longhouse_refresh=rt1;"));
        assert!(cookies_http[1].contains("Path=/api/auth"));

        let mut h_https = HeaderMap::new();
        append_set_session_cookie(&mut h_https, "tok2", 600, true);
        let cookies_https: Vec<String> = h_https
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect();
        // Sets __Host-lh_session AND retires legacy longhouse_session + longhouse_refresh.
        assert_eq!(cookies_https.len(), 3);
        assert!(cookies_https[0].starts_with("__Host-lh_session=tok2;"));
        assert!(cookies_https[0].contains("Secure"));
        assert!(cookies_https[0].contains("Path=/"));
        assert!(cookies_https[1].starts_with("longhouse_session=;"));
        assert!(cookies_https[2].starts_with("longhouse_refresh=;"));
    }

    #[test]
    fn password_rate_limiter_enforces_five_attempts_and_resets_on_success() {
        let limiter = PasswordRateLimiter::default();
        for _ in 0..5 {
            assert_eq!(limiter.check_and_reserve("10.0.0.1"), None);
            limiter.record_failure("10.0.0.1");
        }
        assert!(limiter.check_and_reserve("10.0.0.1").is_some());
        // Different IP is unaffected.
        assert_eq!(limiter.check_and_reserve("10.0.0.2"), None);
        limiter.release_attempt("10.0.0.2");
        // Clearing failures unblocks IP.
        limiter.clear_failures("10.0.0.1");
        assert_eq!(limiter.check_and_reserve("10.0.0.1"), None);
        limiter.release_attempt("10.0.0.1");
    }

    #[test]
    fn redirects_and_recent_login_fail_closed() {
        assert_eq!(
            normalize_local_return_to(Some("/timeline")),
            Some("/timeline".into())
        );
        assert_eq!(normalize_local_return_to(Some("//evil.com")), None);
        assert_eq!(normalize_local_return_to(Some("https://evil.com")), None);
        assert_eq!(normalize_local_return_to(Some("/\\evil.com")), None);

        let stale_caller = AuthenticatedCaller {
            user: json!({"id": 1}),
            owner_id: 1,
            auth_time: Some(now_epoch_i64() - 900),
            device_credential: None,
            auth_disabled: false,
        };
        let err = require_recent_login(&stale_caller, "create a device token").unwrap_err();
        assert_eq!(err.status(), StatusCode::FORBIDDEN);

        let fresh_caller = AuthenticatedCaller {
            user: json!({"id": 1}),
            owner_id: 1,
            auth_time: Some(now_epoch_i64() - 30),
            device_credential: None,
            auth_disabled: false,
        };
        assert!(require_recent_login(&fresh_caller, "create a device token").is_ok());

        // Auth-disabled mode skips recent login check.
        let dev_caller = AuthenticatedCaller {
            user: json!({"id": 1}),
            owner_id: 1,
            auth_time: None,
            device_credential: None,
            auth_disabled: true,
        };
        assert!(require_recent_login(&dev_caller, "create a device token").is_ok());
    }

    #[test]
    fn rotation_token_derivation_is_deterministic_and_prefixed() {
        let next1 = derive_rotation_token("secret-a", "raw-token-1");
        let next2 = derive_rotation_token("secret-a", "raw-token-1");
        let diff = derive_rotation_token("secret-b", "raw-token-1");
        assert_eq!(next1, next2);
        assert_ne!(next1, diff);
        assert!(next1.starts_with("lhr_"));
    }

    #[test]
    fn native_revoke_request_forbids_unknown_fields() {
        let bad = serde_json::from_str::<NativeRevokeRequest>(
            r#"{"refresh_token":"rt","session_id":"sid-not-allowed"}"#,
        );
        assert!(bad.is_err());
        let good = serde_json::from_str::<NativeRevokeRequest>(
            r#"{"refresh_token":"rt","revoke_authority":true}"#,
        )
        .expect("valid revoke request");
        assert!(good.revoke_authority);
    }

    #[test]
    fn browser_auth_header_and_cross_origin_guard_enforce_same_origin() {
        let cfg = AuthConfig {
            auth_disabled: false,
            jwt_secret: Some("sec".into()),
            default_owner_id: 1,
            control_plane_auth: false,
        };
        let rt_cfg = AuthRuntimeConfig::default();

        // Non-browser client (no Origin/Sec-Fetch-*) passes.
        assert!(require_browser_auth_header(&HeaderMap::new(), None, &cfg, &rt_cfg).is_ok());

        // Same-origin browser request WITHOUT X-Longhouse-Auth: 1 is rejected with 403.
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("tenant.example.com"));
        h.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://tenant.example.com"),
        );
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        assert_eq!(
            require_browser_auth_header(&h, None, &cfg, &rt_cfg)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );

        // Adding X-Longhouse-Auth: 1 allows same-origin browser request.
        h.insert("x-longhouse-auth", HeaderValue::from_static("1"));
        assert!(require_browser_auth_header(&h, None, &cfg, &rt_cfg).is_ok());

        // Cross-origin request is rejected even with X-Longhouse-Auth: 1.
        let mut cross = HeaderMap::new();
        cross.insert(header::HOST, HeaderValue::from_static("tenant.example.com"));
        cross.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://evil.example.com"),
        );
        cross.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        cross.insert("x-longhouse-auth", HeaderValue::from_static("1"));
        assert_eq!(
            require_browser_auth_header(&cross, None, &cfg, &rt_cfg)
                .unwrap_err()
                .status(),
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn auth_runtime_config_from_lookup_parses_without_env_mutation() {
        let mut vars = HashMap::new();
        vars.insert("CONTROL_PLANE_URL", "https://cp.example.com/");
        vars.insert("INSTANCE_ID", "  My-Tenant-1 ");
        vars.insert("TRUSTED_PROXY_HOPS", "2");
        vars.insert("ADMIN_EMAILS", "Alice@Example.com, bob@example.com ");
        vars.insert("MAX_USERS", "50");
        vars.insert("SINGLE_TENANT", "false");
        vars.insert("LONGHOUSE_COOKIE_SECURE", "true");

        let rt = AuthRuntimeConfig::from_lookup(|k| vars.get(k).map(|v| (*v).to_string()));
        assert_eq!(rt.control_plane_url.as_deref(), Some("https://cp.example.com"));
        assert_eq!(rt.instance_id.as_deref(), Some("my-tenant-1"));
        assert_eq!(rt.trusted_proxy_hops, 2);
        assert_eq!(
            rt.admin_emails,
            vec!["alice@example.com", "bob@example.com"]
        );
        assert_eq!(rt.max_users, 50);
        assert!(!rt.single_tenant);
        assert!(rt.cookie_secure_override);

        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.1.1.1, 2.2.2.2, 3.3.3.3"),
        );
        assert_eq!(get_client_ip(&h, None, rt.trusted_proxy_hops), "2.2.2.2");
    }
}
