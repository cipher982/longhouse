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

use crate::auth::{authenticate_headers, AuthOutcome};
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

#[derive(Clone)]
pub struct TokenRateLimiter {
    max_requests: usize,
    buckets: Arc<RwLock<HashMap<String, VecDeque<Instant>>>>,
}

impl Default for TokenRateLimiter {
    fn default() -> Self {
        let max_requests = std::env::var("AGENTS_RATE_LIMIT_MAX_REQUESTS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(600);
        Self {
            max_requests,
            buckets: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl TokenRateLimiter {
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
}

fn env_is_false(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
}

fn env_is_true(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Mirrors Python `require_single_tenant()` (501 in multi-tenant mode).
pub fn require_single_tenant() -> Result<(), (StatusCode, Value)> {
    if !env_is_true("TESTING") && env_is_false("SINGLE_TENANT") {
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

/// Verify an agent-only caller (`X-Agents-Token`, or `--auth-disabled` in dev/test).
/// Browser session cookies/JWTs are intentionally NOT accepted here.
pub async fn verify_agents_caller(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AgentPrincipal, (StatusCode, Value)> {
    require_single_tenant()?;
    if let Some(raw_token) = extract_agents_token(headers) {
        if raw_token.starts_with("zst_") || raw_token.starts_with("zms_") {
            return Err((
                StatusCode::FORBIDDEN,
                json!({"detail": "Scoped session/summary token is not permitted on this device endpoint"}),
            ));
        }
        let token_hash = sha256_hex(raw_token);
        let principal = if let Some(cached) = state.device_token_cache.get(&token_hash).await {
            cached
        } else {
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
            let owner_id = token_obj.and_then(|t| t.get("owner_id")).and_then(Value::as_i64);
            if !valid || owner_id.is_none() {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    json!({"detail": "Invalid or revoked X-Agents-Token"}),
                ));
            }
            let p = AgentPrincipal {
                owner_id: owner_id.unwrap(),
                device_id: token_obj
                    .and_then(|t| t.get("device_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                token_hash: Some(token_hash.clone()),
            };
            state.device_token_cache.put(token_hash.clone(), p.clone()).await;
            p
        };
        let rate_key = format!("tok:{token_hash}:api");
        if let Err(retry_after) = state.rate_limiter.check(&rate_key).await {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                json!({"detail": format!("Rate limit exceeded for agents API token (retry after {retry_after}s).")}),
            ));
        }
        return Ok(principal);
    }

    if state.auth.auth_disabled {
        return Ok(AgentPrincipal {
            owner_id: state.auth.default_owner_id,
            device_id: None,
            token_hash: None,
        });
    }

    Err((
        StatusCode::UNAUTHORIZED,
        json!({"detail": "Missing X-Agents-Token"}),
    ))
}
