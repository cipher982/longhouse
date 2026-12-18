//! Wave 4A: Machine control dispatch, Console turn dispatcher, and remaining agent/timeline
//! control & ingest endpoints for `longhouse-runtime`.
//!
//! Exports:
//! - [`ConsoleTurnDispatcher`]: per-tenant serialized Console turn dispatcher with bounded
//!   idle-evicting per-session mutexes, single authoritative `dispatch_console_turn` /
//!   `dispatch_claimed_turn` / `reconcile_machine_turns`, deterministic `run_id` command IDs,
//!   owner+device fencing, and attachment manifest handoff.
//! - [`trigger_console_next_turns`]: non-blocking inline wake for `console_next_turns`
//!   returned by `session.runtime.apply.v2` or Console turn enqueue.
//! - [`spawn_console_background_tasks`]: per-tenant background loop driven by
//!   `ControlRegistry::subscribe_connect_events()` + periodic recovery ticker, owned by
//!   `state.lifecycle.tasks` and exiting promptly on `TenantCancel::cancelled()`.
//! - [`router`]: Axum router registering the 12 HTTP endpoints with wire parity against
//!   FastAPI (`schemas/routes.json`).
//! - Managed-session (`zst_`) token minting & verification matching
//!   `server/zerg/auth/managed_session_tokens.py`.
//! - Bounded preview-file path validation, size caps, and binary block frame decoder.
//!
//! Architectural invariants:
//! - Zero process-global mutable tenant state.
//! - Zero `std::env::var` reads inside handlers or dispatcher logic.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use chrono::{DateTime, Utc};
use longhouse_catalog_core::state_reducer::MAX_MACHINE_EVIDENCE_BYTES;
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::is_canonical_uuid;
use longhouse_core::state_contract::{PRESENTATION_POLICY_VERSION, STATE_CONTRACT_VERSION};
use longhouse_core::state_projector::project_catalog_session_facts;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex};
use uuid::Uuid;

use crate::agent_auth::{
    enforce_agents_lane, verify_agents_caller, verify_agents_caller_without_rate_limit,
    AgentAuthError,
};
use crate::http_util::json_err;
use crate::routes_auth::authenticate_user;
use crate::AppState;

// ---------------------------------------------------------------------------
// Constants (aligned with Python FastAPI contracts)
// ---------------------------------------------------------------------------

pub const CONSOLE_TURN_START_COMMAND: &str = "session.turn.start";
/// A starting turn whose machine is not connected: it waits, it has not failed.
pub const MACHINE_OFFLINE_CODE: &str = "machine_offline";
pub const CONSOLE_STARTING_TTL_SECS: i64 = 5 * 60;
pub const CONSOLE_RECOVERY_INTERVAL_SECS: u64 = 30;
pub const WAKE_FALLBACK_MESSAGE: &str = "Background work update";

pub const MAX_SESSION_DISPATCH_LOCKS: usize = 4096;

#[allow(unused_imports)]
pub use crate::routes_session_chat::managed_token::{
    ManagedSessionToken, MANAGED_SESSION_SCOPE_COORDINATION, MANAGED_SESSION_SCOPE_HOOK,
    MANAGED_SESSION_SELF_HOST_AUDIENCE, MANAGED_SESSION_TOKEN_ISSUER, MANAGED_SESSION_TOKEN_KIND,
    MANAGED_SESSION_TOKEN_LIFETIME_SECS, MANAGED_SESSION_TOKEN_PREFIX,
};

pub const FILE_PREVIEW_BLOCK_BYTES: usize = 512 * 1024;
pub const FILE_PREVIEW_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const FILE_PREVIEW_MAX_PATH_LEN: usize = 4096;
pub const FILE_PREVIEW_WINDOW: usize = 3;
const FILE_PREVIEW_RATE_LIMIT: usize = 60;
const FILE_PREVIEW_RATE_WINDOW: Duration = Duration::from_secs(60);

pub const MAX_HEARTBEAT_DECODED_BYTES: usize = 8 * 1024 * 1024;
const HEARTBEAT_RAW_JSON_MAX_BYTES: usize = 512 * 1024;
const DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECS: &str = "120";
const DEFAULT_MANAGED_SESSION_LEASE_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_MANAGED_SESSION_LEASE_TTL_MS: i64 = 60 * 60 * 1000;
const MACHINE_SCOPE_MAX_AGE_SECS: i64 = 90;
const MACHINE_SCOPE_CLOCK_SKEW_SECS: i64 = 10;

const ARCHIVE_BACKLOG_CONTROL_COMMAND: &str = "archive.backlog_control";
const ARCHIVE_BACKLOG_CONTROL_COMMAND_V2: &str = "archive.backlog_control.v2";

const SIGN_IN_COMMAND_START: &str = "provider.sign_in.start";
const SIGN_IN_COMMAND_CODE: &str = "provider.sign_in.code";
const SIGN_IN_COMMAND_CANCEL: &str = "provider.sign_in.cancel";
const SIGN_IN_START_TIMEOUT_SECS: u64 = 30;
const SIGN_IN_ACTION_TIMEOUT_SECS: u64 = 15;

const DIRECTED_INPUT_PROVIDERS: &[&str] = &["claude", "codex", "omp", "opencode", "cursor", "pi"];

const HEARTBEAT_READER_FIELDS: &[&str] = &[
    "archive_backlog",
    "history_import",
    "resource_usage",
    "shipping_progress",
    "storage_v2_outbox",
    "runtime_event_outbox",
    "managed_launch_recovery",
    "update",
    "last_ship_at",
    "last_ship_result",
    "last_ship_error_kind",
    "last_ship_error_message",
    "last_ship_http_status",
    "ship_attempts_10m",
    "ship_successes_10m",
    "ship_rate_limited_10m",
    "ship_server_errors_10m",
    "ship_retryable_client_errors_10m",
    "ship_connect_errors_10m",
];

const MACHINE_EVIDENCE_DISPOSITIONS: &[&str] = &[
    "applied",
    "partial",
    "disabled",
    "failed",
    "no_evidence",
    "oversize_evidence",
    "rejected",
    "unknown",
    "unsupported_schema",
];

const PRIMARY_PRESENTATION_KEYS: &[&str] = &[
    "closed",
    "launch_failed",
    "starting",
    "needs_answer",
    "needs_approval",
    "compacting",
    "thinking",
    "executing",
    "stalled",
    "delegated_work",
    "provider_auth_required",
    "provider_model_unavailable",
    "provider_error",
    "idle",
    "ended",
    "ready",
    "no_recent_activity",
    "imported",
    "activity_unknown",
];

const ACCESS_PRESENTATION_KEYS: &[&str] = &[
    "live_control",
    "reattach",
    "control_degraded",
    "control_disconnected",
    "control_unknown",
    "read_only",
    "observe_only",
    "search_only",
    "closed",
    "machine_offline",
    "console_no_turn_path",
    "console_no_target",
];

const TRANSCRIPT_PRESENTATION_KEYS: &[&str] = &["transcript_lagging"];
const SIGNAL_STATES: &[&str] = &["attention", "working", "quiet", "unknown", "closed"];
const SHADOW_SUPPORTED_FAMILIES: &[&str] = &[
    "mode",
    "disposition",
    "launch",
    "run",
    "activity",
    "delegation",
    "control",
];
const SHADOW_UNSUPPORTED_FAMILIES: &[&str] =
    &["pending_interaction", "transcript", "host", "presentation"];
const CANONICAL_AUTH_PROVIDERS: &[&str] = &[
    "antigravity",
    "claude",
    "codex",
    "cursor",
    "omp",
    "opencode",
    "pi",
];

// ---------------------------------------------------------------------------
// Per-tenant ConsoleTurnDispatcher
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct OwnerRateLimiter {
    buckets: StdMutex<HashMap<i64, VecDeque<Instant>>>,
}

impl OwnerRateLimiter {
    fn check(&self, owner_id: i64, limit: usize, window: Duration) -> Result<(), u64> {
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        let mut guard = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() > 1024 {
            guard.retain(|_, q| q.back().is_some_and(|&t| t >= cutoff));
        }
        let q = guard.entry(owner_id).or_default();
        while q.front().is_some_and(|&t| t < cutoff) {
            q.pop_front();
        }
        if q.len() >= limit {
            let oldest = q.front().copied().unwrap_or(now);
            let elapsed = now.saturating_duration_since(oldest);
            let retry_after = window.saturating_sub(elapsed).as_secs() + 1;
            return Err(retry_after);
        }
        q.push_back(now);
        Ok(())
    }
}

/// Per-tenant serialized Console turn dispatcher.
///
/// Lives on `AppState` / `TenantContext` (`pub console_dispatcher: Arc<ConsoleTurnDispatcher>`).
/// Guarantees that concurrent inline wakes, reconnect reconciliations, and periodic recovery
/// sweeps targeting the same `session_id` serialize cleanly and never launch duplicate runs.
#[derive(Debug)]
pub struct ConsoleTurnDispatcher {
    session_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    max_locks: usize,
    file_preview_limiter: OwnerRateLimiter,
}

impl Default for ConsoleTurnDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ConsoleTurnDispatcher {
    pub fn new() -> Self {
        Self::with_max_locks(MAX_SESSION_DISPATCH_LOCKS)
    }

    pub fn with_max_locks(max_locks: usize) -> Self {
        Self {
            session_locks: StdMutex::new(HashMap::new()),
            max_locks: max_locks.max(1),
            file_preview_limiter: OwnerRateLimiter::default(),
        }
    }

    /// Acquire (or create) the per-session serialization lock, evicting idle entries
    /// whenever the table reaches its bound.
    pub fn session_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(session_id) {
            return Arc::clone(existing);
        }
        if guard.len() >= self.max_locks {
            guard.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        guard.insert(session_id.to_string(), Arc::clone(&lock));
        lock
    }

    /// Evict a session lock entry if no caller still holds a reference to it.
    pub fn release_idle_session_lock(&self, session_id: &str) {
        let mut guard = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(session_id)
            .is_some_and(|lock| Arc::strong_count(lock) <= 1)
        {
            guard.remove(session_id);
        }
    }

    pub fn cached_session_lock_count(&self) -> usize {
        self.session_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Authoritative dispatch entry point for a Console session's current `starting` turn.
    ///
    /// Serialized per `session_id` so inline wakes, reconnect reconciliation, and periodic
    /// recovery never race to start the same turn twice.
    pub async fn dispatch_console_turn(
        &self,
        state: &AppState,
        owner_id: i64,
        session_id: &str,
        turn_id: Option<&str>,
    ) -> Result<Value, String> {
        let lock = self.session_lock(session_id);
        let outcome = {
            let _guard = lock.lock().await;
            let current = state
                .catalog
                .call(
                    "session.console.turn.current.v2",
                    json!({
                        "session_id": session_id,
                        "owner_id": owner_id,
                    }),
                )
                .await
                .map_err(|err| format!("catalog error: {}", err.message))?;

            if current.get("found").and_then(Value::as_bool) != Some(true) {
                return Err("session_not_found: Console session was not found".to_string());
            }
            let Some(turn) = current.get("turn").filter(|v| v.is_object()).cloned() else {
                return Ok(json!({
                    "dispatched": false,
                    "reason": "no_active_turn",
                    "session_id": session_id,
                }));
            };
            if let Some(expected_tid) = turn_id {
                let actual_tid = turn.get("turn_id").and_then(Value::as_str).unwrap_or("");
                if !expected_tid.is_empty() && actual_tid != expected_tid {
                    return Ok(json!({
                        "dispatched": false,
                        "reason": "turn_id_mismatch",
                        "turn": turn,
                    }));
                }
            }
            let turn_state = turn.get("state").and_then(Value::as_str).unwrap_or("");
            if turn_state != "starting" || turn.get("run_id").and_then(Value::as_str).is_none() {
                return Ok(json!({
                    "dispatched": false,
                    "reason": "not_starting",
                    "turn": turn,
                }));
            }
            dispatch_claimed_turn_locked(state, owner_id, turn).await
        };
        drop(lock);
        self.release_idle_session_lock(session_id);
        outcome
    }

    /// Dispatch a turn already claimed by catalogd (e.g. from `console_next_turns` or
    /// `session.console.turn.enqueue.v2`), serialized under the session's lock and
    /// re-validated against authoritative catalog state to prevent duplicate launches.
    pub async fn dispatch_claimed_turn(
        &self,
        state: &AppState,
        owner_id: i64,
        turn: &Value,
    ) -> Result<Value, String> {
        let Some(session_id) = turn.get("session_id").and_then(Value::as_str) else {
            return Err("claimed turn missing session_id".to_string());
        };
        let expected_turn_id = turn.get("id").and_then(Value::as_str);
        self.dispatch_console_turn(state, owner_id, session_id, expected_turn_id)
            .await
    }

    /// Replay/reconcile all `starting` Console turns assigned to `(owner_id, device_id)`.
    ///
    /// Called on Machine Agent reconnect and from the periodic per-tenant recovery loop.
    /// Uses deterministic `command_id == run_id` so the Machine Agent's durable claim
    /// registry returns any existing launch outcome instead of spawning a second process.
    pub async fn reconcile_machine_turns(
        &self,
        state: &AppState,
        owner_id: i64,
        device_id: &str,
    ) -> usize {
        if state.lifecycle.cancel.is_cancelled() || !state.admission.is_open() {
            return 0;
        }
        let resp = match state
            .catalog
            .call(
                "session.console.turn.starting_for_device.v2",
                json!({
                    "owner_id": owner_id,
                    "device_id": device_id,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(
                    owner_id,
                    device_id,
                    error = %err.message,
                    "reconcile_machine_turns failed to read starting turns"
                );
                return 0;
            }
        };
        let Some(turns) = resp.get("turns").and_then(Value::as_array) else {
            return 0;
        };
        let mut reconciled = 0usize;
        for turn in turns {
            if state.lifecycle.cancel.is_cancelled() {
                break;
            }
            if !turn.is_object() {
                continue;
            }
            let Some(session_id) = turn.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            let lock = self.session_lock(session_id);
            // A held lock is a dispatch waiting on this machine's reply, and
            // that reply settles the turn; the sweep moves on to the next.
            if let Ok(_guard) = lock.try_lock() {
                if reconcile_single_starting_turn_locked(state, owner_id, device_id, turn).await {
                    reconciled += 1;
                }
            }
            drop(lock);
            self.release_idle_session_lock(session_id);
        }
        reconciled
    }
}

// ---------------------------------------------------------------------------
// Console Turn Dispatch Internals
// ---------------------------------------------------------------------------

fn console_turn_is_expired(turn: &Value, now: DateTime<Utc>) -> bool {
    let raw = turn
        .get("updated_at")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| turn.get("created_at").and_then(Value::as_str));
    let Some(raw) = raw else {
        return false;
    };
    let Some(started_at) = parse_sqlite_utc(raw) else {
        return false;
    };
    (now - started_at).num_seconds() > CONSOLE_STARTING_TTL_SECS
}

fn build_turn_start_payload(turn: &Value, provider: &str) -> Value {
    let mut payload = Map::new();
    if let Some(cfg) = turn.get("provider_config").and_then(Value::as_object) {
        for (k, v) in cfg {
            payload.insert(k.clone(), v.clone());
        }
    }
    let origin = turn
        .get("origin")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("user");
    payload.insert(
        "run_id".to_string(),
        json!(turn.get("run_id").and_then(Value::as_str).unwrap_or("")),
    );
    payload.insert(
        "thread_id".to_string(),
        json!(turn.get("thread_id").and_then(Value::as_str).unwrap_or("")),
    );
    payload.insert(
        "turn_id".to_string(),
        json!(turn.get("turn_id").and_then(Value::as_str).unwrap_or("")),
    );
    payload.insert(
        "client_request_id".to_string(),
        json!(turn
            .get("client_request_id")
            .and_then(Value::as_str)
            .unwrap_or("")),
    );
    payload.insert("provider".to_string(), json!(provider));
    payload.insert(
        "cwd".to_string(),
        json!(turn.get("cwd").and_then(Value::as_str).unwrap_or("")),
    );
    let raw_msg = turn.get("message").and_then(Value::as_str).unwrap_or("");
    payload.insert("message".to_string(), json!(raw_msg));
    payload.insert("launch_surface".to_string(), json!("console"));
    payload.insert("origin".to_string(), json!(origin));
    if origin == "wake" {
        payload.insert(
            "wake_id".to_string(),
            json!(turn.get("wake_id").and_then(Value::as_str).unwrap_or("")),
        );
        payload.insert(
            "invocation_id".to_string(),
            json!(turn
                .get("invocation_id")
                .and_then(Value::as_str)
                .unwrap_or("")),
        );
        if raw_msg.is_empty() {
            payload.insert("message".to_string(), json!(WAKE_FALLBACK_MESSAGE));
        }
    } else {
        payload.insert("launch_actor".to_string(), json!("user"));
    }
    if let Some(report_id) = turn
        .get("report_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        payload.insert("report_id".to_string(), json!(report_id));
    }
    if let Some(attachments) = turn
        .get("attachments")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        payload.insert("attachments".to_string(), Value::Array(attachments.clone()));
    }
    for key in [
        "resume_provider_thread_id",
        "resume_session_file",
        "fork_from_provider_thread_id",
        "fork_from_session_id",
        "provider_prompt_prefix",
    ] {
        if let Some(val) = turn.get(key) {
            if !val.is_null() && val.as_str().map(|s| !s.is_empty()).unwrap_or(true) {
                payload.insert(key.to_string(), val.clone());
            }
        }
    }
    Value::Object(payload)
}

async fn persist_native_binding_result(state: &AppState, turn: &Value, response_message: &Value) {
    let provider = turn
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if provider != "pi" && provider != "omp" {
        return;
    }
    let Some(result) = response_message.get("result").and_then(Value::as_object) else {
        return;
    };
    let provider_session_id = result
        .get("provider_thread_id")
        .or_else(|| result.get("provider_session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let source_path = result
        .get("session_file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(provider_session_id), Some(source_path)) = (provider_session_id, source_path) else {
        return;
    };
    let session_id = turn.get("session_id").and_then(Value::as_str).unwrap_or("");
    let thread_id = turn.get("thread_id").and_then(Value::as_str).unwrap_or("");
    let run_id = turn.get("run_id").and_then(Value::as_str).unwrap_or("");
    let device_id = turn
        .get("device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut hasher = Sha256::new();
    hasher.update(format!("{run_id}:{provider_session_id}:{source_path}").as_bytes());
    let dedupe_key = format!("console-binding:{:x}", hasher.finalize());

    let event = json!({
        "runtime_key": format!("{provider}:{session_id}"),
        "session_id": session_id,
        "thread_id": thread_id,
        "run_id": run_id,
        "provider": provider,
        "device_id": device_id,
        "source": "console_turn_start",
        "kind": "binding_signal",
        "occurred_at": Utc::now().to_rfc3339(),
        "dedupe_key": dedupe_key,
        "payload": {
            "provider_session_id": provider_session_id,
            "source_path": source_path,
        },
    });
    if let Err(err) = state
        .catalog
        .call("session.runtime.apply.v2", json!({"events": [event]}))
        .await
    {
        tracing::warn!(
            session_id,
            run_id,
            error = %err.message,
            "failed to persist Pi/OMP native binding result"
        );
    }
}

fn classify_provider_failure_class(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.contains("went to sleep")
        || lower.contains("sleep mid-response")
        || lower.contains("computer was asleep")
        || lower.contains("machine went to sleep")
        || lower.contains("system went to sleep")
    {
        return "machine_slept";
    }
    if lower.contains("insufficient_quota")
        || lower.contains("insufficient quota")
        || lower.contains("exceeded your current quota")
        || lower.contains("credit balance")
        || lower.contains("out of credits")
        || lower.contains("usage_limit")
        || lower.contains("usage limit")
        || lower.contains("quota_exceeded")
        || lower.contains("payment required")
        || lower.contains("billing_error")
        || lower.contains("account_on_hold")
    {
        return "quota";
    }
    if lower.contains("invalid_api_key")
        || lower.contains("invalid api key")
        || lower.contains("incorrect api key")
        || lower.contains("api_key_invalid")
        || lower.contains("authentication")
        || lower.contains("unauthorized")
        || lower.contains("unauthorised")
        || lower.contains("not logged in")
        || lower.contains("please run /login")
        || lower.contains("permission_denied")
        || lower.contains("token expired")
        || lower.contains("token has expired")
        || lower.contains("invalid_grant")
        || lower.contains("re-authenticate")
    {
        return "auth";
    }
    if lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains(" 429")
        || lower.contains("resource_exhausted")
    {
        return "rate_limit";
    }
    if lower.contains("model_not_found")
        || lower.contains("unknown model")
        || lower.contains("no such model")
        || lower.contains("invalid model")
        || lower.contains("not_found_error")
    {
        return "model";
    }
    if lower.contains("overloaded")
        || lower.contains("server_error")
        || lower.contains("internal server error")
        || lower.contains("service unavailable")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
    {
        return "server";
    }
    if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("connection closed")
        || lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("could not resolve")
        || lower.contains("unreachable")
        || lower.contains("stream disconnected")
    {
        return "network";
    }
    if lower.contains("panic")
        || lower.contains("segmentation fault")
        || lower.contains("sigsegv")
        || lower.contains("sigkill")
        || lower.contains("exited unexpectedly")
        || lower.contains("exited unsuccessfully")
        || lower.contains("exited before the turn ended")
        || lower.contains("exited during the turn")
    {
        return "crash";
    }
    "other"
}

fn failure_code_for_class(cls: &str) -> &'static str {
    match cls {
        "machine_slept" => "machine_slept",
        "auth" => "provider_auth_invalid",
        "quota" => "provider_quota_exceeded",
        "rate_limit" => "provider_rate_limited",
        "model" => "provider_model_unavailable",
        "server" => "provider_unavailable",
        "network" => "provider_unreachable",
        "crash" => "provider_crashed",
        _ => "provider_error",
    }
}

fn classify_launch_failure(detail: &str) -> Option<&'static str> {
    let cls = classify_provider_failure_class(detail);
    if matches!(
        cls,
        "machine_slept" | "auth" | "quota" | "rate_limit" | "model" | "server" | "network"
    ) {
        Some(failure_code_for_class(cls))
    } else {
        None
    }
}

async fn update_console_turn_state(
    state: &AppState,
    owner_id: i64,
    turn: &Value,
    next_state: &str,
    error_code: Option<&str>,
    error: Option<&str>,
    preserve_updated_at: Option<&str>,
) -> Result<Value, String> {
    update_console_turn_delivery(
        state,
        owner_id,
        turn,
        next_state,
        true,
        error_code,
        error,
        preserve_updated_at,
    )
    .await
}

/// [`update_console_turn_state`] for a turn whose provider may not hold the
/// prompt yet: with `prompt_delivered` false an active turn's message keeps
/// sending until the run's `prompt_delivered` signal.
#[allow(clippy::too_many_arguments)]
async fn update_console_turn_delivery(
    state: &AppState,
    owner_id: i64,
    turn: &Value,
    next_state: &str,
    prompt_delivered: bool,
    error_code: Option<&str>,
    error: Option<&str>,
    preserve_updated_at: Option<&str>,
) -> Result<Value, String> {
    let updated_at = preserve_updated_at
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    state
        .catalog
        .call(
            "session.console.turn.update.v2",
            json!({
                "turn": {
                    "turn_id": turn.get("turn_id").and_then(Value::as_str),
                    "run_id": turn.get("run_id").and_then(Value::as_str),
                    "owner_id": owner_id,
                    "session_id": turn.get("session_id").and_then(Value::as_str),
                    "thread_id": turn.get("thread_id").and_then(Value::as_str),
                    "provider": turn.get("provider").and_then(Value::as_str),
                    "device_id": turn.get("device_id").and_then(Value::as_str),
                    "state": next_state,
                    "prompt_delivered": prompt_delivered,
                    "expected_state": "starting",
                    "error_code": error_code,
                    "error": error,
                    "updated_at": updated_at,
                }
            }),
        )
        .await
        .map_err(|err| format!("session.console.turn.update.v2 failed: {}", err.message))
}

async fn dispatch_claimed_turn_locked(
    state: &AppState,
    owner_id: i64,
    initial_turn: Value,
) -> Result<Value, String> {
    let mut current_turn = initial_turn;
    // Iterative FIFO loop (bounded to prevent runaway cascades)
    for _ in 0..32 {
        let turn_id = current_turn
            .get("turn_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "turn missing turn_id".to_string())?
            .to_string();
        let run_id = current_turn
            .get("run_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "turn missing run_id".to_string())?
            .to_string();
        let session_id = current_turn
            .get("session_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "turn missing session_id".to_string())?
            .to_string();
        let provider = current_turn
            .get("provider")
            .and_then(Value::as_str)
            .ok_or_else(|| "turn missing provider".to_string())?
            .to_string();
        let device_id = current_turn
            .get("device_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "turn missing device_id".to_string())?
            .to_string();
        let capability = format!("{provider}.turn_start");

        let machine = state
            .control_registry
            .get_machine(owner_id, &device_id)
            .await;
        let capable = machine
            .as_ref()
            .is_some_and(|m| m.supports.iter().any(|s| s == &capability));

        if machine.is_none() {
            // The machine is not connected. The message waits for it: its
            // connect event replays every starting turn (`reconcile_machine_turns`).
            let msg = "Waiting for the machine to connect";
            let upd = update_console_turn_state(
                state,
                owner_id,
                &current_turn,
                "starting",
                Some(MACHINE_OFFLINE_CODE),
                Some(msg),
                current_turn.get("updated_at").and_then(Value::as_str),
            )
            .await?;
            let persisted = upd.get("turn").cloned().unwrap_or(Value::Null);
            return Ok(json!({
                "turn_id": turn_id,
                "run_id": run_id,
                "session_id": session_id,
                "state": persisted.get("state").and_then(Value::as_str).unwrap_or("starting"),
                "error_code": MACHINE_OFFLINE_CODE,
                "error": msg,
            }));
        }

        let mut error_code: Option<String> = None;
        let mut error_msg: Option<String> = None;
        let mut replayed_terminal_state: Option<&'static str> = None;
        // A Machine Agent may acknowledge a turn before its provider holds the
        // prompt (OMP: at spawn). Absent means it does.
        let mut prompt_delivered = true;

        if !capable {
            error_code = Some("adapter_unavailable".to_string());
            error_msg = Some(format!("Machine Agent does not advertise {capability}"));
        } else {
            let payload = build_turn_start_payload(&current_turn, &provider);
            let mut drain_rx = state.admission.subscribe_drain();
            let cancel = state.lifecycle.cancel.clone();

            let cmd_fut = state.control_registry.send_command_for_session(
                owner_id,
                &device_id,
                run_id.clone(),
                CONSOLE_TURN_START_COMMAND,
                Some(session_id.as_str()),
                payload,
                // Every adapter replies once its provider process is spawned
                // and claimed, so the reply is the signal; a dropped channel
                // fails the wait at once and the reconcile replays `run_id`.
                None,
            );

            let reply_opt = tokio::select! {
                res = cmd_fut => Some(res),
                _ = cancel.cancelled() => None,
                _ = async {
                    while drain_rx.changed().await.is_ok() {
                        if *drain_rx.borrow() {
                            break;
                        }
                    }
                } => None,
            };

            let Some(cmd_result) = reply_opt else {
                // Host is draining/shutting down: turn remains committed as `starting`
                // so the successor host reconciles the exact `run_id`.
                return Ok(json!({
                    "turn_id": turn_id,
                    "run_id": run_id,
                    "session_id": session_id,
                    "state": "starting",
                    "left_for_successor": true,
                }));
            };

            match cmd_result {
                Err(transport_err) => {
                    let msg = format!("Console turn dispatch outcome is unknown ({transport_err})");
                    let upd = update_console_turn_state(
                        state,
                        owner_id,
                        &current_turn,
                        "starting",
                        Some("turn_start_outcome_unknown"),
                        Some(&msg),
                        current_turn.get("updated_at").and_then(Value::as_str),
                    )
                    .await?;
                    let persisted = upd.get("turn").cloned().unwrap_or(Value::Null);
                    let applied = upd.get("applied").and_then(Value::as_bool) != Some(false);
                    return Ok(json!({
                        "turn_id": turn_id,
                        "run_id": run_id,
                        "session_id": session_id,
                        "state": persisted.get("state").and_then(Value::as_str).unwrap_or("starting"),
                        "error_code": if applied { Value::String("turn_start_outcome_unknown".to_string()) } else { Value::Null },
                        "error": if applied { json!(msg) } else { persisted.get("error").cloned().unwrap_or(Value::Null) },
                    }));
                }
                Ok(response_message) => {
                    if response_message.get("ok").and_then(Value::as_bool) != Some(true) {
                        let detail = response_message.get("error").and_then(Value::as_object);
                        let mut code = detail
                            .and_then(|d| d.get("code"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("provider_launch_failed")
                            .to_string();
                        let msg = detail
                            .and_then(|d| d.get("message"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Console turn dispatch failed")
                            .to_string();
                        if code == "provider_launch_failed" {
                            if let Some(classified) = classify_launch_failure(&msg) {
                                code = classified.to_string();
                            }
                        }
                        if matches!(
                            code.as_str(),
                            "turn_start_ambiguous"
                                | "turn_start_outcome_unknown"
                                | "attachment_stage_outcome_unknown"
                        ) {
                            let upd = update_console_turn_state(
                                state,
                                owner_id,
                                &current_turn,
                                "starting",
                                Some(&code),
                                Some(&msg),
                                current_turn.get("updated_at").and_then(Value::as_str),
                            )
                            .await?;
                            let persisted = upd.get("turn").cloned().unwrap_or(Value::Null);
                            return Ok(json!({
                                "turn_id": turn_id,
                                "run_id": run_id,
                                "session_id": session_id,
                                "state": persisted.get("state").and_then(Value::as_str).unwrap_or("starting"),
                                "error_code": code,
                                "error": msg,
                            }));
                        }
                        error_code = Some(code);
                        error_msg = Some(msg);
                    } else {
                        let result_obj = response_message.get("result").and_then(Value::as_object);
                        let term = result_obj
                            .and_then(|r| r.get("terminal_state"))
                            .and_then(Value::as_str);
                        if let Some(ts @ ("run_completed" | "run_failed" | "run_cancelled")) = term
                        {
                            replayed_terminal_state = Some(match ts {
                                "run_completed" => "completed",
                                "run_failed" => "failed",
                                _ => "cancelled",
                            });
                            // The same mapping catalogd applies to the live
                            // terminal event, so a replayed claim reads alike.
                            let (ec, em) =
                                longhouse_catalog_core::runtime_events::console_terminal_failure(
                                    Some(ts),
                                    result_obj
                                        .and_then(|r| r.get("terminal_reason"))
                                        .and_then(Value::as_str),
                                    result_obj
                                        .and_then(|r| r.get("stderr_tail"))
                                        .and_then(Value::as_str),
                                    Some(provider.as_str()),
                                );
                            error_code = ec;
                            error_msg = em;
                        } else {
                            prompt_delivered = result_obj
                                .and_then(|r| r.get("prompt_delivered"))
                                .and_then(Value::as_bool)
                                .unwrap_or(true);
                            persist_native_binding_result(state, &current_turn, &response_message)
                                .await;
                        }
                    }
                }
            }
        }

        let target_state = replayed_terminal_state.unwrap_or(if error_msg.is_some() {
            "failed"
        } else {
            "active"
        });
        let upd = update_console_turn_delivery(
            state,
            owner_id,
            &current_turn,
            target_state,
            prompt_delivered,
            error_code.as_deref(),
            error_msg.as_deref(),
            None,
        )
        .await?;
        let persisted = upd.get("turn").cloned().unwrap_or(Value::Null);
        let final_state = persisted
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or(target_state)
            .to_string();
        if upd.get("applied").and_then(Value::as_bool) == Some(false) {
            return Ok(json!({
                "turn_id": turn_id,
                "run_id": run_id,
                "session_id": session_id,
                "state": final_state,
                "error": persisted.get("error").cloned().unwrap_or(Value::Null),
            }));
        }
        if let Some(next_turn) = upd.get("next_turn").filter(|v| v.is_object()).cloned() {
            let next_sid = next_turn.get("session_id").and_then(Value::as_str);
            if next_sid == Some(session_id.as_str()) {
                current_turn = next_turn;
                continue;
            }
            tracing::warn!(
                session_id = %session_id,
                next_session_id = ?next_sid,
                "deferring cross-session next_turn to its own session lock"
            );
        }
        return Ok(json!({
            "turn_id": turn_id,
            "run_id": run_id,
            "session_id": session_id,
            "state": final_state,
            "error_code": error_code,
            "error": error_msg,
        }));
    }
    Err("exceeded maximum FIFO Console turn dispatch cascade depth".to_string())
}

async fn reconcile_single_starting_turn_locked(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
    turn: &Value,
) -> bool {
    let Some(provider) = turn.get("provider").and_then(Value::as_str) else {
        return false;
    };
    let Some(run_id) = turn.get("run_id").and_then(Value::as_str) else {
        return false;
    };
    let capability = format!("{provider}.turn_start");
    let supports_turn_start = state
        .control_registry
        .get_machine(owner_id, device_id)
        .await
        .is_some_and(|m| m.supports.iter().any(|s| s == &capability));
    let now = Utc::now();
    let expired = console_turn_is_expired(turn, now);

    if !supports_turn_start && expired {
        let error = format!(
            "Console turn {run_id} stayed in starting state for {CONSOLE_STARTING_TTL_SECS}s without a proven launch"
        );
        if let Ok(upd) = update_console_turn_state(
            state,
            owner_id,
            turn,
            "failed",
            Some("turn_start_timeout"),
            Some(&error),
            None,
        )
        .await
        {
            if let Some(next_turn) = upd.get("next_turn").filter(|v| v.is_object()).cloned() {
                let _ = dispatch_claimed_turn_locked(state, owner_id, next_turn).await;
            }
        }
        return true;
    }

    if !supports_turn_start {
        let error = format!(
            "Machine Agent reconnected without advertising {capability}; launch outcome remains unknown"
        );
        let _ = update_console_turn_state(
            state,
            owner_id,
            turn,
            "starting",
            Some("turn_start_outcome_unknown"),
            Some(&error),
            turn.get("updated_at").and_then(Value::as_str),
        )
        .await;
        return true;
    }

    match dispatch_claimed_turn_locked(state, owner_id, turn.clone()).await {
        Ok(outcome) => {
            if outcome.get("error_code").and_then(Value::as_str)
                == Some("attachment_stage_outcome_unknown")
                && expired
            {
                let err_detail = outcome
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment staging timed out");
                let error = format!(
                    "Images could not be copied to the machine for {CONSOLE_STARTING_TTL_SECS}s: {err_detail}"
                );
                if let Ok(upd) = update_console_turn_state(
                    state,
                    owner_id,
                    turn,
                    "failed",
                    Some("turn_start_timeout"),
                    Some(&error),
                    None,
                )
                .await
                {
                    if let Some(next_turn) = upd.get("next_turn").filter(|v| v.is_object()).cloned()
                    {
                        let _ = dispatch_claimed_turn_locked(state, owner_id, next_turn).await;
                    }
                }
            }
            true
        }
        Err(err) => {
            tracing::warn!(
                owner_id,
                device_id,
                run_id,
                error = %err,
                "failed to reconcile starting Console turn"
            );
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Trigger 1 (Inline Wake) & Triggers 2+3 (Reconnect + Periodic Recovery Loop)
// ---------------------------------------------------------------------------

/// Non-blocking inline wake for `console_next_turns` returned by
/// `session.runtime.apply.v2` or Console turn enqueue routes.
///
/// Accepts either wrapped entries `{"owner_id": 1, "turn": {...}}` (as returned by
/// `session.runtime.apply.v2`) or raw turn objects `{"session_id": ..., "turn_id": ..., ...}`.
pub async fn trigger_console_next_turns(state: &AppState, owner_id: i64, next_turns: &[Value]) {
    if next_turns.is_empty() || state.lifecycle.cancel.is_cancelled() {
        return;
    }
    for entry in next_turns {
        let (entry_owner_id, turn_obj) = if let Some(inner) = entry.get("turn") {
            let oid = entry
                .get("owner_id")
                .and_then(Value::as_i64)
                .unwrap_or(owner_id);
            (oid, inner.clone())
        } else {
            let oid = entry
                .get("owner_id")
                .and_then(Value::as_i64)
                .unwrap_or(owner_id);
            (oid, entry.clone())
        };
        if !turn_obj.is_object() {
            continue;
        }
        let state_c = state.clone();
        state.lifecycle.spawn_task(async move {
            let cancel = state_c.lifecycle.cancel.clone();
            tokio::select! {
                _ = cancel.cancelled() => {}
                res = async {
                    if turn_obj.get("run_id").and_then(Value::as_str).is_some()
                        && turn_obj.get("provider").and_then(Value::as_str).is_some()
                        && turn_obj.get("device_id").and_then(Value::as_str).is_some()
                    {
                        state_c
                            .console_dispatcher
                            .dispatch_claimed_turn(&state_c, entry_owner_id, &turn_obj)
                            .await
                    } else if let Some(sid) = turn_obj.get("session_id").and_then(Value::as_str) {
                        let tid = turn_obj.get("turn_id").and_then(Value::as_str);
                        state_c
                            .console_dispatcher
                            .dispatch_console_turn(&state_c, entry_owner_id, sid, tid)
                            .await
                    } else {
                        Ok(Value::Null)
                    }
                } => {
                    if let Err(err) = res {
                        tracing::warn!(
                            owner_id = entry_owner_id,
                            error = %err,
                            "inline console_next_turns dispatch failed"
                        );
                    }
                }
            }
        });
    }
}

/// Spawn the per-tenant Machine Agent reconnect + periodic Console turn recovery loop
/// inside `state.lifecycle.tasks` (`TenantTasks`).
///
/// Subscribes to both `state.control_registry.subscribe_connect_events()` and
/// `state.lifecycle.cancel.cancelled()`. The moment `TenantContext` shuts down or drops
/// (calling `cancel.cancel()` and aborting `TenantTasks`), this task exits and drops its
/// `AppState` clone cleanly — preventing any drop cycle with `TenantLifecycle`.
pub fn spawn_console_background_tasks(state: AppState) {
    spawn_console_background_tasks_with_interval(
        state,
        Duration::from_secs(CONSOLE_RECOVERY_INTERVAL_SECS),
    );
}

pub fn spawn_console_background_tasks_with_interval(state: AppState, recovery_interval: Duration) {
    let lifecycle = Arc::clone(&state.lifecycle);
    lifecycle.spawn_task(async move {
        let cancel = state.lifecycle.cancel.clone();
        let mut connect_rx = state.control_registry.subscribe_connect_events();
        let mut tracked_machines: HashSet<(i64, String)> = HashSet::new();

        // Seed with any already-connected machines for the default owner.
        for m in state
            .control_registry
            .list_for_owner(state.auth.default_owner_id)
            .await
        {
            tracked_machines.insert((m.owner_id, m.device_id));
        }

        let mut ticker = tokio::time::interval(recovery_interval.max(Duration::from_millis(50)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so boot does not spuriously sweep before machines connect.
        ticker.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    break;
                }
                event = connect_rx.recv() => {
                    match event {
                        Ok((owner_id, device_id, true)) => {
                            tracked_machines.insert((owner_id, device_id.clone()));
                            let _ = state
                                .console_dispatcher
                                .reconcile_machine_turns(&state, owner_id, &device_id)
                                .await;
                        }
                        Ok((owner_id, device_id, false)) => {
                            tracked_machines.remove(&(owner_id, device_id));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            for m in state
                                .control_registry
                                .list_for_owner(state.auth.default_owner_id)
                                .await
                            {
                                tracked_machines.insert((m.owner_id, m.device_id));
                            }
                            let snapshot: Vec<(i64, String)> =
                                tracked_machines.iter().cloned().collect();
                            for (owner_id, device_id) in snapshot {
                                if cancel.is_cancelled() {
                                    break;
                                }
                                let _ = state
                                    .console_dispatcher
                                    .reconcile_machine_turns(&state, owner_id, &device_id)
                                    .await;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = ticker.tick() => {
                    if cancel.is_cancelled() {
                        break;
                    }
                    for m in state
                        .control_registry
                        .list_for_owner(state.auth.default_owner_id)
                        .await
                    {
                        tracked_machines.insert((m.owner_id, m.device_id));
                    }
                    let snapshot: Vec<(i64, String)> = tracked_machines.iter().cloned().collect();
                    for (owner_id, device_id) in snapshot {
                        if cancel.is_cancelled() {
                            break;
                        }
                        if state
                            .control_registry
                            .get_machine(owner_id, &device_id)
                            .await
                            .is_none()
                        {
                            tracked_machines.remove(&(owner_id, device_id));
                            continue;
                        }
                        let _ = state
                            .console_dispatcher
                            .reconcile_machine_turns(&state, owner_id, &device_id)
                            .await;
                    }
                }
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Managed-Session Tokens (`zst_`) — delegated to `routes_session_chat::managed_token`
// ---------------------------------------------------------------------------

/// Resolve the tenant audience for `zst_` managed-session tokens without reading env vars.
pub fn managed_session_audience(state: &AppState) -> Result<String, &'static str> {
    crate::routes_session_chat::managed_token::managed_session_audience_strict(state)
}

/// Mint a signed `zst_` HS256 managed-session token matching `issue_managed_session_token`
/// in `server/zerg/auth/managed_session_tokens.py`.
#[allow(clippy::too_many_arguments)]
pub fn issue_managed_session_token(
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
    crate::routes_session_chat::managed_token::issue_managed_session_token_with_lifetime(
        jwt_secret,
        audience,
        owner_id,
        session_id,
        project,
        device_id,
        scope,
        lifetime_secs,
        now_epoch,
    )
}

/// Validate a signed `zst_` HS256 managed-session token matching `validate_managed_session_token`
/// in `server/zerg/auth/managed_session_tokens.py`.
pub fn validate_managed_session_token(
    token: &str,
    jwt_secret: &str,
    expected_audience: &str,
    now_epoch: i64,
    verify_exp: bool,
) -> Result<ManagedSessionToken, &'static str> {
    crate::routes_session_chat::managed_token::validate_managed_session_token_checked(
        token,
        jwt_secret,
        expected_audience,
        now_epoch,
        verify_exp,
    )
}

async fn resolve_managed_session_token_for_state(
    raw_token: &str,
    state: &AppState,
) -> Option<ManagedSessionToken> {
    let secret = state.auth.jwt_secret.as_deref().filter(|s| !s.is_empty())?;
    let audience = managed_session_audience(state).ok()?;
    let now = Utc::now().timestamp();
    if let Ok(tok) = validate_managed_session_token(raw_token, secret, &audience, now, true) {
        return Some(tok);
    }
    // Mirror agents_auth.py: accept a past-expiry zst_ token while its session is still open
    // on an active device so long-lived managed sessions do not break hooks after 72h.
    let expired = validate_managed_session_token(raw_token, secret, &audience, now, false).ok()?;
    let dev = expired
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let snapshot = state
        .catalog
        .call(
            "session.read.v2",
            json!({
                "session_id": expired.session_id,
                "owner_id": expired.owner_id,
            }),
        )
        .await
        .ok()?;
    if snapshot.get("found").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let catalog = snapshot.pointer("/facts/catalog")?;
    let session_dev = catalog
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_closed = catalog.get("closed_at").is_some_and(|v| !v.is_null());
    if session_dev == dev && !is_closed {
        Some(expired)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// File Preview Path Validation, Size Caps & Binary Block Frame Decoder
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFileBlock {
    pub command_id: String,
    pub size: u64,
    pub data: Vec<u8>,
}

/// Validate a file path requested for `POST /api/timeline/sessions/{session_id}/preview-file`.
///
/// Rejects empty paths, oversized paths (> 4096 bytes), NUL / control characters, and
/// parent-directory traversal segments (`..`).
pub fn validate_preview_file_path(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.trim().is_empty() {
        return Err("path must not be empty");
    }
    if raw.len() > FILE_PREVIEW_MAX_PATH_LEN {
        return Err("path exceeds 4096 byte limit");
    }
    if raw.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err("path contains disallowed control characters");
    }
    for segment in raw.split(['/', '\\']) {
        if segment == ".." {
            return Err("path traversal segments ('..') are not allowed");
        }
    }
    Ok(raw.to_string())
}

/// Decode a Machine Agent binary `session.file_block` WebSocket frame:
/// `16-byte command UUID + 8-byte big-endian u64 total file size + raw payload`.
///
/// Enforces both the 512 KiB per-block cap and the 256 MiB total file size cap.
pub fn decode_file_block_frame(frame: &[u8]) -> Option<DecodedFileBlock> {
    if frame.len() < 24 || frame.len() > 24 + FILE_PREVIEW_BLOCK_BYTES {
        return None;
    }
    let uuid = Uuid::from_slice(&frame[..16]).ok()?;
    let size = u64::from_be_bytes(frame[16..24].try_into().ok()?);
    if size > FILE_PREVIEW_MAX_BYTES {
        return None;
    }
    Some(DecodedFileBlock {
        command_id: uuid.hyphenated().to_string(),
        size,
        data: frame[24..].to_vec(),
    })
}

/// Extract `(size, block_bytes)` from a `ControlRegistry` command result JSON value.
/// Supports both `{"size": u64, "block_b64": "..."}` (decoded from WS binary frames)
/// and `{"size": u64, "block": [u8...]}` (direct JSON representation).
fn extract_file_block_from_reply(reply: &Value) -> Option<(u64, Vec<u8>)> {
    let size = reply.get("size").and_then(Value::as_u64)?;
    if size > FILE_PREVIEW_MAX_BYTES {
        return None;
    }
    let bytes = if let Some(b64) = reply.get("block_b64").and_then(Value::as_str) {
        // Bound encoded length BEFORE allocating/decoding base64.
        let max_b64_len = (FILE_PREVIEW_BLOCK_BYTES / 3 + 1) * 4 + 8;
        if b64.len() > max_b64_len {
            return None;
        }
        BASE64_STANDARD.decode(b64).ok()?
    } else if let Some(arr) = reply.get("block").and_then(Value::as_array) {
        if arr.len() > FILE_PREVIEW_BLOCK_BYTES {
            return None;
        }
        let mut out = Vec::with_capacity(arr.len());
        for v in arr {
            let n = v.as_u64()?;
            if n > 255 {
                return None;
            }
            out.push(n as u8);
        }
        out
    } else {
        return None;
    };
    if bytes.len() > FILE_PREVIEW_BLOCK_BYTES {
        return None;
    }
    Some((size, bytes))
}

// ---------------------------------------------------------------------------
// Bounded RFC 1952 GZIP Decoder (`flate2`)
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum GunzipError {
    Corrupt(&'static str),
    TooLarge,
}

fn gunzip_bounded(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, GunzipError> {
    use std::io::Read;

    if input.is_empty() {
        return Err(GunzipError::Corrupt("empty gzip input"));
    }
    let decoder = flate2::read::MultiGzDecoder::new(input);
    let limit = (max_bytes as u64).saturating_add(1);
    let mut out = Vec::new();
    decoder
        .take(limit)
        .read_to_end(&mut out)
        .map_err(|_| GunzipError::Corrupt("invalid or corrupt gzip stream"))?;
    if out.len() > max_bytes {
        return Err(GunzipError::TooLarge);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Router Registration (12 Endpoints)
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/agents/heartbeat", post(heartbeat_handler))
        .route("/api/agents/presence", post(presence_handler))
        .route(
            "/api/agents/machines/{device_id}/archive-backlog/control",
            post(archive_backlog_control_handler),
        )
        .route(
            "/api/timeline/machines/{device_id}/providers/{provider}/sign-in",
            post(start_sign_in_handler),
        )
        .route(
            "/api/timeline/machines/{device_id}/sign-in/{attempt_id}/code",
            post(submit_sign_in_code_handler),
        )
        .route(
            "/api/timeline/machines/{device_id}/sign-in/{attempt_id}",
            delete(cancel_sign_in_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/preview-file",
            post(preview_session_file_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/launch-outcome",
            post(launch_outcome_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/coordination-token",
            post(coordination_token_handler),
        )
        .route(
            "/api/agents/sessions",
            get(list_agent_sessions_handler).post(create_agent_console_session_handler),
        )
        .route(
            "/api/agents/session-state/health",
            get(session_state_health_handler),
        )
}

// ---------------------------------------------------------------------------
// Shared Response & Auth Helpers
// ---------------------------------------------------------------------------

fn attach_heartbeat_headers(resp: &mut Response) {
    resp.headers_mut().insert(
        HeaderName::from_static("x-longhouse-request-encodings"),
        HeaderValue::from_static("gzip"),
    );
    resp.headers_mut().insert(
        HeaderName::from_static("x-longhouse-machine-fresh-horizon"),
        HeaderValue::from_static(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECS),
    );
}

fn extract_x_agents_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-agents-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

// ---------------------------------------------------------------------------
// 1. POST /api/agents/heartbeat
// ---------------------------------------------------------------------------

fn machine_process_snapshot_complete(
    machine_evidence: Option<&Value>,
    scope_name: &str,
    received_at: DateTime<Utc>,
) -> bool {
    let Some(scopes) = machine_evidence
        .and_then(|v| v.get("process_snapshot_scopes"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let mut boots = HashSet::new();
    for scope in scopes {
        if let Some(boot) = scope
            .get("machine_boot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            boots.insert(boot);
        }
    }
    if boots.len() > 1 {
        return false;
    }
    for scope in scopes {
        if scope.get("scope").and_then(Value::as_str) != Some(scope_name)
            || scope.get("complete").and_then(Value::as_bool) != Some(true)
        {
            continue;
        }
        let has_boot = scope
            .get("machine_boot_id")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if !has_boot {
            continue;
        }
        let Some(captured_raw) = scope
            .get("captured_at")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(captured_at) = parse_sqlite_utc(captured_raw) else {
            continue;
        };
        let delta = (received_at - captured_at).num_seconds();
        if delta < -MACHINE_SCOPE_CLOCK_SKEW_SECS || delta > MACHINE_SCOPE_MAX_AGE_SECS {
            continue;
        }
        return true;
    }
    false
}

fn nonneg_i64(obj: &Map<String, Value>, key: &str) -> i64 {
    obj.get(key)
        .and_then(Value::as_i64)
        .filter(|&n| n >= 0)
        .unwrap_or(0)
}

fn opt_nonneg_i64(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    obj.get(key).and_then(Value::as_i64).filter(|&n| n >= 0)
}

fn opt_str_bounded(obj: &Map<String, Value>, key: &str, max_chars: usize) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= max_chars)
        .map(String::from)
}

fn normalize_opt_rfc3339(raw: Option<&str>) -> Option<String> {
    raw.and_then(parse_sqlite_utc).map(|dt| dt.to_rfc3339())
}

fn build_managed_leases(
    obj: &Map<String, Value>,
    device_id: &str,
    received_at: DateTime<Utc>,
) -> Vec<Value> {
    let mut legacy_by_sid: HashMap<String, &Map<String, Value>> = HashMap::new();
    let legacy_arr = obj
        .get("managed_sessions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for item in legacy_arr {
        if let Some(m) = item.as_object() {
            if let Some(sid) = m
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
            {
                legacy_by_sid.insert(sid.to_string(), m);
            }
        }
    }

    let mut out = Vec::new();
    if obj.contains_key("sessions") {
        let seq_default = received_at.timestamp_millis().max(0);
        let sessions = obj
            .get("sessions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for s in sessions {
            let Some(sm) = s.as_object() else { continue };
            let cp = sm
                .get("control_path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if cp != "managed" {
                continue;
            }
            let Some(sid) = sm
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
            else {
                continue;
            };
            let Some(provider) = opt_str_bounded(sm, "provider", 64) else {
                continue;
            };
            let Some(state) = opt_str_bounded(sm, "state", 32) else {
                continue;
            };
            let legacy = legacy_by_sid.get(sid).copied();
            let bridge = sm.get("bridge").and_then(Value::as_object);
            let observed_at = normalize_opt_rfc3339(
                sm.get("phase_observed_at")
                    .and_then(Value::as_str)
                    .or_else(|| sm.get("last_activity_at").and_then(Value::as_str))
                    .or_else(|| {
                        bridge
                            .and_then(|b| b.get("heartbeat_at"))
                            .and_then(Value::as_str)
                    }),
            )
            .unwrap_or_else(|| received_at.to_rfc3339());
            let machine_id = legacy
                .and_then(|l| opt_str_bounded(l, "machine_id", 255))
                .unwrap_or_else(|| device_id.to_string());
            let sequence = legacy
                .and_then(|l| l.get("sequence").and_then(Value::as_i64))
                .filter(|&n| n >= 0)
                .unwrap_or(seq_default);
            let lease_ttl_ms = legacy
                .and_then(|l| l.get("lease_ttl_ms").and_then(Value::as_i64))
                .unwrap_or(DEFAULT_MANAGED_SESSION_LEASE_TTL_MS)
                .clamp(1, MAX_MANAGED_SESSION_LEASE_TTL_MS);
            out.push(json!({
                "session_id": sid,
                "provider": provider,
                "machine_id": machine_id,
                "sequence": sequence,
                "state": state,
                "bridge_status": bridge.and_then(|b| opt_str_bounded(b, "status", 64)),
                "thread_subscription_status": bridge.and_then(|b| opt_str_bounded(b, "thread_subscription_status", 64)),
                "observed_at": observed_at,
                "lease_ttl_ms": lease_ttl_ms,
            }));
            if out.len() >= 512 {
                break;
            }
        }
    } else {
        for item in legacy_arr {
            let Some(m) = item.as_object() else { continue };
            let Some(sid) = m
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s))
            else {
                continue;
            };
            let Some(provider) = opt_str_bounded(m, "provider", 64) else {
                continue;
            };
            let Some(state) = opt_str_bounded(m, "state", 32) else {
                continue;
            };
            let Some(sequence) = m
                .get("sequence")
                .and_then(Value::as_i64)
                .filter(|&n| n >= 0)
            else {
                continue;
            };
            let lease_ttl_ms = m
                .get("lease_ttl_ms")
                .and_then(Value::as_i64)
                .unwrap_or(DEFAULT_MANAGED_SESSION_LEASE_TTL_MS)
                .clamp(1, MAX_MANAGED_SESSION_LEASE_TTL_MS);
            out.push(json!({
                "session_id": sid,
                "provider": provider,
                "machine_id": opt_str_bounded(m, "machine_id", 255),
                "sequence": sequence,
                "state": state,
                "bridge_status": opt_str_bounded(m, "bridge_status", 64),
                "thread_subscription_status": opt_str_bounded(m, "thread_subscription_status", 64),
                "observed_at": normalize_opt_rfc3339(m.get("observed_at").and_then(Value::as_str)),
                "lease_ttl_ms": lease_ttl_ms,
            }));
            if out.len() >= 512 {
                break;
            }
        }
    }
    out
}

pub async fn heartbeat_handler(State(state): State<AppState>, req: Request) -> Response {
    let mut resp = heartbeat_handler_inner(state, req).await;
    attach_heartbeat_headers(&mut resp);
    resp
}

async fn heartbeat_handler_inner(state: AppState, req: Request) -> Response {
    let principal = match verify_agents_caller_without_rate_limit(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if let Err(retry_after) = enforce_agents_lane(&state, &principal, "liveness").await {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", retry_after.to_string())],
            Json(json!({"detail": "Rate limit exceeded for agents API token."})),
        )
            .into_response();
    }

    let content_encoding = req
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "identity".to_string());
    let explicit_machine_id = req
        .headers()
        .get("x-longhouse-machine-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let raw_body =
        match axum::body::to_bytes(req.into_body(), MAX_HEARTBEAT_DECODED_BYTES + 1).await {
            Ok(b) => b,
            Err(_) => {
                return json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Heartbeat body exceeds the decoded size limit",
                );
            }
        };
    let decoded_body: Vec<u8> = match content_encoding.as_str() {
        "identity" => {
            if raw_body.len() > MAX_HEARTBEAT_DECODED_BYTES {
                return json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Heartbeat body exceeds the decoded size limit",
                );
            }
            raw_body.to_vec()
        }
        "gzip" => match tokio::task::spawn_blocking(move || {
            gunzip_bounded(&raw_body, MAX_HEARTBEAT_DECODED_BYTES)
        })
        .await
        {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(GunzipError::TooLarge)) => {
                return json_err(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "Heartbeat body exceeds the decoded size limit",
                );
            }
            Ok(Err(GunzipError::Corrupt(_))) => {
                return json_err(StatusCode::BAD_REQUEST, "Corrupt gzip heartbeat body");
            }
            Err(_) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Heartbeat decompression worker failed",
                );
            }
        },
        _ => {
            return json_err(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Unsupported heartbeat content encoding",
            );
        }
    };

    let parsed: Value = match serde_json::from_slice(&decoded_body) {
        Ok(v @ Value::Object(_)) => v,
        Ok(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Heartbeat payload must be a JSON object",
            );
        }
        Err(err) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("JSON decode error: {err}"),
            );
        }
    };
    let obj = parsed.as_object().unwrap();

    let device_id = if let Some(dev) = principal.device_id.as_deref().filter(|s| !s.is_empty()) {
        dev.to_string()
    } else if let Some(explicit) = explicit_machine_id {
        if explicit.is_empty() || explicit.len() > 255 {
            return json_err(
                StatusCode::BAD_REQUEST,
                "machine_id must be 1 to 255 UTF-8 bytes",
            );
        }
        explicit
    } else {
        "unknown".to_string()
    };

    let now = Utc::now();

    // Evidence admission: shape + size budget before catalog RPC.
    let (pre_catalog_disposition, machine_evidence): (Option<&'static str>, Value) =
        match obj.get("machine_evidence") {
            None | Some(Value::Null) => (None, Value::Null),
            Some(ev @ Value::Object(_)) => {
                let sz = serde_json::to_vec(ev)
                    .map(|b| b.len())
                    .unwrap_or(usize::MAX);
                if sz > MAX_MACHINE_EVIDENCE_BYTES {
                    (Some("oversize_evidence"), Value::Null)
                } else {
                    (None, ev.clone())
                }
            }
            Some(_) => (Some("rejected"), Value::Null),
        };

    let mut retention = Map::new();
    for &field in HEARTBEAT_READER_FIELDS {
        if let Some(val) = obj.get(field) {
            retention.insert(field.to_string(), val.clone());
        }
    }
    let raw_json_str = serde_json::to_string(&Value::Object(retention)).ok();
    let raw_json = raw_json_str.filter(|s| s.len() <= HEARTBEAT_RAW_JSON_MAX_BYTES);

    let managed_leases = build_managed_leases(obj, &device_id, now);
    let has_lease_field = obj.contains_key("sessions") || obj.contains_key("managed_sessions");
    let managed_leases_present = has_lease_field
        && machine_process_snapshot_complete(
            if machine_evidence.is_null() {
                None
            } else {
                Some(&machine_evidence)
            },
            "managed_state_files",
            now,
        );

    let is_offline = if obj.get("is_offline").and_then(Value::as_bool) == Some(true) {
        1
    } else {
        0
    };

    let heartbeat_stamp = json!({
        "device_id": device_id,
        "received_at": now.to_rfc3339(),
        "version": opt_str_bounded(obj, "version", 50),
        "last_ship_at": normalize_opt_rfc3339(obj.get("last_ship_at").and_then(Value::as_str)),
        "last_ship_attempt_at": normalize_opt_rfc3339(obj.get("last_ship_attempt_at").and_then(Value::as_str)),
        "last_ship_result": opt_str_bounded(obj, "last_ship_result", 64),
        "last_ship_latency_ms": opt_nonneg_i64(obj, "last_ship_latency_ms"),
        "last_ship_http_status": opt_nonneg_i64(obj, "last_ship_http_status"),
        "spool_pending": nonneg_i64(obj, "spool_pending_count"),
        "spool_dead": nonneg_i64(obj, "spool_dead_count"),
        "parse_errors_1h": nonneg_i64(obj, "parse_error_count_1h"),
        "ship_attempts_1h": nonneg_i64(obj, "ship_attempts_1h"),
        "ship_successes_1h": nonneg_i64(obj, "ship_successes_1h"),
        "ship_rate_limited_1h": nonneg_i64(obj, "ship_rate_limited_1h"),
        "ship_server_errors_1h": nonneg_i64(obj, "ship_server_errors_1h"),
        "ship_payload_rejections_1h": nonneg_i64(obj, "ship_payload_rejections_1h"),
        "ship_payload_too_large_1h": nonneg_i64(obj, "ship_payload_too_large_1h"),
        "ship_retryable_client_errors_1h": nonneg_i64(obj, "ship_retryable_client_errors_1h"),
        "ship_connect_errors_1h": nonneg_i64(obj, "ship_connect_errors_1h"),
        "ship_latency_p50_ms_1h": opt_nonneg_i64(obj, "ship_latency_p50_ms_1h"),
        "ship_latency_p95_ms_1h": opt_nonneg_i64(obj, "ship_latency_p95_ms_1h"),
        "disk_free_bytes": nonneg_i64(obj, "disk_free_bytes"),
        "is_offline": is_offline,
        "raw_json": raw_json,
        "sessions_digest": opt_str_bounded(obj, "sessions_digest", 128),
        "sessions_sequence": opt_nonneg_i64(obj, "sessions_sequence"),
    });

    match state
        .catalog
        .call(
            "machine.heartbeat.apply.v2",
            json!({
                "heartbeat": heartbeat_stamp,
                "machine_evidence": machine_evidence,
                "managed_leases": managed_leases,
                "managed_leases_present": managed_leases_present,
                "owner_id": principal.owner_id,
            }),
        )
        .await
    {
        Ok(result) => {
            state.utility.funnel.heartbeat();
            let catalog_disp = result
                .pointer("/shadow_reducer/status")
                .and_then(Value::as_str)
                .filter(|s| MACHINE_EVIDENCE_DISPOSITIONS.contains(s))
                .unwrap_or("unknown");
            let disposition = pre_catalog_disposition.unwrap_or(catalog_disp);
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Ok(hv) = HeaderValue::from_str(disposition) {
                resp.headers_mut()
                    .insert(HeaderName::from_static("x-longhouse-machine-evidence"), hv);
            }
            resp
        }
        Err(err) => {
            let status = if err.retryable {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            let code = if err.retryable {
                "catalog_unavailable"
            } else {
                "catalog_operation_failed"
            };
            let msg = if err.retryable {
                "Catalog mutation is temporarily unavailable."
            } else {
                "Catalog heartbeat mutation failed."
            };
            let mut resp = (
                status,
                Json(json!({"detail": {"code": code, "message": msg}})),
            )
                .into_response();
            if err.retryable {
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            }
            resp
        }
    }
}

// ---------------------------------------------------------------------------
// 2. POST /api/agents/presence
// ---------------------------------------------------------------------------

fn phase_freshness_ms(phase: &str) -> Option<i64> {
    match phase {
        "thinking" | "blocked" => Some(90_000),
        "running" | "compacting" | "needs_user" | "stalled" | "idle" => Some(600_000),
        _ => None,
    }
}

fn source_for_provider_hook(provider: &str) -> String {
    let mut normalized = String::new();
    let mut prev_us = false;
    for ch in provider.trim().to_ascii_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            normalized.push(ch);
            prev_us = false;
        } else if !prev_us && !normalized.is_empty() {
            normalized.push('_');
            prev_us = true;
        }
    }
    let trimmed = normalized.trim_matches('_');
    let base = if trimmed.is_empty() {
        "claude"
    } else {
        trimmed
    };
    let truncated: String = base.chars().take(58).collect();
    format!("{truncated}_hook")
}

#[derive(Debug, Deserialize)]
struct PresenceIn {
    session_id: String,
    state: Option<String>,
    tool_name: Option<String>,
    cwd: Option<String>,
    provider: Option<String>,
    occurred_at: Option<String>,
    dedupe_key: Option<String>,
    delegation: Option<Value>,
    delegation_update: Option<Value>,
    run_id: Option<String>,
    provider_session_id: Option<String>,
    hook_event_name: Option<String>,
    session_usage: Option<Value>,
    session_crons: Option<Value>,
    permission_mode: Option<String>,
    git_branch: Option<String>,
    provider_failure: Option<Value>,
}

pub async fn presence_handler(State(state): State<AppState>, req: Request) -> Response {
    let (owner_id, device_id, managed_tok) =
        if let Some(raw_tok) = extract_x_agents_token(req.headers()) {
            if raw_tok.starts_with(MANAGED_SESSION_TOKEN_PREFIX) {
                match resolve_managed_session_token_for_state(raw_tok, &state).await {
                    Some(tok) if tok.scope == MANAGED_SESSION_SCOPE_HOOK => {
                        (tok.owner_id, tok.device_id.clone(), Some(tok))
                    }
                    Some(_) => {
                        return json_err(
                            StatusCode::FORBIDDEN,
                            "Scoped session token is not permitted on this endpoint",
                        );
                    }
                    None => {
                        return json_err(StatusCode::UNAUTHORIZED, "Invalid managed session token");
                    }
                }
            } else {
                match verify_agents_caller(req.headers(), &state).await {
                    Ok(p) => (p.owner_id, p.device_id, None),
                    Err(AgentAuthError::Http(code, body)) => {
                        return (code, Json(body)).into_response();
                    }
                }
            }
        } else {
            match verify_agents_caller(req.headers(), &state).await {
                Ok(p) => (p.owner_id, p.device_id, None),
                Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
            }
        };

    let body_bytes = match axum::body::to_bytes(req.into_body(), 2 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Presence payload too large"),
    };
    let payload: PresenceIn = match serde_json::from_slice(&body_bytes) {
        Ok(p) => p,
        Err(err) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Invalid presence payload: {err}"),
            );
        }
    };

    if let Some(ref st) = payload.state {
        if phase_freshness_ms(st).is_none() {
            // Silently ignore unknown states rather than erroring hooks (Python parity).
            return StatusCode::NO_CONTENT.into_response();
        }
    }

    let cwd_clean = payload.cwd.as_deref().unwrap_or("").trim();
    let git_branch_clean = payload.git_branch.as_deref().unwrap_or("").trim();
    let permission_mode_clean = payload.permission_mode.as_deref().unwrap_or("").trim();
    let hook_event_clean = payload.hook_event_name.as_deref().unwrap_or("").trim();

    let has_metadata = payload.session_usage.is_some()
        || payload.session_crons.is_some()
        || payload.provider_failure.is_some()
        || !permission_mode_clean.is_empty()
        || !git_branch_clean.is_empty()
        || (hook_event_clean == "CwdChanged" && !cwd_clean.is_empty());

    if payload.state.is_none()
        && payload.delegation.is_none()
        && payload.delegation_update.is_none()
        && !has_metadata
    {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Presence requires phase, delegation, or metadata evidence",
        );
    }

    if let Some(ref tok) = managed_tok {
        if tok.session_id != payload.session_id {
            return json_err(
                StatusCode::FORBIDDEN,
                "Managed-session hook scope does not match session",
            );
        }
    }

    let now = payload
        .occurred_at
        .as_deref()
        .and_then(parse_sqlite_utc)
        .unwrap_or_else(Utc::now);
    let now_iso = now.to_rfc3339();
    let runtime_provider = payload
        .provider
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("claude");
    let runtime_key = format!("{runtime_provider}:{}", payload.session_id);
    let runtime_tool_name = match payload.state.as_deref() {
        Some("running" | "blocked") => payload.tool_name.clone(),
        _ => None,
    };
    let event_suffix = if !hook_event_clean.is_empty() {
        hook_event_clean.to_string()
    } else {
        payload
            .delegation_update
            .as_ref()
            .and_then(|d| d.get("source_event"))
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string()
    };
    let dedupe_key = payload.dedupe_key.clone().unwrap_or_else(|| {
        format!(
            "presence:{}:{}:{}:{}:{}",
            payload.session_id,
            payload.state.as_deref().unwrap_or("None"),
            event_suffix,
            runtime_tool_name.as_deref().unwrap_or("-"),
            now_iso
        )
    });

    let mut ev_payload = Map::new();
    if let Some(d) = payload.delegation {
        ev_payload.insert("delegation".to_string(), d);
    }
    if let Some(du) = payload.delegation_update {
        ev_payload.insert("delegation_update".to_string(), du);
    }
    if !hook_event_clean.is_empty() {
        ev_payload.insert("hook_event_name".to_string(), json!(hook_event_clean));
    }
    if !cwd_clean.is_empty() {
        ev_payload.insert("cwd".to_string(), json!(cwd_clean));
    }
    if !git_branch_clean.is_empty() {
        ev_payload.insert("git_branch".to_string(), json!(git_branch_clean));
    }
    if !permission_mode_clean.is_empty() {
        ev_payload.insert("permission_mode".to_string(), json!(permission_mode_clean));
    }
    if let Some(u) = payload.session_usage {
        ev_payload.insert("session_usage".to_string(), u);
    }
    if let Some(c) = payload.session_crons {
        ev_payload.insert("session_crons".to_string(), c);
    }
    if let Some(pf) = payload.provider_failure {
        ev_payload.insert("provider_failure".to_string(), pf);
    }

    let parsed_sid = Uuid::parse_str(&payload.session_id)
        .ok()
        .map(|u| u.hyphenated().to_string());
    let parsed_run_id = payload
        .run_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .map(|u| u.hyphenated().to_string());
    let source = source_for_provider_hook(runtime_provider);
    let kind = if payload.state.is_some() {
        "phase_signal"
    } else {
        "delegation_signal"
    };
    let freshness = payload.state.as_deref().and_then(phase_freshness_ms);

    let mut events = vec![json!({
        "runtime_key": runtime_key,
        "session_id": parsed_sid,
        "provider": runtime_provider,
        "device_id": device_id,
        "source": source,
        "kind": kind,
        "phase": payload.state,
        "tool_name": runtime_tool_name,
        "occurred_at": now_iso,
        "freshness_ms": freshness,
        "dedupe_key": dedupe_key,
        "run_id": parsed_run_id,
        "payload": Value::Object(ev_payload),
    })];

    let provider_sid = payload.provider_session_id.as_deref().unwrap_or("").trim();
    if !provider_sid.is_empty() && provider_sid != payload.session_id && parsed_sid.is_some() {
        events.push(json!({
            "runtime_key": runtime_key,
            "session_id": parsed_sid,
            "provider": runtime_provider,
            "device_id": device_id,
            "source": source,
            "kind": "binding_signal",
            "occurred_at": now_iso,
            "dedupe_key": format!("presence-binding:{}:{}", payload.session_id, provider_sid),
            "payload": {"provider_session_id": provider_sid},
        }));
    }

    match state
        .catalog
        .call("session.runtime.apply.v2", json!({"events": events}))
        .await
    {
        Ok(val) => {
            if let Some(next_turns) = val.get("console_next_turns").and_then(Value::as_array) {
                trigger_console_next_turns(&state, owner_id, next_turns).await;
            }
            let mut resp = StatusCode::NO_CONTENT.into_response();
            if let Some(seq) = val.get("commit_seq").and_then(|v| {
                v.as_str()
                    .map(String::from)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            }) {
                if let Ok(hv) = HeaderValue::from_str(&seq) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static("x-catalog-commit-seq"), hv);
                }
            }
            resp
        }
        Err(err) => {
            let status = match err.code.as_str() {
                "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            let mut resp = json_err(status, json!({"code": err.code, "message": err.message}));
            if err.retryable {
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            }
            resp
        }
    }
}

// ---------------------------------------------------------------------------
// 3. POST /api/agents/machines/{device_id}/archive-backlog/control
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchiveBacklogControlRequest {
    mode: String,
    #[serde(default = "default_archive_lease_seconds")]
    lease_seconds: i64,
    timeout_secs: Option<u64>,
}

fn default_archive_lease_seconds() -> i64 {
    3600
}

pub async fn archive_backlog_control_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };

    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let body: ArchiveBacklogControlRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, format!("{err}")),
    };
    if !matches!(body.mode.as_str(), "paused" | "trickle" | "drain") {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "mode must be paused, trickle, or drain",
        );
    }
    if !(60..=86400).contains(&body.lease_seconds) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "lease_seconds must be between 60 and 86400",
        );
    }
    let timeout_secs = body.timeout_secs.unwrap_or(15);
    if !(1..=60).contains(&timeout_secs) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "timeout_secs must be between 1 and 60",
        );
    }

    let owner_id = principal.owner_id;
    let Some(machine) = state
        .control_registry
        .get_machine(owner_id, &device_id)
        .await
    else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Machine Agent control channel is offline",
        );
    };
    let command_type = if body.mode == "paused" {
        ARCHIVE_BACKLOG_CONTROL_COMMAND
    } else {
        ARCHIVE_BACKLOG_CONTROL_COMMAND_V2
    };
    if !machine.supports.iter().any(|s| s == command_type) {
        return json_err(
            StatusCode::CONFLICT,
            "Machine Agent does not advertise archive backlog control",
        );
    }

    let payload = json!({
        "mode": body.mode,
        "lease_seconds": body.lease_seconds,
    });
    match state
        .control_registry
        .send_command(
            owner_id,
            &device_id,
            command_type,
            payload,
            Duration::from_secs(timeout_secs),
        )
        .await
    {
        Ok(message) => {
            if message.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = message.get("error").and_then(Value::as_object);
                let code = err
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("archive_backlog_control_failed");
                let msg = err
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Machine Agent archive backlog control failed");
                return json_err(
                    StatusCode::FAILED_DEPENDENCY,
                    json!({"code": code, "message": msg}),
                );
            }
            (
                StatusCode::OK,
                Json(json!({
                    "device_id": device_id,
                    "command_id": message.get("command_id").and_then(Value::as_str).unwrap_or(""),
                    "result": message.get("result").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})),
                })),
            )
                .into_response()
        }
        Err(reason) => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Machine control command failed ({reason})"),
        ),
    }
}

// ---------------------------------------------------------------------------
// 4-6. Machine Provider Sign-In Relay Routes
// ---------------------------------------------------------------------------

async fn relay_sign_in_command(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
    command_type: &str,
    payload: Value,
    timeout_secs: u64,
) -> Result<Value, Response> {
    if state
        .control_registry
        .get_machine(owner_id, device_id)
        .await
        .is_none()
    {
        return Err(json_err(
            StatusCode::CONFLICT,
            json!({"code": "machine_offline", "message": format!("{device_id} is offline")}),
        ));
    }
    match state
        .control_registry
        .send_command(
            owner_id,
            device_id,
            command_type,
            payload,
            Duration::from_secs(timeout_secs),
        )
        .await
    {
        Ok(message) => {
            if message.get("ok").and_then(Value::as_bool) != Some(true) {
                let err = message.get("error").and_then(Value::as_object);
                let code = err
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("sign_in_failed");
                let msg = err
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Sign-in failed");
                return Err(json_err(
                    StatusCode::CONFLICT,
                    json!({"code": code, "message": msg}),
                ));
            }
            Ok(message
                .get("result")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})))
        }
        Err(reason) => Err(json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"code": "machine_unreachable", "message": format!("{device_id} did not answer ({reason})")}),
        )),
    }
}

pub async fn start_sign_in_handler(
    State(state): State<AppState>,
    Path((device_id, provider)): Path<(String, String)>,
    req: Request,
) -> Response {
    let caller = match authenticate_user(req.headers(), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let provider_norm = provider.trim().to_ascii_lowercase();
    let capability = format!("{provider_norm}.sign_in");
    let supported = state
        .control_registry
        .get_machine(caller.owner_id, &device_id)
        .await
        .is_some_and(|m| m.supports.iter().any(|s| s == &capability));
    if !supported {
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "code": "sign_in_unsupported",
                "message": format!("{device_id} cannot relay a {provider_norm} sign-in"),
            }),
        );
    }
    match relay_sign_in_command(
        &state,
        caller.owner_id,
        &device_id,
        SIGN_IN_COMMAND_START,
        json!({"provider": provider_norm}),
        SIGN_IN_START_TIMEOUT_SECS,
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(resp) => resp,
    }
}

#[derive(Debug, Deserialize)]
struct ProviderSignInCodeRequest {
    code: String,
}

pub async fn submit_sign_in_code_handler(
    State(state): State<AppState>,
    Path((device_id, attempt_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let caller = match authenticate_user(req.headers(), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let body: ProviderSignInCodeRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, format!("{err}")),
    };
    if body.code.is_empty() || body.code.len() > 4096 {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "code must be between 1 and 4096 characters",
        );
    }
    match relay_sign_in_command(
        &state,
        caller.owner_id,
        &device_id,
        SIGN_IN_COMMAND_CODE,
        json!({"attempt_id": attempt_id, "code": body.code}),
        SIGN_IN_ACTION_TIMEOUT_SECS,
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn cancel_sign_in_handler(
    State(state): State<AppState>,
    Path((device_id, attempt_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let caller = match authenticate_user(req.headers(), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    match relay_sign_in_command(
        &state,
        caller.owner_id,
        &device_id,
        SIGN_IN_COMMAND_CANCEL,
        json!({"attempt_id": attempt_id}),
        SIGN_IN_ACTION_TIMEOUT_SECS,
    )
    .await
    {
        Ok(res) => (StatusCode::OK, Json(res)).into_response(),
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// 7. POST /api/timeline/sessions/{session_id}/preview-file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct PreviewFileRequest {
    path: String,
}

async fn pull_file_block(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
    command_id: String,
    payload: Value,
    timeout_secs: u64,
) -> Result<(u64, Vec<u8>), Response> {
    let reply = state
        .control_registry
        .send_command_with_id(
            owner_id,
            device_id,
            command_id,
            "session.file_block",
            payload,
            Duration::from_secs(timeout_secs),
        )
        .await
        .map_err(|_| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Source machine unavailable",
            )
        })?;
    extract_file_block_from_reply(&reply).ok_or_else(|| {
        json_err(
            StatusCode::NOT_FOUND,
            "File unavailable, restricted, or larger than 256 MiB",
        )
    })
}

pub async fn preview_session_file_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let caller = match authenticate_user(req.headers(), &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let parsed_sid = match Uuid::parse_str(session_id.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };
    if let Err(retry_after) = state.console_dispatcher.file_preview_limiter.check(
        caller.owner_id,
        FILE_PREVIEW_RATE_LIMIT,
        FILE_PREVIEW_RATE_WINDOW,
    ) {
        let mut resp = json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "File preview rate limit exceeded",
        );
        if let Ok(hv) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, hv);
        }
        return resp;
    }

    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let body: PreviewFileRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, format!("{err}")),
    };
    let clean_path = match validate_preview_file_path(&body.path) {
        Ok(p) => p,
        Err(reason) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, reason),
    };

    let snapshot = match state
        .catalog
        .call(
            "session.read.v2",
            json!({
                "session_id": parsed_sid,
                "owner_id": caller.owner_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Catalog read failed: {}", err.message),
            );
        }
    };
    if snapshot.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "No source machine for this session");
    }
    let Some(device_id) = snapshot
        .pointer("/facts/catalog/device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
    else {
        return json_err(StatusCode::NOT_FOUND, "No source machine for this session");
    };
    if let Some(ref dc) = caller.device_credential {
        if dc.device_id != device_id {
            return json_err(
                StatusCode::FORBIDDEN,
                json!({
                    "code": "device_token_wrong_machine",
                    "message": "A device token can only preview files for sessions on its own machine.",
                }),
            );
        }
    }

    let ticket = Uuid::new_v4().hyphenated().to_string();
    let (size, first) = match pull_file_block(
        &state,
        caller.owner_id,
        &device_id,
        ticket.clone(),
        json!({"path": clean_path, "session_id": parsed_sid}),
        15,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let expected_first = (size as usize).min(FILE_PREVIEW_BLOCK_BYTES);
    if first.len() != expected_first {
        return json_err(StatusCode::FAILED_DEPENDENCY, "Incomplete first block");
    }

    let apply_headers = |resp: &mut Response| {
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
        if let Ok(hv) = HeaderValue::from_str(&size.to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, hv);
        }
        resp.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        resp.headers_mut().insert(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
        resp.headers_mut().insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
    };

    if size <= FILE_PREVIEW_BLOCK_BYTES as u64 {
        let mut resp = Response::new(Body::from(first));
        apply_headers(&mut resp);
        return resp;
    }

    let (tx, mut rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(FILE_PREVIEW_WINDOW);
    let owner_id = caller.owner_id;
    tokio::spawn(async move {
        if tx.send(Ok(first)).await.is_err() {
            let _ = state
                .control_registry
                .send_command(
                    owner_id,
                    &device_id,
                    "session.file_block",
                    json!({"transfer": ticket, "close": true}),
                    Duration::from_secs(2),
                )
                .await;
            return;
        }
        let mut offset: u64 = FILE_PREVIEW_BLOCK_BYTES as u64;
        while offset < size {
            let cmd_id = Uuid::new_v4().hyphenated().to_string();
            let res = pull_file_block(
                &state,
                owner_id,
                &device_id,
                cmd_id,
                json!({"transfer": ticket, "offset": offset}),
                15,
            )
            .await;
            match res {
                Ok((total, chunk)) => {
                    let expected = (size - offset).min(FILE_PREVIEW_BLOCK_BYTES as u64) as usize;
                    if total != size || chunk.len() != expected {
                        let _ = tx
                            .send(Err(std::io::Error::other("File changed during transfer")))
                            .await;
                        break;
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                    offset += FILE_PREVIEW_BLOCK_BYTES as u64;
                }
                Err(_) => {
                    let _ = tx
                        .send(Err(std::io::Error::other("File transfer interrupted")))
                        .await;
                    break;
                }
            }
        }
        let _ = state
            .control_registry
            .send_command(
                owner_id,
                &device_id,
                "session.file_block",
                json!({"transfer": ticket, "close": true}),
                Duration::from_secs(2),
            )
            .await;
    });

    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut resp = Response::new(Body::from_stream(stream));
    apply_headers(&mut resp);
    resp
}

// ---------------------------------------------------------------------------
// 8. POST /api/agents/sessions/{session_id}/launch-outcome
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ManagedLocalLaunchOutcomeRequest {
    run_id: String,
    outcome: String,
    error_code: Option<String>,
    error_message: Option<String>,
}

pub async fn launch_outcome_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    if extract_x_agents_token(req.headers())
        .is_some_and(|t| t.starts_with(MANAGED_SESSION_TOKEN_PREFIX))
    {
        return json_err(StatusCode::FORBIDDEN, "A device token is required");
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Some(device_id) = principal
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_err(
            StatusCode::FORBIDDEN,
            "Device token is missing device identity",
        );
    };
    let parsed_sid = match Uuid::parse_str(session_id.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };

    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let body: ManagedLocalLaunchOutcomeRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, format!("{err}")),
    };
    let parsed_run_id = match Uuid::parse_str(body.run_id.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "run_id must be a valid UUID",
            );
        }
    };
    if body.outcome != "confirmed" && body.outcome != "aborted" {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "outcome must be confirmed or aborted",
        );
    }
    let (launch_state, error_code, error_message) = if body.outcome == "confirmed" {
        ("adopted", None, None)
    } else {
        let code = body
            .error_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("provider_launch_failed")
            .to_string();
        if code.len() > 64 {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "error_code must be at most 64 characters",
            );
        }
        let msg = body
            .error_message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if msg.as_ref().is_some_and(|m| m.len() > 2000) {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "error_message must be at most 2000 characters",
            );
        }
        ("failed", Some(code), msg)
    };

    match state
        .catalog
        .call(
            "session.launch.local.finish.v2",
            json!({
                "outcome": {
                    "session_id": parsed_sid,
                    "run_id": parsed_run_id,
                    "owner_id": principal.owner_id,
                    "device_id": device_id,
                    "state": launch_state,
                    "error_code": error_code,
                    "error_message": error_message,
                    "observed_at": Utc::now().to_rfc3339(),
                }
            }),
        )
        .await
    {
        Ok(result) => {
            let launch = result.get("launch").and_then(Value::as_object);
            (
                StatusCode::OK,
                Json(json!({
                    "recorded": true,
                    "session_id": parsed_sid,
                    "run_id": parsed_run_id,
                    "launch_state": launch
                        .and_then(|l| l.get("launch_state"))
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                    "error_code": launch
                        .and_then(|l| l.get("launch_error_code"))
                        .cloned()
                        .unwrap_or(Value::Null),
                })),
            )
                .into_response()
        }
        Err(err) => match err.code.as_str() {
            "not_found" => json_err(StatusCode::NOT_FOUND, "Launch was not found"),
            "conflict" => json_err(StatusCode::CONFLICT, err.message),
            _ if err.retryable => {
                let mut resp = json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Launch outcomes require catalogd",
                );
                resp.headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
                resp
            }
            _ => json_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Launch outcome was rejected",
            ),
        },
    }
}

// ---------------------------------------------------------------------------
// 9. POST /api/agents/sessions/{session_id}/coordination-token
// ---------------------------------------------------------------------------

pub async fn coordination_token_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    if extract_x_agents_token(req.headers())
        .is_some_and(|t| t.starts_with(MANAGED_SESSION_TOKEN_PREFIX))
    {
        return json_err(StatusCode::FORBIDDEN, "A device token is required");
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let parsed_sid = match Uuid::parse_str(session_id.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };

    let snapshot = match state
        .catalog
        .call(
            "session.read.v2",
            json!({
                "session_id": parsed_sid,
                "owner_id": principal.owner_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Catalog read unavailable: {}", err.message),
            );
        }
    };
    if snapshot.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "Session not found");
    }
    let facts = snapshot.get("facts").unwrap_or(&Value::Null);
    let catalog = facts.get("catalog").unwrap_or(&Value::Null);

    let provider = catalog
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !DIRECTED_INPUT_PROVIDERS.contains(&provider.as_str()) {
        return json_err(
            StatusCode::CONFLICT,
            "Session provider has no coordination tools",
        );
    }

    let token_dev = principal.device_id.as_deref().unwrap_or("").trim();
    let session_dev = catalog
        .get("device_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if token_dev.is_empty() || session_dev.is_empty() || token_dev != session_dev {
        return json_err(StatusCode::FORBIDDEN, "Session belongs to another device");
    }

    let is_closed = catalog.get("closed_at").is_some_and(|v| !v.is_null());
    if is_closed {
        return json_err(StatusCode::CONFLICT, "Session is closed");
    }

    let has_connections = facts
        .get("connections")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty());
    if !has_connections {
        return json_err(
            StatusCode::CONFLICT,
            "Coordination authority is only issued for managed sessions",
        );
    }

    let Some(secret) = state.auth.jwt_secret.as_deref().filter(|s| !s.is_empty()) else {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "JWT signing secret is not configured",
        );
    };
    let audience = match managed_session_audience(&state) {
        Ok(a) => a,
        Err(msg) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, msg),
    };
    let project = catalog.get("project").and_then(Value::as_str);
    match issue_managed_session_token(
        secret,
        &audience,
        principal.owner_id,
        &parsed_sid,
        project,
        Some(session_dev),
        MANAGED_SESSION_SCOPE_COORDINATION,
        MANAGED_SESSION_TOKEN_LIFETIME_SECS,
        Utc::now().timestamp(),
    ) {
        Ok(token) => (StatusCode::OK, Json(json!({"coordination_token": token}))).into_response(),
        Err(reason) => json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to mint coordination token: {reason}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// 10. GET /api/agents/sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct AgentSessionsListQuery {
    pub project: Option<String>,
    pub provider: Option<String>,
    pub environment: Option<String>,
    pub include_test: Option<bool>,
    pub hide_autonomous: Option<bool>,
    pub include_automation: Option<bool>,
    pub device_id: Option<String>,
    pub days_back: Option<i64>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    #[allow(dead_code)]
    pub sort: Option<String>,
    pub context_mode: Option<String>,
}

fn project_machine_session_from_timeline_row(
    row: &Value,
    commit_seq: i64,
    observed_at: &str,
    match_meta: Option<(&Value, Option<f64>)>,
) -> Value {
    let proj = project_catalog_session_facts(row, commit_seq, observed_at);
    let cat = row.pointer("/facts/catalog").unwrap_or(&Value::Null);
    let card = row.pointer("/facts/card").unwrap_or(&Value::Null);
    let sid = cat.get("session_id").and_then(Value::as_str).unwrap_or("");
    let first_user_message = card
        .get("first_user_message_preview")
        .or_else(|| cat.get("first_user_message_preview"))
        .or_else(|| card.get("first_user_message"))
        .or_else(|| cat.get("first_user_message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let summary_title = card
        .get("summary_title")
        .or_else(|| cat.get("summary_title"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let anchor_title = cat
        .get("anchor_title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let title = anchor_title.or(summary_title).or(first_user_message);
    let (title_state, title_source) = if anchor_title.is_some() {
        ("ready", Some("ai"))
    } else if summary_title.is_some() {
        ("ready", Some("ai"))
    } else if first_user_message.is_some() {
        ("pending", Some("prompt"))
    } else {
        ("awaiting_input", Some("project"))
    };

    let (match_event_id, match_snippet, match_role, match_score) = match match_meta {
        Some((hit, score)) => (
            hit.get("event_id").cloned().unwrap_or(Value::Null),
            hit.get("snippet").cloned().unwrap_or(Value::Null),
            hit.get("role").cloned().unwrap_or(Value::Null),
            score.map(|s| json!(s)).unwrap_or(Value::Null),
        ),
        None => (Value::Null, Value::Null, Value::Null, Value::Null),
    };

    json!({
        "id": sid,
        "provider": cat.get("provider").cloned().unwrap_or(Value::Null),
        "provider_session_id": cat.get("provider_session_id").cloned().unwrap_or(Value::Null),
        "origin_kind": cat.get("origin_kind").cloned().unwrap_or(Value::Null),
        "project": cat.get("project").cloned().unwrap_or(Value::Null),
        "device_id": cat.get("device_id").cloned().unwrap_or(Value::Null),
        "environment": cat.get("environment").cloned().unwrap_or(Value::Null),
        "cwd": cat.get("cwd").cloned().unwrap_or(Value::Null),
        "git_repo": cat.get("git_repo").cloned().unwrap_or(Value::Null),
        "git_branch": cat.get("git_branch").cloned().unwrap_or(Value::Null),
        "started_at": cat.get("started_at").cloned().unwrap_or(Value::Null),
        "ended_at": cat.get("ended_at").cloned().unwrap_or(Value::Null),
        "last_activity_at": proj.last_activity_at,
        "user_messages": card.get("user_messages").or_else(|| cat.get("user_messages")).cloned().unwrap_or(json!(0)),
        "assistant_messages": card.get("assistant_messages").or_else(|| cat.get("assistant_messages")).cloned().unwrap_or(json!(0)),
        "tool_calls": card.get("tool_calls").or_else(|| cat.get("tool_calls")).cloned().unwrap_or(json!(0)),
        "title": title,
        "timeline_title": title,
        "anchor_title": anchor_title,
        "title_state": title_state,
        "title_source": title_source,
        "hidden_from_default_timeline": cat.get("hidden_from_default_timeline").and_then(Value::as_bool).unwrap_or(false),
        "launch_actor": cat.get("launch_actor").cloned().unwrap_or(Value::Null),
        "launch_surface": cat.get("launch_surface").cloned().unwrap_or(Value::Null),
        "summary": card.get("summary").or_else(|| cat.get("summary")).cloned().unwrap_or(Value::Null),
        "first_user_message": first_user_message,
        "is_sidechain": cat.get("is_sidechain").and_then(Value::as_bool).unwrap_or(false),
        "searchable": proj.session_state.transcript.searchable,
        "thread_root_session_id": sid,
        "thread_head_session_id": sid,
        "continued_from_session_id": cat.get("continued_from_session_id").cloned().unwrap_or(Value::Null),
        "match_event_id": match_event_id,
        "match_snippet": match_snippet,
        "match_role": match_role,
        "match_score": match_score,
    })
}

pub async fn list_agent_sessions_handler(
    State(state): State<AppState>,
    Query(query): Query<AgentSessionsListQuery>,
    req: Request,
) -> Response {
    let (owner_id, managed_tok) = if let Some(raw_tok) = extract_x_agents_token(req.headers()) {
        if raw_tok.starts_with(MANAGED_SESSION_TOKEN_PREFIX) {
            match resolve_managed_session_token_for_state(raw_tok, &state).await {
                Some(tok) => (tok.owner_id, Some(tok)),
                None => return json_err(StatusCode::UNAUTHORIZED, "Invalid managed session token"),
            }
        } else {
            match verify_agents_caller(req.headers(), &state).await {
                Ok(p) => (p.owner_id, None),
                Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
            }
        }
    } else {
        match verify_agents_caller(req.headers(), &state).await {
            Ok(p) => (p.owner_id, None),
            Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
        }
    };

    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 100",
        );
    }
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "offset must be >= 0");
    }
    if let Some(d) = query.days_back {
        if !(1..=3650).contains(&d) {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "days_back must be between 1 and 3650",
            );
        }
    }

    let clean_query = query
        .query
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    // Enforce hook-scope restriction matching `validate_managed_hook_scope`.
    if let Some(ref tok) = managed_tok {
        if tok.scope == MANAGED_SESSION_SCOPE_HOOK {
            let tok_proj = tok.project.as_deref().unwrap_or("").trim();
            let req_proj = query.project.as_deref().unwrap_or("").trim();
            if tok_proj.is_empty() || tok_proj != req_proj {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "Managed-session hook scope requires a matching project filter",
                );
            }
            if query.provider.is_some()
                || query.environment.is_some()
                || query.include_test == Some(true)
                || query.device_id.is_some()
                || clean_query.is_some()
                || offset != 0
                || limit > 10
            {
                return json_err(
                    StatusCode::FORBIDDEN,
                    "Managed-session hook scope only permits bounded recent project lookup",
                );
            }
        }
    }

    let include_test = query.include_test.unwrap_or(false);
    let hide_autonomous = query.hide_autonomous.unwrap_or(true);
    let include_automation = query.include_automation.unwrap_or(false);
    let context_mode = query.context_mode.as_deref().unwrap_or("forensic");

    if let Some(q) = clean_query {
        if context_mode != "forensic" {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({
                    "code": "search_mode_unsupported",
                    "message": "Storage-v2 search does not yet project active-context boundaries.",
                }),
            );
        }
        if !state.search.is_enabled() {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "Search backend is unavailable",
            );
        }
        let window_start_us = query
            .days_back
            .map(|days| (Utc::now() - chrono::Duration::days(days)).timestamp_micros());
        let search_res = match state
            .search
            .call(
                "search.query.v2",
                json!({
                    "owner_id": owner_id.to_string(),
                    "device_id": query.device_id,
                    "query": q,
                    "project": query.project,
                    "provider": query.provider,
                    "environment": query.environment,
                    "window_start_us": window_start_us,
                    "window_end_us": Value::Null,
                    "limit": (limit + offset) as u64,
                    "include_snippets": true,
                    "include_origin_hidden": include_automation,
                    "include_test": include_test,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({"code": "search_unavailable", "message": err.to_string()}),
                );
            }
        };
        let coverage = state
            .search
            .call(
                "search.coverage.v2",
                json!({"owner_id": owner_id.to_string()}),
            )
            .await
            .ok();

        // searchd answers one row per matching event, best match first. The
        // list shows each session once, with its best match.
        let results = search_res
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut session_ids: Vec<String> = Vec::new();
        let mut match_by_sid: HashMap<String, (Value, Option<f64>)> = HashMap::new();
        for result in &results {
            let Some(sid) = result.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            if Uuid::parse_str(sid).is_err() || match_by_sid.contains_key(sid) {
                continue;
            }
            let matched = json!({
                "event_id": result
                    .get("event_id")
                    .cloned()
                    .or_else(|| result.get("search_event_id").cloned())
                    .unwrap_or(Value::Null),
                "snippet": result
                    .get("content_snippet")
                    .filter(|v| !v.is_null())
                    .or_else(|| result.get("tool_output_snippet"))
                    .cloned()
                    .unwrap_or(Value::Null),
                "role": result.get("role").cloned().unwrap_or(Value::Null),
            });
            let score = result
                .get("rank")
                .and_then(Value::as_f64)
                .map(|rank| (-rank).max(0.0));
            session_ids.push(sid.to_string());
            match_by_sid.insert(sid.to_string(), (matched, score));
        }
        let mut sessions_out = Vec::new();
        // The catalog reads at most 20 sessions per call.
        for chunk in session_ids.chunks(20) {
            // A failed read answers an error, never an empty list: the list
            // cannot tell "no session matched" from "the catalog refused".
            let batch = match state.catalog.read_shadow_state_batch(owner_id, chunk).await {
                Ok(batch) => batch,
                Err(err) => {
                    return json_err(
                        StatusCode::SERVICE_UNAVAILABLE,
                        json!({"code": "catalog_unavailable", "message": err.message}),
                    );
                }
            };
            let commit_seq = batch
                .get("commit_seq")
                .and_then(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                })
                .unwrap_or(0);
            let observed_at = batch
                .get("observed_at")
                .and_then(Value::as_str)
                .map(String::from)
                .unwrap_or_else(|| Utc::now().to_rfc3339());
            // Each owned session comes back as its facts and heads: the row
            // shape the timeline list serves, which the projection reads.
            let mut rows_by_sid: HashMap<String, Value> = HashMap::new();
            for item in batch
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if item.get("found").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                if let Some(sid) = item.get("session_id").and_then(Value::as_str) {
                    rows_by_sid.insert(
                        sid.to_string(),
                        json!({
                            "facts": item.get("legacy_facts").cloned().unwrap_or(Value::Null),
                            "heads": item.get("heads").cloned().unwrap_or_else(|| json!([])),
                        }),
                    );
                }
            }
            for sid in chunk {
                let Some(row) = rows_by_sid.get(sid) else {
                    continue;
                };
                if hide_autonomous {
                    let user_msgs = row
                        .pointer("/facts/card/user_messages")
                        .or_else(|| row.pointer("/facts/catalog/user_messages"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let is_sidechain = row
                        .pointer("/facts/catalog/is_sidechain")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if user_msgs == 0 || is_sidechain {
                        continue;
                    }
                }
                let (matched, score) = &match_by_sid[sid];
                sessions_out.push(project_machine_session_from_timeline_row(
                    row,
                    commit_seq,
                    &observed_at,
                    Some((matched, *score)),
                ));
            }
        }
        let total = sessions_out.len();
        let page: Vec<Value> = sessions_out
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect();
        return (
            StatusCode::OK,
            Json(json!({
                "sessions": page,
                "total": total,
                "has_real_sessions": total > 0,
                "lanes": [],
                "degraded": false,
                "coverage": coverage,
            })),
        )
            .into_response();
    }

    let days_back = query
        .days_back
        .unwrap_or(state.default_list_days_back)
        .clamp(1, 3650);
    let snapshot = match state
        .catalog
        .call(
            "session.timeline.list.v2",
            json!({
                "project": query.project,
                "provider": query.provider,
                "environment": query.environment,
                "include_test": include_test,
                "hide_autonomous": hide_autonomous,
                "include_automation": include_automation,
                "include_hidden": false,
                "device_id": query.device_id,
                "days_back": days_back,
                "limit": limit,
                "offset": offset,
                "owner_id": owner_id,
                "include_state_heads": true,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Catalog timeline read failed: {}", err.message),
            );
        }
    };

    let commit_seq = snapshot
        .get("commit_seq")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let observed_at = snapshot
        .get("observed_at")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let empty = Vec::new();
    let raw_rows = snapshot
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let sessions: Vec<Value> = raw_rows
        .iter()
        .map(|row| project_machine_session_from_timeline_row(row, commit_seq, &observed_at, None))
        .collect();
    (
        StatusCode::OK,
        Json(json!({
            "sessions": sessions,
            "total": snapshot.get("total").cloned().unwrap_or_else(|| json!(raw_rows.len())),
            "has_real_sessions": snapshot.get("has_real_sessions").cloned().unwrap_or_else(|| json!(!raw_rows.is_empty())),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 11. POST /api/agents/sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ConsoleSessionCreateRequest {
    device_id: String,
    provider: String,
    cwd: String,
    project: Option<String>,
    display_name: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    launch_surface: Option<String>,
}

fn resolve_console_effort(
    provider: &str,
    requested: Option<&str>,
) -> Result<Option<String>, String> {
    let harness = provider.trim().to_ascii_lowercase();
    let levels: Option<&[&str]> = match harness.as_str() {
        "claude" => Some(&["low", "medium", "high", "xhigh", "max"]),
        "codex" => Some(&[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        "omp" => Some(&[
            "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
        ]),
        "pi" => Some(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        "opencode" => Some(&[
            "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        _ => None,
    };
    let effort = requested
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let Some(allowed) = levels else {
        if effort.is_some() {
            return Err(format!(
                "{} Console sessions do not take a reasoning effort",
                if harness.is_empty() {
                    provider
                } else {
                    &harness
                }
            ));
        }
        return Ok(None);
    };
    let Some(eff) = effort else {
        return Ok(None);
    };
    if !allowed.contains(&eff.as_str()) {
        return Err(format!("effort must be one of: {}", allowed.join(", ")));
    }
    Ok(Some(eff))
}

pub async fn create_agent_console_session_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
    };
    let body: ConsoleSessionCreateRequest = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, format!("{err}")),
    };

    let owner_id = principal.owner_id;
    let provider = body.provider.trim().to_ascii_lowercase();
    let device_id = body.device_id.trim();
    let cwd = body.cwd.trim();
    if provider.is_empty()
        || device_id.is_empty()
        || !(cwd.starts_with('/') || cwd == "~" || cwd.starts_with("~/"))
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "provider, device_id, and absolute or home-relative cwd are required",
        );
    }
    if !state.auth.auth_disabled && principal.device_id.as_deref() != Some(device_id) {
        return json_err(
            StatusCode::FORBIDDEN,
            json!({
                "code": "device_token_wrong_machine",
                "message": "A device token can only start console sessions on its own machine.",
            }),
        );
    }

    let capability = format!("{provider}.turn_start");
    let capable = state
        .control_registry
        .get_machine(owner_id, device_id)
        .await
        .is_some_and(|m| m.supports.iter().any(|s| s == &capability));
    if !capable {
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "code": "adapter_unavailable",
                "message": format!("Machine Agent does not advertise {capability}"),
            }),
        );
    }

    let effort = match resolve_console_effort(&provider, body.effort.as_deref()) {
        Ok(e) => e,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };

    let launch_surface = body
        .launch_surface
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "api".to_string());
    let launch_actor = if launch_surface == "test" {
        "automation"
    } else {
        "user"
    };
    let default_project = cwd
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "~")
        .unwrap_or("console");
    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_project);
    let display_name = body
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let mut provider_config = Map::new();
    if let Some(m) = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_config.insert("model".to_string(), json!(m));
    }
    if let Some(eff) = effort {
        provider_config.insert("effort".to_string(), json!(eff));
    }

    let session_id = Uuid::new_v4().hyphenated().to_string();
    let thread_id = Uuid::new_v4().hyphenated().to_string();

    match state
        .catalog
        .call(
            "session.console.create.v2",
            json!({
                "session": {
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "owner_id": owner_id,
                    "provider": provider,
                    "device_id": device_id,
                    "cwd": cwd,
                    "project": project,
                    "display_name": display_name,
                    "provider_config": Value::Object(provider_config),
                    "launch_actor": launch_actor,
                    "launch_surface": launch_surface,
                    "started_at": Utc::now().to_rfc3339(),
                    "parent_thread_id": Value::Null,
                    "parent_session_id": Value::Null,
                    "branch_kind": "root",
                }
            }),
        )
        .await
    {
        Ok(res) => {
            if res.get("idempotency_conflict").and_then(Value::as_bool) == Some(true) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "Console session identity was reused with different attributes",
                );
            }
            (
                StatusCode::CREATED,
                Json(json!({
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "created": res.get("created").and_then(Value::as_bool).unwrap_or(true),
                })),
            )
                .into_response()
        }
        Err(err) => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Console session create failed: {}", err.message),
        ),
    }
}

// ---------------------------------------------------------------------------
// 12. GET /api/agents/session-state/health
// ---------------------------------------------------------------------------

/// Compute the canonical session-state contract manifest & SHA-256 fingerprint
/// matching `session_state_contract_manifest()` in `server/zerg/services/session_state_contract.py`.
pub fn session_state_contract_manifest() -> Value {
    let mut keys = BTreeMap::new();
    keys.insert("access", json!(ACCESS_PRESENTATION_KEYS));
    keys.insert("primary", json!(PRIMARY_PRESENTATION_KEYS));
    keys.insert("signal", json!(SIGNAL_STATES));
    keys.insert("transcript", json!(TRANSCRIPT_PRESENTATION_KEYS));

    let mut canonical = BTreeMap::new();
    canonical.insert("presentation_keys", json!(keys));
    canonical.insert(
        "presentation_policy_version",
        json!(PRESENTATION_POLICY_VERSION),
    );
    canonical.insert("state_contract_version", json!(STATE_CONTRACT_VERSION));

    let encoded = serde_json::to_string(&canonical).unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(encoded.as_bytes());
    let fingerprint = format!("{:x}", hasher.finalize());

    json!({
        "state_contract_version": STATE_CONTRACT_VERSION,
        "presentation_policy_version": PRESENTATION_POLICY_VERSION,
        "presentation_keys": {
            "primary": PRIMARY_PRESENTATION_KEYS,
            "access": ACCESS_PRESENTATION_KEYS,
            "transcript": TRANSCRIPT_PRESENTATION_KEYS,
            "signal": SIGNAL_STATES,
        },
        "fingerprint": fingerprint,
    })
}

pub async fn session_state_health_handler(State(state): State<AppState>, req: Request) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };

    let snapshot = match state
        .catalog
        .call(
            "session.shadow_state.health.v2",
            json!({"owner_id": principal.owner_id}),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Catalog reducer health unavailable: {}", err.message),
            );
        }
    };

    if snapshot.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "Owner not found");
    }

    let Some(recent) = snapshot.get("recent_batches").filter(|v| v.is_object()) else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "code": "invalid_catalog_snapshot",
                "message": "Catalog reducer health returned an invalid snapshot.",
            }),
        );
    };
    let Some(storage) = snapshot.get("storage").filter(|v| v.is_object()) else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "code": "invalid_catalog_snapshot",
                "message": "Catalog reducer health returned an invalid snapshot.",
            }),
        );
    };
    let commit_seq = match snapshot.get("commit_seq").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    }) {
        Some(n) => n,
        None => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({
                    "code": "invalid_catalog_snapshot",
                    "message": "Catalog reducer health returned an invalid snapshot.",
                }),
            );
        }
    };

    let ingest_enabled = snapshot
        .get("ingest_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let parity_enabled = snapshot
        .get("parity_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let sample_size = recent
        .get("sample_size")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let malformed = recent
        .get("malformed_results")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reducer_failed = recent
        .pointer("/reducer_status_counts/failed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let parity_failed = recent
        .pointer("/parity_status_counts/failed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let reducer_applied = recent
        .pointer("/reducer_status_counts/applied")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let parity_compared = recent
        .pointer("/parity_status_counts/compared")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let health_status = if !ingest_enabled {
        "disabled"
    } else if sample_size == 0 {
        "no_samples"
    } else if reducer_failed + parity_failed > 0 || malformed > 0 {
        "degraded"
    } else if reducer_applied == 0 {
        "not_reducing"
    } else if !parity_enabled || parity_compared == 0 {
        "not_comparable"
    } else {
        "observing"
    };

    (
        StatusCode::OK,
        Json(json!({
            "status": health_status,
            "catalog_commit_seq": commit_seq,
            "observed_at": snapshot.get("observed_at").cloned().unwrap_or_else(|| json!(Utc::now().to_rfc3339())),
            "ingest_enabled": ingest_enabled,
            "parity_enabled": parity_enabled,
            "served_path": "canonical_session_detail",
            "authorization_path": "provider_scoped_canonical_control",
            "canonical_authorization_providers": CANONICAL_AUTH_PROVIDERS,
            "contract": session_state_contract_manifest(),
            "projected_families": SHADOW_SUPPORTED_FAMILIES,
            "unsupported_families": SHADOW_UNSUPPORTED_FAMILIES,
            "storage": storage,
            "recent_batches": recent,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthConfig;
    use crate::context::{
        CatalogConfig, HostContext, HostContextConfig, SearchConfig, TenantConfig, TenantContext,
    };
    use crate::normalizer_pool::NormalizerPoolConfig;
    use crate::routes_health::BuildInfo;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_test_tenant(tmp_root: &std::path::Path, tenant_id: &str) -> TenantContext {
        let dir = tmp_root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        std::fs::create_dir_all(&objects_root).unwrap();
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let host = Arc::new(
            HostContext::new(HostContextConfig {
                build_info: BuildInfo {
                    version: "0.2.0-test".to_string(),
                    commit: "12345678".to_string(),
                    commit_short: "12345678".to_string(),
                    dirty: false,
                    built_at: "2026-12-14T12:00:00Z".to_string(),
                    channel: "dev".to_string(),
                },
                frontend_dist_dir: None,
                static_dir: None,
                normalizer: NormalizerPoolConfig::default(),
                embedder: crate::embedder::EmbedderConfig::default(),
            })
            .unwrap(),
        );
        let cfg = TenantConfig {
            tenant_id: tenant_id.to_string(),
            catalog: CatalogConfig::InProcess {
                database_path: dir.join("live.db"),
                runtime_boot_id: Some("boot-test".to_string()),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::Disabled,
            objects_root,
            data_dir,
            auth: AuthConfig {
                auth_disabled: true,
                jwt_secret: Some("test-jwt-secret-0123456789abcdef".to_string()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: None,
            public_origin_configured: false,
            projectors: crate::projectors::ProjectorsConfig::default(),
            utility: crate::routes_utility::UtilityConfig::default(),
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
            client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
        };
        TenantContext::open(host, cfg).unwrap()
    }

    #[test]
    fn route_registration_has_zero_conflicts() {
        // Building and merging `control_dispatch::router()` into the rest of the runtime router
        // must panic-free verify zero route conflicts across all 12 endpoints.
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-control-dispatch-routes-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = make_test_tenant(&tmp_root, "route-check");
        let state = tenant.app_state();
        let _app: Router = Router::new()
            .merge(router())
            .merge(crate::routes_auth::router())
            .merge(crate::routes_devices::router())
            .merge(crate::routes_ingest::router())
            .merge(crate::routes_workspace::router())
            .with_state(state);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn per_session_serialization_prevents_concurrent_overlap_and_evicts_idle() {
        let dispatcher = Arc::new(ConsoleTurnDispatcher::with_max_locks(8));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let d = Arc::clone(&dispatcher);
            let cur = Arc::clone(&in_flight);
            let peak = Arc::clone(&max_concurrent);
            handles.push(tokio::spawn(async move {
                let lock = d.session_lock("sess-serialize-1");
                {
                    let _guard = lock.lock().await;
                    let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(active, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    cur.fetch_sub(1, Ordering::SeqCst);
                }
                drop(lock);
                d.release_idle_session_lock("sess-serialize-1");
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "same-session dispatches must never overlap"
        );
        assert_eq!(
            dispatcher.cached_session_lock_count(),
            0,
            "idle session lock should be evicted once all callers drop"
        );

        // Two distinct sessions must run concurrently without blocking each other.
        let lock_a = dispatcher.session_lock("sess-a");
        let lock_b = dispatcher.session_lock("sess-b");
        let _ga = lock_a.lock().await;
        assert!(
            lock_b.try_lock().is_ok(),
            "different sessions must not serialize against each other"
        );
    }

    #[tokio::test]
    async fn a_message_for_an_offline_machine_waits_for_it_instead_of_failing() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-control-dispatch-offline-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = make_test_tenant(&tmp_root, "offline-test");
        let state = tenant.app_state();
        state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({"email": "owner@example.com", "provider": "test", "provider_user_id": null}),
            )
            .await
            .unwrap();
        let session_id = Uuid::new_v4().to_string();
        state
            .catalog
            .call(
                "session.console.create.v2",
                json!({"session": {
                    "session_id": session_id,
                    "thread_id": Uuid::new_v4().to_string(),
                    "owner_id": 1,
                    "provider": "omp",
                    "device_id": "cinder",
                    "machine_name": "cinder",
                    "cwd": "/tmp",
                    "started_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        let enqueued = state
            .catalog
            .call(
                "session.console.turn.enqueue.v2",
                json!({"turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "fix the login test",
                    "client_request_id": "crid-offline",
                    "receipt_id": Uuid::new_v4().to_string(),
                    "created_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        let turn_id = enqueued["turn"]["turn_id"].as_str().unwrap().to_string();
        assert_eq!(enqueued["turn"]["state"], "starting");

        // No Machine Agent is connected for "cinder".
        let outcome = state
            .console_dispatcher
            .dispatch_console_turn(&state, 1, &session_id, Some(turn_id.as_str()))
            .await
            .unwrap();
        assert_eq!(outcome["state"], "starting", "{outcome}");
        assert_eq!(outcome["error_code"], MACHINE_OFFLINE_CODE);

        let current = state
            .catalog
            .call(
                "session.console.turn.current.v2",
                json!({"session_id": session_id, "owner_id": 1}),
            )
            .await
            .unwrap();
        assert_eq!(current["turn"]["turn_id"], turn_id.as_str());
        assert_eq!(current["turn"]["state"], "starting", "{current}");
        assert_eq!(current["turn"]["error_code"], MACHINE_OFFLINE_CODE);

        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    /// The phone reads session detail and the web reads `/inputs`; both serve
    /// the same receipt, so every device shows a message the same way. A saved
    /// message for an offline machine is waiting, not failed, and session detail
    /// lists it before the session has any transcript (a new Console session's
    /// first message).
    #[tokio::test]
    async fn every_reader_serves_one_receipt_shape_and_a_waiting_message_is_not_an_error() {
        use axum::body::Body;
        use axum::http::Request as HttpRequest;
        use tower::ServiceExt;

        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-control-dispatch-receipt-shape-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = make_test_tenant(&tmp_root, "receipt-shape-test");
        let state = tenant.app_state();
        state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({"email": "owner@example.com", "provider": "test", "provider_user_id": null}),
            )
            .await
            .unwrap();
        let session_id = Uuid::new_v4().to_string();
        state
            .catalog
            .call(
                "session.console.create.v2",
                json!({"session": {
                    "session_id": session_id,
                    "thread_id": Uuid::new_v4().to_string(),
                    "owner_id": 1,
                    "provider": "omp",
                    "device_id": "cinder",
                    "machine_name": "cinder",
                    "cwd": "/tmp",
                    "started_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        let enqueued = state
            .catalog
            .call(
                "session.console.turn.enqueue.v2",
                json!({"turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "fix the login test",
                    "client_request_id": "crid-shape",
                    "receipt_id": Uuid::new_v4().to_string(),
                    "created_at": Utc::now().to_rfc3339(),
                }}),
            )
            .await
            .unwrap();
        let turn_id = enqueued["turn"]["turn_id"].as_str().unwrap().to_string();
        state
            .console_dispatcher
            .dispatch_console_turn(&state, 1, &session_id, Some(turn_id.as_str()))
            .await
            .unwrap();

        let raw_token = "zdt_receipt_shape_token_owner1_cinder_0123456789";
        state
            .catalog
            .call(
                "auth.device.create.v2",
                json!({
                    "owner_id": 1,
                    "token_id": Uuid::new_v4().hyphenated().to_string(),
                    "device_id": "cinder",
                    "token_hash": crate::routes_auth::sha256_hex(raw_token),
                }),
            )
            .await
            .unwrap();
        let app = crate::build_router(state.clone(), false);
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let resp = app
                    .oneshot(
                        HttpRequest::builder()
                            .method("GET")
                            .uri(&uri)
                            .header("x-agents-token", raw_token)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), axum::http::StatusCode::OK, "{uri}");
                let body = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&body).unwrap()
            }
        };

        let listed = get(format!("/api/sessions/{session_id}/inputs")).await;
        let listed = listed.as_array().expect("inputs list").clone();
        assert_eq!(listed.len(), 1, "{listed:?}");
        let receipt = &listed[0];
        assert_eq!(receipt["client_request_id"], "crid-shape");
        assert_eq!(receipt["status"], "delivering");
        assert_eq!(receipt["turn"]["state"], "starting");
        assert_eq!(receipt["waiting_for_machine"], true, "{receipt}");
        assert_eq!(receipt["delivery"], "waiting_for_machine", "{receipt}");
        assert!(receipt["last_error"].is_null(), "{receipt}");
        assert!(receipt["last_error_code"].is_null(), "{receipt}");
        assert!(
            receipt["last_error_message"].is_null(),
            "a waiting message must not say it was not sent: {receipt}"
        );

        for uri in [
            format!("/api/timeline/sessions/{session_id}"),
            format!("/api/timeline/sessions/{session_id}/workspace?limit=50&branch_mode=head"),
            format!("/api/timeline/sessions/{session_id}/mobile-tail?limit=50&offset=0&branch_mode=head"),
        ] {
            let body = get(uri.clone()).await;
            let detail_receipts = body
                .pointer("/session/input_receipts")
                .or_else(|| body.get("input_receipts"))
                .and_then(Value::as_array)
                .unwrap_or_else(|| panic!("{uri} serves no input_receipts: {body}"));
            assert_eq!(detail_receipts, &listed, "{uri} must serve the /inputs receipts");
        }

        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[tokio::test]
    async fn tenant_cancel_exits_background_connect_and_recovery_loop_immediately() {
        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-control-dispatch-cancel-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = make_test_tenant(&tmp_root, "cancel-test");
        let state = tenant.app_state();
        let lifecycle = Arc::clone(&state.lifecycle);
        spawn_console_background_tasks(state);

        // Let the task enter its select! loop.
        tokio::task::yield_now().await;
        assert_eq!(lifecycle.tasks.len(), 1);

        // Shutting down triggers TenantCancel + joins the JoinSet promptly without
        // waiting for the 30s recovery interval.
        let started = Instant::now();
        tenant.shutdown_and_join(Duration::from_secs(2)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "background connect/recovery loop did not exit promptly on shutdown_and_join"
        );
        assert_eq!(lifecycle.tasks.len(), 0);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn coordination_token_minting_and_verification_matches_python_contract() {
        let secret = "super-secret-signing-key-for-parity-check";
        let sid = "11111111-2222-4333-8444-555555555555";
        let now = 1_750_000_000i64;

        let token = issue_managed_session_token(
            secret,
            "self-host",
            42,
            sid,
            Some("longhouse"),
            Some("mac-dev-1"),
            MANAGED_SESSION_SCOPE_COORDINATION,
            MANAGED_SESSION_TOKEN_LIFETIME_SECS,
            now,
        )
        .expect("mint token");

        assert!(token.starts_with(MANAGED_SESSION_TOKEN_PREFIX));
        let jwt_body = token.strip_prefix(MANAGED_SESSION_TOKEN_PREFIX).unwrap();
        let parts: Vec<&str> = jwt_body.split('.').collect();
        assert_eq!(parts.len(), 3);

        // Verify exact JWT claim keys match server/zerg/auth/managed_session_tokens.py.
        let claims: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(parts[1])
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["sub"], "42");
        assert_eq!(claims["sid"], sid);
        assert_eq!(claims["typ"], "managed_session");
        assert_eq!(claims["scp"], "coordination");
        assert_eq!(claims["iss"], "longhouse-runtime-host");
        assert_eq!(claims["aud"], "self-host");
        assert_eq!(claims["prj"], "longhouse");
        assert_eq!(claims["did"], "mac-dev-1");
        assert_eq!(claims["exp"], now + MANAGED_SESSION_TOKEN_LIFETIME_SECS);

        // Valid verification succeeds.
        let parsed = validate_managed_session_token(&token, secret, "self-host", now + 60, true)
            .expect("verify valid token");
        assert_eq!(parsed.owner_id, 42);
        assert_eq!(parsed.session_id, sid);
        assert_eq!(parsed.scope, "coordination");
        assert_eq!(parsed.project.as_deref(), Some("longhouse"));
        assert_eq!(parsed.device_id.as_deref(), Some("mac-dev-1"));

        // Wrong audience fails closed (cross-tenant isolation).
        assert_eq!(
            validate_managed_session_token(&token, secret, "other-tenant", now + 60, true),
            Err("invalid_audience")
        );

        // Wrong secret fails closed.
        assert_eq!(
            validate_managed_session_token(&token, "wrong-secret", "self-host", now + 60, true),
            Err("invalid_signature")
        );

        // Expired token rejected when verify_exp=true, accepted when verify_exp=false.
        let after_exp = now + MANAGED_SESSION_TOKEN_LIFETIME_SECS + 1;
        assert_eq!(
            validate_managed_session_token(&token, secret, "self-host", after_exp, true),
            Err("token_expired")
        );
        assert!(
            validate_managed_session_token(&token, secret, "self-host", after_exp, false).is_ok()
        );

        // Unsupported scope rejected.
        assert_eq!(
            issue_managed_session_token(
                secret,
                "self-host",
                42,
                sid,
                None,
                None,
                "admin",
                3600,
                now,
            ),
            Err("unsupported_scope")
        );

        // Browser session JWTs must never pass managed-session validation.
        assert_eq!(
            validate_managed_session_token(jwt_body, secret, "self-host", now, true),
            Err("missing_prefix")
        );
    }

    #[test]
    fn preview_file_path_validation_and_size_caps() {
        // Valid paths
        assert!(validate_preview_file_path("/tmp/report.png").is_ok());
        assert!(validate_preview_file_path("~/Downloads/demo.mp4").is_ok());
        assert!(validate_preview_file_path("src/main.rs").is_ok());

        // Empty / whitespace
        assert!(validate_preview_file_path("").is_err());
        assert!(validate_preview_file_path("   ").is_err());

        // Oversized path (> 4096 bytes)
        let too_long = format!("/{}", "a".repeat(FILE_PREVIEW_MAX_PATH_LEN));
        assert!(validate_preview_file_path(&too_long).is_err());
        let exact_max = format!("/{}", "a".repeat(FILE_PREVIEW_MAX_PATH_LEN - 1));
        assert!(validate_preview_file_path(&exact_max).is_ok());

        // NUL and control characters
        assert!(validate_preview_file_path("/tmp/foo\0bar").is_err());
        assert!(validate_preview_file_path("/tmp/foo\nbar").is_err());
        assert!(validate_preview_file_path("/tmp/foo\rbar").is_err());

        // Traversal segments
        assert!(validate_preview_file_path("/tmp/../etc/passwd").is_err());
        assert!(validate_preview_file_path("../secret").is_err());
        assert!(validate_preview_file_path("a\\..\\b").is_err());
        // Legitimate filenames containing double dots are fine
        assert!(validate_preview_file_path("/tmp/foo..bar.txt").is_ok());

        // Binary block frame decoding & 256 MiB / 512 KiB caps
        let cmd_uuid = Uuid::parse_str("12345678-1234-4123-8123-123456789abc").unwrap();
        let mut frame = Vec::new();
        frame.extend_from_slice(cmd_uuid.as_bytes());
        frame.extend_from_slice(&11u64.to_be_bytes());
        frame.extend_from_slice(b"hello world");
        let decoded = decode_file_block_frame(&frame).expect("valid frame");
        assert_eq!(decoded.command_id, "12345678-1234-4123-8123-123456789abc");
        assert_eq!(decoded.size, 11);
        assert_eq!(decoded.data, b"hello world");

        // Size > 256 MiB rejected
        let mut huge_size_frame = Vec::new();
        huge_size_frame.extend_from_slice(cmd_uuid.as_bytes());
        huge_size_frame.extend_from_slice(&(FILE_PREVIEW_MAX_BYTES + 1).to_be_bytes());
        assert!(decode_file_block_frame(&huge_size_frame).is_none());

        // Block payload > 512 KiB rejected
        let mut huge_block_frame = Vec::with_capacity(24 + FILE_PREVIEW_BLOCK_BYTES + 1);
        huge_block_frame.extend_from_slice(cmd_uuid.as_bytes());
        huge_block_frame.extend_from_slice(&(FILE_PREVIEW_BLOCK_BYTES as u64 + 1).to_be_bytes());
        huge_block_frame.resize(24 + FILE_PREVIEW_BLOCK_BYTES + 1, 0xAB);
        assert!(decode_file_block_frame(&huge_block_frame).is_none());

        // Truncated header rejected
        assert!(decode_file_block_frame(&frame[..23]).is_none());
    }

    #[test]
    fn gunzip_bounded_decodes_stored_and_dynamic_huffman_and_enforces_limit() {
        let sample = br#"{"version":"0.1.99","spool_pending_count":0,"is_offline":false}"#;
        use std::io::Write;
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        enc.write_all(sample).unwrap();
        let stored_gz = enc.finish().unwrap();
        let decoded = gunzip_bounded(&stored_gz, 1024).expect("decode stored gzip");
        assert_eq!(decoded, sample);

        // Real Python gzip.compress(..., compresslevel=9) dynamic-Huffman vector (680 bytes -> 143 bytes)
        let dyn_hex = "1f8b0800000000000203edce4d0e82301040e1bbccba2114f1a7bdcc04cb5426d6b661061243bcbb2e74eb09d8bec5cbb7c14ab370c9e0a16d6ce31c18905a4ac24a79e47cc35096ace05b032c58624c9c097c1c92908191e58e7126c2eb5349c0dbeed01f4fe78bfb6c26ae38a8d2a3aaa09dc0f7ddb7ca120289d02fbfb6ddb13bfe38dea98c7e4da8020000";
        let dyn_gz: Vec<u8> = (0..dyn_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&dyn_hex[i..i + 2], 16).unwrap())
            .collect();
        let expected_dyn = br#"{"version":"0.1.99","spool_pending_count":0,"is_offline":false,"disk_free_bytes":123456789,"ship_attempts_1h":42,"ship_successes_1h":42}"#.repeat(5);
        let dyn_decoded = gunzip_bounded(&dyn_gz, 4096).expect("decode dynamic huffman gzip");
        assert_eq!(dyn_decoded, expected_dyn);

        // Enforce size cap against dynamic Huffman expansion
        assert_eq!(gunzip_bounded(&dyn_gz, 100), Err(GunzipError::TooLarge));
        assert_eq!(gunzip_bounded(&stored_gz, 10), Err(GunzipError::TooLarge));

        // Corrupt CRC rejected
        let mut bad_crc = stored_gz.clone();
        let last = bad_crc.len() - 5;
        bad_crc[last] ^= 0xFF;
        assert!(matches!(
            gunzip_bounded(&bad_crc, 1024),
            Err(GunzipError::Corrupt(_))
        ));

        // Exact boundary succeeds; one byte under returns TooLarge.
        assert_eq!(
            gunzip_bounded(&stored_gz, sample.len()),
            Ok(sample.to_vec())
        );
        assert_eq!(
            gunzip_bounded(&stored_gz, sample.len() - 1),
            Err(GunzipError::TooLarge)
        );

        // Multi-member gzip concatenation decodes cleanly.
        let mut multi = stored_gz.clone();
        multi.extend_from_slice(&stored_gz);
        let mut expected_multi = sample.to_vec();
        expected_multi.extend_from_slice(sample);
        assert_eq!(gunzip_bounded(&multi, 1024), Ok(expected_multi));

        // Empty and truncated streams rejected as Corrupt.
        assert!(matches!(
            gunzip_bounded(&[], 1024),
            Err(GunzipError::Corrupt(_))
        ));
        assert!(matches!(
            gunzip_bounded(&stored_gz[..10], 1024),
            Err(GunzipError::Corrupt(_))
        ));

        // Zip bomb (256 KiB of zeros compressed to ~300 bytes) stopped immediately at max_bytes.
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        enc.write_all(&vec![0u8; 256 * 1024]).unwrap();
        let bomb = enc.finish().unwrap();
        assert!(bomb.len() < 1024);
        assert_eq!(gunzip_bounded(&bomb, 4096), Err(GunzipError::TooLarge));
    }

    #[test]
    fn session_state_contract_manifest_matches_python_fingerprint_exactly() {
        let m = session_state_contract_manifest();
        assert_eq!(m["state_contract_version"], STATE_CONTRACT_VERSION);
        assert_eq!(
            m["presentation_policy_version"],
            PRESENTATION_POLICY_VERSION
        );
        assert_eq!(
            m["fingerprint"].as_str(),
            Some("8c394373bc93f97961030998f626f8584f96b1180e9b190bc3a70eef226313fb"),
            "SHA-256 fingerprint must match the canonical session-state contract manifest"
        );
    }

    #[tokio::test]
    async fn http_endpoints_wire_parity_smoke() {
        use axum::body::to_bytes;
        use axum::http::{Method, Request as HttpRequest};
        use tower::ServiceExt;

        let tmp_root = std::env::temp_dir().join(format!(
            "longhouse-control-dispatch-http-{}",
            Uuid::new_v4().simple()
        ));
        let tenant = make_test_tenant(&tmp_root, "http-parity");
        let db_path = tmp_root.join("http-parity").join("live.db");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let now = Utc::now().format("%Y-%m-%d %H:%M:%S.000000").to_string();
            conn.execute(
                "INSERT OR REPLACE INTO users (id, email, is_active, created_at) VALUES (1, 'owner@test.local', 1, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
        }
        let app = router().with_state(tenant.app_state());

        // 1. POST /api/agents/heartbeat (identity) -> 204 + headers
        let hb_body =
            json!({"version": "0.1.99", "spool_pending_count": 0, "disk_free_bytes": 1000});
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/heartbeat")
                    .header("content-type", "application/json")
                    .header("x-longhouse-machine-id", "mac-test-1")
                    .body(Body::from(hb_body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            resp.headers()
                .get("x-longhouse-request-encodings")
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            resp.headers()
                .get("x-longhouse-machine-fresh-horizon")
                .and_then(|v| v.to_str().ok()),
            Some("120")
        );

        // 2. POST /api/agents/heartbeat (unsupported encoding) -> 415 + headers
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/heartbeat")
                    .header("content-encoding", "br")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

        // 3. POST /api/agents/presence (unknown state -> 204 silently; empty -> 422)
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/presence")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"session_id": "11111111-1111-4111-8111-111111111111", "state": "finished"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/presence")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"session_id": "11111111-1111-4111-8111-111111111111"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 4. GET /api/agents/session-state/health -> 200 with exact contract fingerprint
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri("/api/agents/session-state/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let health: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            health["contract"]["fingerprint"],
            "8c394373bc93f97961030998f626f8584f96b1180e9b190bc3a70eef226313fb"
        );
        assert_eq!(health["served_path"], "canonical_session_detail");

        // 5. GET /api/agents/sessions -> 200
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri("/api/agents/sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 6. POST /api/agents/sessions when machine offline -> 409 adapter_unavailable
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/sessions")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"device_id": "offline-dev", "provider": "claude", "cwd": "/tmp/work"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // 7. POST /api/timeline/sessions/{id}/preview-file traversal -> 422
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/timeline/sessions/11111111-1111-4111-8111-111111111111/preview-file")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"path": "/tmp/../etc/passwd"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 8. POST /api/agents/machines/{device_id}/archive-backlog/control offline -> 503
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/machines/offline-dev/archive-backlog/control")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"mode": "paused"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

        // 9. POST /api/timeline/machines/{device_id}/providers/claude/sign-in offline -> 409
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/timeline/machines/offline-dev/providers/claude/sign-in")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        drop(app);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&tmp_root);
    }

    #[test]
    fn machine_session_summary_reads_first_user_message_preview() {
        let sid = Uuid::new_v4().to_string();
        let row = json!({
            "thread_id": sid,
            "heads": [],
            "heads_truncated": false,
            "facts": {
                "catalog": {
                    "session_id": sid,
                    "provider": "claude",
                    "project": "demo-proj",
                    "first_user_message_preview": "fix workspace sse state delta",
                    "user_messages": 1,
                    "assistant_messages": 0,
                    "tool_calls": 0,
                },
                "card": {
                    "first_user_message_preview": "fix workspace sse state delta",
                    "user_messages": 1,
                    "assistant_messages": 0,
                    "tool_calls": 0,
                },
            },
        });
        let summary =
            project_machine_session_from_timeline_row(&row, 10, "2026-12-14T20:00:00Z", None);
        assert_eq!(
            summary["first_user_message"],
            json!("fix workspace sse state delta")
        );
        assert_eq!(summary["title"], json!("fix workspace sse state delta"));
        assert_eq!(
            summary["timeline_title"],
            json!("fix workspace sse state delta")
        );
        assert_eq!(summary["title_source"], json!("prompt"));
    }
}
