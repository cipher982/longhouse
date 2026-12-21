//! Sign-in routes (`/api/auth/*`), the one credential resolver every route uses,
//! and the cookie, origin and rate-limit guards around them.
//!
//! The hosted control plane authenticates a person at sign-in and tells the tenant who it was,
//! once. From then on the tenant alone decides whether a request is signed in. Every credential
//! is an opaque token whose SHA-256 hash is a catalog row: `lhs_` sign-in sessions and
//! read-only `lhp_` probe sessions in `auth_sessions`, `zdt_` machine tokens in
//! `device_tokens`. No request depends on the control plane; it is consulted only to
//! exchange a one-use sign-in code for the person's identity. Self-host uses the same
//! sessions; only the sign-in door differs (password or Google ID token on the tenant itself).
//!
//! Why: the earlier design verified signed tokens against keys fetched over the network, and
//! the cache, fallback and refresh machinery around that dependency caused an outage where a
//! cancelled key refresh wedged all browser auth for 70 minutes while every health check stayed
//! green. Do not reintroduce a signed, refreshable or control-plane-verified request credential.
//!
//! Rules that follow:
//! - An invalid, unknown or expired credential is 401 and always means "sign in again"; clients
//!   never retry or refresh. 503 from auth means only that this tenant's own catalog is down.
//! - `/api/auth/status` answers 200 with `authenticated: false` for a bad credential, not 401.
//! - A credential is the session cookie or `Authorization: Bearer`; an Authorization header is
//!   terminal (a malformed one never falls back to the cookie).
//! - Revocation is instant and local (delete the row). The control plane reaches tenant sessions
//!   only through the two `/api/internal/auth/*` routes. Identity changes made at the control
//!   plane (name, avatar) arrive at the next sign-in.
//! - A control-plane outage stops new sign-ins only; signed-in browsers and phones keep working.
//! - The native (iOS) handoff keeps PKCE: its code arrives over a custom URL scheme another app
//!   could claim, and the native accept route is public.
//! - Monitoring uses a `probe` session as an ordinary bearer through the public URL: it must load
//!   `/api/auth/status` (authenticated), the timeline list and the first session's detail.
//!   `/api/livez` and `/api/readyz` stay local process and dependency checks and never run that
//!   journey.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroU32;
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
use chrono::DateTime;
use ring::hmac;
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::AuthConfig;
use crate::env_config::{lookup_is_falsey, lookup_is_truthy, lookup_nonempty, lookup_parse};
use crate::google_jwks::{
    normalize_instance_id, now_epoch_f64, now_epoch_i64, GoogleJwksVerifier, GoogleTokenError,
};
use crate::http_util::{json_err, peer_from_extensions};
use crate::AppState;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Sign-in session tokens (`web` and `ios`).
pub const SESSION_TOKEN_PREFIX: &str = "lhs_";
/// Read-only monitoring session tokens (`probe`).
pub const PROBE_TOKEN_PREFIX: &str = "lhp_";
/// Machine tokens.
pub const DEVICE_TOKEN_PREFIX: &str = "zdt_";

/// The cookie outlives any session; the catalog's idle rule decides validity.
const SESSION_COOKIE_MAX_AGE: i64 = 400 * 24 * 60 * 60;
/// Step-up window: minting a device token, approving `longhouse auth`, starting an export or
/// deleting an account needs a sign-in this recent (the session's `created_at`). A stolen browser
/// cookie must not create a permanent credential, hand over every transcript or destroy them. On a
/// hosted tenant "sign in again" is a fresh handoff, which prompts only if the control-plane
/// session is gone: a stolen tenant cookie cannot mint, a stolen control-plane session still can.
/// A device token can never mint another (`refuse_device_credential`).
pub const RECENT_LOGIN_MAX_AGE_SECONDS: i64 = 600;
pub const DEVICE_TOKEN_TOUCH_INTERVAL_SECONDS: i64 = 3600;

const SECURE_SESSION_COOKIE_NAME: &str = "__Host-lh_session";
const LOCAL_SESSION_COOKIE_NAME: &str = "longhouse_session";

pub const TENANT_LOGIN_STATE_MAX_AGE: i64 = 10 * 60;
pub const MAX_TENANT_LOGIN_ATTEMPTS: usize = 4;
pub const MAX_TENANT_LOGIN_STATE_LENGTH: usize = 128;
const ATTEMPT_ID_LENGTH: usize = 26;
const HANDOFF_ATTEMPT_MAX_AGE: f64 = 60.0;
const HANDOFF_ATTEMPT_MAX_COUNT: u32 = 4;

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
const HANDOFF_RATE_MAX_KEYS: usize = 2048;

const ROUTE_RATE_MAX_KEYS: usize = 4096;

// ---------------------------------------------------------------------------
// AuthRuntimeConfig & AuthRuntimeState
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

/// Runtime state owned by auth & device routes, embedded in `AppState`.
pub struct AuthRuntimeState {
    pub config: AuthRuntimeConfig,
    pub google_jwks: Arc<GoogleJwksVerifier>,
    pub password_limiter: Arc<PasswordRateLimiter>,
    pub handoff_limiter: Arc<HandoffRateLimiter>,
    pub route_limiter: Arc<RouteRateLimiter>,
    pub connect_codes: Arc<PendingConnectStore>,
}

impl Default for AuthRuntimeState {
    fn default() -> Self {
        Self::new(
            Arc::new(GoogleJwksVerifier::default()),
            AuthRuntimeConfig::default(),
        )
    }
}

impl AuthRuntimeState {
    pub fn new(google_jwks: Arc<GoogleJwksVerifier>, config: AuthRuntimeConfig) -> Self {
        Self {
            config,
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
        SECURE_SESSION_COOKIE_NAME
    } else {
        LOCAL_SESSION_COOKIE_NAME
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

/// Set the session cookie (`__Host-lh_session` over HTTPS, `longhouse_session` on plain-HTTP local).
pub fn append_set_session_cookie(headers: &mut HeaderMap, token: &str, secure: bool) {
    append_cookie_header(
        headers,
        format_set_cookie(
            session_cookie_name(secure),
            token,
            SESSION_COOKIE_MAX_AGE,
            "/",
            true,
            secure,
        ),
    );
}

pub fn append_clear_session_cookie(headers: &mut HeaderMap, secure: bool) {
    append_cookie_header(
        headers,
        format_delete_cookie(session_cookie_name(secure), "/", true, secure),
    );
}

/// The session cookie under either name; the server decides validity, not the name.
fn session_cookie(headers: &HeaderMap) -> Option<String> {
    extract_cookie(headers, SECURE_SESSION_COOKIE_NAME)
        .or_else(|| extract_cookie(headers, LOCAL_SESSION_COOKIE_NAME))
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

/// Which machines a caller may make act.
///
/// An agent can read its own machine's device token, so a device token never reaches
/// another machine: otherwise one compromised machine is all of them. Every handler that
/// sends a machine a command or starts a turn on it asks `allow` first; the test
/// `a_device_token_never_acts_on_another_machine` calls every state-changing route with
/// another machine's token and fails on one that forgets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineScope {
    /// The owner signed in, or auth is off.
    Any,
    /// A device token. Empty when the token names no machine, which matches none.
    Only(String),
}

impl MachineScope {
    pub fn allow(&self, device_id: Option<&str>, action: &str) -> Result<(), Response> {
        let Self::Only(own) = self else {
            return Ok(());
        };
        let own = own.trim();
        if !own.is_empty() && device_id.map(str::trim) == Some(own) {
            return Ok(());
        }
        Err((
            StatusCode::FORBIDDEN,
            Json(json!({
                "detail": {
                    "code": "device_token_wrong_machine",
                    "message": format!("A device token can only {action} on its own machine."),
                }
            })),
        )
            .into_response())
    }
}

impl AuthenticatedCaller {
    pub fn machine_scope(&self) -> MachineScope {
        match &self.device_credential {
            None => MachineScope::Any,
            Some(device) => MachineScope::Only(device.device_id.clone()),
        }
    }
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

fn unauthorized(detail: &str) -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"detail": detail}))).into_response()
}

async fn resolve_session_caller(
    token: &str,
    state: &AppState,
) -> Result<AuthenticatedCaller, Response> {
    let res = state
        .catalog
        .call(
            "auth.session.resolve.v2",
            json!({"token_hash": sha256_hex(token)}),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    if res.get("valid").and_then(Value::as_bool) != Some(true) {
        return Err(unauthorized("Invalid or expired session"));
    }
    let user = res
        .get("user")
        .cloned()
        .filter(Value::is_object)
        .ok_or_else(catalog_auth_unavailable)?;
    let owner_id = user
        .get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)?;
    let auth_time = res["session"]["created_at"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.timestamp());
    Ok(AuthenticatedCaller {
        user,
        owner_id,
        auth_time,
        device_credential: None,
        auth_disabled: false,
    })
}

async fn authenticate_token_value(
    token: &str,
    state: &AppState,
) -> Result<AuthenticatedCaller, Response> {
    if token.starts_with(DEVICE_TOKEN_PREFIX) {
        resolve_device_caller(token, state, true).await
    } else if token.starts_with(SESSION_TOKEN_PREFIX) || token.starts_with(PROBE_TOKEN_PREFIX) {
        resolve_session_caller(token, state).await
    } else {
        Err(unauthorized("Invalid or expired token"))
    }
}

/// The credential a request presents: `Authorization: Bearer` (terminal; a malformed
/// header never falls back to a cookie) or the session cookie.
pub fn presented_credential(headers: &HeaderMap) -> Option<String> {
    match extract_bearer_header(headers) {
        Some(bearer) => bearer,
        None => session_cookie(headers),
    }
}

/// Resolve the caller of any authenticated route. 401 means sign in again; 503 means
/// only that the tenant's own catalog did not answer.
pub async fn authenticate_user(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AuthenticatedCaller, Response> {
    if state.auth.auth_disabled {
        return resolve_dev_user(state).await;
    }
    let token = presented_credential(headers)
        .ok_or_else(|| unauthorized("Missing bearer token or session cookie"))?;
    let caller = authenticate_token_value(&token, state).await?;
    if caller.device_credential.is_none() {
        crate::funnel::authenticated();
    }
    Ok(caller)
}

/// How often a long-lived stream checks that the credential it opened with still
/// signs someone in.
const STREAM_CREDENTIAL_RECHECK: Duration = Duration::from_secs(60);

/// Resolves once `credential` no longer signs anyone in: logout or
/// sign-out-everywhere deleted its session, it expired, or its device token was
/// revoked. A stream ends on it, so it never outlives the sign-in that opened it.
/// No credential (auth disabled) never resolves, and a catalog that does not
/// answer is not a revocation.
pub async fn credential_revoked(state: AppState, credential: Option<String>) {
    credential_revoked_every(state, credential, STREAM_CREDENTIAL_RECHECK).await
}

pub(crate) async fn credential_revoked_every(
    state: AppState,
    credential: Option<String>,
    every: Duration,
) {
    let Some(credential) = credential else {
        return std::future::pending().await;
    };
    let mut check = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    loop {
        check.tick().await;
        if authenticate_token_value(&credential, &state)
            .await
            .is_err_and(|resp| resp.status() == StatusCode::UNAUTHORIZED)
        {
            return;
        }
    }
}

/// Like [`authenticate_user`], but a missing or rejected credential is `Ok(None)`.
async fn authenticate_optional(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<Option<AuthenticatedCaller>, Response> {
    match authenticate_user(headers, state).await {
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

/// Create a session row for `owner_id` and return its raw token (shown exactly once).
async fn mint_session(state: &AppState, owner_id: i64, kind: &str) -> Result<String, Response> {
    let prefix = if kind == "probe" {
        PROBE_TOKEN_PREFIX
    } else {
        SESSION_TOKEN_PREFIX
    };
    let token = format!("{prefix}{}", random_urlsafe_token(32));
    let res = state
        .catalog
        .call(
            "auth.session.create.v2",
            json!({"owner_id": owner_id, "token_hash": sha256_hex(&token), "kind": kind}),
        )
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    if res.get("created").and_then(Value::as_bool) != Some(true) {
        return Err(unauthorized("User not found or inactive"));
    }
    Ok(token)
}

fn user_owner_id(user: &Value) -> Result<i64, Response> {
    user.get("id")
        .and_then(Value::as_i64)
        .ok_or_else(catalog_auth_unavailable)
}

/// Sign `user` in: a `web` session in the cookie, and the same token in the body for
/// clients that send it as a bearer.
async fn sign_in_response(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    state: &AppState,
    user: &Value,
) -> Response {
    let token = match user_owner_id(user) {
        Ok(owner_id) => match mint_session(state, owner_id, "web").await {
            Ok(t) => t,
            Err(resp) => return resp,
        },
        Err(resp) => return resp,
    };
    let secure = request_cookie_secure(headers, peer, &state.auth, &state.auth_runtime.config);
    let mut resp = (
        StatusCode::OK,
        Json(json!({"token": token, "token_type": "bearer"})),
    )
        .into_response();
    append_set_session_cookie(resp.headers_mut(), &token, secure);
    set_no_store_headers(resp.headers_mut(), true);
    resp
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
        let owner_email = get_owner_email(&state.auth, cfg)?
            .trim()
            .to_ascii_lowercase();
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
// Control-plane calls: the sign-in code exchange and sign-out everywhere
// ---------------------------------------------------------------------------

/// Why an exchange failed: the control plane's status (0 when it could not be
/// reached or answered nonsense) and any `Retry-After`.
#[derive(Debug)]
struct ExchangeError {
    status: u16,
    retry_after: Option<String>,
}

/// Trade a one-use sign-in code for the person's identity.
async fn exchange_handoff_code(
    state: &AppState,
    cp_url: &str,
    code: &str,
    tenant: &str,
    tenant_state: &str,
    code_verifier: Option<&str>,
    client: &str,
) -> Result<Value, ExchangeError> {
    let unreachable = ExchangeError {
        status: 0,
        retry_after: None,
    };
    if code.is_empty()
        || code.len() > 256
        || !code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ExchangeError {
            status: 400,
            retry_after: None,
        });
    }
    let Some(secret) = internal_api_secret(state) else {
        tracing::error!("hosted sign-in needs INTERNAL_API_SECRET");
        return Err(unreachable);
    };
    let mut body =
        json!({"code": code, "tenant": tenant, "tenant_state": tenant_state, "client": client});
    if let Some(cv) = code_verifier {
        body["code_verifier"] = json!(cv);
    }
    let resp = state
        .http
        .post(format!(
            "{}/api/identity/exchange-handoff",
            cp_url.trim_end_matches('/')
        ))
        .header("X-Internal-Token", secret)
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "control plane sign-in exchange failed");
            ExchangeError {
                status: 0,
                retry_after: None,
            }
        })?;
    let status = resp.status().as_u16();
    if status >= 400 {
        let retry_after = resp
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        tracing::warn!(status, "control plane rejected sign-in code");
        return Err(ExchangeError {
            status,
            retry_after,
        });
    }
    let payload: Value = resp.json().await.map_err(|_| ExchangeError {
        status: 0,
        retry_after: None,
    })?;
    let user = payload.get("user").cloned().filter(Value::is_object);
    match user {
        Some(u) if u.get("cp_user_id").and_then(Value::as_i64).is_some() => Ok(u),
        _ => {
            tracing::error!("control plane sign-in answer has no user identity");
            Err(unreachable)
        }
    }
}

/// End every control-plane sign-in of this tenant's owner. A browser still signed in
/// there would mint a fresh sign-in here on its next visit, so a tenant alone cannot
/// sign its owner out everywhere. `Ok` without a control plane (self-hosted).
async fn end_control_plane_sessions(state: &AppState) -> Result<(), Response> {
    let cfg = &state.auth_runtime.config;
    let Some(cp_url) = cfg.control_plane_url.as_deref() else {
        return Ok(());
    };
    let tenant = hosted_instance_id(cfg)?;
    let unreachable = || {
        json_err(
            StatusCode::BAD_GATEWAY,
            json!({
                "code": "control_plane_unreachable",
                "message": "Could not reach the Longhouse sign-in service. Nothing was signed out.",
            }),
        )
    };
    let Some(secret) = internal_api_secret(state) else {
        tracing::error!("sign out everywhere needs INTERNAL_API_SECRET");
        return Err(unreachable());
    };
    match state
        .http
        .post(format!(
            "{}/api/identity/sign-out-everywhere",
            cp_url.trim_end_matches('/')
        ))
        .header("X-Internal-Token", secret)
        .json(&json!({"tenant": tenant}))
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => Ok(()),
        Ok(resp) => {
            tracing::warn!(
                status = resp.status().as_u16(),
                "control plane refused sign out everywhere"
            );
            Err(unreachable())
        }
        Err(err) => {
            tracing::warn!(error = %err, "control plane sign out everywhere failed");
            Err(unreachable())
        }
    }
}

/// Link the control-plane person to this tenant's user (by `cp_user_id`, verified-email
/// fallback on first sign-in), creating or refreshing the row.
async fn resolve_cp_identity(state: &AppState, identity: &Value) -> Result<Value, Response> {
    let params = json!({
        "cp_user_id": identity.get("cp_user_id"),
        "email": identity.get("email"),
        "email_verified": identity.get("email_verified").and_then(Value::as_bool).unwrap_or(false),
        "display_name": identity.get("display_name"),
        "avatar_url": identity.get("avatar_url"),
    });
    let resolved = state
        .catalog
        .call("auth.user.resolve_cp.v2", params)
        .await
        .map_err(|err| {
            if err.code == "conflict" {
                let msg = match err
                    .details
                    .as_ref()
                    .and_then(|d| d.get("reason"))
                    .and_then(Value::as_str)
                {
                    Some("email_unverified_link") => "Email must be verified",
                    _ => "Account link conflict",
                };
                return (StatusCode::FORBIDDEN, Json(json!({"detail": msg}))).into_response();
            }
            catalog_auth_unavailable()
        })?;
    resolved
        .get("user")
        .cloned()
        .filter(Value::is_object)
        .ok_or_else(catalog_auth_unavailable)
}

fn redirect_response(location: &str, status: StatusCode) -> Response {
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = status;
    if let Ok(val) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp.headers_mut().insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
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
    resp.headers_mut().insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"),
    );
    if let Some(ra) = retry_after {
        if let Ok(v) = HeaderValue::from_str(ra) {
            resp.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    if clear_login_state {
        if let Some(cookie_name) = tenant_state.and_then(|ts| tenant_login_cookie_name(ts, true)) {
            append_cookie_header(
                resp.headers_mut(),
                format_delete_cookie(&cookie_name, "/", true, true),
            );
        }
    }
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(tenant_handoff_attempt_cookie_name(true), "/", true, true),
    );
    resp
}

fn rate_limited_handoff(retry_after: u64) -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({"detail": "Too many handoff attempts. Try again later."})),
    )
        .into_response();
    if let Ok(v) = HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}

// ---------------------------------------------------------------------------
// Request DTOs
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
#[serde(deny_unknown_fields)]
pub struct InternalSessionRequest {
    pub kind: String,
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

/// `GET /api/auth/status`: always 200 when the catalog answers.
pub async fn auth_status_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let body = match authenticate_optional(&headers, &state).await {
        Err(resp) => return resp,
        Ok(None) => json!({"authenticated": false, "user": Value::Null}),
        Ok(Some(c)) => {
            let field = |k: &str, default: Value| c.user.get(k).cloned().unwrap_or(default);
            json!({
                "authenticated": true,
                "user": {
                    "id": field("id", Value::Null),
                    "email": field("email", Value::Null),
                    "display_name": field("display_name", Value::Null),
                    "avatar_url": field("avatar_url", Value::Null),
                    "is_active": field("is_active", json!(true)),
                    "email_verified": field("email_verified", json!(true)),
                    "created_at": field("created_at", Value::Null),
                    "last_login": field("last_login", Value::Null),
                    "prefs": field("prefs", Value::Null),
                    "role": field("role", json!("USER")),
                }
            })
        }
    };
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    set_no_store_headers(resp.headers_mut(), true);
    resp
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
    sign_in_response(&headers, peer, &state, &user).await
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
    sign_in_response(&headers, peer, &state, user).await
}

/// `POST /api/auth/logout[?everywhere=true]`: delete the presented session, or every
/// `web` and `ios` session of its owner and every control-plane sign-in, and clear
/// the cookie. Everywhere ends the control-plane sign-ins first: if that fails,
/// nothing changed and this browser can try again.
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
    let token = presented_credential(&headers)
        .filter(|t| t.starts_with(SESSION_TOKEN_PREFIX) || t.starts_with(PROBE_TOKEN_PREFIX));

    let mut status = StatusCode::NO_CONTENT;
    let params = if query.everywhere {
        match authenticate_user(&headers, &state).await {
            Ok(caller) if caller.device_credential.is_none() => {
                Some(json!({"owner_id": caller.owner_id, "token_hash": Value::Null}))
            }
            Ok(_) => {
                status = StatusCode::FORBIDDEN;
                None
            }
            Err(resp) => {
                status = resp.status();
                None
            }
        }
    } else {
        token.map(|t| json!({"owner_id": Value::Null, "token_hash": sha256_hex(&t)}))
    };
    if let Some(params) = params {
        if query.everywhere {
            if let Err(resp) = end_control_plane_sessions(&state).await {
                return resp;
            }
        }
        if state
            .catalog
            .call("auth.session.delete.v2", params)
            .await
            .is_err()
        {
            status = StatusCode::SERVICE_UNAVAILABLE;
        }
    }

    let mut resp = status.into_response();
    append_clear_session_cookie(resp.headers_mut(), secure);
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

/// `GET /api/auth/accept-handoff`: the browser returns from the control plane with a
/// one-use code. Exchange it for identity, sign the person in, go to `return_to`.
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
    let Some(code) = query.code.as_deref().filter(|s| !s.is_empty()) else {
        return handoff_failure_redirect(return_to, "handoff_missing", false, None, None);
    };
    if !hosted_cookie_origin_is_secure(&state.auth, cfg) {
        return handoff_failure_redirect(return_to, "auth_misconfigured", false, None, None);
    }

    // Ignore browser prefetchers so they never spend a one-use handoff code.
    let header_str = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    };
    let fetch_dest = header_str("sec-fetch-dest");
    if header_str("purpose").contains("prefetch")
        || header_str("sec-purpose").contains("prefetch")
        || (!fetch_dest.is_empty() && fetch_dest != "document")
    {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        set_no_store_headers(resp.headers_mut(), false);
        return resp;
    }

    let Some(tenant_state) = query.tenant_state.as_deref().filter(|s| !s.is_empty()) else {
        return handoff_failure_redirect(return_to, "login_state_not_returned", false, None, None);
    };
    let Ok(expected_secret) = tenant_login_cookie_secret(internal_api_secret(&state), tenant_state)
    else {
        return handoff_failure_redirect(return_to, "auth_misconfigured", false, None, None);
    };
    let (Some(login_cookie_name), Some(expected_secret)) = (
        tenant_login_cookie_name(tenant_state, true),
        expected_secret,
    ) else {
        return handoff_failure_redirect(return_to, "login_state_malformed", false, None, None);
    };
    let actual_secret = extract_cookie(&headers, &login_cookie_name);
    if actual_secret.is_none() && tenant_login_state_has_expired(tenant_state) {
        // A restored tab: start a fresh sign-in instead of showing an error.
        let safe_return =
            normalize_local_return_to(return_to).unwrap_or_else(|| "/timeline".into());
        return redirect_response(
            &format!(
                "/api/auth/start-handoff?return_to={}",
                percent_encode(&safe_return)
            ),
            StatusCode::SEE_OTHER,
        );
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

    let identity =
        match exchange_handoff_code(&state, cp_url, code, &tenant, tenant_state, None, "web").await
        {
            Ok(identity) => identity,
            Err(err) => {
                let error_code = match err.status {
                    404 | 410 => "handoff_expired",
                    403 => "login_state_mismatch",
                    0 | 500.. => "cp_unavailable",
                    _ => "handoff_failed",
                };
                let keep_state = error_code == "cp_unavailable";
                return handoff_failure_redirect(
                    return_to,
                    error_code,
                    !keep_state,
                    Some(tenant_state),
                    err.retry_after.as_deref(),
                );
            }
        };
    let user = match resolve_cp_identity(&state, &identity).await {
        Ok(u) => u,
        Err(resp) => {
            let unavailable = resp.status() == StatusCode::SERVICE_UNAVAILABLE;
            let code = if unavailable {
                "catalog_unavailable"
            } else {
                "handoff_failed"
            };
            return handoff_failure_redirect(
                return_to,
                code,
                !unavailable,
                Some(tenant_state),
                None,
            );
        }
    };
    let token = match user_owner_id(&user) {
        Ok(owner_id) => mint_session(&state, owner_id, "web").await,
        Err(resp) => Err(resp),
    };
    let token = match token {
        Ok(t) => t,
        Err(_) => {
            return handoff_failure_redirect(
                return_to,
                "catalog_unavailable",
                false,
                Some(tenant_state),
                None,
            )
        }
    };

    let safe_return = normalize_local_return_to(return_to).unwrap_or_else(|| "/timeline".into());
    let mut resp = redirect_response(&safe_return, StatusCode::SEE_OTHER);
    append_set_session_cookie(resp.headers_mut(), &token, true);
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(&login_cookie_name, "/", true, true),
    );
    append_cookie_header(
        resp.headers_mut(),
        format_delete_cookie(tenant_handoff_attempt_cookie_name(true), "/", true, true),
    );
    resp
}

/// `POST /api/auth/accept-native-handoff`: the iOS app exchanges its code (with the
/// PKCE verifier) for a bearer session token.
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
    let client_ip = get_client_ip(&headers, peer, cfg.trusted_proxy_hops);
    if let Err(retry_after) = state.auth_runtime.handoff_limiter.enforce(
        &tenant,
        "native",
        Some(&body.tenant_state),
        Some(&client_ip),
    ) {
        return rate_limited_handoff(retry_after);
    }

    let identity = match exchange_handoff_code(
        &state,
        cp_url,
        &body.code,
        &tenant,
        &body.tenant_state,
        Some(&body.code_verifier),
        "ios",
    )
    .await
    {
        Ok(identity) => identity,
        Err(err) => {
            let (status, code) = match err.status {
                0 | 500.. => (StatusCode::SERVICE_UNAVAILABLE, "cp_unavailable"),
                404 | 410 => (StatusCode::GONE, "handoff_expired"),
                403 => (StatusCode::FORBIDDEN, "login_state_mismatch"),
                _ => (StatusCode::BAD_REQUEST, "handoff_failed"),
            };
            return (status, Json(json!({"detail": {"code": code}}))).into_response();
        }
    };
    let token = match resolve_cp_identity(&state, &identity).await {
        Ok(user) => match user_owner_id(&user) {
            Ok(owner_id) => mint_session(&state, owner_id, "ios").await,
            Err(resp) => Err(resp),
        },
        Err(resp) => Err(resp),
    };
    match token {
        Ok(token) => {
            let mut resp = (
                StatusCode::OK,
                Json(json!({"token": token, "token_type": "bearer"})),
            )
                .into_response();
            set_no_store_headers(resp.headers_mut(), false);
            resp
        }
        Err(resp) => resp,
    }
}

async fn tenant_owner_id(state: &AppState) -> Result<i64, Response> {
    let owner = state
        .catalog
        .call("auth.owner.get.v2", json!({}))
        .await
        .map_err(|_| catalog_auth_unavailable())?;
    owner
        .get("owner_id")
        .and_then(Value::as_i64)
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "This tenant has no owner yet"})),
            )
                .into_response()
        })
}

/// `POST /api/internal/auth/sessions` (control plane only): mint a `web` session for
/// canary QA or a read-only `probe` session for monitoring.
pub async fn internal_mint_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<InternalSessionRequest>,
) -> Response {
    if let Err(resp) = crate::routes_utility::require_internal_token(&headers, &state) {
        return resp;
    }
    if body.kind != "web" && body.kind != "probe" {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "kind must be web or probe"})),
        )
            .into_response();
    }
    let token = match tenant_owner_id(&state).await {
        Ok(owner_id) => mint_session(&state, owner_id, &body.kind).await,
        Err(resp) => Err(resp),
    };
    match token {
        Ok(token) => {
            let mut resp = (
                StatusCode::OK,
                Json(json!({"token": token, "kind": body.kind})),
            )
                .into_response();
            set_no_store_headers(resp.headers_mut(), false);
            resp
        }
        Err(resp) => resp,
    }
}

/// `POST /api/internal/auth/sign-out-everywhere` (control plane only): end every
/// `web` and `ios` session, for example after a password reset.
pub async fn internal_sign_out_everywhere_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = crate::routes_utility::require_internal_token(&headers, &state) {
        return resp;
    }
    let owner_id = match tenant_owner_id(&state).await {
        Ok(id) => id,
        Err(resp) if resp.status() == StatusCode::NOT_FOUND => {
            return StatusCode::NO_CONTENT.into_response()
        }
        Err(resp) => return resp,
    };
    match state
        .catalog
        .call(
            "auth.session.delete.v2",
            json!({"owner_id": owner_id, "token_hash": Value::Null}),
        )
        .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => catalog_auth_unavailable(),
    }
}

/// Mint a real `web` session for tests that need a signed-in caller.
#[cfg(test)]
pub async fn test_session_token(state: &AppState, owner_id: i64) -> String {
    mint_session(state, owner_id, "web")
        .await
        .unwrap_or_else(|resp| panic!("test session for owner {owner_id}: {}", resp.status()))
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/auth/methods", get(get_auth_methods_handler))
        .route("/api/auth/status", get(auth_status_handler))
        .route("/api/auth/password", post(password_login_handler))
        .route("/api/auth/google", post(google_sign_in_handler))
        .route("/api/auth/logout", post(logout_handler))
        .route("/api/auth/start-handoff", get(start_handoff_handler))
        .route("/api/auth/accept-handoff", get(accept_handoff_handler))
        .route(
            "/api/auth/accept-native-handoff",
            post(accept_native_handoff_handler),
        )
        .route(
            "/api/internal/auth/sessions",
            post(internal_mint_session_handler),
        )
        .route(
            "/api/internal/auth/sign-out-everywhere",
            post(internal_sign_out_everywhere_handler),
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
    fn session_cookie_names_follow_the_scheme() {
        let mut h_http = HeaderMap::new();
        append_set_session_cookie(&mut h_http, "lhs_a", false);
        let c = h_http.get(header::SET_COOKIE).unwrap().to_str().unwrap();
        assert!(c.starts_with("longhouse_session=lhs_a;"));
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Lax") && !c.contains("Secure"));

        let mut h_https = HeaderMap::new();
        append_set_session_cookie(&mut h_https, "lhs_b", true);
        let c = h_https.get(header::SET_COOKIE).unwrap().to_str().unwrap();
        assert!(c.starts_with("__Host-lh_session=lhs_b;"));
        assert!(c.contains("Secure") && c.contains("Path=/"));

        let mut req = HeaderMap::new();
        req.insert(
            header::COOKIE,
            HeaderValue::from_static("a=1; longhouse_session=lhs_c"),
        );
        assert_eq!(presented_credential(&req).as_deref(), Some("lhs_c"));
        req.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer zdt_d"),
        );
        assert_eq!(presented_credential(&req).as_deref(), Some("zdt_d"));
        req.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic x"));
        assert_eq!(presented_credential(&req), None);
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
        assert_eq!(
            rt.control_plane_url.as_deref(),
            Some("https://cp.example.com")
        );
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
