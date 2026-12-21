//! Machine/agent device-token authentication (`X-Agents-Token`) with 10s TTL cache.
//!
//! Mirrors `zerg.dependencies.agents_auth._validate_device_token_through_catalogd`:
//! hashes the bearer/header token with SHA-256, checks a bounded 1024-entry in-memory
//! cache (10s TTL), and on miss resolves via in-process `auth.device.resolve.v2`.

use axum::http::{HeaderMap, StatusCode};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use crate::env_config::env_parse_or;
use crate::routes_auth::MachineScope;
use crate::AppState;

const DEVICE_TOKEN_CACHE_TTL: Duration = Duration::from_secs(10);
const DEVICE_TOKEN_CACHE_MAX_ENTRIES: usize = 1024;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const RATE_LIMIT_MAX_BUCKETS: usize = 4096;

#[derive(Debug, Clone)]
pub struct AgentPrincipal {
    pub owner_id: i64,
    #[allow(dead_code)]
    pub device_id: Option<String>,
    pub token_hash: Option<String>,
}

impl AgentPrincipal {
    pub fn machine_scope(&self, state: &AppState) -> MachineScope {
        if state.auth.auth_disabled {
            return MachineScope::Any;
        }
        MachineScope::Only(self.device_id.clone().unwrap_or_default())
    }
}

#[derive(Clone)]
pub struct TokenRateLimiter {
    max_requests: usize,
    buckets: Arc<RwLock<HashMap<String, VecDeque<Instant>>>>,
}

impl Default for TokenRateLimiter {
    fn default() -> Self {
        Self::with_max_requests(env_parse_or("AGENTS_RATE_LIMIT_MAX_REQUESTS", 600))
    }
}

impl TokenRateLimiter {
    pub fn with_max_requests(max_requests: usize) -> Self {
        Self {
            max_requests,
            buckets: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn check(&self, rate_key: &str) -> Result<(), u64> {
        if self.max_requests == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let cutoff = now.checked_sub(RATE_LIMIT_WINDOW).unwrap_or(now);
        let mut guard = self.buckets.write().await;
        if guard.len() > RATE_LIMIT_MAX_BUCKETS {
            guard.retain(|_, q| q.back().is_some_and(|&t| t >= cutoff));
        }
        let q = guard.entry(rate_key.to_string()).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= self.max_requests {
            let oldest = q.front().copied().unwrap_or(now);
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = RATE_LIMIT_WINDOW.saturating_sub(elapsed).as_secs() + 1;
            return Err(retry_after);
        }
        q.push_back(now);
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct CachedToken {
    expires_at: Instant,
    principal: AgentPrincipal,
}

#[derive(Default, Clone)]
pub struct DeviceTokenCache {
    inner: Arc<RwLock<HashMap<String, CachedToken>>>,
}

impl DeviceTokenCache {
    pub async fn get(&self, token_hash: &str) -> Option<AgentPrincipal> {
        let now = Instant::now();
        let guard = self.inner.read().await;
        let entry = guard.get(token_hash)?;
        if entry.expires_at > now {
            Some(entry.principal.clone())
        } else {
            None
        }
    }

    pub async fn put(&self, token_hash: String, principal: AgentPrincipal) {
        let now = Instant::now();
        let mut guard = self.inner.write().await;
        if guard.len() >= DEVICE_TOKEN_CACHE_MAX_ENTRIES {
            guard.retain(|_, v| v.expires_at > now);
        }
        if guard.len() >= DEVICE_TOKEN_CACHE_MAX_ENTRIES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(
            token_hash,
            CachedToken {
                expires_at: now + DEVICE_TOKEN_CACHE_TTL,
                principal,
            },
        );
    }

    /// Clear cached device tokens immediately (called on token revocation).
    pub async fn clear(&self) {
        self.inner.write().await.clear();
    }
}

/// Mirrors Python `require_single_tenant()` (501 in multi-tenant mode).
pub fn require_single_tenant(
    single_tenant: bool,
    testing: bool,
) -> Result<(), (StatusCode, Value)> {
    if !testing && !single_tenant {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            json!({"detail": "Multi-tenant agents API is not implemented"}),
        ));
    }
    Ok(())
}

fn sha256_hex(raw: &str) -> String {
    let mut h = Sha256::new();
    h.update(raw.as_bytes());
    format!("{:x}", h.finalize())
}

fn extract_agents_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-agents-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Debug)]
pub enum AgentAuthError {
    Http(StatusCode, Value),
}

/// Resolve a raw `zdt_` device token against the cache + catalogd (`auth.device.resolve.v2`).
pub async fn resolve_device_token_raw(
    raw_token: &str,
    state: &AppState,
) -> Result<AgentPrincipal, (StatusCode, Value)> {
    let token_hash = sha256_hex(raw_token);
    if let Some(cached) = state.device_token_cache.get(&token_hash).await {
        return Ok(cached);
    }
    let resolved = state
        .catalog
        .call(
            "auth.device.resolve.v2",
            json!({
                "token_hash": token_hash,
                "touch_last_used": true,
                "touch_interval_seconds": 300,
            }),
        )
        .await
        .map_err(|err| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": format!("device token validation unavailable: {}", err.message)}),
            )
        })?;
    let valid = resolved
        .get("valid")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let token_obj = resolved.get("token").and_then(Value::as_object);
    let owner_id = token_obj
        .and_then(|t| t.get("owner_id"))
        .and_then(Value::as_i64);
    if !valid || owner_id.is_none() {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({"detail": "Invalid or revoked device token"}),
        ));
    }
    let principal = AgentPrincipal {
        owner_id: owner_id.unwrap(),
        device_id: token_obj
            .and_then(|t| t.get("device_id"))
            .and_then(Value::as_str)
            .map(str::to_string),
        token_hash: Some(token_hash.clone()),
    };
    state
        .device_token_cache
        .put(token_hash, principal.clone())
        .await;
    Ok(principal)
}

/// Verify an agent-only caller (`X-Agents-Token`, or `--auth-disabled` in dev/test).
/// Browser session cookies/JWTs are intentionally NOT accepted here.
pub async fn verify_agents_caller(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AgentPrincipal, AgentAuthError> {
    verify_agents_caller_inner(headers, state, true).await
}

/// Verify an agent caller without spending the generic API bucket. Routes that
/// own a dedicated lane (runtime events, heartbeat) enforce that lane themselves.
///
/// Storage-v2 writes must stay on this path. A first import is thousands of
/// small writes, and counting them against the 600 requests/60 s bucket held a
/// 2.15 GB import to exactly 600 writes a minute while the host idled (51
/// minutes, 14,911 HTTP 429s; each 429 mid-envelope failed the envelope and
/// re-uploaded it, 29.5k writes for 5.9k of work, and starved live runtime
/// event batches). Writes admit on real resources instead (lane-isolated
/// worker pools with live capacity reserved, catalog `resource_exhausted`,
/// disk and stored-byte admission). Removing the count took that import from
/// 3,060 s to 460-500 s.
pub async fn verify_agents_caller_without_rate_limit(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AgentPrincipal, AgentAuthError> {
    verify_agents_caller_inner(headers, state, false).await
}

pub async fn enforce_agents_lane(
    state: &AppState,
    principal: &AgentPrincipal,
    lane: &str,
) -> Result<(), u64> {
    let Some(ref token_hash) = principal.token_hash else {
        return Ok(());
    };
    state
        .rate_limiter
        .check(&format!("tok:{token_hash}:{lane}"))
        .await
}

async fn verify_agents_caller_inner(
    headers: &HeaderMap,
    state: &AppState,
    check_rate: bool,
) -> Result<AgentPrincipal, AgentAuthError> {
    require_single_tenant(
        state.auth_runtime.config.single_tenant,
        state.auth_runtime.config.testing,
    )
    .map_err(|(c, b)| AgentAuthError::Http(c, b))?;
    if let Some(raw_token) = extract_agents_token(headers) {
        if raw_token.starts_with("zst_") || raw_token.starts_with("zms_") {
            return Err(AgentAuthError::Http(
                StatusCode::FORBIDDEN,
                json!({"detail": "Scoped session/summary token is not permitted on this device endpoint"}),
            ));
        }
        match resolve_device_token_raw(raw_token, state).await {
            Ok(principal) => {
                if check_rate {
                    if let Some(ref token_hash) = principal.token_hash {
                        let rate_key = format!("tok:{token_hash}:api");
                        if let Err(retry_after) = state.rate_limiter.check(&rate_key).await {
                            return Err(AgentAuthError::Http(
                                StatusCode::TOO_MANY_REQUESTS,
                                json!({"detail": format!("Rate limit exceeded for agents API token (retry after {retry_after}s).")}),
                            ));
                        }
                    }
                }
                return Ok(principal);
            }
            Err((StatusCode::UNAUTHORIZED, _)) if state.auth.auth_disabled => {
                // Match Python agents_auth.py: in auth_disabled mode an unrecognized
                // X-Agents-Token falls back to default_owner_id rather than 401.
                return Ok(AgentPrincipal {
                    owner_id: state.auth.default_owner_id,
                    device_id: None,
                    token_hash: None,
                });
            }
            Err((code, body)) => return Err(AgentAuthError::Http(code, body)),
        }
    }

    if state.auth.auth_disabled {
        return Ok(AgentPrincipal {
            owner_id: state.auth.default_owner_id,
            device_id: None,
            token_hash: None,
        });
    }

    Err(AgentAuthError::Http(
        StatusCode::UNAUTHORIZED,
        json!({"detail": "Missing X-Agents-Token"}),
    ))
}
