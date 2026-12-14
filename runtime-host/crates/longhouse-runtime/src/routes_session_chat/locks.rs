//! Per-session advisory locks (`SessionLock`, `SessionLockManager`, and HTTP handlers).

use std::collections::HashMap;
use std::time::Instant;

use axum::extract::{Path as AxumPath, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::http_util::peer_from_extensions;
use crate::routes_auth::authenticate_user;
use crate::AppState;

use super::{load_owned_session, require_browser_caller_own_device};

#[derive(Debug, Clone)]
pub struct SessionLock {
    pub session_id: String,
    pub holder: String,
    pub acquired_at: Instant,
    pub ttl_seconds: u64,
}

impl SessionLock {
    pub fn is_expired(&self) -> bool {
        self.acquired_at.elapsed().as_secs_f64() > self.ttl_seconds as f64
    }

    pub fn time_remaining_seconds(&self) -> f64 {
        let elapsed = self.acquired_at.elapsed().as_secs_f64();
        (self.ttl_seconds as f64 - elapsed).max(0.0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionLockInfo {
    pub locked: bool,
    pub holder: Option<String>,
    pub time_remaining_seconds: Option<f64>,
    pub fork_available: bool,
}

const MAX_SESSION_LOCKS: usize = 4096;

#[derive(Debug, Default)]
pub struct SessionLockManager {
    locks: Mutex<HashMap<String, SessionLock>>,
}

impl SessionLockManager {
    pub fn acquire(
        &self,
        session_id: &str,
        holder: &str,
        ttl_seconds: u64,
    ) -> Option<SessionLock> {
        let mut guard = self.locks.lock();
        guard.retain(|_, lock| !lock.is_expired());
        if guard.contains_key(session_id) || guard.len() >= MAX_SESSION_LOCKS {
            return None;
        }
        let lock = SessionLock {
            session_id: session_id.to_string(),
            holder: holder.to_string(),
            acquired_at: Instant::now(),
            ttl_seconds,
        };
        guard.insert(session_id.to_string(), lock.clone());
        Some(lock)
    }

    pub fn release(&self, session_id: &str, holder: Option<&str>) -> bool {
        let mut guard = self.locks.lock();
        let Some(existing) = guard.get(session_id) else {
            return false;
        };
        if let Some(expected_holder) = holder {
            if existing.holder != expected_holder {
                return false;
            }
        }
        guard.remove(session_id);
        true
    }

    pub fn get_lock_info(&self, session_id: &str) -> Option<SessionLock> {
        let mut guard = self.locks.lock();
        guard.retain(|_, lock| !lock.is_expired());
        guard.get(session_id).cloned()
    }
}

// ---------------------------------------------------------------------------
// 19. Session lock status & release (`GET /lock`, `DELETE /lock`)
// ---------------------------------------------------------------------------

/// `GET /api/sessions/{session_id}/lock`
pub async fn get_session_lock_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    if let Some(lock) = state.session_chat.locks.get_lock_info(&session.id) {
        (
            StatusCode::OK,
            Json(SessionLockInfo {
                locked: true,
                holder: Some(lock.holder.clone()),
                time_remaining_seconds: Some(lock.time_remaining_seconds()),
                fork_available: true,
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::OK,
            Json(SessionLockInfo {
                locked: false,
                holder: None,
                time_remaining_seconds: None,
                fork_available: false,
            }),
        )
            .into_response()
    }
}

/// `DELETE /api/sessions/{session_id}/lock`
pub async fn release_session_lock_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    ext: Extensions,
) -> Response {
    let caller = match authenticate_user(&headers, peer_from_extensions(&ext), &state, true).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let session = match load_owned_session(&state, &session_id, caller.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        require_browser_caller_own_device(&caller, &session, "release a session lock")
    {
        return resp;
    }
    let released = state.session_chat.locks.release(&session.id, None);
    (
        StatusCode::OK,
        Json(json!({
            "released": released,
            "session_id": session_id,
            "lock_session_id": session.id,
        })),
    )
        .into_response()
}
