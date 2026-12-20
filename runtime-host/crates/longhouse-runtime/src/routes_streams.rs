//! Workstream 4C: Event-driven real-time SSE and WebSocket streams for `longhouse-runtime`.
//!
//! Exports:
//! - [`ClientWsHub`]: per-tenant WebSocket connection & topic hub with bounded connection
//!   capacity, bounded per-client outbound queues (evicting slow clients cleanly instead of
//!   accumulating memory), origin guard, and live canary marker fan-out.
//! - [`router`]: Axum router registering all 5 real-time endpoints:
//!   1. `GET /api/timeline/sessions/stream`
//!   2. `GET /api/timeline/machines/stream`
//!   3. `GET /api/timeline/sessions/{session_id}/workspace/stream`
//!   4. `GET /api/telemetry/canary-stream`
//!   5. `WS /api/ws`
//!
//! Architectural invariants:
//! - Zero process-global mutable tenant state and zero `std::env::var` reads inside handlers.
//! - Subscribe-before-snapshot + lag resync: every SSE stream and WS topic subscription
//!   subscribes to `state.catalog.subscribe_events()` (or falls back cleanly to a 1s tick
//!   in UDS mode) BEFORE taking its initial snapshot, tracks `last_commit_seq`, wakes
//!   immediately on matching `CatalogStreamItem::Event`, and runs an authoritative snapshot
//!   resync on `CatalogStreamItem::Lagged { missed }`.
//! - Cooperative cancellation: every spawned stream/WS task selects on BOTH
//!   `state.lifecycle.cancel.cancelled()` AND `state.admission.subscribe_drain()` so dropping
//!   a `TenantContext` terminates all streams immediately with zero drop cycles.
//!
//! Coordinator wiring checklist:
//! 1. `main.rs`: `mod routes_streams;`, add `pub client_ws_hub: Arc<routes_streams::ClientWsHub>`
//!    to `AppState`, merge `routes_streams::router()` inside `if single_binary { ... }`.
//! 2. `context.rs`: initialize `client_ws_hub: Arc::new(crate::routes_streams::ClientWsHub::default())`
//!    (or `ClientWsHub::with_config(...)` / `ClientWsHub::from_env()` at startup).
//! 3. `control_channel.rs`: make `SseStreamGuard` and `SseStreamLimiter::try_acquire` `pub`.
//! 4. `route_inventory.rs`: add the 5 routes to `native_rust_routes()`.

use crate::routes_workspace::fetch_machines_directory_body;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use futures_util::stream::{Stream, StreamExt};
use longhouse_catalogd::events::{
    CatalogChangeEvent, CatalogEventKind, CatalogEventStream, CatalogStreamItem, CatalogTryRecv,
};

use longhouse_core::state_projector::{format_utc, parse_dt, project_catalog_session_facts};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::control_channel::{ConnectedMachine, SseStreamGuard};
use crate::env_config::env_nonempty;
use crate::http_util::{bool_field, json_err, str_field};
use crate::routes_auth::{authenticate_user, credential_revoked, presented_credential};
use crate::routes_workspace::projection::{
    build_runtime_display_json, build_session_capabilities_json, connected_machines_map_for_facts,
    hex_encode, inject_console_control_facts, project_session_hud_json, timeline_card,
    workspace_revision_for_state, workspace_transcript_revision,
};
use crate::transcript_render::strip_noise;
use crate::AppState;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const DEFAULT_WS_MAX_CONNECTIONS: usize = 256;
pub const DEFAULT_WS_PER_CLIENT_QUEUE: usize = 128;

const TIMELINE_DEBOUNCE_MS: u64 = 50;
const TIMELINE_HEARTBEAT_SECS: u64 = 30;
const MACHINES_PING_SECS: u64 = 15;
const WORKSPACE_HEARTBEAT_SECS: u64 = 15;
const CANARY_HEARTBEAT_SECS: u64 = 5;
const UDS_FALLBACK_TICK_SECS: u64 = 1;
const WS_HEARTBEAT_SECS: u64 = 30;
const WS_PONG_TIMEOUT_SECS: u64 = 65;
const WS_SEND_TIMEOUT_SECS: u64 = 2;
const SSE_CHANNEL_CAPACITY: usize = 64;
/// A workspace stream pushes a projection delta only when its read beats this
/// budget; a slower read leaves the client on its normal revision wake. Tests
/// share the machine with hundreds of others, so there it admits a slow read.
const WORKSPACE_DELTA_BUDGET: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_millis(100)
};

const CLOSE_PROTOCOL_ERROR: u16 = 1002;
const CLOSE_SERVICE_RESTART: u16 = 1012;
const CLOSE_TRY_AGAIN_LATER: u16 = 1013;
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_HEARTBEAT_TIMEOUT: u16 = 4408;

// ---------------------------------------------------------------------------
// Per-tenant ClientWsHub (zero process-global state)
// ---------------------------------------------------------------------------

/// Typed configuration for [`ClientWsHub`] resolved once at startup or passed explicitly.
#[derive(Debug, Clone)]
pub struct ClientWsHubConfig {
    pub max_connections: usize,
    pub per_client_queue: usize,
    pub allowed_origins: Vec<String>,
    pub canary_token: Option<String>,
}

impl Default for ClientWsHubConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_WS_MAX_CONNECTIONS,
            per_client_queue: DEFAULT_WS_PER_CLIENT_QUEUE,
            allowed_origins: Vec::new(),
            canary_token: None,
        }
    }
}

impl ClientWsHubConfig {
    /// Resolve startup-only env configuration once (never called inside request handlers).
    pub fn from_env() -> Self {
        let mut allowed_origins = Vec::new();
        for key in ["PUBLIC_SITE_URL", "APP_PUBLIC_URL", "PUBLIC_API_URL"] {
            if let Some(val) = env_nonempty(key) {
                if let Some(origin) = normalize_origin(&val) {
                    if !allowed_origins.contains(&origin) {
                        allowed_origins.push(origin);
                    }
                }
            }
        }
        if let Some(raw) = env_nonempty("ALLOWED_CORS_ORIGINS") {
            for part in raw.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() || trimmed == "*" {
                    continue;
                }
                if let Some(origin) = normalize_origin(trimmed) {
                    if !allowed_origins.contains(&origin) {
                        allowed_origins.push(origin);
                    }
                }
            }
        }
        let canary_token = env_nonempty("LONGHOUSE_CANARY_TOKEN");
        Self {
            max_connections: DEFAULT_WS_MAX_CONNECTIONS,
            per_client_queue: DEFAULT_WS_PER_CLIENT_QUEUE,
            allowed_origins,
            canary_token,
        }
    }
}

/// Outbound frame delivered to a WebSocket client's bounded channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsOutbound {
    Text(String),
    Close { code: u16, reason: String },
}

/// Error returned when registering a client in [`ClientWsHub`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsHubError {
    CapacityExceeded,
}

/// Live canary producer observation broadcast on a per-tenant channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryMarker {
    pub session_id: String,
    pub canary_seq: i64,
    pub canary_emitted_at_ms: i64,
    pub server_fanout_at_ms: i64,
    pub pubsub_seq: i64,
}

struct WsClientEntry {
    owner_id: i64,
    is_admin: bool,
    tx: mpsc::Sender<WsOutbound>,
    topics: HashSet<String>,
    last_pong: Instant,
}

#[derive(Default)]
struct WsHubInner {
    clients: HashMap<String, WsClientEntry>,
    topic_subscribers: HashMap<String, HashSet<String>>,
}

/// Per-tenant WebSocket connection & topic subscription hub.
///
/// Enforces a hard connection cap and bounded per-client outbound channels so slow
/// consumers are evicted cleanly instead of growing memory unboundedly.
pub struct ClientWsHub {
    max_connections: usize,
    per_client_queue: usize,
    allowed_origins: Vec<String>,
    canary_token: Option<String>,
    inner: Mutex<WsHubInner>,
    canary_tx: broadcast::Sender<CanaryMarker>,
    canary_seq_counter: AtomicU64,
}

impl Default for ClientWsHub {
    fn default() -> Self {
        Self::with_config(ClientWsHubConfig::default())
    }
}

impl ClientWsHub {
    /// Construct a hub with explicit connection and per-client queue bounds (zero env reads).
    pub fn new(max_connections: usize, per_client_queue: usize) -> Self {
        Self::with_config(ClientWsHubConfig {
            max_connections: max_connections.max(1),
            per_client_queue: per_client_queue.max(1),
            ..ClientWsHubConfig::default()
        })
    }

    /// Construct a hub from explicit typed configuration (zero env reads).
    pub fn with_config(config: ClientWsHubConfig) -> Self {
        let (canary_tx, _) = broadcast::channel(256);
        let allowed_origins = config
            .allowed_origins
            .into_iter()
            .filter_map(|o| normalize_origin(&o))
            .collect();
        Self {
            max_connections: config.max_connections.max(1),
            per_client_queue: config.per_client_queue.max(1),
            allowed_origins,
            canary_token: config
                .canary_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            inner: Mutex::new(WsHubInner::default()),
            canary_tx,
            canary_seq_counter: AtomicU64::new(1),
        }
    }

    /// Construct a hub reading startup-only env configuration once (never call in handlers).
    #[allow(dead_code)]
    pub fn from_env() -> Self {
        Self::with_config(ClientWsHubConfig::from_env())
    }

    /// Register a new WebSocket client, enforcing `max_connections`.
    pub fn try_register(
        &self,
        client_id: String,
        owner_id: i64,
        is_admin: bool,
    ) -> Result<mpsc::Receiver<WsOutbound>, WsHubError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.clients.len() >= self.max_connections && !guard.clients.contains_key(&client_id) {
            return Err(WsHubError::CapacityExceeded);
        }
        // Clean any prior registration under the same id.
        remove_client_locked(&mut guard, &client_id);

        let (tx, rx) = mpsc::channel(self.per_client_queue);
        guard.clients.insert(
            client_id,
            WsClientEntry {
                owner_id,
                is_admin,
                tx,
                topics: HashSet::new(),
                last_pong: Instant::now(),
            },
        );
        Ok(rx)
    }

    /// Remove a client and prune all of its topic memberships.
    pub fn unregister(&self, client_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        remove_client_locked(&mut guard, client_id);
    }

    /// Subscribe an active client to `topic`. Returns `false` if the client is not registered.
    pub fn subscribe(&self, client_id: &str, topic: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = guard.clients.get_mut(client_id) else {
            return false;
        };
        client.topics.insert(topic.to_string());
        guard
            .topic_subscribers
            .entry(topic.to_string())
            .or_default()
            .insert(client_id.to_string());
        true
    }

    /// Unsubscribe an active client from `topic`, pruning empty topic sets.
    pub fn unsubscribe(&self, client_id: &str, topic: &str) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed_client = guard
            .clients
            .get_mut(client_id)
            .is_some_and(|c| c.topics.remove(topic));
        if let Some(subs) = guard.topic_subscribers.get_mut(topic) {
            subs.remove(client_id);
            if subs.is_empty() {
                guard.topic_subscribers.remove(topic);
            }
        }
        removed_client
    }

    /// Record a heartbeat pong for `client_id`.
    pub fn record_pong(&self, client_id: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(client) = guard.clients.get_mut(client_id) {
            client.last_pong = Instant::now();
        }
    }

    /// Check whether `client_id` has exceeded the pong watchdog timeout.
    pub fn is_pong_stale(&self, client_id: &str, max_age: Duration) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .clients
            .get(client_id)
            .is_some_and(|c| c.last_pong.elapsed() > max_age)
    }

    /// Return a snapshot of the topics currently subscribed by `client_id`.
    pub fn client_topics(&self, client_id: &str) -> Vec<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .clients
            .get(client_id)
            .map(|c| c.topics.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Return whether `client_id` is currently registered as an admin.
    pub fn client_is_admin(&self, client_id: &str) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.clients.get(client_id).is_some_and(|c| c.is_admin)
    }

    /// Current number of active registered WS clients in this tenant hub.
    pub fn client_count(&self) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.clients.len()
    }

    pub fn max_connections(&self) -> usize {
        self.max_connections
    }

    /// Current number of subscribers for a specific `topic`.
    #[allow(dead_code)]
    pub fn topic_subscriber_count(&self, topic: &str) -> usize {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.topic_subscribers.get(topic).map_or(0, HashSet::len)
    }

    /// Send a JSON payload to one client through its bounded queue.
    ///
    /// If the client's bounded channel is full or closed, the client is immediately evicted
    /// so slow consumers never leak memory or stall producers.
    pub fn send_to_client(&self, client_id: &str, payload: &Value) -> bool {
        let serialized = payload.to_string();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(client) = guard.clients.get(client_id) else {
            return false;
        };
        match client.tx.try_send(WsOutbound::Text(serialized)) {
            Ok(()) => true,
            Err(_) => {
                tracing::debug!(
                    client_id,
                    "evicting slow or closed WebSocket client (bounded outbound queue full)"
                );
                remove_client_locked(&mut guard, client_id);
                false
            }
        }
    }

    /// Fan out a JSON payload to every subscriber of `topic`, evicting any slow/closed client.
    pub fn broadcast_topic(&self, topic: &str, payload: &Value) -> usize {
        self.broadcast_topic_for_owner(topic, None, payload)
    }

    /// Fan out a JSON payload to subscribers of `topic`, optionally scoped to one `owner_id`.
    ///
    /// Slow clients whose bounded outbound queue is full are evicted immediately.
    pub fn broadcast_topic_for_owner(
        &self,
        topic: &str,
        owner_filter: Option<i64>,
        payload: &Value,
    ) -> usize {
        let serialized = payload.to_string();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sub_ids) = guard.topic_subscribers.get(topic) else {
            return 0;
        };
        let targets: Vec<String> = sub_ids.iter().cloned().collect();
        let mut delivered = 0usize;
        let mut evict = Vec::new();

        for cid in targets {
            let Some(client) = guard.clients.get(&cid) else {
                evict.push(cid);
                continue;
            };
            if let Some(expected_owner) = owner_filter {
                if client.owner_id != expected_owner {
                    continue;
                }
            }
            match client.tx.try_send(WsOutbound::Text(serialized.clone())) {
                Ok(()) => delivered += 1,
                Err(_) => evict.push(cid),
            }
        }

        for cid in evict {
            tracing::debug!(
                client_id = %cid,
                topic,
                "evicting slow or closed WebSocket client during topic fan-out"
            );
            remove_client_locked(&mut guard, &cid);
        }

        delivered
    }

    /// Close and unregister all connected clients in this tenant hub (e.g. during drain).
    #[allow(dead_code)]
    pub fn close_all(&self, code: u16, reason: &str) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let count = guard.clients.len();
        for (_cid, client) in guard.clients.drain() {
            let _ = client.tx.try_send(WsOutbound::Close {
                code,
                reason: reason.to_string(),
            });
        }
        guard.topic_subscribers.clear();
        count
    }

    /// Same-site Origin check for browser WebSocket upgrades matching `websocket.py`.
    ///
    /// Loopback origins (`localhost`, `127.0.0.1`, `::1`), same-host origins matching the
    /// request `Host` header, and explicitly configured `allowed_origins` are accepted.
    pub fn is_origin_allowed(&self, origin: &str, host_header: Option<&str>) -> bool {
        let Some((_scheme, origin_host, origin_port)) = parse_origin_parts(origin) else {
            return false;
        };
        if matches!(
            origin_host.as_str(),
            "localhost" | "127.0.0.1" | "::1" | "[::1]"
        ) {
            return true;
        }
        if let Some(normalized) = normalize_origin(origin) {
            if self
                .allowed_origins
                .iter()
                .any(|allowed| allowed == &normalized)
            {
                return true;
            }
        }
        if let Some(host_raw) = host_header.map(str::trim).filter(|s| !s.is_empty()) {
            let (req_host, req_port) = split_host_port(host_raw);
            if origin_host.eq_ignore_ascii_case(&req_host)
                && (origin_port == req_port || (origin_port.is_none() && req_port.is_none()))
            {
                return true;
            }
        }
        false
    }

    /// Constant-time verification of `X-Canary-Token` matching `telemetry.py`.
    pub fn canary_token_matches(&self, candidate: Option<&str>) -> bool {
        let Some(expected) = self.canary_token.as_deref().filter(|s| !s.is_empty()) else {
            return false;
        };
        let Some(provided) = candidate.filter(|s| !s.is_empty()) else {
            return false;
        };
        constant_time_eq(expected.as_bytes(), provided.as_bytes())
    }

    /// Publish a live canary marker to any subscribed `/api/telemetry/canary-stream` listeners.
    pub fn publish_canary_marker(
        &self,
        session_id: impl Into<String>,
        canary_seq: i64,
        canary_emitted_at_ms: i64,
    ) -> usize {
        let pubsub_seq = self.canary_seq_counter.fetch_add(1, Ordering::Relaxed) as i64;
        let marker = CanaryMarker {
            session_id: session_id.into(),
            canary_seq,
            canary_emitted_at_ms,
            server_fanout_at_ms: now_ms(),
            pubsub_seq,
        };
        self.canary_tx.send(marker).unwrap_or(0)
    }

    /// Subscribe to live per-tenant canary markers.
    pub fn subscribe_canary_markers(&self) -> broadcast::Receiver<CanaryMarker> {
        self.canary_tx.subscribe()
    }
}

fn remove_client_locked(inner: &mut WsHubInner, client_id: &str) {
    if let Some(entry) = inner.clients.remove(client_id) {
        for topic in entry.topics {
            if let Some(subs) = inner.topic_subscribers.get_mut(&topic) {
                subs.remove(client_id);
                if subs.is_empty() {
                    inner.topic_subscribers.remove(&topic);
                }
            }
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    crate::routes_auth::constant_time_eq(a, b)
}

fn normalize_origin(raw: &str) -> Option<String> {
    let (scheme, host, port) = parse_origin_parts(raw)?;
    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    if port.is_some() && port != default_port {
        Some(format!("{scheme}://{host}:{}", port.unwrap()))
    } else {
        Some(format!("{scheme}://{host}"))
    }
}

fn parse_origin_parts(raw: &str) -> Option<(String, String, Option<u16>)> {
    let trimmed = raw.trim();
    let (scheme_raw, rest) = trimmed.split_once("://")?;
    let scheme = scheme_raw.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = split_host_port(authority);
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase(), port))
}

fn split_host_port(authority: &str) -> (String, Option<u16>) {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((v6, tail)) = rest.split_once(']') {
            let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
            return (format!("[{v6}]"), port);
        }
    }
    if let Some((h, p)) = authority.rsplit_once(':') {
        if !h.contains(':') {
            if let Ok(port) = p.parse::<u16>() {
                return (h.to_string(), Some(port));
            }
        }
    }
    (authority.to_string(), None)
}

// ---------------------------------------------------------------------------
// Public Router
// ---------------------------------------------------------------------------

/// Router mounting all 5 real-time SSE and WebSocket endpoints.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/timeline/sessions/stream",
            get(timeline_sessions_stream_handler),
        )
        .route(
            "/api/timeline/machines/stream",
            get(timeline_machines_stream_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/workspace/stream",
            get(timeline_session_workspace_stream_handler),
        )
        .route(
            "/api/telemetry/canary-stream",
            get(telemetry_canary_stream_handler),
        )
        .route("/api/ws", get(client_ws_handler))
}

// ---------------------------------------------------------------------------
// Shared Auth, Time, and Catalog Wake Helpers
// ---------------------------------------------------------------------------

enum BrowserAuthResult {
    Authenticated {
        owner_id: i64,
        is_admin: bool,
        user: Option<Value>,
        /// What the caller signed in with; a stream ends when it stops resolving.
        credential: Option<String>,
    },
    Http(Response),
}

async fn authorize_browser_caller(headers: &HeaderMap, state: &AppState) -> BrowserAuthResult {
    match authenticate_user(headers, state).await {
        Ok(caller) => {
            let is_admin = caller.auth_disabled
                || caller
                    .user
                    .get("role")
                    .and_then(Value::as_str)
                    .is_some_and(|r| r.eq_ignore_ascii_case("ADMIN"));
            BrowserAuthResult::Authenticated {
                owner_id: caller.owner_id,
                is_admin,
                user: Some(caller.user),
                credential: (!caller.auth_disabled)
                    .then(|| presented_credential(headers))
                    .flatten(),
            }
        }
        Err(resp) => BrowserAuthResult::Http(resp),
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn utc_now_z() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn parse_i64_value(val: &Value) -> Option<i64> {
    val.as_i64()
        .or_else(|| val.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

fn normalize_iso_dt(val: Option<&Value>) -> Option<String> {
    let v = val?;
    parse_dt(v, true).map(format_utc)
}

fn tokio_stream_from_mpsc<T>(rx: mpsc::Receiver<T>) -> impl Stream<Item = T> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

/// Unified catalog wake abstraction: event-driven `CatalogEventStream` in-process,
/// graceful 1s fallback interval in UDS mode.
enum CatalogWakeSource {
    InProcess(CatalogEventStream),
    UdsFallback(tokio::time::Interval),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WakeSignal {
    Event(CatalogChangeEvent),
    Lagged { missed: u64 },
    FallbackTick,
    Closed,
}

impl CatalogWakeSource {
    fn from_state(state: &AppState) -> Self {
        match state.catalog.subscribe_events() {
            Some(stream) => Self::InProcess(stream),
            None => {
                let mut interval =
                    tokio::time::interval(Duration::from_secs(UDS_FALLBACK_TICK_SECS));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                Self::UdsFallback(interval)
            }
        }
    }

    #[cfg(test)]
    fn from_event_stream(stream: CatalogEventStream) -> Self {
        Self::InProcess(stream)
    }

    async fn next(&mut self) -> WakeSignal {
        match self {
            Self::InProcess(stream) => match stream.recv().await {
                Some(CatalogStreamItem::Event(ev)) => WakeSignal::Event(ev),
                Some(CatalogStreamItem::Lagged { missed }) => WakeSignal::Lagged { missed },
                None => WakeSignal::Closed,
            },
            Self::UdsFallback(interval) => {
                interval.tick().await;
                WakeSignal::FallbackTick
            }
        }
    }

    /// Non-blocking drain of buffered events during burst coalescing.
    fn try_drain_all(&mut self) -> (Vec<CatalogChangeEvent>, Option<u64>) {
        let mut events = Vec::new();
        let mut lagged_total: Option<u64> = None;
        if let Self::InProcess(stream) = self {
            loop {
                match stream.try_recv() {
                    CatalogTryRecv::Item(CatalogStreamItem::Event(ev)) => events.push(ev),
                    CatalogTryRecv::Item(CatalogStreamItem::Lagged { missed }) => {
                        lagged_total = Some(lagged_total.unwrap_or(0).saturating_add(missed));
                    }
                    CatalogTryRecv::Empty | CatalogTryRecv::Closed => break,
                }
            }
        }
        (events, lagged_total)
    }
}

/// Owned session lookup matching `resolve_live_session` in `routes_workspace.rs`.
struct OwnedSessionSnapshot {
    effective_session_id: String,
    commit_seq: i64,
    observed_at: String,
    provider: Option<String>,
    transcript_revision: Option<i64>,
    raw_snapshot: Value,
}

async fn lookup_owned_session(
    state: &AppState,
    requested_id: &str,
    owner_id: i64,
) -> Result<Option<OwnedSessionSnapshot>, (StatusCode, Value)> {
    let fetch = |sid: String| {
        let catalog = state.catalog.clone();
        async move {
            catalog
                .call(
                    "session.shadow_state.read.v2",
                    json!({
                        "session_id": sid,
                        "owner_id": owner_id,
                    }),
                )
                .await
        }
    };

    let mut effective_id = requested_id.to_string();
    let mut snap = fetch(effective_id.clone()).await.map_err(|err| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({
                "detail": {
                    "code": "catalog_unavailable",
                    "message": format!("catalogd session read failed: {err}"),
                }
            }),
        )
    })?;

    let mut found = snap.get("found").and_then(Value::as_bool) == Some(true)
        && snap.get("legacy_facts").is_some_and(|v| !v.is_null());

    if !found {
        if let Ok(alias) = state
            .catalog
            .call(
                "session.alias.resolve.v2",
                json!({
                    "provider_session_id": requested_id,
                    "owner_id": owner_id,
                }),
            )
            .await
        {
            if alias.get("found").and_then(Value::as_bool) == Some(true) {
                if let Some(resolved_sid) = str_field(&alias, "session_id") {
                    effective_id = resolved_sid.to_string();
                    snap = fetch(effective_id.clone()).await.map_err(|err| {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            json!({
                                "detail": {
                                    "code": "catalog_unavailable",
                                    "message": format!("catalogd session read failed: {err}"),
                                }
                            }),
                        )
                    })?;
                    found = snap.get("found").and_then(Value::as_bool) == Some(true)
                        && snap.get("legacy_facts").is_some_and(|v| !v.is_null());
                }
            }
        }
    }

    if !found {
        return Ok(None);
    }

    // Console control facts (machine online, adapter support, turn actions) are
    // derived from the live control registry, not persisted by catalogd. Apply
    // them before snapshotting so streamed state deltas match the initial
    // workspace GET instead of regressing a connected session to disconnected.
    if let Some(facts) = snap.get_mut("legacy_facts") {
        let connected_by_id = connected_machines_map_for_facts(state, owner_id, facts).await;
        inject_console_control_facts(facts, &connected_by_id);
    }

    let commit_seq = snap
        .get("commit_seq")
        .and_then(parse_i64_value)
        .unwrap_or(0);
    let observed_at = str_field(&snap, "observed_at")
        .map(String::from)
        .unwrap_or_else(|| format_utc(Utc::now()));
    let provider = snap
        .pointer("/legacy_facts/catalog/provider")
        .and_then(Value::as_str)
        .map(String::from);
    let transcript_revision = workspace_transcript_revision(&snap["legacy_facts"]);

    Ok(Some(OwnedSessionSnapshot {
        effective_session_id: effective_id,
        commit_seq,
        observed_at,
        provider,
        transcript_revision,
        raw_snapshot: snap,
    }))
}

fn extract_first_user_message<'a>(card: &'a Value, catalog: &'a Value) -> Option<&'a str> {
    str_field(card, "first_user_message_preview")
        .or_else(|| str_field(catalog, "first_user_message_preview"))
        .or_else(|| str_field(card, "first_user_message"))
        .or_else(|| str_field(catalog, "first_user_message"))
}

fn resolve_timeline_title(
    anchor_title: Option<&str>,
    summary_title: Option<&str>,
    first_user_message: Option<&str>,
    project: Option<&str>,
) -> (String, &'static str, &'static str) {
    if let Some(t) = anchor_title {
        return (t.to_string(), "ai", "ready");
    }
    if let Some(t) = summary_title {
        return (t.to_string(), "ai", "ready");
    }
    if let Some(msg) = first_user_message {
        let cleaned = strip_noise(msg);
        let first_line = cleaned.lines().next().unwrap_or("").trim();
        let trimmed = if first_line.chars().count() > 100 {
            let cut: String = first_line.chars().take(97).collect();
            format!("{}...", cut.trim_end())
        } else {
            first_line.to_string()
        };
        if !trimmed.is_empty() {
            return (trimmed, "prompt", "pending");
        }
    }
    (
        project
            .map(|p| format!("{p} session"))
            .unwrap_or_else(|| "Untitled session".to_string()),
        "project",
        "awaiting_input",
    )
}

fn project_pause_request_display(pending_interaction: Option<&Value>) -> Value {
    let Some(interaction) = pending_interaction.filter(|v| v.is_object()) else {
        return Value::Null;
    };
    if str_field(interaction, "status") != Some("pending") {
        return Value::Null;
    }
    let mut proj = interaction
        .get("projection")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if !proj.contains_key("id") {
        if let Some(id) = interaction.get("id") {
            proj.insert("id".to_string(), id.clone());
        }
    }
    if !proj.contains_key("kind") {
        if let Some(kind) = interaction.get("kind") {
            proj.insert("kind".to_string(), kind.clone());
        }
    }
    if !proj.contains_key("provider") {
        if let Some(provider) = interaction.get("provider") {
            proj.insert("provider".to_string(), provider.clone());
        }
    }
    proj.insert(
        "status".to_string(),
        interaction
            .get("status")
            .cloned()
            .unwrap_or_else(|| json!("pending")),
    );
    proj.insert(
        "can_respond".to_string(),
        json!(interaction.get("can_respond").and_then(Value::as_bool) == Some(true)),
    );
    proj.insert(
        "occurred_at".to_string(),
        interaction
            .get("occurred_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    proj.insert(
        "last_seen_at".to_string(),
        interaction
            .get("last_seen_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    proj.insert(
        "resolved_at".to_string(),
        interaction
            .get("resolved_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    proj.insert(
        "expires_at".to_string(),
        interaction
            .get("expires_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    Value::Object(proj)
}

fn build_session_json(
    sid: &str,
    legacy_facts: &Value,
    proj: &longhouse_core::state_projector::ProjectedCatalogSession,
    observed_at: &str,
) -> Value {
    let catalog = legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let card = legacy_facts.get("card").unwrap_or(&Value::Null);
    let runtime_row = legacy_facts
        .get("runtime")
        .or_else(|| legacy_facts.get("runtime_state"))
        .unwrap_or(&Value::Null);
    let primary_thread = legacy_facts.get("primary_thread").unwrap_or(&Value::Null);
    let latest_run = legacy_facts.get("latest_run").unwrap_or(&Value::Null);
    let config = legacy_facts.get("console_config").unwrap_or(&Value::Null);
    let pending_interaction = legacy_facts.get("pending_interaction");

    let provider = str_field(catalog, "provider").unwrap_or("unknown");
    let provider_session_id = str_field(catalog, "provider_session_id")
        .or_else(|| str_field(primary_thread, "provider_session_id"));
    let project = str_field(catalog, "project");
    let device_id = str_field(catalog, "device_id");
    let environment = str_field(catalog, "environment");
    let cwd = str_field(catalog, "cwd");
    let git_repo = str_field(catalog, "git_repo");
    let git_branch = str_field(catalog, "git_branch");
    let started_at =
        normalize_iso_dt(catalog.get("started_at")).unwrap_or_else(|| observed_at.to_string());
    let ended_at = normalize_iso_dt(catalog.get("ended_at"));

    let user_messages = card
        .get("user_messages")
        .and_then(parse_i64_value)
        .or_else(|| catalog.get("user_messages").and_then(parse_i64_value))
        .unwrap_or(0);
    let assistant_messages = card
        .get("assistant_messages")
        .and_then(parse_i64_value)
        .or_else(|| catalog.get("assistant_messages").and_then(parse_i64_value))
        .unwrap_or(0);
    let tool_calls = card
        .get("tool_calls")
        .and_then(parse_i64_value)
        .or_else(|| catalog.get("tool_calls").and_then(parse_i64_value))
        .unwrap_or(0);

    let summary = str_field(card, "summary").or_else(|| str_field(catalog, "summary"));
    let summary_title =
        str_field(card, "summary_title").or_else(|| str_field(catalog, "summary_title"));
    let anchor_title = str_field(catalog, "anchor_title");
    let first_user_message = extract_first_user_message(card, catalog);
    let (timeline_title, title_source, title_state) =
        resolve_timeline_title(anchor_title, summary_title, first_user_message, project);

    let summary_status = if summary.is_some() {
        "ready"
    } else if user_messages + assistant_messages > 0 {
        "pending"
    } else {
        "unavailable"
    };

    let state = &proj.session_state;
    let capabilities = build_session_capabilities_json(legacy_facts, state);
    let provider_facts = legacy_facts
        .get("provider_facts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let runtime_meta = legacy_facts.get("runtime_meta").unwrap_or(&Value::Null);
    let hud = project_session_hud_json(
        provider_facts,
        runtime_meta,
        Some(provider),
        &state.delegation,
    );
    let pause_request = state
        .pending_interaction
        .as_ref()
        .map(|_| project_pause_request_display(pending_interaction));
    let now = observed_at.parse().unwrap_or_else(|_| Utc::now());
    let runtime_display = build_runtime_display_json(state, pause_request.as_ref(), now);
    let presence_state = runtime_display.get("state").cloned().unwrap_or(Value::Null);
    let status_str = match state.activity.state.as_str() {
        "thinking" | "executing" => "working",
        "waiting_input" | "blocked" => "active",
        "idle" | "quiescent" if state.disposition.state == "open" => "idle",
        _ => "completed",
    };

    let control_obj = state.control.as_ref().map(|c| {
        json!({
            "managed_transport": str_field(catalog, "managed_transport").or(c.control_plane.as_deref()),
            "execution_home": str_field(catalog, "execution_home"),
            "device_id": device_id,
            "control_plane": c.control_plane,
            "connection_id": c.connection_id,
            "connection": c.connection,
            "ownership": c.ownership,
            "lease_generation": c.lease_generation,
            "terminal_attached": c.terminal_attached,
            "run_id": state.run.as_ref().and_then(|r| r.id.as_deref()).or_else(|| str_field(latest_run, "run_id")),
        })
    });

    let primary_thread_config_val: Option<Value> = primary_thread
        .get("provider_config_json")
        .and_then(|v| match v {
            Value::Object(_) => Some(v.clone()),
            Value::String(s) => serde_json::from_str::<Value>(s).ok(),
            _ => None,
        });
    let selected_model = primary_thread_config_val
        .as_ref()
        .and_then(|c| str_field(c, "model"))
        .or_else(|| str_field(config, "model"))
        .or_else(|| str_field(catalog, "selected_model"));
    let selected_effort = primary_thread_config_val
        .as_ref()
        .and_then(|c| str_field(c, "effort"))
        .or_else(|| str_field(config, "effort"))
        .or_else(|| str_field(catalog, "selected_effort"));
    let permission_mode =
        str_field(catalog, "permission_mode").or_else(|| str_field(runtime_row, "permission_mode"));

    let thread_root = str_field(catalog, "thread_root_session_id").unwrap_or(sid);
    let continued_from = str_field(catalog, "continued_from_session_id");
    let continuation_kind = str_field(catalog, "continuation_kind");
    let origin_label = str_field(catalog, "origin_label").or(environment);
    let home_label = str_field(catalog, "home_label").or_else(|| {
        str_field(catalog, "device_name")
            .or(device_id)
            .or(Some("Local"))
    });
    let user_hidden = bool_field(catalog, "user_hidden_from_timeline");
    let hidden_from_default = bool_field(catalog, "hidden_from_default_timeline") || user_hidden;

    let mut out = Map::new();
    out.insert("id".to_string(), json!(sid));
    out.insert(
        "origin_kind".to_string(),
        json!(str_field(catalog, "origin_kind")),
    );
    out.insert("provider".to_string(), json!(provider));
    out.insert(
        "provider_session_id".to_string(),
        json!(provider_session_id),
    );
    out.insert("project".to_string(), json!(project));
    out.insert("device_id".to_string(), json!(device_id));
    out.insert("environment".to_string(), json!(environment));
    out.insert("cwd".to_string(), json!(cwd));
    out.insert("git_repo".to_string(), json!(git_repo));
    out.insert("git_branch".to_string(), json!(git_branch));
    out.insert("started_at".to_string(), json!(started_at));
    out.insert("ended_at".to_string(), json!(ended_at));
    out.insert("user_messages".to_string(), json!(user_messages));
    out.insert("assistant_messages".to_string(), json!(assistant_messages));
    out.insert("tool_calls".to_string(), json!(tool_calls));
    out.insert("last_activity_at".to_string(), json!(proj.last_activity_at));
    out.insert(
        "timeline_anchor_at".to_string(),
        json!(proj.timeline_anchor_at),
    );
    out.insert(
        "runtime_phase".to_string(),
        json!(str_field(runtime_row, "runtime_phase")),
    );
    out.insert(
        "phase_started_at".to_string(),
        json!(normalize_iso_dt(runtime_row.get("phase_started_at"))),
    );
    out.insert(
        "last_progress_at".to_string(),
        json!(normalize_iso_dt(runtime_row.get("last_progress_at"))),
    );
    out.insert(
        "runtime_source".to_string(),
        json!(str_field(runtime_row, "runtime_source")),
    );
    out.insert(
        "terminal_state".to_string(),
        json!(
            str_field(runtime_row, "terminal_state").or(state.disposition.close_reason.as_deref())
        ),
    );
    out.insert(
        "runtime_version".to_string(),
        json!(runtime_row.get("runtime_version").and_then(parse_i64_value)),
    );
    out.insert("status".to_string(), json!(status_str));
    out.insert("presence_state".to_string(), presence_state);
    out.insert("presence_tool".to_string(), json!(state.activity.tool));
    out.insert(
        "presence_updated_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert(
        "last_live_at".to_string(),
        json!(state.activity.observed_at),
    );
    out.insert(
        "display_phase".to_string(),
        runtime_display
            .get("headline")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("active_tool".to_string(), json!(state.activity.tool));
    out.insert(
        "confidence".to_string(),
        runtime_display
            .get("confidence")
            .cloned()
            .unwrap_or(Value::Null),
    );
    out.insert("summary".to_string(), json!(summary));
    out.insert("summary_title".to_string(), json!(summary_title));
    out.insert("anchor_title".to_string(), json!(anchor_title));
    out.insert("timeline_title".to_string(), json!(timeline_title));
    out.insert("title_state".to_string(), json!(title_state));
    out.insert("title_source".to_string(), json!(title_source));
    out.insert(
        "hidden_from_default_timeline".to_string(),
        json!(hidden_from_default),
    );
    out.insert("user_hidden_from_timeline".to_string(), json!(user_hidden));
    out.insert(
        "launch_actor".to_string(),
        json!(str_field(catalog, "launch_actor")),
    );
    out.insert(
        "launch_surface".to_string(),
        json!(str_field(catalog, "launch_surface")),
    );
    out.insert("summary_status".to_string(), json!(summary_status));
    out.insert("first_user_message".to_string(), json!(first_user_message));
    out.insert("match_event_id".to_string(), Value::Null);
    out.insert("match_snippet".to_string(), Value::Null);
    out.insert("match_role".to_string(), Value::Null);
    out.insert("match_score".to_string(), Value::Null);
    out.insert("thread_root_session_id".to_string(), json!(thread_root));
    let head = str_field(catalog, "thread_head_session_id").unwrap_or(sid);
    out.insert("thread_head_session_id".to_string(), json!(head));
    out.insert("thread_continuation_count".to_string(), json!(catalog.get("thread_continuation_count").and_then(Value::as_i64).unwrap_or(1)));
    out.insert(
        "continued_from_session_id".to_string(),
        json!(continued_from),
    );
    out.insert("continuation_kind".to_string(), json!(continuation_kind));
    out.insert("origin_label".to_string(), json!(origin_label));
    out.insert("provider_sign_in_notice".to_string(), Value::Null);
    out.insert("home_label".to_string(), json!(home_label));
    out.insert("branched_from_event_id".to_string(), Value::Null);
    out.insert("is_writable_head".to_string(), json!(head == sid));
    out.insert(
        "is_sidechain".to_string(),
        json!(bool_field(catalog, "is_sidechain")),
    );
    out.insert("control".to_string(), json!(control_obj));
    out.insert("capabilities".to_string(), capabilities);
    out.insert("session_state".to_string(), json!(state));
    out.insert("timeline_card".to_string(), timeline_card(state));
    out.insert("runtime_display".to_string(), runtime_display);
    out.insert("transcript_preview".to_string(), Value::Null);
    out.insert("input_receipts".to_string(), json!([]));
    out.insert("last_turn".to_string(), Value::Null);
    out.insert("recap".to_string(), Value::Null);
    out.insert("goal".to_string(), Value::Null);
    out.insert("sync_warning".to_string(), Value::Null);
    out.insert("checklist".to_string(), Value::Null);
    out.insert("selected_model".to_string(), json!(selected_model));
    out.insert("selected_effort".to_string(), json!(selected_effort));
    out.insert("usage_latest".to_string(), json!(hud.usage_latest));
    out.insert("permission_mode".to_string(), json!(permission_mode));
    out.insert(
        "execution_lifetime".to_string(),
        json!(
            legacy_facts
                .get("readiness")
                .and_then(|r| str_field(r, "execution_lifetime"))
        ),
    );
    out.insert("provider_title".to_string(), json!(hud.provider_title));
    out.insert("worktree".to_string(), json!(hud.worktree));
    out.insert("session_crons".to_string(), json!(hud.session_crons));
    out.insert(
        "pending_background_agent_count".to_string(),
        json!(hud.pending_background_agent_count),
    );
    Value::Object(out)
}

struct Sha256Writer<'a>(&'a mut Sha256);

impl std::io::Write for Sha256Writer<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Project a session's workspace state delta and compute its stable content signature
/// in a single pass so `project_catalog_session_facts` and `build_session_json` only
/// run once per wakeup.
///
/// The signature excludes volatile global `commit_seq` and wall-clock `observed_at`
/// fallbacks so unrelated tenant mutations (e.g. background search/title projector ticks)
/// do not emit spurious `workspace_changed` / `state_delta` frames.
fn project_owned_session_state_delta_with_sig(snap: &OwnedSessionSnapshot) -> (String, Value) {
    let legacy_facts = snap
        .raw_snapshot
        .get("legacy_facts")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let heads = snap
        .raw_snapshot
        .get("heads")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let row = json!({
        "facts": &legacy_facts,
        "heads_truncated": snap.raw_snapshot.get("heads_truncated").cloned().unwrap_or(json!(false)),
        "heads": &heads,
    });
    let proj = project_catalog_session_facts(&row, snap.commit_seq, &snap.observed_at);
    let mut session_payload = build_session_json(
        &snap.effective_session_id,
        &legacy_facts,
        &proj,
        &snap.observed_at,
    );
    let workspace_revision = workspace_revision_for_state(
        &snap.effective_session_id,
        snap.commit_seq,
        &legacy_facts,
        &proj.session_state,
        proj.last_activity_at.as_deref(),
    );
    let transcript_revision = snap
        .transcript_revision
        .unwrap_or(proj.session_state.transcript.transcript_revision);

    // Temporarily mask volatile `commit_seq` (and wall-clock fallback timestamps when
    // `catalog.started_at` is absent) while streaming directly into SHA-256.
    let saved_commit_seq = session_payload
        .pointer_mut("/session_state/commit_seq")
        .map(|slot| std::mem::replace(slot, Value::from(0)));
    let mut saved_fallbacks: Vec<(&'static str, Value)> = Vec::new();
    if normalize_iso_dt(legacy_facts.pointer("/catalog/started_at")).is_none() {
        if let Some(obj) = session_payload.as_object_mut() {
            for key in ["started_at", "last_activity_at", "timeline_anchor_at"] {
                if let Some(slot) = obj.get_mut(key) {
                    let prev = std::mem::replace(slot, Value::Null);
                    saved_fallbacks.push((key, prev));
                }
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(transcript_revision.to_le_bytes());
    hasher.update(b"|");
    let _ = serde_json::to_writer(Sha256Writer(&mut hasher), &session_payload);
    hasher.update(b"|");
    let _ = serde_json::to_writer(Sha256Writer(&mut hasher), &heads);
    let sig = hex_encode(&hasher.finalize());

    if let Some(prev) = saved_commit_seq {
        if let Some(slot) = session_payload.pointer_mut("/session_state/commit_seq") {
            *slot = prev;
        }
    }
    if !saved_fallbacks.is_empty() {
        if let Some(obj) = session_payload.as_object_mut() {
            for (key, prev) in saved_fallbacks {
                obj.insert(key.to_string(), prev);
            }
        }
    }

    let delta = json!({
        "session": session_payload,
        "transcript_revision": transcript_revision,
        "workspace_revision": workspace_revision,
    });
    (sig, delta)
}

#[cfg(test)]
fn project_owned_session_state_delta(snap: &OwnedSessionSnapshot) -> Value {
    project_owned_session_state_delta_with_sig(snap).1
}

// ---------------------------------------------------------------------------
// 1. GET /api/timeline/sessions/stream
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Clone)]
pub struct TimelineStreamQuery {
    pub project: Option<String>,
    pub provider: Option<String>,
    pub environment: Option<String>,
    pub include_test: Option<bool>,
    pub hide_autonomous: Option<bool>,
    pub include_automation: Option<bool>,
    pub include_hidden: Option<bool>,
    pub device_id: Option<String>,
    pub days_back: Option<i64>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub sort: Option<String>,
    #[allow(dead_code)]
    pub context_mode: Option<String>,
    pub skip_initial_replay: Option<bool>,
    #[serde(default)]
    pub snapshot: bool,
    #[serde(default)]
    pub batch_changes: bool,
}

fn validate_timeline_stream_contract(
    query: Option<&str>,
    sort: Option<&str>,
) -> Result<(), Response> {
    let has_query = query.is_some_and(|q| !q.trim().is_empty());
    let effective_sort = sort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(if has_query { "relevance" } else { "recency" });
    if !has_query && effective_sort == "recency" {
        return Ok(());
    }
    Err(json_err(
        StatusCode::BAD_REQUEST,
        "Timeline session stream only supports the default no-query lexical recency contract.",
    ))
}

fn parse_timeline_resume_seq(last_event_id: Option<&str>, stream_epoch: &str) -> Option<i64> {
    let raw = last_event_id?.trim();
    let (epoch, seq_str) = raw.rsplit_once(':')?;
    if epoch != stream_epoch {
        return None;
    }
    seq_str.parse::<i64>().ok().filter(|&s| s >= 0)
}

/// Compare immutable cards without treating catalog read stamps as changes.
/// A missing field (including a stamp) is still a change.
fn same_timeline_card(previous: &Value, current: &Value) -> bool {
    fn same(a: &Value, b: &Value, depth: u8) -> bool {
        let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
            return a == b;
        };
        a.len() == b.len()
            && a.iter().all(|(key, old)| {
                let Some(new) = b.get(key) else { return false };
                match (depth, key.as_str()) {
                    (0, "head") | (1, "session_state") => same(old, new, depth + 1),
                    (1, "runtime_version") | (2, "commit_seq" | "observed_at") => true,
                    _ => old == new,
                }
            })
    }
    same(previous, current, 0)
}

struct TimelineSnapshot {
    commit_seq: i64,
    total: i64,
    has_real_sessions: bool,
    cards: Vec<(String, String, Value)>,
    by_thread: std::collections::BTreeMap<String, usize>,
}

impl TimelineSnapshot {
    fn frame(&self, ev_id: &str, stream_epoch: &str) -> Event {
        // Encode the borrowed cards directly. json! would construct a
        // second owned copy of every nested session before encoding.
        #[derive(serde::Serialize)]
        struct Frame<'a> {
            sessions: Vec<&'a Value>,
            total: i64,
            has_real_sessions: bool,
            commit_seq: i64,
            stream_epoch: &'a str,
            server_now_ms: i64,
        }
        let frame = Frame {
            sessions: self.cards.iter().map(|(_, _, card)| card).collect(),
            total: self.total,
            has_real_sessions: self.has_real_sessions,
            commit_seq: self.commit_seq,
            stream_epoch,
            server_now_ms: now_ms(),
        };
        Event::default()
            .event("timeline_snapshot")
            .id(ev_id)
            .json_data(frame)
            .expect("timeline frame contains only JSON values")
    }

    fn upsert(&self, id: &str, card: &Value) -> Event {
        #[derive(serde::Serialize)]
        struct Frame<'a> {
            session: &'a Value,
            server_now_ms: i64,
            total: i64,
            has_real_sessions: bool,
        }
        Event::default()
            .event("session_upsert")
            .id(id)
            .json_data(Frame {
                session: card,
                server_now_ms: now_ms(),
                total: self.total,
                has_real_sessions: self.has_real_sessions,
            })
            .expect("timeline frame contains only JSON values")
    }
}

/// One batch per normalized catalog request, including owner and page, scoped
/// to this tenant. Each stream subscribes first and keeps its own wake queue.
/// Only join before the read starts: a later client could have missed a commit
/// or machine disconnect that happened during the read.
#[derive(Default)]
pub struct TimelineReads {
    pending: Mutex<Vec<Weak<TimelineBatch>>>,
    #[cfg(test)]
    joined: OnceLock<tokio::sync::Barrier>,
    #[cfg(test)]
    reads: AtomicU64,
    #[cfg(test)]
    cards: AtomicU64,
    #[cfg(test)]
    frames: AtomicU64,
    #[cfg(test)]
    diffs: AtomicU64,
}

type TimelineRead = Shared<BoxFuture<'static, Result<Arc<TimelineSnapshot>, String>>>;

struct TimelineBatch {
    params: Value,
    deadline: tokio::time::Instant,
    snapshot: OnceLock<TimelineRead>,
    // Encoded frames live only through delivery, never until the next wake.
    frame: OnceLock<Event>,
    delta: OnceLock<TimelineDelta>,
}

struct TimelineDelta {
    baseline: Weak<TimelineSnapshot>,
    removed: Vec<usize>,
    changed: Vec<usize>,
    frame: OnceLock<Event>,
}

impl TimelineDelta {
    fn between(previous: &Arc<TimelineSnapshot>, next: &TimelineSnapshot) -> Self {
        let removed = previous
            .by_thread
            .iter()
            .filter(|(tid, _)| !next.by_thread.contains_key(*tid))
            .map(|(_, i)| *i)
            .collect();
        let changed = next
            .cards
            .iter()
            .enumerate()
            .filter(|(_, (tid, _, card))| {
                !previous
                    .by_thread
                    .get(tid)
                    .is_some_and(|i| same_timeline_card(&previous.cards[*i].2, card))
            })
            .map(|(i, _)| i)
            .collect();
        Self {
            baseline: Arc::downgrade(previous),
            removed,
            changed,
            frame: OnceLock::new(),
        }
    }

    fn frame(&self, previous: &TimelineSnapshot, next: &TimelineSnapshot, id: &str) -> Event {
        #[derive(serde::Serialize)]
        struct Removal<'a> {
            thread_id: &'a str,
            session_id: &'a str,
        }
        #[derive(serde::Serialize)]
        struct Frame<'a> {
            removed: Vec<Removal<'a>>,
            upserts: Vec<&'a Value>,
            total: i64,
            has_real_sessions: bool,
            server_now_ms: i64,
        }
        self.frame
            .get_or_init(|| {
                let removed = self
                    .removed
                    .iter()
                    .map(|&i| {
                        let (thread_id, session_id, _) = &previous.cards[i];
                        Removal {
                            thread_id,
                            session_id,
                        }
                    })
                    .collect();
                Event::default()
                    .event("timeline_delta")
                    .id(id)
                    .json_data(Frame {
                        removed,
                        upserts: self.changed.iter().map(|&i| &next.cards[i].2).collect(),
                        total: next.total,
                        has_real_sessions: next.has_real_sessions,
                        server_now_ms: now_ms(),
                    })
                    .expect("timeline delta contains only JSON values")
            })
            .clone()
    }

    fn matches(&self, previous: &Arc<TimelineSnapshot>) -> bool {
        // Equal catalog commits can have different live control or lease state.
        self.baseline.as_ptr() == Arc::as_ptr(previous)
    }
}

impl TimelineReads {
    fn snapshot_frame(
        &self,
        batch: &Arc<TimelineBatch>,
        snap: &TimelineSnapshot,
        id: &str,
        epoch: &str,
    ) -> Event {
        let encode = || {
            #[cfg(test)]
            self.frames.fetch_add(1, Ordering::Relaxed);
            snap.frame(id, epoch)
        };
        // Once sealed the batch can only shrink. A lone consumer can
        // move the encoded frame straight into its queue without a copy.
        if Arc::strong_count(batch) == 1 && batch.frame.get().is_none() {
            encode()
        } else {
            batch.frame.get_or_init(encode).clone()
        }
    }

    fn join(&self, params: Value, delay: Duration) -> Arc<TimelineBatch> {
        // Bounded by the tenant's SSE stream limit. Weak entries keep no
        // snapshot alive and disappear even if all waiting streams cancel.
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = tokio::time::Instant::now() + delay;
        pending.retain(|w| w.strong_count() != 0);
        for batch in pending.iter().filter_map(Weak::upgrade) {
            if batch.deadline <= deadline && batch.params == params {
                return batch;
            }
        }
        let batch = Arc::new(TimelineBatch {
            params,
            deadline,
            snapshot: OnceLock::new(),
            frame: OnceLock::new(),
            delta: OnceLock::new(),
        });
        pending.push(Arc::downgrade(&batch));
        batch
    }

    // Every waiter drives the same future. If the first disconnects during
    // the catalog call, another continues it. The last disconnect drops it.
    fn start(
        &self,
        batch: &Arc<TimelineBatch>,
        read: impl FnOnce() -> TimelineRead,
    ) -> TimelineRead {
        batch
            .snapshot
            .get_or_init(|| {
                self.seal(batch);
                read()
            })
            .clone()
    }

    fn seal(&self, batch: &Arc<TimelineBatch>) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|w| w.as_ptr() != Arc::as_ptr(batch));
    }
}

// Give concurrent attachments a short opportunity to join without making
// the first paint wait through the full change-event debounce.
const TIMELINE_ATTACH_MS: u64 = 2;

async fn fetch_timeline_snapshot(
    state: &AppState,
    owner_id: i64,
    params: &TimelineStreamQuery,
    days_back: i64,
    limit: i64,
    offset: i64,
    delay_ms: u64,
) -> Result<(Arc<TimelineBatch>, Arc<TimelineSnapshot>), String> {
    let rpc_params = json!({
        "project": params.project,
        "provider": params.provider,
        "environment": params.environment,
        "include_test": params.include_test.unwrap_or(false),
        "hide_autonomous": params.hide_autonomous.unwrap_or(true),
        "include_automation": params.include_automation.unwrap_or(false),
        "include_hidden": params.include_hidden.unwrap_or(false),
        "device_id": params.device_id,
        "days_back": days_back,
        "limit": limit,
        "offset": offset,
        "owner_id": owner_id,
        "include_state_heads": true,
    });
    let batch = state
        .timeline_reads
        .join(rpc_params, Duration::from_millis(delay_ms));
    #[cfg(test)]
    if let Some(barrier) = state.timeline_reads.joined.get() {
        barrier.wait().await;
    }
    tokio::time::sleep_until(batch.deadline).await;
    let snapshot = state
        .timeline_reads
        .start(&batch, || {
            let state = state.clone();
            let params = batch.params.clone();
            async move {
                read_timeline_snapshot(&state, owner_id, params)
                    .await
                    .map(Arc::new)
            }
            .boxed()
            .shared()
        })
        .await?;
    Ok((batch, snapshot))
}

async fn read_timeline_snapshot(
    state: &AppState,
    owner_id: i64,
    rpc_params: Value,
) -> Result<TimelineSnapshot, String> {
    #[cfg(test)]
    state.timeline_reads.reads.fetch_add(1, Ordering::Relaxed);
    let mut snap = state
        .catalog
        .call("session.timeline.list.v2", rpc_params)
        .await
        .map_err(|e| e.to_string())?;
    let commit_seq = snap
        .get("commit_seq")
        .and_then(parse_i64_value)
        .unwrap_or(0);
    let observed_at = str_field(&snap, "observed_at")
        .map(String::from)
        .unwrap_or_else(|| format_utc(Utc::now()));
    let rows = snap
        .get_mut("rows")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or("invalid timeline rows")?;
    let total = snap
        .get("total")
        .and_then(parse_i64_value)
        .unwrap_or(rows.len() as i64);
    let has_real_sessions = snap
        .get("has_real_sessions")
        .and_then(Value::as_bool)
        .unwrap_or(!rows.is_empty());

    let connected_by_id: HashMap<String, ConnectedMachine> = state
        .control_registry
        .list_for_owner(owner_id)
        .await
        .into_iter()
        .map(|conn| (conn.device_id.clone(), conn))
        .collect();
    let mut cards = Vec::with_capacity(rows.len());
    for row in rows {
        let card = crate::routes_workspace::build_timeline_card_from_catalog_row(
            row,
            commit_seq,
            &observed_at,
            &connected_by_id,
            None,
        )
        .ok_or("invalid timeline card")?;
        let tid = card["thread_id"].as_str().ok_or("missing thread id")?;
        let sid = card["head"]["id"].as_str().ok_or("missing session id")?;
        #[cfg(test)]
        state.timeline_reads.cards.fetch_add(1, Ordering::Relaxed);
        cards.push((tid.to_owned(), sid.to_owned(), card));
    }
    let by_thread = cards
        .iter()
        .enumerate()
        .map(|(i, (tid, _, _))| (tid.clone(), i))
        .collect();
    Ok(TimelineSnapshot {
        by_thread,
        commit_seq,
        total,
        has_real_sessions,
        cards,
    })
}

fn timeline_event_relevant(ev: &CatalogChangeEvent, owner_id: i64) -> bool {
    !ev.owner_id.is_some_and(|id| id != owner_id)
}

pub async fn timeline_sessions_stream_handler(
    State(state): State<AppState>,
    Query(query): Query<TimelineStreamQuery>,
    req: Request,
) -> Response {
    let (owner_id, credential) = match authorize_browser_caller(req.headers(), &state).await {
        BrowserAuthResult::Authenticated {
            owner_id,
            credential,
            ..
        } => (owner_id, credential),
        BrowserAuthResult::Http(resp) => return resp,
    };

    if let Err(resp) =
        validate_timeline_stream_contract(query.query.as_deref(), query.sort.as_deref())
    {
        return resp;
    }
    let days_back = query.days_back.unwrap_or(state.default_list_days_back);
    if !(1..=3650).contains(&days_back) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "days_back must be between 1 and 3650",
        );
    }
    let raw_limit = query.limit.unwrap_or(20);
    if raw_limit < 1 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "limit must be >= 1");
    }
    let limit = raw_limit.min(100);
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, "offset must be >= 0");
    }

    let Some(sse_guard) = state.sse_limiter.try_acquire(owner_id) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many concurrent timeline SSE streams"})),
        )
            .into_response();
    };

    let last_event_id = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(String::from);

    let wake = CatalogWakeSource::from_state(&state);
    let connect_rx = state.control_registry.subscribe_connect_events();
    let revoked = credential_revoked(state.clone(), credential);
    let stream = build_timeline_sessions_sse_stream(
        state,
        owner_id,
        query,
        days_back,
        limit,
        offset,
        last_event_id,
        wake,
        connect_rx,
        sse_guard,
    )
    .take_until(revoked);

    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(TIMELINE_HEARTBEAT_SECS))
            .text("ping"),
    );
    let mut resp = sse.into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-limit-cap"),
        HeaderValue::from_static("100"),
    );
    resp
}

#[allow(clippy::too_many_arguments)]
fn build_timeline_sessions_sse_stream(
    state: AppState,
    owner_id: i64,
    query: TimelineStreamQuery,
    days_back: i64,
    limit: i64,
    offset: i64,
    last_event_id: Option<String>,
    mut wake: CatalogWakeSource,
    mut connect_rx: broadcast::Receiver<(i64, String, bool)>,
    sse_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let _guard = sse_guard;
        let stream_epoch = state.admission.runtime_epoch.clone();
        let cancel = state.lifecycle.cancel.clone();
        let mut drain_rx = state.admission.subscribe_drain();

        // 1. Emit initial `connected` + `host_lifecycle`.
        let connected = Event::default().event("connected").data(
            json!({
                "message": "Timeline session stream connected",
                "stream_epoch": stream_epoch,
                "runtime_epoch": state.admission.runtime_epoch,
                "admission": state.admission.admission_str(),
                "server_now_ms": now_ms(),
            })
            .to_string(),
        );
        if tx.send(Ok(connected)).await.is_err() {
            return;
        }
        let lc = Event::default()
            .event("host_lifecycle")
            .data(state.admission.host_lifecycle_frame().to_string());
        if tx.send(Ok(lc)).await.is_err() {
            return;
        }

        // The watch was subscribed before this read. A reconnect replaces the
        // entire window, even when empty or when Last-Event-ID is present.
        let fetch = |delay| {
            fetch_timeline_snapshot(&state, owner_id, &query, days_back, limit, offset, delay)
        };
        let lifecycle = || {
            Event::default()
                .event("host_lifecycle")
                .data(state.admission.host_lifecycle_frame().to_string())
        };
        let mut previous = {
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                _ = drain_rx.changed() => None,
                _ = tx.closed() => return,
                result = fetch(TIMELINE_ATTACH_MS) => Some(result),
            };
            let Some(result) = result else {
                let _ = tx.try_send(Ok(lifecycle()));
                return;
            };
            let Ok((batch, snap)) = result else {
                tracing::warn!(owner_id, "timeline bootstrap failed, closing stream");
                return;
            };
            let ev_id = format!("{stream_epoch}:{}", snap.commit_seq);
            if query.snapshot {
                let ev = state
                    .timeline_reads
                    .snapshot_frame(&batch, &snap, &ev_id, &stream_epoch);
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            // The desktop projection still consumes individual initial rows.
            let replay_initial = !query.snapshot
                && (!query.skip_initial_replay.unwrap_or(false)
                    || (last_event_id.is_some()
                        && parse_timeline_resume_seq(last_event_id.as_deref(), &stream_epoch)
                            .is_none()));
            if replay_initial {
                for (_, _, card) in &snap.cards {
                    if tx.send(Ok(snap.upsert(&ev_id, card))).await.is_err() {
                        return;
                    }
                }
            }
            snap
        };

        // 3. Event-driven loop with 50ms burst debounce, lag resync, 30s heartbeat,
        //    and instant exit on TenantCancel / RuntimeAdmission drain.
        let mut heartbeat = tokio::time::interval(Duration::from_secs(TIMELINE_HEARTBEAT_SECS));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat.tick().await; // consume initial immediate tick

        loop {
            let last_commit_seq = previous.commit_seq;
            let mut required_seq = last_commit_seq;
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }

            let mut force_resync = false;
            let mut should_refresh = false;
            let mut from_fallback = false;

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = tx.try_send(Ok(lifecycle()));
                    break;
                }
                _ = drain_rx.changed() => {
                    let _ = tx.try_send(Ok(lifecycle()));
                    break;
                }
                _ = tx.closed() => break,
                _ = heartbeat.tick() => {
                    let ev_id = format!("{stream_epoch}:{}", last_commit_seq.max(0));
                    let hb = Event::default()
                        .event("heartbeat")
                        .id(ev_id)
                        .data(json!({"timestamp": utc_now_z()}).to_string());
                    if tx.send(Ok(hb)).await.is_err() {
                        break;
                    }
                    continue;
                }
                conn_ev = connect_rx.recv() => {
                    match conn_ev {
                        Ok((ev_owner, _, _)) => {
                            let mut owner_changed = ev_owner == owner_id;
                            while let Ok((o, _, _)) = connect_rx.try_recv() {
                                if o == owner_id {
                                    owner_changed = true;
                                }
                            }
                            if owner_changed {
                                should_refresh = true;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            should_refresh = true;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                sig = wake.next() => {
                    match sig {
                        WakeSignal::Event(ev) => {
                            if timeline_event_relevant(&ev, owner_id) && ev.commit_seq > last_commit_seq {
                                required_seq = ev.commit_seq;
                                should_refresh = true;
                            }
                        }
                        WakeSignal::Lagged { missed } => {
                            tracing::debug!(owner_id, missed, "timeline stream lagged; forcing full snapshot resync");
                            force_resync = true;
                            should_refresh = true;
                        }
                        WakeSignal::FallbackTick => {
                            from_fallback = true;
                            should_refresh = true;
                        }
                        WakeSignal::Closed => break,
                    }
                }
            }

            if !should_refresh {
                continue;
            }
            // Drain before joining. Never discard events after the shared read
            // starts, even if another subscriber finished its projection first.
            let (more, lagged) = wake.try_drain_all();
            for ev in more {
                if timeline_event_relevant(&ev, owner_id) {
                    required_seq = required_seq.max(ev.commit_seq);
                }
            }
            force_resync |= lagged.is_some();
            let woke_at = (!from_fallback && !force_resync).then(Instant::now);
            let delay = if force_resync || from_fallback {
                TIMELINE_ATTACH_MS
            } else {
                TIMELINE_DEBOUNCE_MS
            };
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                _ = drain_rx.changed() => None,
                _ = tx.closed() => break,
                result = fetch(delay) => Some(result),
            };
            let Some(result) = result else {
                let _ = tx.try_send(Ok(lifecycle()));
                break;
            };
            if let Ok((batch, snap)) = result {
                // A stale read must not silently consume a wake. Reconnect to
                // replace the window, just as for a failed catalog read.
                if snap.commit_seq < required_seq {
                    tracing::warn!(
                        owner_id,
                        required_seq,
                        got = snap.commit_seq,
                        "timeline read behind wake"
                    );
                    return;
                }
                if from_fallback && !force_resync && snap.commit_seq <= last_commit_seq {
                    continue;
                }
                let ev_id = format!("{stream_epoch}:{}", snap.commit_seq);

                // A lagged web view needs a complete replacement even if
                // the server still has a matching previous snapshot.
                let batch_changes = query.snapshot && query.batch_changes;
                if batch_changes && force_resync {
                    let ev =
                        state
                            .timeline_reads
                            .snapshot_frame(&batch, &snap, &ev_id, &stream_epoch);
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                    previous = snap;
                    continue;
                }
                let mut metadata_changed = snap.total != previous.total
                    || snap.has_real_sessions != previous.has_real_sessions;
                let compare = || {
                    #[cfg(test)]
                    state.timeline_reads.diffs.fetch_add(1, Ordering::Relaxed);
                    TimelineDelta::between(&previous, &snap)
                };
                let shared = batch.delta.get_or_init(compare);
                let independent;
                let delta = if shared.matches(&previous) {
                    shared
                } else {
                    independent = compare();
                    &independent
                };
                // One atomic cache patch for a multi-row change. Keep single
                // events and clients that consume row events individually.
                if batch_changes && delta.removed.len() + delta.changed.len() > 1 {
                    let event = delta.frame(&previous, &snap, &ev_id);
                    if tx.send(Ok(event)).await.is_err() {
                        return;
                    }
                    if let Some(at) = woke_at {
                        for &i in &delta.changed {
                            state.projectors.record_stream_push(
                                "timeline",
                                &snap.cards[i].1,
                                at.elapsed(),
                            );
                        }
                    }
                    previous = snap;
                    continue;
                }
                for &index in &delta.removed {
                    let (tid, sid, _) = &previous.cards[index];
                    metadata_changed = false;
                    let payload = json!({
                        "thread_id": tid,
                        "session_id": sid,
                        "server_now_ms": now_ms(),
                        "total": snap.total,
                        "has_real_sessions": snap.has_real_sessions,
                    });
                    let ev = Event::default()
                        .event("session_remove")
                        .id(ev_id.clone())
                        .data(payload.to_string());
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                }

                let all;
                let upserts = if force_resync {
                    all = (0..snap.cards.len()).collect::<Vec<_>>();
                    &all
                } else {
                    &delta.changed
                };
                for &index in upserts {
                    let (_, sid, card) = &snap.cards[index];
                    metadata_changed = false;
                    if tx.send(Ok(snap.upsert(&ev_id, card))).await.is_err() {
                        return;
                    }
                    if let Some(at) = woke_at {
                        state
                            .projectors
                            .record_stream_push("timeline", sid, at.elapsed());
                    }
                }
                // A change outside the visible page can affect just the total.
                if metadata_changed {
                    if let Some((_, _, card)) = snap.cards.first() {
                        if tx.send(Ok(snap.upsert(&ev_id, card))).await.is_err() {
                            return;
                        }
                    } else if query.snapshot {
                        let ev = state.timeline_reads.snapshot_frame(
                            &batch,
                            &snap,
                            &ev_id,
                            &stream_epoch,
                        );
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                }
                previous = snap;
            } else {
                // A missed wake must not leave a healthy-looking heartbeat forever.
                tracing::warn!(owner_id, "timeline resync failed, closing stream");
                return;
            }
        }
    });
    tokio_stream_from_mpsc(rx)
}

// ---------------------------------------------------------------------------
// 2. GET /api/timeline/machines/stream
// ---------------------------------------------------------------------------

/// Signature matching `machines_directory_stream.py:_signature` (ignores `last_seen_at`).
fn machines_directory_signature(body: &Value) -> String {
    let mut stripped = Vec::new();
    if let Some(arr) = body.get("machines").and_then(Value::as_array) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                let mut m = serde_json::Map::new();
                for (k, v) in obj {
                    if k != "last_seen_at" {
                        m.insert(k.clone(), v.clone());
                    }
                }
                stripped.push(Value::Object(m));
            }
        }
    }
    Value::Array(stripped).to_string()
}

pub async fn timeline_machines_stream_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let (owner_id, credential) = match authorize_browser_caller(req.headers(), &state).await {
        BrowserAuthResult::Authenticated {
            owner_id,
            credential,
            ..
        } => (owner_id, credential),
        BrowserAuthResult::Http(resp) => return resp,
    };

    let Some(sse_guard) = state.sse_limiter.try_acquire(owner_id) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many concurrent machines SSE streams"})),
        )
            .into_response();
    };

    // Subscribe to BOTH catalog event bus AND ControlRegistry connect/disconnect events
    // BEFORE taking the initial snapshot!
    let catalog_wake = CatalogWakeSource::from_state(&state);
    let connect_rx = state.control_registry.subscribe_connect_events();
    let revoked = credential_revoked(state.clone(), credential);
    let stream = build_machines_sse_stream(state, owner_id, catalog_wake, connect_rx, sse_guard)
        .take_until(revoked);

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(MACHINES_PING_SECS))
                .text("ping"),
        )
        .into_response()
}

fn build_machines_sse_stream(
    state: AppState,
    owner_id: i64,
    mut catalog_wake: CatalogWakeSource,
    mut connect_rx: broadcast::Receiver<(i64, String, bool)>,
    sse_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let _guard = sse_guard;
        let stream_epoch = state.admission.runtime_epoch.clone();
        let cancel = state.lifecycle.cancel.clone();
        let mut drain_rx = state.admission.subscribe_drain();
        let mut cursor: i64 = 0;
        let mut last_commit_seq: i64 = -1;
        let mut sent_sig: Option<String> = None;
        let mut owed = true;
        let mut readiness = state.control_registry.subscribe_readiness();
        let mut retry_tick = tokio::time::interval(Duration::from_secs(1));
        retry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        retry_tick.tick().await;

        loop {
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }

            if owed {
                match fetch_machines_directory_body(&state, owner_id).await {
                    Ok((body, seq)) => {
                        owed = false;
                        last_commit_seq = last_commit_seq.max(seq);
                        let sig = machines_directory_signature(&body);
                        if sent_sig.as_deref() != Some(sig.as_str()) {
                            sent_sig = Some(sig);
                            cursor += 1;
                            let ev = Event::default()
                                .event("machines")
                                .id(format!("{stream_epoch}:{cursor}"))
                                .data(body.to_string());
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        tracing::debug!(owner_id, %err, "machines stream snapshot failed; will retry");
                    }
                }
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = drain_rx.changed() => {
                    if *drain_rx.borrow() {
                        break;
                    }
                }
                _ = tx.closed() => break,
                change = readiness.recv() => {
                    match change {
                        Ok(owner) => owed |= owner==owner_id,
                        Err(broadcast::error::RecvError::Lagged(_)) => owed=true,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                conn_ev = connect_rx.recv() => {
                    match conn_ev {
                        Ok((ev_owner, _device_id, _connected)) => {
                            if ev_owner == owner_id {
                                owed = true;
                            }
                            while let Ok((o, _, _)) = connect_rx.try_recv() {
                                if o == owner_id {
                                    owed = true;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            owed = true;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                sig = catalog_wake.next() => {
                    match sig {
                        WakeSignal::Event(ev) => {
                            let owner_ok = ev.owner_id.is_none() || ev.owner_id == Some(owner_id);
                            let kind_ok = matches!(
                                ev.kind,
                                CatalogEventKind::MachineUpdated | CatalogEventKind::GenericMutation
                            );
                            if owner_ok && kind_ok && ev.commit_seq > last_commit_seq {
                                owed = true;
                            }
                            let (more, lagged) = catalog_wake.try_drain_all();
                            if lagged.is_some()
                                || more.iter().any(|e| {
                                    (e.owner_id.is_none() || e.owner_id == Some(owner_id))
                                        && matches!(
                                            e.kind,
                                            CatalogEventKind::MachineUpdated
                                                | CatalogEventKind::GenericMutation
                                        )
                                })
                            {
                                owed = true;
                            }
                        }
                        WakeSignal::Lagged { missed } => {
                            tracing::debug!(owner_id, missed, "machines stream catalog wake lagged; forcing resync");
                            sent_sig = None;
                            owed = true;
                        }
                        WakeSignal::FallbackTick => {
                            owed = true;
                        }
                        WakeSignal::Closed => break,
                    }
                }
                _ = retry_tick.tick(), if owed => {
                    // Retry failed snapshot read on next loop iteration.
                }
            }
        }
    });
    tokio_stream_from_mpsc(rx)
}

// ---------------------------------------------------------------------------
// 3. GET /api/timeline/sessions/{session_id}/workspace/stream
// ---------------------------------------------------------------------------

/// The workspace stream is an invalidation channel (plus optional previews and
/// deltas), never transcript truth: REST owns the complete durable payloads.
/// Rules that keep a client from rendering a stale tail:
///
/// - Cached transcript state is instant paint only. Opening a session always
///   schedules a durable tail refresh; there is no "fresh enough" age.
/// - `Last-Event-ID` / pubsub sequence is process-local and ring-buffered, a
///   latency optimization only. It resets on a Runtime Host restart, so a
///   persisted client sequence can be ahead of or collide with the new process.
///   `stream_epoch` detects that, and `replay_gap` always means "refresh the
///   durable tail".
/// - Do not derive correctness from "REST returns the latest pubsub seq": REST
///   reads the DB, an event commits and publishes, REST returns the post-publish
///   seq, and the client subscribes past an event its snapshot lacks.
/// - Rejected: sending the initial snapshot over SSE (heavier mobile
///   reconnects, duplicates REST building inside an SSE lifecycle, drifts toward
///   a second transcript transport); a true transcript delta stream (needs a
///   durable ordered delta log first); poll-only detail (stays only as the
///   fallback while the stream is down).
///
/// Incident: a notification-driven iOS open painted a cached tail that ended
/// before a large assistant message and a pause-request question. The client
/// treated the warm cache as fresh and attached with `skip_initial=true`, so the
/// event behind the notification was never seen, and the workspace signature did
/// not move when a pause request appeared.
#[derive(Debug, Deserialize, Clone, Default)]
pub struct WorkspaceStreamQuery {
    /// Request to skip the initial refresh on a matching epoch and revision.
    pub skip_initial: Option<bool>,
    /// Required to skip the initial refresh. A stale or absent revision forces a read.
    pub known_workspace_fingerprint: Option<String>,
    pub stream_epoch: Option<String>,
    #[allow(dead_code)]
    pub preview_kinds: Option<String>,
    pub projection_delta: Option<bool>,
    pub include_state: Option<bool>,
    /// Accepted for clients that still ask (web sends `wake_rows=true`), but
    /// the host does not put rows on the wake: it pushes `projection_delta`
    /// when `projection_delta=true`, otherwise the client reads.
    #[allow(dead_code)]
    pub wake_rows: Option<bool>,
    /// `rows`: deltas carry Longhouse inputs as transcript rows, and a
    /// receipt or turn change pushes one (`input_rows`).
    pub inputs: Option<String>,
}

// Use the same owner-scoped, hydrated lite page as the HTTP reader. Send a
// short overlapping suffix. The browser verifies the anchor against its own
// cache and falls back to HTTP for gaps and older running tools.
async fn workspace_delta(
    state: &AppState,
    owner_id: i64,
    session_id: &str,
    revision: i64,
    seq: i64,
    input_rows: bool,
    inputs_moved: bool,
) -> Option<String> {
    use crate::routes_workspace::{read_session_projection, ProjectionQuery};
    let query = ProjectionQuery {
        limit: Some(21), // anchor plus the web reader’s 20-event overlap
        offset: None,
        branch_mode: Some("head".into()),
        anchor: Some("tail".into()),
        cursor: None,
        detail: Some("lite".into()),
        inputs: input_rows.then(|| "rows".to_string()),
    };
    let page = read_session_projection(state.clone(), owner_id, session_id.to_owned(), query, true)
        .await
        .ok()?;
    // An input outside the tail that changed in this burst would go stale
    // under a delta that carries only the tail: let the client read. Only a
    // receipt, turn or runtime write changes one there; the transcript row
    // that takes an input's place is in the delta, and the client drops the
    // input it echoes wherever it holds it.
    if inputs_moved && page["changing_inputs_off_page"].as_u64().unwrap_or(0) > 0 {
        return None;
    }
    let delta = delta_from_tail(page, session_id, revision, inputs_moved)?;
    // `inputs_moved` tells the client whether this push may pass an input it
    // holds above the anchor that may still move (only a moved one cannot).
    let body = json!({
        "session_id": session_id,
        "pubsub_seq": seq,
        "server_now_ms": now_ms(),
        "inputs_moved": inputs_moved,
        "delta": delta,
    })
    .to_string();
    (body.len() <= 64 * 1024).then_some(body)
}

/// A cheap fingerprint of a session's recent receipts (`GET /inputs`), which
/// every input row is drawn from.
async fn receipts_signature(state: &AppState, session_id: &str, owner_id: i64) -> Option<String> {
    let (rows, _) =
        crate::routes_session_chat::list_recent_input_summaries_at(state, session_id, owner_id)
            .await
            .ok()?;
    Some(crate::routes_session_chat::receipts_signature(&rows))
}

fn delta_from_tail(
    mut page: Value,
    session_id: &str,
    revision: i64,
    inputs_moved: bool,
) -> Option<Value> {
    if page["head_session_id"].as_str()? != session_id
        || page["transcript_revision"].as_i64()? != revision
        || page["generation_id"].as_str()?.is_empty()
    {
        return None;
    }
    let items = page["items"].as_array_mut()?;
    let at = items.iter().position(|item| {
        item.pointer("/event/cursor")
            .and_then(Value::as_str)
            .is_some_and(|c| !c.is_empty())
    })?;
    // An input row before the anchor is not in the delta; the client keeps
    // what it holds there, so one that moved in this burst needs a read.
    if inputs_moved
        && items[..at].iter().any(|item| {
            item["kind"] == "input"
                && longhouse_catalog_core::transcript::input_may_move(&item["input"])
        })
    {
        return None;
    }
    let anchor = items[at]["event"]["cursor"].take();
    items.drain(..=at);
    if items.is_empty() {
        return None;
    }
    // The tail's pagination metadata points backwards. This suffix ends at
    // the newest row and has no further page in the forward direction.
    page["anchor_cursor"] = anchor;
    page["has_more"] = json!(false);
    page["next_cursor"] = Value::Null;
    page["page_offset"] = json!(0);
    Some(page)
}

fn workspace_event_matches(ev: &CatalogChangeEvent, owner_id: i64, session_id: &str) -> bool {
    if ev.owner_id.is_some_and(|id| id != owner_id) {
        return false;
    }
    match ev.session_id.as_deref() {
        Some(ev_sid) => ev_sid == session_id,
        None => matches!(
            ev.kind,
            CatalogEventKind::GenericMutation
                | CatalogEventKind::RuntimeStateUpdated
                | CatalogEventKind::SessionUpdated
                | CatalogEventKind::MachineUpdated
        ),
    }
}

/// A receipt or turn write, or a runtime apply (it settles turns and writes
/// wakes), can add or move an input row without a new transcript revision.
fn moves_input_rows(kind: CatalogEventKind) -> bool {
    matches!(
        kind,
        CatalogEventKind::ConsoleTurnUpdated | CatalogEventKind::RuntimeStateUpdated
    )
}

fn change_kind_for_catalog_event(kind: CatalogEventKind) -> &'static str {
    match kind {
        CatalogEventKind::TranscriptAppended => "ingest",
        CatalogEventKind::RuntimeStateUpdated => "runtime",
        CatalogEventKind::ConsoleTurnUpdated => "console_turn",
        CatalogEventKind::InteractionUpdated => "interaction",
        CatalogEventKind::SessionUpdated
        | CatalogEventKind::MachineUpdated
        | CatalogEventKind::GenericMutation => "session",
    }
}

pub async fn timeline_session_workspace_stream_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<WorkspaceStreamQuery>,
    req: Request,
) -> Response {
    let (owner_id, credential) = match authorize_browser_caller(req.headers(), &state).await {
        BrowserAuthResult::Authenticated {
            owner_id,
            credential,
            ..
        } => (owner_id, credential),
        BrowserAuthResult::Http(resp) => return resp,
    };

    let Ok(parsed_uuid) = Uuid::parse_str(session_id.trim()) else {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid session_id UUID: {session_id}"),
        );
    };
    let canonical_sid = parsed_uuid.to_string();

    // Subscribe BEFORE taking the authoritative ownership + initial snapshot read so
    // no commit between check and stream attach can ever be missed.
    let wake = CatalogWakeSource::from_state(&state);
    let connect_rx = state.control_registry.subscribe_connect_events();
    let preview_rx = state.preview_hub.subscribe();

    let initial_snap = match lookup_owned_session(&state, &canonical_sid, owner_id).await {
        Ok(Some(snap)) => snap,
        Ok(None) => {
            return json_err(
                StatusCode::NOT_FOUND,
                format!("Session {canonical_sid} not found"),
            );
        }
        Err((code, body)) => return (code, Json(body)).into_response(),
    };

    let Some(sse_guard) = state.sse_limiter.try_acquire(owner_id) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many concurrent workspace SSE streams"})),
        )
            .into_response();
    };

    let last_event_id = req
        .headers()
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|&n| n >= 0);

    let revoked = credential_revoked(state.clone(), credential);
    let stream = build_workspace_sse_stream(
        state,
        owner_id,
        initial_snap,
        query,
        last_event_id,
        wake,
        connect_rx,
        preview_rx,
        sse_guard,
    )
    .take_until(revoked);

    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(WORKSPACE_HEARTBEAT_SECS))
                .text("ping"),
        )
        .into_response()
}

fn build_workspace_sse_stream(
    state: AppState,
    owner_id: i64,
    initial_snap: OwnedSessionSnapshot,
    query: WorkspaceStreamQuery,
    last_event_id: Option<i64>,
    mut wake: CatalogWakeSource,
    mut connect_rx: broadcast::Receiver<(i64, String, bool)>,
    mut preview_rx: broadcast::Receiver<crate::live_preview::PreviewEvent>,
    sse_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let _guard = sse_guard;
        let session_id = initial_snap.effective_session_id.clone();
        let stream_epoch = state.admission.runtime_epoch.clone();
        let cancel = state.lifecycle.cancel.clone();
        let mut drain_rx = state.admission.subscribe_drain();
        let include_state = query.include_state.unwrap_or(false);
        let preview_filter =
            crate::live_preview::PreviewKindFilter::parse(query.preview_kinds.as_deref());
        let initial_preview = crate::live_preview::transcript_preview_from_facts(
            initial_snap
                .raw_snapshot
                .get("legacy_facts")
                .unwrap_or(&Value::Null),
            None,
            chrono::Utc::now(),
        );
        let mut last_preview_sig = initial_preview
            .as_ref()
            .and_then(crate::live_preview::preview_signature);
        let mut last_commit_seq = initial_snap.commit_seq;
        // The commit of the newest envelope trace this stream sent
        // (`transcript_latency`).
        // The receipts behind the input rows this stream last read: a receipt
        // or runtime write that changed none of them needs no read or push.
        let mut last_receipts_sig: Option<String> = None;
        let mut transcript_revision = initial_snap.transcript_revision;
        let (mut last_state_sig, initial_delta) =
            project_owned_session_state_delta_with_sig(&initial_snap);
        let matches_read = query
            .known_workspace_fingerprint
            .as_deref()
            .is_some_and(|known| {
                initial_delta["workspace_revision"]["fingerprint"].as_str() == Some(known)
            });
        drop(initial_delta);
        let mut pubsub_seq: i64 = last_event_id.unwrap_or(0);

        // 1. Emit `connected` + `host_lifecycle`. A stream serving input rows
        // says which receipts it starts from (`inputs_sig`, as reads stamp
        // it): a change between the client's read and this attach reaches no
        // event, so a client holding another fingerprint reads again.
        let mut connected = json!({
            "session_id": session_id,
            "stream_epoch": stream_epoch,
            "server_now_ms": now_ms(),
            "runtime_epoch": state.admission.runtime_epoch,
            "admission": state.admission.admission_str(),
            "transcript_revision": transcript_revision,
        });
        if query.inputs.as_deref() == Some("rows") {
            if let Some(sig) = receipts_signature(&state, &session_id, owner_id).await {
                connected["inputs_sig"] = json!(sig);
            }
        }
        let connected = Event::default().event("connected").data(connected.to_string());
        if tx.send(Ok(connected)).await.is_err() {
            return;
        }
        let lc = Event::default()
            .event("host_lifecycle")
            .data(state.admission.host_lifecycle_frame().to_string());
        if tx.send(Ok(lc)).await.is_err() {
            return;
        }

        // 2. Check stream_epoch mismatch -> replay_gap.
        let epoch_mismatch = query
            .stream_epoch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|e| e != stream_epoch);
        let skip_initial = query.skip_initial.unwrap_or(false) && !epoch_mismatch && matches_read;
        if epoch_mismatch {
            let gap = Event::default()
                .event("replay_gap")
                .id(last_commit_seq.to_string())
                .data(
                    json!({
                        "session_id": session_id,
                        "requested_seq": last_event_id,
                        "earliest_seq": Value::Null,
                        "latest_seq": last_commit_seq,
                        "reason": "stream_epoch_mismatch",
                        "stream_epoch": stream_epoch,
                    })
                    .to_string(),
                );
            if tx.send(Ok(gap)).await.is_err() {
                return;
            }
        }

        // 3. Emit initial `workspace_changed` unless validly skipped.
        if !skip_initial {
            let initial_ev = Event::default().event("workspace_changed").data(
                json!({
                    "session_id": session_id,
                    "stream_epoch": stream_epoch,
                    "latest_event_id": 0,
                    "server_now_ms": now_ms(),
                    "pubsub_seq": 0,
                    "transcript_revision": transcript_revision,
                })
                .to_string(),
            );
            if tx.send(Ok(initial_ev)).await.is_err() {
                return;
            }
        }

        // 4. Event-driven loop with lag resync & cooperative cancellation.
        let mut heartbeat = tokio::time::interval(Duration::from_secs(WORKSPACE_HEARTBEAT_SECS));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat.tick().await;

        loop {
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }

            let mut matched_kind: Option<&'static str> = None;
            // Any matched event in the burst that can move an input row.
            let mut inputs_moved = false;
            let mut explicit_session_match = false;
            let mut lagged_missed: Option<u64> = None;
            let mut from_fallback = false;
            let mut woke_seq: i64 = last_commit_seq;
            // This frame announces the commits after this one, up to woke_seq.
            let announced_after = last_commit_seq;

            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = tx.send(Ok(
                        Event::default()
                            .event("host_lifecycle")
                            .data(state.admission.host_lifecycle_frame().to_string()),
                    )).await;
                    break;
                }
                _ = drain_rx.changed() => {
                    if *drain_rx.borrow() {
                        let _ = tx.send(Ok(
                            Event::default()
                                .event("host_lifecycle")
                                .data(state.admission.host_lifecycle_frame().to_string()),
                        )).await;
                        break;
                    }
                }
                _ = tx.closed() => break,
                _ = heartbeat.tick() => {
                    let hb = Event::default()
                        .event("heartbeat")
                        .data(json!({"timestamp": utc_now_z()}).to_string());
                    if tx.send(Ok(hb)).await.is_err() {
                        break;
                    }
                    continue;
                }
                conn_ev = connect_rx.recv() => {
                    match conn_ev {
                        Ok((ev_owner, _, _)) => {
                            let mut owner_changed = ev_owner == owner_id;
                            while let Ok((o, _, _)) = connect_rx.try_recv() {
                                if o == owner_id {
                                    owner_changed = true;
                                }
                            }
                            if owner_changed {
                                matched_kind = Some("session");
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            matched_kind = Some("session");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                preview_ev = preview_rx.recv() => {
                    match preview_ev {
                        Ok(ev) if ev.owner_id == owner_id && ev.session_id == session_id => {
                            if preview_filter.allows_payload(&ev.transcript_preview) {
                                let sig = crate::live_preview::preview_signature(
                                    &ev.transcript_preview,
                                );
                                if sig.is_some() && sig == last_preview_sig {
                                    continue;
                                }
                                pubsub_seq += 1;
                                last_preview_sig = sig;
                                let frame = Event::default()
                                    .event("workspace_changed")
                                    .id(pubsub_seq.to_string())
                                    .data(
                                        json!({
                                            "session_id": session_id,
                                            "stream_epoch": stream_epoch,
                                            "change_kind": "transcript_preview",
                                            "latest_event_id": 0,
                                            "server_now_ms": now_ms(),
                                            "catalog_commit_seq": Value::Null,
                                            "server_fanout_at_ms": ev.published_at_ms,
                                            "pubsub_seq": pubsub_seq,
                                            "transcript_preview": ev.transcript_preview,
                                        })
                                        .to_string(),
                                    );
                                if tx.send(Ok(frame)).await.is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(missed)) => {
                            tracing::debug!(session_id, missed, "workspace preview stream lagged; forcing catalog resync");
                            matched_kind = Some("session");
                        }
                        Err(broadcast::error::RecvError::Closed) => {}
                    }
                }
                sig = wake.next() => {
                    match sig {
                        WakeSignal::Event(ev) => {
                            if workspace_event_matches(&ev, owner_id, &session_id)
                                && ev.commit_seq > last_commit_seq
                            {
                                woke_seq = woke_seq.max(ev.commit_seq);
                                matched_kind = Some(change_kind_for_catalog_event(ev.kind));
                                inputs_moved |= moves_input_rows(ev.kind);
                                if ev.session_id.as_deref() == Some(session_id.as_str()) {
                                    explicit_session_match = true;
                                }
                            }
                            let (more, lagged) = wake.try_drain_all();
                            if let Some(m) = lagged {
                                lagged_missed = Some(m);
                            }
                            for e in more {
                                if workspace_event_matches(&e, owner_id, &session_id)
                                    && e.commit_seq > last_commit_seq
                                {
                                    woke_seq = woke_seq.max(e.commit_seq);
                                    inputs_moved |= moves_input_rows(e.kind);
                                    if e.session_id.as_deref() == Some(session_id.as_str()) {
                                        explicit_session_match = true;
                                    }
                                    // Prefer "ingest" over other kinds if a burst included transcript writes.
                                    let k = change_kind_for_catalog_event(e.kind);
                                    if matched_kind != Some("ingest") {
                                        matched_kind = Some(k);
                                    }
                                }
                            }
                        }
                        WakeSignal::Lagged { missed } => {
                            lagged_missed = Some(missed);
                        }
                        WakeSignal::FallbackTick => {
                            from_fallback = true;
                        }
                        WakeSignal::Closed => break,
                    }
                }
            }

            if matched_kind.is_none() && lagged_missed.is_none() && !from_fallback {
                continue;
            }
            let woke_at = (!from_fallback && lagged_missed.is_none()).then(Instant::now);

            match lookup_owned_session(&state, &session_id, owner_id).await {
                Ok(Some(snap)) => {
                    let is_lag_resync = lagged_missed.is_some();
                    if from_fallback
                        && matched_kind.is_none()
                        && !is_lag_resync
                        && snap.commit_seq <= last_commit_seq
                    {
                        continue;
                    }
                    let (next_state_sig, state_delta) =
                        project_owned_session_state_delta_with_sig(&snap);
                    let next_preview = crate::live_preview::transcript_preview_from_facts(
                        snap.raw_snapshot
                            .get("legacy_facts")
                            .unwrap_or(&Value::Null),
                        None,
                        chrono::Utc::now(),
                    );
                    let next_preview_sig = next_preview
                        .as_ref()
                        .and_then(crate::live_preview::preview_signature);
                    let preview_changed = next_preview_sig != last_preview_sig;
                    last_commit_seq = snap.commit_seq;
                    if !explicit_session_match
                        && !is_lag_resync
                        && next_state_sig == last_state_sig
                        && !preview_changed
                    {
                        continue;
                    }
                    last_state_sig = next_state_sig;
                    last_preview_sig = next_preview_sig;
                    let advanced = snap.transcript_revision > transcript_revision;
                    transcript_revision = snap.transcript_revision;
                    pubsub_seq += 1;

                    if is_lag_resync {
                        let gap = Event::default()
                            .event("replay_gap")
                            .id(pubsub_seq.to_string())
                            .data(
                                json!({
                                    "session_id": session_id,
                                    "requested_seq": pubsub_seq - 1,
                                    "earliest_seq": Value::Null,
                                    "latest_seq": last_commit_seq,
                                    "reason": "lagged",
                                    "missed": lagged_missed.unwrap_or(0),
                                    "stream_epoch": stream_epoch,
                                })
                                .to_string(),
                            );
                        if tx.send(Ok(gap)).await.is_err() {
                            return;
                        }
                    }

                    // Advertise a follow-up only once it is ready. Keep the
                    // normal revision wake on slow, missing or oversized reads.
                    // With input rows, a change that moves an input row
                    // without a new transcript revision pushes the tail too.
                    let input_rows = query.inputs.as_deref() == Some("rows");
                    let ingest_push = advanced && matched_kind == Some("ingest");
                    // One budget for the receipts check and the delta read,
                    // so neither holds the frame past it.
                    let push_deadline = tokio::time::Instant::now() + WORKSPACE_DELTA_BUDGET;
                    let mut inputs_unchanged = false;
                    let mut receipts_sig = None;
                    if query.projection_delta == Some(true)
                        && !is_lag_resync
                        && input_rows
                        && inputs_moved
                        && !ingest_push
                    {
                        receipts_sig = tokio::time::timeout_at(
                            push_deadline,
                            receipts_signature(&state, &session_id, owner_id),
                        )
                        .await
                        .ok()
                        .flatten();
                        inputs_unchanged =
                            receipts_sig.is_some() && receipts_sig == last_receipts_sig;
                    }
                    let push_delta = query.projection_delta == Some(true)
                        && !is_lag_resync
                        && (ingest_push || (input_rows && inputs_moved && !inputs_unchanged));
                    let pushed = match transcript_revision {
                        Some(rev) if push_delta => tokio::time::timeout_at(
                            push_deadline,
                            workspace_delta(
                                &state,
                                owner_id,
                                &session_id,
                                rev,
                                pubsub_seq,
                                input_rows,
                                inputs_moved,
                            ),
                        )
                        .await
                        .unwrap_or(None),
                        _ => None,
                    };
                    // The client holds these receipts only once a delta
                    // carried them; until then it reads, and "unchanged"
                    // would leave a failed read stale.
                    if pushed.is_some() && receipts_sig.is_some() {
                        last_receipts_sig = receipts_sig;
                    }
                    let fanout_ms = now_ms();
                    let change_kind = if preview_changed && matched_kind.is_none() {
                        "transcript_preview"
                    } else {
                        matched_kind.unwrap_or("session")
                    };
                    let transcript_preview = if preview_changed {
                        next_preview.unwrap_or(Value::Null)
                    } else {
                        Value::Null
                    };
                    let mut payload = json!({
                        "session_id": session_id,
                        "stream_epoch": stream_epoch,
                        "change_kind": change_kind,
                        "latest_event_id": 0,
                        "server_now_ms": fanout_ms,
                        "catalog_commit_seq": last_commit_seq,
                        "server_fanout_at_ms": fanout_ms,
                        "pubsub_seq": pubsub_seq,
                        "transcript_preview": transcript_preview,
                    });
                    if include_state {
                        payload["state_delta"] = json!("follows");
                    }
                    if let Some(rev) = transcript_revision {
                        payload["transcript_revision"] = json!(rev);
                    }
                    if pushed.is_some() {
                        payload["projection_delta"] = json!("follows");
                    } else if inputs_unchanged {
                        // Nothing to read: no input row moved.
                        payload["input_rows"] = json!("unchanged");
                    }
                    // The burst held a receipt, turn or runtime change, which
                    // can move an input row whatever kind the frame names (a
                    // turn ending beside an ingest is named "ingest"). A
                    // client holding inputs above the pushed tail reads them.
                    if inputs_moved {
                        payload["inputs_moved"] = json!(true);
                    }
                    if change_kind == "ingest" {
                        payload["trace"] = state.utility.transcript_latency.frame_trace(
                            &session_id,
                            announced_after,
                            woke_seq,
                        );
                    }
                    let ev = Event::default()
                        .event("workspace_changed")
                        .id(pubsub_seq.to_string())
                        .data(payload.to_string());
                    if tx.send(Ok(ev)).await.is_err() {
                        return;
                    }
                    if let Some(at) = woke_at {
                        state
                            .projectors
                            .record_stream_push("workspace", &session_id, at.elapsed());
                    }

                    if let Some(body) = pushed {
                        let frame = Event::default().event("projection_delta").data(body);
                        if tx.send(Ok(frame)).await.is_err() {
                            return;
                        }
                    }
                    if include_state {
                        let delta_ev = Event::default().event("state_delta").data(
                            json!({
                                "session_id": session_id,
                                "pubsub_seq": pubsub_seq,
                                "server_now_ms": now_ms(),
                                "state": state_delta,
                            })
                            .to_string(),
                        );
                        if tx.send(Ok(delta_ev)).await.is_err() {
                            return;
                        }
                    }
                }
                Ok(None) => {
                    let err_ev = Event::default()
                        .event("error")
                        .data(json!({"error": "session_not_found"}).to_string());
                    let _ = tx.send(Ok(err_ev)).await;
                    return;
                }
                Err(_) => {
                    // Transient catalog unavailability: stay connected and retry on next wake.
                }
            }
        }
    });
    tokio_stream_from_mpsc(rx)
}

// ---------------------------------------------------------------------------
// 4. GET /api/telemetry/canary-stream
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct CanaryStreamQuery {
    pub session_id: String,
}

/// Extract an optional `(canary_seq, canary_emitted_at_ms)` marker from catalog session state.
fn extract_canary_marker_from_snapshot(snap: &OwnedSessionSnapshot) -> Option<(i64, i64)> {
    // Check canonical `heads` or `legacy_facts.runtime_state` / `runtime_meta` for producer markers.
    let candidates = [
        snap.raw_snapshot.pointer("/legacy_facts/runtime_meta"),
        snap.raw_snapshot.pointer("/legacy_facts/runtime_state"),
        snap.raw_snapshot
            .pointer("/legacy_facts/runtime_state/payload"),
    ];
    for candidate in candidates.into_iter().flatten() {
        if let Some(pair) = extract_canary_pair(candidate) {
            return Some(pair);
        }
    }
    if let Some(heads) = snap.raw_snapshot.get("heads").and_then(Value::as_array) {
        for head in heads.iter().rev() {
            if let Some(pair) = extract_canary_pair(head) {
                return Some(pair);
            }
            if let Some(payload) = head.get("payload") {
                if let Some(pair) = extract_canary_pair(payload) {
                    return Some(pair);
                }
            }
        }
    }
    None
}

fn extract_canary_pair(val: &Value) -> Option<(i64, i64)> {
    let seq = val.get("canary_seq").and_then(Value::as_i64)?;
    let emitted = val.get("canary_emitted_at_ms").and_then(Value::as_i64)?;
    Some((seq, emitted))
}

fn validate_canary_observation(
    canary_seq: i64,
    canary_emitted_at_ms: i64,
    server_fanout_at_ms: i64,
    server_now_ms: i64,
    pubsub_seq: i64,
) -> Result<Value, &'static str> {
    if canary_seq < 0
        || canary_emitted_at_ms <= 0
        || server_fanout_at_ms <= 0
        || server_now_ms <= 0
        || pubsub_seq <= 0
    {
        return Err("invalid_canary_marker");
    }
    // Strictly ONLY these 5 keys — never leak transcript or workspace content.
    Ok(json!({
        "canary_seq": canary_seq,
        "canary_emitted_at_ms": canary_emitted_at_ms,
        "server_fanout_at_ms": server_fanout_at_ms,
        "server_now_ms": server_now_ms,
        "pubsub_seq": pubsub_seq,
    }))
}

pub async fn telemetry_canary_stream_handler(
    State(state): State<AppState>,
    Query(query): Query<CanaryStreamQuery>,
    req: Request,
) -> Response {
    // Factor 1: X-Canary-Token (constant-time comparison against per-tenant config).
    let header_token = req
        .headers()
        .get("x-canary-token")
        .and_then(|v| v.to_str().ok());
    if !state.client_ws_hub.canary_token_matches(header_token) {
        return json_err(StatusCode::UNAUTHORIZED, "canary token required");
    }

    // Factor 2: Agent caller authentication (`X-Agents-Token` or `auth_disabled`).
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };

    let Ok(parsed_uuid) = Uuid::parse_str(query.session_id.trim()) else {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid session_id UUID: {}", query.session_id),
        );
    };
    let canonical_sid = parsed_uuid.to_string();
    let owner_id = principal.owner_id;

    // Subscribe BEFORE owner-scoped canonical session lookup.
    let catalog_wake = CatalogWakeSource::from_state(&state);
    let canary_rx = state.client_ws_hub.subscribe_canary_markers();

    let initial_snap = match lookup_owned_session(&state, &canonical_sid, owner_id).await {
        Ok(Some(snap)) => snap,
        Ok(None) => return json_err(StatusCode::NOT_FOUND, "Canary session not found"),
        Err((code, body)) => return (code, Json(body)).into_response(),
    };

    if !initial_snap
        .provider
        .as_deref()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("canary"))
    {
        return json_err(StatusCode::NOT_FOUND, "Canary session not found");
    }

    let Some(sse_guard) = state.sse_limiter.try_acquire(owner_id) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many concurrent canary SSE streams"})),
        )
            .into_response();
    };

    let stream = build_canary_sse_stream(
        state,
        owner_id,
        initial_snap,
        catalog_wake,
        canary_rx,
        sse_guard,
    );
    Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(CANARY_HEARTBEAT_SECS))
                .text("ping"),
        )
        .into_response()
}

fn build_canary_sse_stream(
    state: AppState,
    owner_id: i64,
    initial_snap: OwnedSessionSnapshot,
    mut catalog_wake: CatalogWakeSource,
    mut canary_rx: broadcast::Receiver<CanaryMarker>,
    sse_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        let _guard = sse_guard;
        let session_id = initial_snap.effective_session_id.clone();
        let cancel = state.lifecycle.cancel.clone();
        let mut drain_rx = state.admission.subscribe_drain();
        let mut last_commit_seq = initial_snap.commit_seq;
        let mut last_canary_seq: Option<i64> =
            extract_canary_marker_from_snapshot(&initial_snap).map(|(seq, _)| seq);
        let mut pubsub_seq: i64 = 0;

        let connected = Event::default()
            .event("connected")
            .data(json!({"server_now_ms": now_ms()}).to_string());
        if tx.send(Ok(connected)).await.is_err() {
            return;
        }

        let mut heartbeat = tokio::time::interval(Duration::from_secs(CANARY_HEARTBEAT_SECS));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        heartbeat.tick().await;

        loop {
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }

            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = drain_rx.changed() => {
                    if *drain_rx.borrow() {
                        break;
                    }
                }
                _ = tx.closed() => break,
                _ = heartbeat.tick() => {
                    let hb = Event::default()
                        .event("heartbeat")
                        .data(json!({"timestamp": utc_now_z()}).to_string());
                    if tx.send(Ok(hb)).await.is_err() {
                        break;
                    }
                }
                marker_res = canary_rx.recv() => {
                    match marker_res {
                        Ok(marker) if marker.session_id == session_id => {
                            let seq_id = marker.pubsub_seq.max(pubsub_seq + 1);
                            pubsub_seq = seq_id;
                            let server_now = now_ms();
                            match validate_canary_observation(
                                marker.canary_seq,
                                marker.canary_emitted_at_ms,
                                marker.server_fanout_at_ms,
                                server_now,
                                seq_id,
                            ) {
                                Ok(body) => {
                                    last_canary_seq = Some(marker.canary_seq);
                                    let ev = Event::default()
                                        .event("canary_observation")
                                        .id(seq_id.to_string())
                                        .data(body.to_string());
                                    if tx.send(Ok(ev)).await.is_err() {
                                        return;
                                    }
                                }
                                Err(code) => {
                                    let ev = Event::default()
                                        .event("error")
                                        .data(json!({"error": code}).to_string());
                                    let _ = tx.send(Ok(ev)).await;
                                    return;
                                }
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // Fall through to catalog check on next wake or immediate resync.
                            if let Ok(Some(snap)) = lookup_owned_session(&state, &session_id, owner_id).await {
                                last_commit_seq = last_commit_seq.max(snap.commit_seq);
                                if let Some((c_seq, emitted_ms)) = extract_canary_marker_from_snapshot(&snap) {
                                    if last_canary_seq != Some(c_seq) {
                                        pubsub_seq += 1;
                                        let now = now_ms();
                                        if let Ok(body) = validate_canary_observation(c_seq, emitted_ms, now, now, pubsub_seq) {
                                            last_canary_seq = Some(c_seq);
                                            let ev = Event::default()
                                                .event("canary_observation")
                                                .id(pubsub_seq.to_string())
                                                .data(body.to_string());
                                            if tx.send(Ok(ev)).await.is_err() {
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                sig = catalog_wake.next() => {
                    let (check_catalog, force_resync) = match sig {
                        WakeSignal::Event(ev) => (
                            workspace_event_matches(&ev, owner_id, &session_id)
                                && ev.commit_seq > last_commit_seq,
                            false,
                        ),
                        WakeSignal::Lagged { .. } => (true, true),
                        WakeSignal::FallbackTick => (true, false),
                        WakeSignal::Closed => break,
                    };
                    if !check_catalog {
                        continue;
                    }
                    match lookup_owned_session(&state, &session_id, owner_id).await {
                        Ok(Some(snap)) => {
                            if !force_resync && snap.commit_seq <= last_commit_seq {
                                continue;
                            }
                            last_commit_seq = last_commit_seq.max(snap.commit_seq);
                            if let Some((c_seq, emitted_ms)) = extract_canary_marker_from_snapshot(&snap) {
                                if force_resync || last_canary_seq != Some(c_seq) {
                                    pubsub_seq += 1;
                                    let now = now_ms();
                                    match validate_canary_observation(
                                        c_seq,
                                        emitted_ms,
                                        now,
                                        now,
                                        pubsub_seq,
                                    ) {
                                        Ok(body) => {
                                            last_canary_seq = Some(c_seq);
                                            let ev = Event::default()
                                                .event("canary_observation")
                                                .id(pubsub_seq.to_string())
                                                .data(body.to_string());
                                            if tx.send(Ok(ev)).await.is_err() {
                                                return;
                                            }
                                        }
                                        Err(code) => {
                                            let ev = Event::default()
                                                .event("error")
                                                .data(json!({"error": code}).to_string());
                                            let _ = tx.send(Ok(ev)).await;
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            let ev = Event::default()
                                .event("error")
                                .data(json!({"error": "session_not_found"}).to_string());
                            let _ = tx.send(Ok(ev)).await;
                            return;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    });
    tokio_stream_from_mpsc(rx)
}

// ---------------------------------------------------------------------------
// 5. WS /api/ws (Browser & client topic WebSocket backed by ClientWsHub)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
pub struct ClientWsQuery {
    pub initial_topics: Option<String>,
    #[allow(dead_code)]
    pub worker: Option<String>,
}

fn make_envelope(message_type: &str, topic: &str, data: Value, req_id: Option<&str>) -> Value {
    json!({
        "v": 1,
        "type": message_type.to_ascii_lowercase(),
        "topic": topic,
        "req_id": req_id,
        "ts": now_ms(),
        "data": data,
    })
}

async fn close_ws(socket: &mut WebSocket, code: u16, reason: &str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_string().into(),
        })))
        .await;
}

pub async fn client_ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Query(query): Query<ClientWsQuery>,
    req: Request,
) -> Response {
    // 1. Pre-upgrade Origin guard (fail closed with 403 Forbidden).
    if let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) {
        let host = req.headers().get("host").and_then(|v| v.to_str().ok());
        if !state.client_ws_hub.is_origin_allowed(origin, host) {
            tracing::info!(origin, "WS /api/ws rejected cross-origin handshake");
            return json_err(StatusCode::FORBIDDEN, "Forbidden origin");
        }
    }

    // 2. Pre-upgrade browser/device authentication (fail closed with 401/503).
    let (owner_id, is_admin, user_snapshot, credential) =
        match authorize_browser_caller(req.headers(), &state).await {
            BrowserAuthResult::Authenticated {
                owner_id,
                is_admin,
                user,
                credential,
            } => (owner_id, is_admin, user, credential),
            BrowserAuthResult::Http(resp) => return resp,
        };

    // 3. Respect runtime admission drain (close 1012 so client reconnects cleanly).
    if !state.admission.is_open() || state.lifecycle.cancel.is_cancelled() {
        return ws.on_upgrade(|mut socket| async move {
            close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle").await;
        });
    }

    // 4. Fast pre-upgrade capacity check (actual registration happens inside `on_upgrade`
    //    so a failed HTTP upgrade handshake can never leak a ClientWsHub slot).
    if state.client_ws_hub.client_count() >= state.client_ws_hub.max_connections() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many active WebSocket connections"})),
        )
            .into_response();
    }

    let initial_topics: Vec<String> = query
        .initial_topics
        .as_deref()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let guard = state.lifecycle.acquire_in_flight();
    ws.on_upgrade(move |mut socket| async move {
        let _guard = guard;
        let client_id = Uuid::new_v4().to_string();
        let outbound_rx =
            match state
                .client_ws_hub
                .try_register(client_id.clone(), owner_id, is_admin)
            {
                Ok(rx) => rx,
                Err(WsHubError::CapacityExceeded) => {
                    close_ws(&mut socket, 1013, "Too many active WebSocket connections").await;
                    return;
                }
            };
        handle_client_ws_socket(
            socket,
            state,
            client_id,
            owner_id,
            user_snapshot,
            credential,
            initial_topics,
            outbound_rx,
        )
        .await;
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_client_ws_socket(
    mut socket: WebSocket,
    state: AppState,
    client_id: String,
    owner_id: i64,
    user_snapshot: Option<Value>,
    credential: Option<String>,
    initial_topics: Vec<String>,
    mut outbound_rx: mpsc::Receiver<WsOutbound>,
) {
    // Subscribe to CatalogEventBus and ControlRegistry BEFORE any initial snapshot or topic state!
    let mut catalog_wake = CatalogWakeSource::from_state(&state);
    let mut connect_rx = state.control_registry.subscribe_connect_events();
    let mut drain_rx = state.admission.subscribe_drain();
    let cancel = state.lifecycle.cancel.clone();
    let revoked = credential_revoked(state.clone(), credential);
    tokio::pin!(revoked);

    // Auto-subscribe to personal user topic & global system topic (matching TopicConnectionManager).
    state
        .client_ws_hub
        .subscribe(&client_id, &format!("user:{owner_id}"));
    state.client_ws_hub.subscribe(&client_id, "system");

    // Send `auth_ready` handshake frame (exact parity with websocket.py).
    let auth_ready = json!({
        "type": "auth_ready",
        "runtime_epoch": state.admission.runtime_epoch,
        "admission": state.admission.admission_str(),
        "host_lifecycle": state.admission.host_lifecycle_frame(),
    });
    if socket
        .send(Message::Text(auth_ready.to_string().into()))
        .await
        .is_err()
    {
        state.client_ws_hub.unregister(&client_id);
        return;
    }

    // Handle initial_topics if provided in the query string.
    if !initial_topics.is_empty() {
        let msg_id = format!("auto-subscribe-{}", Uuid::new_v4());
        handle_ws_subscribe(
            &state,
            &client_id,
            owner_id,
            user_snapshot.as_ref(),
            &initial_topics,
            &msg_id,
        )
        .await;
    }

    let mut heartbeat = tokio::time::interval(Duration::from_secs(WS_HEARTBEAT_SECS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;

    let mut last_commit_seq: i64 = -1;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let lc = make_envelope(
                    "host_lifecycle",
                    "system",
                    state.admission.host_lifecycle_frame(),
                    None,
                );
                let _ = socket.send(Message::Text(lc.to_string().into())).await;
                close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle").await;
                break;
            }
            _ = drain_rx.changed() => {
                if *drain_rx.borrow() {
                    let lc = make_envelope(
                        "host_lifecycle",
                        "system",
                        state.admission.host_lifecycle_frame(),
                        None,
                    );
                    let _ = socket.send(Message::Text(lc.to_string().into())).await;
                    close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle").await;
                    break;
                }
            }
            _ = &mut revoked => {
                close_ws(&mut socket, CLOSE_UNAUTHORIZED, "Unauthorized").await;
                break;
            }
            outbound = outbound_rx.recv() => {
                match outbound {
                    Some(WsOutbound::Text(txt)) => {
                        let send_res = tokio::time::timeout(
                            Duration::from_secs(WS_SEND_TIMEOUT_SECS),
                            socket.send(Message::Text(txt.into())),
                        )
                        .await;
                        if !matches!(send_res, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Some(WsOutbound::Close { code, reason }) => {
                        close_ws(&mut socket, code, &reason).await;
                        break;
                    }
                    None => {
                        // Hub evicted this client (slow consumer or close_all).
                        close_ws(&mut socket, CLOSE_TRY_AGAIN_LATER, "Backpressure disconnect").await;
                        break;
                    }
                }
            }
            inbound = socket.recv() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        let close_code = dispatch_ws_client_message(
                            &state,
                            &client_id,
                            owner_id,
                            user_snapshot.as_ref(),
                            &txt,
                        )
                        .await;
                        if let Some((code, reason)) = close_code {
                            // Flush any queued error envelope before closing.
                            while let Ok(WsOutbound::Text(pending)) = outbound_rx.try_recv() {
                                let _ = socket.send(Message::Text(pending.into())).await;
                            }
                            close_ws(&mut socket, code, reason).await;
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        state.client_ws_hub.record_pong(&client_id);
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        state.client_ws_hub.record_pong(&client_id);
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Binary(_))) => {}
                }
            }
            _ = heartbeat.tick() => {
                if state
                    .client_ws_hub
                    .is_pong_stale(&client_id, Duration::from_secs(WS_PONG_TIMEOUT_SECS))
                {
                    close_ws(&mut socket, CLOSE_HEARTBEAT_TIMEOUT, "Heartbeat timeout").await;
                    break;
                }
                let ping_env = make_envelope("ping", "system", json!({}), None);
                if !state.client_ws_hub.send_to_client(&client_id, &ping_env) {
                    break;
                }
            }
            conn_ev = connect_rx.recv() => {
                match conn_ev {
                    Ok((ev_owner, device_id, online)) if ev_owner == owner_id => {
                        let topics = state.client_ws_hub.client_topics(&client_id);
                        if topics.iter().any(|t| t == "machines") {
                            let env = make_envelope(
                                "machines_update",
                                "machines",
                                json!({
                                    "device_id": device_id,
                                    "online": online,
                                    "server_now_ms": now_ms(),
                                }),
                                None,
                            );
                            if !state.client_ws_hub.send_to_client(&client_id, &env) {
                                break;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let topics = state.client_ws_hub.client_topics(&client_id);
                        if topics.iter().any(|t| t == "machines") {
                            let env = make_envelope(
                                "machines_update",
                                "machines",
                                json!({"resync": true, "server_now_ms": now_ms()}),
                                None,
                            );
                            if !state.client_ws_hub.send_to_client(&client_id, &env) {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            sig = catalog_wake.next() => {
                match sig {
                    WakeSignal::Event(ev) => {
                        if ev.commit_seq <= last_commit_seq {
                            continue;
                        }
                        last_commit_seq = ev.commit_seq;
                        if !forward_catalog_event_to_ws_client(&state, &client_id, owner_id, &ev) {
                            break;
                        }
                    }
                    WakeSignal::Lagged { missed } => {
                        if !resync_ws_client_after_lag(&state, &client_id, owner_id, missed).await {
                            break;
                        }
                    }
                    WakeSignal::FallbackTick => {
                        // In UDS mode without in-process event bus, check for commit_seq progress
                        // only if the client holds active catalog-backed subscriptions.
                        let topics = state.client_ws_hub.client_topics(&client_id);
                        let has_catalog_topic = topics.iter().any(|t| {
                            t == "timeline" || t == "machines" || t.starts_with("session:")
                        });
                        if has_catalog_topic {
                            if let Ok(snap) = state
                                .catalog
                                .call(
                                    "session.timeline.list.v2",
                                    json!({
                                        "owner_id": owner_id,
                                        "days_back": state.default_list_days_back,
                                        "limit": 1,
                                        "offset": 0,
                                        "include_state_heads": false,
                                    }),
                                )
                                .await
                            {
                                let seq = snap
                                    .get("commit_seq")
                                    .and_then(parse_i64_value)
                                    .unwrap_or(0);
                                if last_commit_seq >= 0 && seq > last_commit_seq {
                                    last_commit_seq = seq;
                                    let ev = CatalogChangeEvent {
                                        commit_seq: seq,
                                        kind: CatalogEventKind::GenericMutation,
                                        owner_id: Some(owner_id),
                                        session_id: None,
                                        device_id: None,
                                    };
                                    if !forward_catalog_event_to_ws_client(
                                        &state, &client_id, owner_id, &ev,
                                    ) {
                                        break;
                                    }
                                } else if last_commit_seq < 0 {
                                    last_commit_seq = seq;
                                }
                            }
                        }
                    }
                    WakeSignal::Closed => break,
                }
            }
        }
    }

    state.client_ws_hub.unregister(&client_id);
}

fn forward_catalog_event_to_ws_client(
    state: &AppState,
    client_id: &str,
    owner_id: i64,
    ev: &CatalogChangeEvent,
) -> bool {
    if ev.owner_id.is_some_and(|id| id != owner_id) {
        return true;
    }
    let topics = state.client_ws_hub.client_topics(client_id);
    if topics.is_empty() {
        return true;
    }
    let ts_ms = now_ms();
    for topic in topics {
        if topic == "timeline" && timeline_event_relevant(ev, owner_id) {
            let env = make_envelope(
                "timeline_update",
                "timeline",
                json!({
                    "commit_seq": ev.commit_seq,
                    "kind": ev.kind,
                    "session_id": ev.session_id,
                    "server_now_ms": ts_ms,
                }),
                None,
            );
            if !state.client_ws_hub.send_to_client(client_id, &env) {
                return false;
            }
        } else if topic == "machines"
            && matches!(
                ev.kind,
                CatalogEventKind::MachineUpdated | CatalogEventKind::GenericMutation
            )
        {
            let env = make_envelope(
                "machines_update",
                "machines",
                json!({
                    "commit_seq": ev.commit_seq,
                    "device_id": ev.device_id,
                    "server_now_ms": ts_ms,
                }),
                None,
            );
            if !state.client_ws_hub.send_to_client(client_id, &env) {
                return false;
            }
        } else if let Some(sid) = topic.strip_prefix("session:") {
            if workspace_event_matches(ev, owner_id, sid) {
                let env = make_envelope(
                    "session_update",
                    &topic,
                    json!({
                        "session_id": sid,
                        "commit_seq": ev.commit_seq,
                        "kind": ev.kind,
                        "change_kind": change_kind_for_catalog_event(ev.kind),
                        "server_now_ms": ts_ms,
                    }),
                    None,
                );
                if !state.client_ws_hub.send_to_client(client_id, &env) {
                    return false;
                }
            }
        }
    }
    true
}

async fn resync_ws_client_after_lag(
    state: &AppState,
    client_id: &str,
    owner_id: i64,
    missed: u64,
) -> bool {
    let topics = state.client_ws_hub.client_topics(client_id);
    let ts_ms = now_ms();
    for topic in topics {
        if topic == "timeline" {
            let env = make_envelope(
                "timeline_update",
                "timeline",
                json!({
                    "resync": true,
                    "missed": missed,
                    "server_now_ms": ts_ms,
                }),
                None,
            );
            if !state.client_ws_hub.send_to_client(client_id, &env) {
                return false;
            }
        } else if topic == "machines" {
            let machines_data = match fetch_machines_directory_body(state, owner_id).await {
                Ok((body, seq)) => json!({
                    "resync": true,
                    "missed": missed,
                    "commit_seq": seq,
                    "machines": body.get("machines").cloned().unwrap_or_else(|| json!([])),
                    "server_now_ms": ts_ms,
                }),
                Err(_) => json!({
                    "resync": true,
                    "missed": missed,
                    "server_now_ms": ts_ms,
                }),
            };
            let env = make_envelope("machines_update", "machines", machines_data, None);
            if !state.client_ws_hub.send_to_client(client_id, &env) {
                return false;
            }
        } else if let Some(sid) = topic.strip_prefix("session:") {
            let data = match lookup_owned_session(state, sid, owner_id).await {
                Ok(Some(snap)) => json!({
                    "session_id": snap.effective_session_id,
                    "resync": true,
                    "missed": missed,
                    "commit_seq": snap.commit_seq,
                    "transcript_revision": snap.transcript_revision,
                    "server_now_ms": ts_ms,
                }),
                _ => json!({
                    "session_id": sid,
                    "resync": true,
                    "missed": missed,
                    "server_now_ms": ts_ms,
                }),
            };
            let env = make_envelope("session_update", &topic, data, None);
            if !state.client_ws_hub.send_to_client(client_id, &env) {
                return false;
            }
        }
    }
    true
}

/// Dispatch one inbound text JSON frame from a WS client.
/// Returns `Some((close_code, reason))` when a protocol error requires closing the socket.
async fn dispatch_ws_client_message(
    state: &AppState,
    client_id: &str,
    owner_id: i64,
    user_snapshot: Option<&Value>,
    raw_text: &str,
) -> Option<(u16, &'static str)> {
    let parsed: Value = match serde_json::from_str::<Value>(raw_text) {
        Ok(v) if v.is_object() => v,
        _ => {
            let err_env = make_envelope(
                "error",
                "system",
                json!({"error": "Invalid JSON payload", "details": Value::Null}),
                None,
            );
            state.client_ws_hub.send_to_client(client_id, &err_env);
            return None;
        }
    };

    // Normalize either strict Envelope `{v: 1, type, topic, ts, data, req_id}` or
    // lightweight shorthand `{type: "ping"|"pong"|"subscribe"|"unsubscribe", ...}`.
    let (msg_type, req_id, data) = if let Some(v_field) = parsed.get("v") {
        let valid_v = v_field.as_i64() == Some(1);
        let msg_type = parsed.get("type").and_then(Value::as_str);
        let has_topic = parsed.get("topic").and_then(Value::as_str).is_some();
        let has_ts = parsed.get("ts").and_then(Value::as_i64).is_some();
        let data_obj = parsed.get("data").filter(|d| d.is_object());
        match (valid_v, msg_type, has_topic, has_ts, data_obj) {
            (true, Some(t), true, true, Some(d)) => {
                let req_id = parsed
                    .get("req_id")
                    .and_then(Value::as_str)
                    .map(String::from);
                (t.to_ascii_lowercase(), req_id, d.clone())
            }
            _ => {
                let err_env = make_envelope(
                    "error",
                    "system",
                    json!({
                        "error": "INVALID_ENVELOPE: all messages must use envelope format",
                        "details": Value::Null,
                    }),
                    None,
                );
                state.client_ws_hub.send_to_client(client_id, &err_env);
                return Some((CLOSE_PROTOCOL_ERROR, "Invalid envelope"));
            }
        }
    } else if let Some(t) = parsed.get("type").and_then(Value::as_str) {
        let lower = t.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "ping" | "pong" | "subscribe" | "unsubscribe"
        ) {
            let err_env = make_envelope(
                "error",
                "system",
                json!({
                    "error": "INVALID_ENVELOPE: all messages must use envelope format",
                    "details": Value::Null,
                }),
                None,
            );
            state.client_ws_hub.send_to_client(client_id, &err_env);
            return Some((CLOSE_PROTOCOL_ERROR, "Invalid envelope"));
        }
        let req_id = parsed
            .get("req_id")
            .or_else(|| parsed.get("message_id"))
            .and_then(Value::as_str)
            .map(String::from);
        let data = parsed
            .get("data")
            .filter(|d| d.is_object())
            .cloned()
            .unwrap_or_else(|| parsed.clone());
        (lower, req_id, data)
    } else {
        let err_env = make_envelope(
            "error",
            "system",
            json!({
                "error": "INVALID_ENVELOPE: all messages must use envelope format",
                "details": Value::Null,
            }),
            None,
        );
        state.client_ws_hub.send_to_client(client_id, &err_env);
        return Some((CLOSE_PROTOCOL_ERROR, "Invalid envelope"));
    };

    match msg_type.as_str() {
        "ping" => {
            let ts = data.get("timestamp").and_then(Value::as_i64);
            if data
                .get("timestamp")
                .is_some_and(|v| !v.is_null() && ts.is_none_or(|n| n < 0))
            {
                send_ws_error(state, client_id, "INVALID_PAYLOAD", req_id.as_deref());
                return Some((CLOSE_PROTOCOL_ERROR, "Invalid payload"));
            }
            let pong = make_envelope(
                "pong",
                "system",
                json!({"timestamp": ts}),
                req_id.as_deref(),
            );
            state.client_ws_hub.send_to_client(client_id, &pong);
        }
        "pong" => {
            state.client_ws_hub.record_pong(client_id);
        }
        "subscribe" => {
            let Some(topics_val) = data.get("topics").and_then(Value::as_array) else {
                send_ws_error(state, client_id, "INVALID_PAYLOAD", req_id.as_deref());
                return Some((CLOSE_PROTOCOL_ERROR, "Invalid payload"));
            };
            let mut topics = Vec::with_capacity(topics_val.len());
            for item in topics_val {
                let Some(s) = item.as_str() else {
                    send_ws_error(state, client_id, "INVALID_PAYLOAD", req_id.as_deref());
                    return Some((CLOSE_PROTOCOL_ERROR, "Invalid payload"));
                };
                topics.push(s.to_string());
            }
            let msg_id = data
                .get("message_id")
                .and_then(Value::as_str)
                .or(req_id.as_deref())
                .unwrap_or("unknown");
            handle_ws_subscribe(state, client_id, owner_id, user_snapshot, &topics, msg_id).await;
        }
        "unsubscribe" => {
            let Some(topics_val) = data.get("topics").and_then(Value::as_array) else {
                send_ws_error(state, client_id, "INVALID_PAYLOAD", req_id.as_deref());
                return Some((CLOSE_PROTOCOL_ERROR, "Invalid payload"));
            };
            let mut topics = Vec::with_capacity(topics_val.len());
            for item in topics_val {
                let Some(s) = item.as_str() else {
                    send_ws_error(state, client_id, "INVALID_PAYLOAD", req_id.as_deref());
                    return Some((CLOSE_PROTOCOL_ERROR, "Invalid payload"));
                };
                state.client_ws_hub.unsubscribe(client_id, s);
                topics.push(s.to_string());
            }
            let msg_id = data
                .get("message_id")
                .and_then(Value::as_str)
                .or(req_id.as_deref())
                .unwrap_or("");
            let ack = make_envelope(
                "unsubscribe_success",
                "system",
                json!({"message_id": msg_id, "topics": topics}),
                Some(msg_id),
            );
            state.client_ws_hub.send_to_client(client_id, &ack);
        }
        other => {
            send_ws_error(
                state,
                client_id,
                &format!("Unknown message type: {other}"),
                req_id.as_deref(),
            );
        }
    }
    None
}

fn send_ws_error(state: &AppState, client_id: &str, msg: &str, req_id: Option<&str>) {
    let details = req_id.map(|id| json!({"message_id": id}));
    let env = make_envelope(
        "error",
        "system",
        json!({"error": msg, "details": details}),
        req_id,
    );
    state.client_ws_hub.send_to_client(client_id, &env);
}

fn send_subscribe_ack(state: &AppState, client_id: &str, message_id: &str, topics: &[String]) {
    let env = make_envelope(
        "subscribe_ack",
        "system",
        json!({"message_id": message_id, "topics": topics}),
        Some(message_id),
    );
    state.client_ws_hub.send_to_client(client_id, &env);
}

fn send_subscribe_error(
    state: &AppState,
    client_id: &str,
    message_id: &str,
    error: &str,
    topics: &[String],
    error_code: &str,
) {
    let env = make_envelope(
        "subscribe_error",
        "system",
        json!({
            "message_id": message_id,
            "topics": topics,
            "error": error,
            "error_code": error_code,
        }),
        Some(message_id),
    );
    state.client_ws_hub.send_to_client(client_id, &env);
}

async fn handle_ws_subscribe(
    state: &AppState,
    client_id: &str,
    owner_id: i64,
    user_snapshot: Option<&Value>,
    topics: &[String],
    message_id: &str,
) {
    for topic in topics {
        let trimmed = topic.trim();
        if trimmed.is_empty() {
            send_subscribe_error(
                state,
                client_id,
                message_id,
                &format!("Invalid topic format: {topic}"),
                &[topic.clone()],
                "INVALID_FORMAT",
            );
            continue;
        }

        if trimmed == "timeline" {
            state.client_ws_hub.subscribe(client_id, "timeline");
            send_subscribe_ack(state, client_id, message_id, &[trimmed.to_string()]);
            continue;
        }

        if trimmed == "machines" {
            state.client_ws_hub.subscribe(client_id, "machines");
            if let Ok((body, seq)) = fetch_machines_directory_body(state, owner_id).await {
                let initial = make_envelope(
                    "machines_update",
                    "machines",
                    json!({
                        "commit_seq": seq,
                        "machines": body.get("machines").cloned().unwrap_or_else(|| json!([])),
                        "server_now_ms": now_ms(),
                    }),
                    Some(message_id),
                );
                state.client_ws_hub.send_to_client(client_id, &initial);
            }
            send_subscribe_ack(state, client_id, message_id, &[trimmed.to_string()]);
            continue;
        }

        let Some((prefix, topic_id)) = trimmed.split_once(':') else {
            send_subscribe_error(
                state,
                client_id,
                message_id,
                &format!("Invalid topic format: {topic}"),
                &[topic.clone()],
                "INVALID_FORMAT",
            );
            continue;
        };

        match prefix {
            "user" => {
                let Ok(requested_uid) = topic_id.parse::<i64>() else {
                    send_subscribe_error(
                        state,
                        client_id,
                        message_id,
                        &format!("Invalid topic format: {topic}"),
                        &[topic.clone()],
                        "INVALID_FORMAT",
                    );
                    continue;
                };
                if requested_uid <= 0 || requested_uid != owner_id {
                    send_subscribe_error(
                        state,
                        client_id,
                        message_id,
                        "Not allowed to subscribe to this user",
                        &[trimmed.to_string()],
                        "FORBIDDEN",
                    );
                    continue;
                }
                let user_val = if let Some(u) = user_snapshot {
                    Some(u.clone())
                } else {
                    state
                        .catalog
                        .call(
                            "auth.user.get.v2",
                            json!({"user_id": owner_id, "touch_last_login": false}),
                        )
                        .await
                        .ok()
                        .filter(|v| v.get("found").and_then(Value::as_bool) == Some(true))
                        .and_then(|v| v.get("user").cloned())
                };
                let user_data = match user_val {
                    Some(u) => json!({
                        "id": u.get("id").and_then(Value::as_i64).unwrap_or(owner_id),
                        "email": u.get("email").cloned().unwrap_or(Value::Null),
                        "display_name": u.get("display_name").cloned().unwrap_or(Value::Null),
                        "avatar_url": u.get("avatar_url").cloned().unwrap_or(Value::Null),
                    }),
                    None if state.auth.auth_disabled => json!({
                        "id": owner_id,
                        "email": Value::Null,
                        "display_name": Value::Null,
                        "avatar_url": Value::Null,
                    }),
                    None => {
                        send_subscribe_error(
                            state,
                            client_id,
                            message_id,
                            &format!("User {requested_uid} not found"),
                            &[trimmed.to_string()],
                            "NOT_FOUND",
                        );
                        continue;
                    }
                };
                state.client_ws_hub.subscribe(client_id, trimmed);
                let state_env = make_envelope("user_update", trimmed, user_data, Some(message_id));
                state.client_ws_hub.send_to_client(client_id, &state_env);
                send_subscribe_ack(state, client_id, message_id, &[trimmed.to_string()]);
            }
            "ops" if topic_id == "events" => {
                let is_admin = state.client_ws_hub.client_is_admin(client_id)
                    || user_snapshot
                        .and_then(|u| u.get("role"))
                        .and_then(Value::as_str)
                        .is_some_and(|r| r.eq_ignore_ascii_case("ADMIN"));
                if !is_admin {
                    send_subscribe_error(
                        state,
                        client_id,
                        message_id,
                        "Admin privileges required",
                        &[trimmed.to_string()],
                        "FORBIDDEN",
                    );
                    continue;
                }
                state.client_ws_hub.subscribe(client_id, trimmed);
                send_subscribe_ack(state, client_id, message_id, &[trimmed.to_string()]);
            }
            "session" => {
                let Ok(parsed_uuid) = Uuid::parse_str(topic_id.trim()) else {
                    send_subscribe_error(
                        state,
                        client_id,
                        message_id,
                        &format!("Invalid topic format: {topic}"),
                        &[topic.clone()],
                        "INVALID_FORMAT",
                    );
                    continue;
                };
                let canonical_sid = parsed_uuid.to_string();
                match lookup_owned_session(state, &canonical_sid, owner_id).await {
                    Ok(Some(snap)) => {
                        let canonical_topic = format!("session:{}", snap.effective_session_id);
                        state.client_ws_hub.subscribe(client_id, &canonical_topic);
                        let state_env = make_envelope(
                            "session_state",
                            &canonical_topic,
                            json!({
                                "session_id": snap.effective_session_id,
                                "commit_seq": snap.commit_seq,
                                "transcript_revision": snap.transcript_revision,
                                "server_now_ms": now_ms(),
                            }),
                            Some(message_id),
                        );
                        state.client_ws_hub.send_to_client(client_id, &state_env);
                        send_subscribe_ack(state, client_id, message_id, &[canonical_topic]);
                    }
                    Ok(None) => {
                        send_subscribe_error(
                            state,
                            client_id,
                            message_id,
                            &format!("Session {canonical_sid} not found"),
                            &[trimmed.to_string()],
                            "NOT_FOUND",
                        );
                    }
                    Err(_) => {
                        send_subscribe_error(
                            state,
                            client_id,
                            message_id,
                            "Catalog temporarily unavailable",
                            &[trimmed.to_string()],
                            "UNAVAILABLE",
                        );
                    }
                }
            }
            _ => {
                send_subscribe_error(
                    state,
                    client_id,
                    message_id,
                    &format!("Unsupported topic type: {prefix}"),
                    &[trimmed.to_string()],
                    "UNSUPPORTED",
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Unit & Integration Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_card_diff_key_ignores_snapshot_stamps_but_not_card_changes() {
        let card = |commit_seq: i64, status: &str| {
            serde_json::json!({
                "session_id": "s1",
                "head": {
                    "runtime_version": commit_seq,
                    "status": status,
                    "session_state": {"commit_seq": commit_seq, "observed_at": format!("t{commit_seq}")},
                },
            })
        };
        assert!(same_timeline_card(&card(10, "idle"), &card(11, "idle")));
        let mut missing = card(11, "idle");
        missing["head"]["session_state"].as_object_mut().unwrap().remove("commit_seq");
        assert!(!same_timeline_card(&card(10, "idle"), &missing));
        assert!(!same_timeline_card(
            &card(10, "idle"),
            &card(11, "running")
        ));
    }
    use std::path::Path;

    use axum::body::Body;
    use axum::http::{Method, Request as HttpRequest};
    use futures_util::{SinkExt, StreamExt};
    use longhouse_catalogd::events::CatalogEventBus;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as TungMessage;
    use tower::ServiceExt;

    use crate::auth::AuthConfig;
    use crate::context::{
        CatalogConfig, HostContext, HostContextConfig, SearchConfig, TenantConfig, TenantContext,
    };
    use crate::normalizer_pool::NormalizerPoolConfig;
    use crate::routes_health::BuildInfo;

    #[test]
    fn projection_delta_requires_a_matching_revision_and_overlapping_event() {
        let page = crate::transcript_render::lite_projection(&json!({
            "generation_id": "g", "head_session_id": "s", "transcript_revision": 8,
            "has_more": true, "next_cursor": "older", "page_offset": 10,
            "items": [
                {"kind": "event", "event": {"id": 10, "cursor": "c10"}},
                {"kind": "event", "event": {"id": 11, "cursor": "c11", "content_text": "fresh"}}
            ]
        }));
        assert!(delta_from_tail(page.clone(), "other", 8, false).is_none());
        assert!(delta_from_tail(page.clone(), "s", 9, false).is_none());
        let delta = delta_from_tail(page, "s", 8, false).unwrap();
        assert_eq!(delta["anchor_cursor"], "c10");
        assert_eq!(delta["items"].as_array().unwrap().len(), 1);
        assert_eq!(delta["items"][0]["event"]["content_text"], "fresh");
        assert_eq!(delta["has_more"], false);
        assert!(delta["next_cursor"].is_null());
        assert!(delta_from_tail(delta, "s", 8, false).is_none());
    }

    #[test]
    fn a_moving_input_above_the_anchor_blocks_only_a_delta_that_moved_inputs() {
        let page = json!({
            "generation_id": "g", "head_session_id": "s", "transcript_revision": 8,
            "items": [
                {"kind": "input", "placement": "anchored",
                 "input": {"origin": "user", "status": "delivered",
                           "turn": {"state": "active", "started_at": "2026-12-16T21:02:00Z"}}},
                {"kind": "event", "event": {"id": 10, "cursor": "c10"}},
                {"kind": "event", "event": {"id": 11, "cursor": "c11"}}
            ]
        });
        assert!(delta_from_tail(page.clone(), "s", 8, true).is_none());
        let delta = delta_from_tail(page, "s", 8, false).unwrap();
        assert_eq!(delta["anchor_cursor"], "c10");
        assert_eq!(delta["items"].as_array().unwrap().len(), 1);
    }

    fn test_host() -> Arc<HostContext> {
        Arc::new(
            HostContext::new(HostContextConfig {
                build_info: BuildInfo {
                    version: "0.2.0-test".to_string(),
                    commit: "deadbeef".to_string(),
                    commit_short: "deadbeef".to_string(),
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
        )
    }

    fn make_tenant(
        root: &Path,
        tenant_id: &str,
        auth: AuthConfig,
        hub: Option<ClientWsHub>,
    ) -> (TenantContext, AppState, std::path::PathBuf) {
        let dir = root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&objects_root).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = dir.join("live.db");
        let cfg = TenantConfig {
            tenant_id: tenant_id.to_string(),
            stored_bytes_ceiling: 0,
            catalog: CatalogConfig::InProcess {
                database_path: db_path.clone(),
                runtime_boot_id: Some(format!("boot-{tenant_id}")),
                embedding_projector_id: None,
                writer_max_depth: 64,
                writer_derived_max_depth: 16,
                e2e_reset_enabled: false,
            },
            search: SearchConfig::Disabled,
            objects_root,
            data_dir,
            auth,
            agents_rate_limit_max_requests: 600,
            default_list_days_back: 14,
            internal_api_secret: Some("internal-secret".to_string()),
            public_origin_configured: false,
            projectors: crate::projectors::ProjectorsConfig::default(),
            utility: crate::routes_utility::UtilityConfig::default(),
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
            client_ws_hub: ClientWsHubConfig::default(),
        };
        let tenant = TenantContext::open(test_host(), cfg).unwrap();
        let mut state = tenant.app_state();
        if let Some(custom_hub) = hub {
            state.client_ws_hub = Arc::new(custom_hub);
        }
        (tenant, state, db_path)
    }

    fn seed_session(
        db_path: &Path,
        owner_id: i64,
        session_id: &str,
        provider: &str,
        project: &str,
    ) {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        let now = Utc::now().format("%Y-%m-%d %H:%M:%S.000000").to_string();
        let thread_id = Uuid::new_v4().hyphenated().to_string();
        let run_id = Uuid::new_v4().hyphenated().to_string();
        conn.execute(
            "INSERT OR REPLACE INTO users (id, email, is_active, created_at) VALUES (?1, ?2, 1, ?3)",
            rusqlite::params![owner_id, format!("user-{owner_id}@test.local"), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions \
             (session_id, tenant_id, owner_id, provider, machine_id, environment, project, cwd, \
              render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
             VALUES (?1, 'default', ?2, ?3, 'dev-a', 'production', ?4, '/work/repo', 'ready', 1, ?5, ?5, 1, ?5, ?5)",
            rusqlite::params![session_id, owner_id.to_string(), provider, project, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_catalog \
             (session_id, provider, environment, device_id, project, cwd, primary_thread_id, origin_kind, \
              user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) \
             VALUES (?1, ?2, 'production', 'dev-a', ?3, '/work/repo', ?4, 'managed', 1, ?5, ?5, ?5, 0)",
            rusqlite::params![session_id, provider, project, thread_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_timeline_cards \
             (session_id, provider, environment, device_id, project, cwd, parser_revision, \
              user_messages, started_at, last_activity_at, updated_at) \
             VALUES (?1, ?2, 'production', 'dev-a', ?3, '/work/repo', 'v1', 1, ?4, ?4, ?4)",
            rusqlite::params![session_id, provider, project, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_sessions \
             (session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) \
             VALUES (?1, ?2, ?3, 'dev-a', 'running', ?4, ?4, ?4)",
            rusqlite::params![session_id, owner_id.to_string(), provider, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_threads \
             (id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) \
             VALUES (?1, ?2, ?3, 'dev-a', '/work/repo', 1, ?4, ?4)",
            rusqlite::params![thread_id, session_id, provider, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO live_session_runs \
             (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
             VALUES (?1, ?2, ?3, 'dev-a', '/work/repo', 'managed', ?4)",
            rusqlite::params![run_id, thread_id, provider, now],
        )
        .unwrap();
    }

    #[test]
    fn route_registration_merges_cleanly_with_workspace_and_read_routes_without_conflicts() {
        let merged: Router<AppState> = Router::new()
            .route(
                "/api/timeline/sessions/summary",
                get(|| async { StatusCode::OK }),
            )
            .merge(crate::routes_workspace::router())
            .merge(router());
        // Axum panics immediately on conflicting route definitions when building the Router.
        let _ = merged;
    }

    #[test]
    fn client_ws_hub_enforces_capacity_topic_fanout_owner_scoping_and_slow_client_eviction() {
        let hub = ClientWsHub::new(2, 2);

        let mut rx_a = hub.try_register("c-a".to_string(), 1, false).unwrap();
        let mut rx_b = hub.try_register("c-b".to_string(), 2, false).unwrap();
        assert_eq!(hub.client_count(), 2);

        // Connection cap enforced cleanly.
        assert_eq!(
            hub.try_register("c-c".to_string(), 1, false).unwrap_err(),
            WsHubError::CapacityExceeded
        );

        assert!(hub.subscribe("c-a", "timeline"));
        assert!(hub.subscribe("c-b", "timeline"));
        assert!(hub.subscribe("c-a", "session:111"));
        assert_eq!(hub.topic_subscriber_count("timeline"), 2);
        assert_eq!(hub.topic_subscriber_count("session:111"), 1);

        // Owner-scoped fan-out delivers only to owner 1.
        let delivered = hub.broadcast_topic_for_owner(
            "timeline",
            Some(1),
            &json!({"type": "timeline_update", "owner": 1}),
        );
        assert_eq!(delivered, 1);
        assert!(rx_a.try_recv().is_ok());
        assert!(rx_b.try_recv().is_err());

        // Slow-client eviction: fill c-b's queue (cap=2) without reading, then push a 3rd message.
        assert_eq!(hub.broadcast_topic("timeline", &json!({"n": 1})), 2);
        let _ = rx_a.try_recv(); // c-a stays healthy
        assert_eq!(hub.broadcast_topic("timeline", &json!({"n": 2})), 2);
        let _ = rx_a.try_recv(); // c-a stays healthy

        // 3rd push overflows c-b (queue full -> evicted!) while c-a still receives it.
        assert_eq!(hub.broadcast_topic("timeline", &json!({"n": 3})), 1);
        assert_eq!(hub.client_count(), 1);
        assert_eq!(hub.topic_subscriber_count("timeline"), 1);
        assert!(rx_a.try_recv().is_ok());

        // Drain c-b's 2 buffered frames, then observe channel closed because hub dropped tx.
        assert!(rx_b.try_recv().is_ok());
        assert!(rx_b.try_recv().is_ok());
        assert!(matches!(
            rx_b.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        // Unsubscribe cleans up empty topic entries.
        assert!(hub.unsubscribe("c-a", "timeline"));
        assert_eq!(hub.topic_subscriber_count("timeline"), 0);

        // Slot freed by eviction allows a new registration.
        let _rx_c = hub.try_register("c-c".to_string(), 3, false).unwrap();
        assert_eq!(hub.client_count(), 2);

        // close_all drains everyone.
        assert_eq!(hub.close_all(CLOSE_SERVICE_RESTART, "host.lifecycle"), 2);
        assert_eq!(hub.client_count(), 0);
    }

    #[test]
    fn client_ws_hub_origin_guard_and_canary_token_validation() {
        let hub = ClientWsHub::with_config(ClientWsHubConfig {
            allowed_origins: vec!["https://app.longhouse.ai".to_string()],
            canary_token: Some("canary-secret-xyz".to_string()),
            ..ClientWsHubConfig::default()
        });

        assert!(hub.is_origin_allowed("http://localhost:5173", Some("127.0.0.1:8080")));
        assert!(hub.is_origin_allowed("http://127.0.0.1:3000", None));
        assert!(hub.is_origin_allowed("https://app.longhouse.ai", Some("api.other.test")));
        assert!(hub.is_origin_allowed(
            "https://david010.longhouse.ai",
            Some("david010.longhouse.ai")
        ));
        assert!(!hub.is_origin_allowed("https://evil.example.com", Some("david010.longhouse.ai")));
        assert!(!hub.is_origin_allowed("not-a-url", Some("localhost")));

        assert!(hub.canary_token_matches(Some("canary-secret-xyz")));
        assert!(!hub.canary_token_matches(Some("wrong")));
        assert!(!hub.canary_token_matches(Some("")));
        assert!(!hub.canary_token_matches(None));

        let unconfigured = ClientWsHub::default();
        assert!(!unconfigured.canary_token_matches(Some("anything")));
    }

    #[tokio::test]
    async fn snapshot_subscription_replaces_the_window_even_with_a_resume_id() {
        let tmp = std::env::temp_dir().join(format!("timeline-sync-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db) = make_tenant(
            &tmp,
            "snapshot",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let sid = Uuid::new_v4().to_string();
        for populated in [false, true] {
            // Commit while disconnected. A same-epoch resume must include it.
            if populated {
                seed_session(&db, 1, &sid, "claude", "snapshot");
            }
            let query = serde_json::from_value(json!({"snapshot":true})).unwrap();
            let mut stream = Box::pin(build_timeline_sessions_sse_stream(
                state.clone(),
                1,
                query,
                14,
                40,
                0,
                Some(format!("{}:0", state.admission.runtime_epoch)),
                CatalogWakeSource::from_state(&state),
                state.control_registry.subscribe_connect_events(),
                state.sse_limiter.try_acquire(1).unwrap(),
            ));
            for expected in ["connected", "host_lifecycle", "timeline_snapshot"] {
                let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                let text = format!("{frame:?}");
                assert!(text.contains(expected), "{text}");
                if expected == "timeline_snapshot" {
                    assert!(text.contains("sessions"));
                    assert_eq!(text.contains(&sid), populated);
                }
            }
        }
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn timeline_batches_isolate_owners_filters_pages_and_late_arrivals() {
        let reads = TimelineReads::default();
        let params = json!({"owner_id":1,"limit":20,"offset":0,"provider":"codex"});
        let delay = Duration::from_secs(60);
        let batch = reads.join(params.clone(), delay);
        let follower = reads.join(params.clone(), delay);
        assert!(Arc::ptr_eq(&batch, &follower));
        for (key, val) in [
            ("owner_id", json!(2)),
            ("provider", json!("omp")),
            ("offset", json!(20)),
            ("limit", json!(50)),
        ] {
            let mut other = params.clone();
            other[key] = val;
            assert!(!Arc::ptr_eq(&batch, &reads.join(other, delay)));
        }
        drop(batch);
        assert!(Arc::ptr_eq(&follower, &reads.join(params.clone(), delay)));
        drop(follower);
        let started = reads.join(params.clone(), delay);
        reads.seal(&started);
        assert!(!Arc::ptr_eq(&started, &reads.join(params, delay)));
    }

    #[test]
    fn timeline_delta_only_matches_the_exact_previous_window() {
        let window = |name: &str| {
            Arc::new(TimelineSnapshot {
                commit_seq: 1,
                total: 1,
                has_real_sessions: true,
                cards: vec![(name.into(), name.into(), json!({"thread_id": name}))],
                by_thread: [(name.to_string(), 0)].into(),
            })
        };
        let old = window("old");
        let current = window("new");
        let delta = TimelineDelta::between(&old, &current);
        assert!(delta.matches(&old.clone()));
        assert!(!delta.matches(&current));
        let frame = format!("{:?}", delta.frame(&old, &current, "epoch:1"));
        for part in ["timeline_delta", "removed", "old", "upserts", "new"] {
            assert!(frame.contains(part), "{frame}");
        }
        drop(old);
        assert!(delta.baseline.upgrade().is_none());
    }

    #[tokio::test]
    async fn timeline_read_survives_the_first_waiter_disconnecting() {
        let reads = TimelineReads::default();
        let batch = reads.join(json!({"owner_id":1}), Duration::ZERO);
        let (finish, done) = tokio::sync::oneshot::channel::<()>();
        let mut first = reads.start(&batch, || {
            async move {
                done.await.unwrap();
                Err("shared result".to_string())
            }
            .boxed()
            .shared()
        });
        assert!(futures_util::poll!(&mut first).is_pending());
        drop(first);
        let next = reads.start(&batch, || panic!("read restarted"));
        finish.send(()).unwrap();
        assert_eq!(next.await.err().as_deref(), Some("shared result"));
    }

    #[tokio::test]
    async fn timeline_batch_hydration_preserves_order_and_owner_boundaries() {
        let tmp = std::env::temp_dir().join(format!("timeline-hydrate-{}", Uuid::new_v4()));
        let (_tenant, state, db) = make_tenant(
            &tmp,
            "lookup",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let ids: Vec<_> = (0..4).map(|_| Uuid::new_v4().to_string()).collect();
        seed_session(&db, 1, &ids[3], "omp", "last");
        seed_session(&db, 2, &ids[1], "claude", "other");
        seed_session(&db, 1, &ids[0], "codex", "first");
        let result = state
            .catalog
            .read_shadow_state_batch(1, &ids)
            .await
            .unwrap();
        let sessions = result["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 4);
        for (i, row) in sessions.iter().enumerate() {
            assert_eq!(row["session_id"], ids[i]);
            if i == 1 || i == 2 {
                assert_eq!(row["found"], false);
                assert_eq!(row["heads"], json!([]));
                assert!(row["legacy_facts"].is_null());
            } else {
                assert_eq!(row["legacy_facts"]["catalog"]["session_id"], ids[i]);
                assert_eq!(row["head_count"], row["heads"].as_array().unwrap().len());
            }
        }
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn timeline_snapshot_updates_the_total_even_on_an_empty_page() {
        let tmp = std::env::temp_dir().join(format!("timeline-total-{}", Uuid::new_v4()));
        let (_tenant, state, db) = make_tenant(
            &tmp,
            "totals",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let bus = CatalogEventBus::new(8);
        let mut stream = Box::pin(build_timeline_sessions_sse_stream(
            state.clone(),
            1,
            serde_json::from_value(json!({"snapshot":true})).unwrap(),
            14,
            20,
            20,
            None,
            CatalogWakeSource::from_event_stream(bus.subscribe()),
            state.control_registry.subscribe_connect_events(),
            state.sse_limiter.try_acquire(1).unwrap(),
        ));
        for _ in 0..3 {
            let _ = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        }
        let sid = Uuid::new_v4().to_string();
        seed_session(&db, 1, &sid, "codex", "added");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE catalog_meta SET commit_seq = 50", [])
            .unwrap();
        bus.publish(CatalogChangeEvent {
            commit_seq: 50,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = format!("{ev:?}");
        assert!(
            text.contains("timeline_snapshot") && !text.contains(&sid),
            "{text}"
        );
        assert!(text.contains(r#"\"total\":1"#), "{text}");
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[tokio::test]
    async fn concurrent_timeline_subscribers_share_bootstrap_and_burst() {
        let tmp = std::env::temp_dir().join(format!("timeline-batch-{}", Uuid::new_v4()));
        let (_tenant, state, db) = make_tenant(
            &tmp,
            "batch",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        // Hold the read until all eight requests have joined, independent
        // of scheduler delays in CI.
        state
            .timeline_reads
            .joined
            .set(tokio::sync::Barrier::new(8))
            .unwrap();
        for _ in 0..25 {
            seed_session(&db, 1, &Uuid::new_v4().to_string(), "claude", "shared");
        }
        let bus = CatalogEventBus::new(64);
        let mut streams = Vec::new();
        let started = Instant::now();
        for i in 0..8 {
            let query = serde_json::from_value(json!({
                "snapshot": true, "batch_changes": i < 4,
            }))
            .unwrap();
            streams.push(Box::pin(build_timeline_sessions_sse_stream(
                state.clone(),
                1,
                query,
                14,
                40,
                0,
                None,
                CatalogWakeSource::from_event_stream(bus.subscribe()),
                state.control_registry.subscribe_connect_events(),
                state.sse_limiter.try_acquire(1).unwrap(),
            )));
        }
        for stream in &mut streams {
            for expected in ["connected", "host_lifecycle", "timeline_snapshot"] {
                let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(format!("{ev:?}").contains(expected));
            }
        }
        let counts = || {
            (
                state.timeline_reads.reads.load(Ordering::Relaxed),
                state.timeline_reads.cards.load(Ordering::Relaxed),
            )
        };
        let initial = counts();
        eprintln!(
            "8 clients, bootstrap: {initial:?} in {:?}",
            started.elapsed()
        );
        let sid = Uuid::new_v4().to_string();
        seed_session(&db, 1, &sid, "codex", "added");
        let started = Instant::now();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE catalog_meta SET commit_seq = 59", [])
            .unwrap();
        for commit_seq in 50..60 {
            bus.publish(CatalogChangeEvent {
                commit_seq,
                kind: CatalogEventKind::SessionUpdated,
                owner_id: Some(1),
                session_id: Some(sid.clone()),
                device_id: None,
            });
        }
        for stream in &mut streams {
            let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = format!("{ev:?}");
            assert!(
                text.contains("session_upsert") && text.contains(&sid),
                "{text}"
            );
        }
        let total = counts();
        let elapsed = started.elapsed();

        // A hide removes the same thread from every independently held window.
        let conn = rusqlite::Connection::open(&db).unwrap();
        for table in ["sessions", "live_timeline_cards", "live_session_catalog"] {
            conn.execute(
                &format!("UPDATE {table} SET user_hidden_from_timeline = 1 WHERE session_id = ?1"),
                [&sid],
            )
            .unwrap();
        }
        conn.execute("UPDATE catalog_meta SET commit_seq = 60", [])
            .unwrap();
        drop(conn);
        bus.publish(CatalogChangeEvent {
            commit_seq: 60,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        for stream in &mut streams {
            let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let text = format!("{ev:?}");
            assert!(
                text.contains("session_remove") && text.contains(&sid),
                "{text}"
            );
        }
        // Web consumers receive both new cards together. Individual row
        // consumers on the very same read must still get both events.
        let ids = [Uuid::new_v4().to_string(), Uuid::new_v4().to_string()];
        for id in &ids {
            seed_session(&db, 1, id, "claude", "both");
        }
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE catalog_meta SET commit_seq = 61", [])
            .unwrap();
        bus.publish(CatalogChangeEvent {
            commit_seq: 61,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: None,
            device_id: None,
        });
        for (i, stream) in streams.iter_mut().enumerate() {
            let mut text = String::new();
            for _ in 0..if i < 4 { 1 } else { 2 } {
                let ev = tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                text.push_str(&format!("{ev:?}"));
            }
            assert!(ids.iter().all(|id| text.contains(id)));
            assert_eq!(text.contains("timeline_delta"), i < 4);
            assert_eq!(
                text.matches("session_upsert").count(),
                if i < 4 { 0 } else { 2 }
            );
        }
        // A delivered event newer than the snapshot cannot be acknowledged
        // with an unchanged heartbeat, even if the first event was covered.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE catalog_meta SET commit_seq = 62", [])
            .unwrap();
        for commit_seq in [62, 63] {
            bus.publish(CatalogChangeEvent {
                commit_seq,
                kind: CatalogEventKind::SessionUpdated,
                owner_id: Some(1),
                session_id: Some(sid.clone()),
                device_id: None,
            });
        }
        for stream in &mut streams {
            assert!(tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .is_none());
        }
        eprintln!(
            "8 clients, burst: {:?} in {:?}",
            (total.0 - initial.0, total.1 - initial.1),
            elapsed
        );
        state.lifecycle.cancel.cancel();
        drop(streams);
        let _ = std::fs::remove_dir_all(tmp);
        assert_eq!(state.timeline_reads.frames.load(Ordering::Relaxed), 1);
        assert_eq!(state.timeline_reads.diffs.load(Ordering::Relaxed), 3);
        assert_eq!(initial, (1, 25));
        assert_eq!(total, (2, 51));
    }

    #[tokio::test]
    async fn timeline_sse_wakes_on_catalog_event_resyncs_on_lag_and_cancels_cleanly() {
        let tmp =
            std::env::temp_dir().join(format!("longhouse-streams-tl-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "tl-lag",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );

        let sid1 = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid1, "claude", "proj-initial");

        // Use a tiny 2-slot bus so we can deterministically trigger both normal Event wake
        // AND CatalogStreamItem::Lagged { missed } resync!
        let bus = CatalogEventBus::new(2);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let sse_guard = state.sse_limiter.try_acquire(1).unwrap();
        let query = TimelineStreamQuery {
            project: None,
            provider: None,
            environment: None,
            include_test: Some(false),
            hide_autonomous: Some(true),
            include_automation: Some(false),
            include_hidden: Some(false),
            device_id: None,
            days_back: Some(14),
            query: None,
            limit: Some(20),
            offset: Some(0),
            sort: None,
            context_mode: None,
            skip_initial_replay: Some(false),
            snapshot: false,
            batch_changes: false,
        };
        let mut stream = Box::pin(build_timeline_sessions_sse_stream(
            state.clone(),
            1,
            query,
            14,
            20,
            0,
            None,
            wake,
            state.control_registry.subscribe_connect_events(),
            sse_guard,
        ));

        // 1. Initial frames: connected, host_lifecycle, and initial session_upsert.
        let mut initial_texts = Vec::new();
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .expect("initial SSE frame timed out")
                .expect("stream ended early")
                .unwrap();
            initial_texts.push(format!("{ev:?}"));
        }
        assert!(initial_texts[0].contains("connected"));
        assert!(initial_texts[1].contains("host_lifecycle"));
        assert!(initial_texts[2].contains("session_upsert") && initial_texts[2].contains(&sid1));

        // 2. Seed a second session and publish a single CatalogChangeEvent -> immediate wake!
        let sid2 = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid2, "codex", "proj-woken");
        // Bump commit_seq in DB meta so snapshot seq advances past initial seq.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute("UPDATE catalog_meta SET commit_seq = 50", [])
                .unwrap();
            conn.execute(
                "UPDATE sessions SET commit_seq = 50 WHERE session_id = ?1",
                [&sid2],
            )
            .unwrap();
        }
        bus.publish(CatalogChangeEvent {
            commit_seq: 50,
            kind: CatalogEventKind::SessionUpdated,
            owner_id: Some(1),
            session_id: Some(sid2.clone()),
            device_id: None,
        });

        let wake_ev = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("event-driven timeline wake should arrive well under 500ms")
            .expect("stream closed")
            .unwrap();
        let wake_str = format!("{wake_ev:?}");
        assert!(
            wake_str.contains("session_upsert") && wake_str.contains(&sid2),
            "expected upsert for {sid2}, got {wake_str}"
        );
        let pushes = state.projectors.recent_pushes(&sid2);
        assert_eq!(pushes.len(), 1, "a commit wake is push-timed: {pushes:?}");
        assert_eq!(pushes[0]["stream"], "timeline");

        let mut web = Box::pin(build_timeline_sessions_sse_stream(
            state.clone(),
            1,
            serde_json::from_value(json!({"snapshot": true, "batch_changes": true})).unwrap(),
            14,
            20,
            0,
            None,
            CatalogWakeSource::from_event_stream(bus.subscribe()),
            state.control_registry.subscribe_connect_events(),
            state.sse_limiter.try_acquire(1).unwrap(),
        ));
        for frame in ["connected", "host_lifecycle", "timeline_snapshot"] {
            let ev = tokio::time::timeout(Duration::from_secs(2), web.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(format!("{ev:?}").contains(frame));
        }

        // 3. Overflow the 2-slot bus to trigger CatalogStreamItem::Lagged -> authoritative resync!
        let sid3 = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid3, "claude", "proj-lag-resync");
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute("UPDATE catalog_meta SET commit_seq = 66", [])
            .unwrap();
        for seq in 60..=66 {
            bus.publish(CatalogChangeEvent {
                commit_seq: seq,
                kind: CatalogEventKind::SessionUpdated,
                owner_id: Some(1),
                session_id: Some(format!("burst-{seq}")),
                device_id: None,
            });
        }

        let full = tokio::time::timeout(Duration::from_secs(2), web.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let text = format!("{full:?}");
        assert!(text.contains("timeline_snapshot"));
        assert!(text.contains(&sid1) && text.contains(&sid2) && text.contains(&sid3));

        let mut saw_sid3 = false;
        for _ in 0..5 {
            if let Ok(Some(Ok(ev))) =
                tokio::time::timeout(Duration::from_millis(500), stream.next()).await
            {
                if format!("{ev:?}").contains(&sid3) {
                    saw_sid3 = true;
                    break;
                }
            } else {
                break;
            }
        }
        assert!(
            saw_sid3,
            "lag resync must emit full authoritative snapshot including {sid3}"
        );
        assert!(
            state.projectors.recent_pushes(&sid3).is_empty(),
            "a lag resync is not a push"
        );

        // 4. TenantCancel terminates stream immediately after emitting host_lifecycle.
        state.lifecycle.cancel.cancel();
        let mut closed = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
                Ok(None) => {
                    closed = true;
                    break;
                }
                Ok(Some(Ok(_))) => continue,
                other => panic!("unexpected result on cancel: {other:?}"),
            }
        }
        assert!(
            closed,
            "SSE stream must terminate immediately on TenantCancel"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn workspace_and_canary_streams_enforce_owner_isolation_and_cancel_cleanly() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-owner-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let secret = "test-jwt-secret-streams-123";
        let hub = ClientWsHub::with_config(ClientWsHubConfig {
            canary_token: Some("secret-canary-tok".to_string()),
            ..ClientWsHubConfig::default()
        });
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "owner-iso",
            AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(secret.to_string()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            Some(hub),
        );

        let owner1_session = Uuid::new_v4().to_string();
        let owner1_canary = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &owner1_session, "claude", "owner1-proj");
        seed_session(&db_path, 1, &owner1_canary, "canary", "canary");

        let app = router().with_state(state.clone());
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            for id in [1, 2] {
                conn.execute(
                    "INSERT OR IGNORE INTO users (id, email, created_at) VALUES (?1, ?2, CURRENT_TIMESTAMP)",
                    rusqlite::params![id, format!("owner{id}@test.local")],
                )
                .unwrap();
            }
        }
        let owner2_jwt = crate::routes_auth::test_session_token(&state, 2).await;
        let owner1_jwt = crate::routes_auth::test_session_token(&state, 1).await;

        // Unauthenticated workspace stream -> 401.
        let unauth = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/timeline/sessions/{owner1_session}/workspace/stream"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Cross-owner workspace stream -> 404.
        let cross_owner = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/timeline/sessions/{owner1_session}/workspace/stream"
                    ))
                    .header("authorization", format!("Bearer {owner2_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_owner.status(), StatusCode::NOT_FOUND);

        // Timeline stream rejects non-default query/sort contract with 400.
        let bad_contract = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri("/api/timeline/sessions/stream?query=hello")
                    .header("authorization", format!("Bearer {owner1_jwt}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_contract.status(), StatusCode::BAD_REQUEST);

        // Canary stream rejects missing X-Canary-Token with 401.
        let no_canary_tok = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/telemetry/canary-stream?session_id={owner1_canary}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_canary_tok.status(), StatusCode::UNAUTHORIZED);

        // Canary stream with valid X-Canary-Token but missing X-Agents-Token -> 401.
        let no_agent_tok = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/telemetry/canary-stream?session_id={owner1_canary}"
                    ))
                    .header("x-canary-token", "secret-canary-tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_agent_tok.status(), StatusCode::UNAUTHORIZED);

        // Direct canary SSE stream test: publishes marker -> emits canary_observation -> TenantCancel closes cleanly.
        let initial_canary = lookup_owned_session(&state, &owner1_canary, 1)
            .await
            .unwrap()
            .unwrap();
        let canary_rx = state.client_ws_hub.subscribe_canary_markers();
        let wake = CatalogWakeSource::from_state(&state);
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let mut canary_stream = Box::pin(build_canary_sse_stream(
            state.clone(),
            1,
            initial_canary,
            wake,
            canary_rx,
            guard,
        ));

        let conn_ev = tokio::time::timeout(Duration::from_secs(1), canary_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(format!("{conn_ev:?}").contains("connected"));

        let emitted_ms = now_ms();
        state
            .client_ws_hub
            .publish_canary_marker(owner1_canary.clone(), 42, emitted_ms);
        let obs_ev = tokio::time::timeout(Duration::from_millis(500), canary_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let obs_str = format!("{obs_ev:?}").replace("\\\"", "\"");
        assert!(obs_str.contains("canary_observation"), "obs_str={obs_str}");
        assert!(obs_str.contains("\"canary_seq\":42"), "obs_str={obs_str}");
        assert!(!obs_str.contains("transcript_preview"), "obs_str={obs_str}");

        // TenantCancel closes canary stream immediately.
        state.lifecycle.cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_millis(500), canary_stream.next())
            .await
            .unwrap();
        assert!(
            ended.is_none(),
            "canary SSE must close immediately on TenantCancel"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn a_stream_credential_is_revoked_when_its_session_is_deleted() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-revoke-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "revoke",
            AuthConfig {
                auth_disabled: false,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        seed_session(&db_path, 1, &Uuid::new_v4().to_string(), "claude", "revoke");
        let token = crate::routes_auth::test_session_token(&state, 1).await;
        let every = Duration::from_millis(20);
        let revoked =
            crate::routes_auth::credential_revoked_every(state.clone(), Some(token.clone()), every);
        tokio::pin!(revoked);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut revoked)
                .await
                .is_err(),
            "a stream stays open while its session signs someone in"
        );

        // What logout does to the presented session.
        state
            .catalog
            .call(
                "auth.session.delete.v2",
                json!({"token_hash": crate::routes_auth::sha256_hex(&token), "owner_id": null}),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), &mut revoked)
            .await
            .expect("a stream ends once its session is deleted");

        // Auth disabled: there is no credential to revoke.
        let unauthenticated =
            crate::routes_auth::credential_revoked_every(state.clone(), None, every);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), unauthenticated)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn client_ws_auth_origin_topics_catalog_forwarding_and_tenant_cancel() {
        let tmp =
            std::env::temp_dir().join(format!("longhouse-streams-ws-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&tmp).unwrap();
        let secret = ["ws", "jwt", "test", "987654"].join("-");
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "ws-e2e",
            AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(secret.clone()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );

        let sid = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid, "claude", "ws-proj");

        let app = router().with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let jwt = crate::routes_auth::test_session_token(&state, 1).await;

        // 1. Bad Origin rejected pre-upgrade with 403 Forbidden.
        let mut bad_origin_req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        bad_origin_req.headers_mut().insert(
            "Origin",
            HeaderValue::from_static("https://evil.example.com"),
        );
        bad_origin_req.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {jwt}")).unwrap(),
        );
        let err = tokio_tungstenite::connect_async(bad_origin_req)
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("403"),
            "expected 403 Forbidden for bad origin, got {err}"
        );

        // 2. Missing credentials rejected pre-upgrade with 401 Unauthorized.
        let unauth_req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        let err = tokio_tungstenite::connect_async(unauth_req)
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("401"),
            "expected 401 Unauthorized without credentials, got {err}"
        );

        // 3. Authenticated WS connection via cookie -> auth_ready -> ping/pong -> subscribe -> TenantCancel!
        let mut authed_req = format!("ws://{addr}/api/ws").into_client_request().unwrap();
        authed_req
            .headers_mut()
            .insert("Origin", HeaderValue::from_static("http://localhost:5173"));
        authed_req.headers_mut().insert(
            "Cookie",
            HeaderValue::from_str(&format!("longhouse_session={jwt}")).unwrap(),
        );
        let (mut ws_stream, _resp) = tokio_tungstenite::connect_async(authed_req)
            .await
            .expect("authenticated WS handshake must succeed");

        // Receive `auth_ready`.
        let first = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let first_json: Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
        assert_eq!(first_json["type"], "auth_ready");
        assert_eq!(first_json["admission"], "open");
        assert_eq!(state.client_ws_hub.client_count(), 1);

        // Send `ping` -> expect `pong`.
        let ping_frame = make_envelope("ping", "system", json!({"timestamp": 12345}), Some("p1"));
        ws_stream
            .send(TungMessage::Text(ping_frame.to_string().into()))
            .await
            .unwrap();
        let pong_msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let pong_json: Value = serde_json::from_str(pong_msg.to_text().unwrap()).unwrap();
        assert_eq!(pong_json["type"], "pong");
        assert_eq!(pong_json["data"]["timestamp"], 12345);

        // Subscribe to `session:{sid}`, `timeline`, and forbidden `user:999`.
        let sub_frame = make_envelope(
            "subscribe",
            "system",
            json!({
                "topics": [format!("session:{sid}"), "timeline", "user:999"],
                "message_id": "sub-1",
            }),
            Some("sub-1"),
        );
        ws_stream
            .send(TungMessage::Text(sub_frame.to_string().into()))
            .await
            .unwrap();

        let mut saw_session_state = false;
        let mut saw_timeline_ack = false;
        let mut saw_forbidden_user = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws_stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            match v["type"].as_str() {
                Some("session_state") => saw_session_state = true,
                Some("subscribe_ack") => {
                    if v["data"]["topics"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|t| t == "timeline"))
                    {
                        saw_timeline_ack = true;
                    }
                }
                Some("subscribe_error") => {
                    if v["data"]["error_code"] == "FORBIDDEN" {
                        saw_forbidden_user = true;
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_session_state,
            "expected session_state on session:{sid} subscribe"
        );
        assert!(saw_timeline_ack, "expected subscribe_ack for timeline");
        assert!(
            saw_forbidden_user,
            "expected FORBIDDEN subscribe_error for user:999"
        );

        // Trigger a real in-process catalog mutation -> CatalogEventBus wakes WS via ClientWsHub!
        let mut_res = state
            .catalog
            .call(
                "session.preferences.update.v2",
                json!({
                    "session_id": sid,
                    "owner_id": 1,
                    "observed_at": format_utc(Utc::now()),
                    "user_hidden_from_timeline": true,
                }),
            )
            .await
            .expect("session.preferences.update.v2 must succeed");
        assert_eq!(mut_res["found"], true, "mut_res={mut_res}");

        let mut saw_live_update = false;
        for _ in 0..3 {
            if let Ok(Some(Ok(msg))) =
                tokio::time::timeout(Duration::from_millis(800), ws_stream.next()).await
            {
                if let Ok(txt) = msg.to_text() {
                    if txt.contains("session_update") || txt.contains("timeline_update") {
                        saw_live_update = true;
                        break;
                    }
                }
            }
        }
        assert!(
            saw_live_update,
            "expected live CatalogEventBus mutation forwarded through ClientWsHub"
        );

        // TenantCancel closes the WS cleanly with 1012 and removes client from ClientWsHub.
        state.lifecycle.cancel.cancel();
        let mut saw_close_1012 = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_secs(2), ws_stream.next()).await {
                Ok(Some(Ok(TungMessage::Close(Some(frame))))) => {
                    if u16::from(frame.code) == CLOSE_SERVICE_RESTART {
                        saw_close_1012 = true;
                    }
                    break;
                }
                Ok(Some(Ok(TungMessage::Text(_)))) => continue,
                Ok(None) => break,
                _ => break,
            }
        }
        assert!(saw_close_1012, "WS must close with 1012 on TenantCancel");

        // Wait briefly for unregister cleanup.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.client_ws_hub.client_count(), 0);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn machines_sse_wakes_on_control_registry_and_catalog_lag_and_cancels_cleanly() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-machines-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, _db_path) = make_tenant(
            &tmp,
            "machines-sse",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );

        let bus = CatalogEventBus::new(2);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let (conn_tx, conn_rx) = broadcast::channel::<(i64, String, bool)>(16);
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let mut stream = Box::pin(build_machines_sse_stream(
            state.clone(),
            1,
            wake,
            conn_rx,
            guard,
        ));

        // Initial snapshot emitted immediately.
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("initial machines frame timed out")
            .expect("stream ended")
            .unwrap();
        let first_str = format!("{first:?}");
        assert!(first_str.contains("machines"));

        // Wake the subscriber and overflow its two-slot bus to force a resync.
        let _ = conn_tx.send((1, "cinder-test".to_string(), true));
        for seq in 10..=15 {
            bus.publish(CatalogChangeEvent {
                commit_seq: seq,
                kind: CatalogEventKind::MachineUpdated,
                owner_id: Some(1),
                session_id: None,
                device_id: Some("cinder-test".to_string()),
            });
        }

        // Expect a fresh `machines` snapshot after Lagged cleared `sent_sig`.
        let resynced = tokio::time::timeout(Duration::from_millis(800), stream.next())
            .await
            .expect("machines stream must resync on lag")
            .expect("stream ended")
            .unwrap();
        assert!(format!("{resynced:?}").contains("machines"));

        // TenantCancel closes stream immediately.
        state.lifecycle.cancel.cancel();
        let closed = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("machines stream did not close on cancel");
        assert!(closed.is_none());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn workspace_sse_wakes_on_session_event_resyncs_on_lag_and_emits_state_delta() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-ws-sse-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "workspace-sse",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );

        let sid = Uuid::new_v4().to_string();
        let other_sid = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid, "claude", "ws-stream-proj");
        seed_session(&db_path, 1, &other_sid, "codex", "other-proj");

        let bus = CatalogEventBus::new(2);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let initial_snap = lookup_owned_session(&state, &sid, 1)
            .await
            .unwrap()
            .unwrap();
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let query = WorkspaceStreamQuery {
            skip_initial: Some(false),
            include_state: Some(true),
            ..WorkspaceStreamQuery::default()
        };
        let mut stream = Box::pin(build_workspace_sse_stream(
            state.clone(),
            1,
            initial_snap,
            query,
            None,
            wake,
            state.control_registry.subscribe_connect_events(),
            state.preview_hub.subscribe(),
            guard,
        ));

        // 1. Initial connected + host_lifecycle + workspace_changed.
        let mut initial = Vec::new();
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            initial.push(format!("{ev:?}"));
        }
        assert!(initial[0].contains("connected"));
        assert!(initial[1].contains("host_lifecycle"));
        assert!(initial[2].contains("workspace_changed"));

        // 2. Unrelated session event must be ignored (no frame within 150ms).
        bus.publish(CatalogChangeEvent {
            commit_seq: 20,
            kind: CatalogEventKind::TranscriptAppended,
            owner_id: Some(1),
            session_id: Some(other_sid),
            device_id: None,
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), stream.next())
                .await
                .is_err(),
            "workspace stream must ignore unrelated session events"
        );

        // 3. Matching session event wakes immediately and emits workspace_changed + state_delta.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE sessions SET commit_seq = 25 WHERE session_id = ?1",
                [&sid],
            )
            .unwrap();
        }
        bus.publish(CatalogChangeEvent {
            commit_seq: 25,
            kind: CatalogEventKind::TranscriptAppended,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        let changed = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("matching workspace event should wake immediately")
            .unwrap()
            .unwrap();
        let delta = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("include_state=true should emit state_delta")
            .unwrap()
            .unwrap();
        let changed_str = format!("{changed:?}").replace("\\\"", "\"");
        let delta_str = format!("{delta:?}").replace("\\\"", "\"");
        assert!(
            changed_str.contains("workspace_changed")
                && changed_str.contains("\"change_kind\":\"ingest\""),
            "changed_str={changed_str}"
        );
        assert!(
            delta_str.contains("state_delta") && delta_str.contains(&sid),
            "delta_str={delta_str}"
        );

        // 4. Overflow bus -> Lagged emits replay_gap + workspace_changed + state_delta!
        for seq in 30..=36 {
            bus.publish(CatalogChangeEvent {
                commit_seq: seq,
                kind: CatalogEventKind::GenericMutation,
                owner_id: Some(1),
                session_id: None,
                device_id: None,
            });
        }
        let gap = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("lag must emit replay_gap")
            .unwrap()
            .unwrap();
        assert!(format!("{gap:?}").contains("replay_gap"));

        // 5. TenantCancel terminates cleanly.
        state.lifecycle.cancel.cancel();
        let mut ended = false;
        for _ in 0..5 {
            match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
                Ok(None) => {
                    ended = true;
                    break;
                }
                Ok(Some(Ok(_))) => continue,
                other => panic!("unexpected result on cancel: {other:?}"),
            }
        }
        assert!(
            ended,
            "workspace SSE stream must close immediately on TenantCancel"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn state_delta_includes_capabilities_runtime_display_pause_request_and_workspace_revision() {
        let sid = Uuid::new_v4().to_string();
        let pause_id = Uuid::new_v4().to_string();
        let base_snap = |pending_interaction: Value| OwnedSessionSnapshot {
            effective_session_id: sid.clone(),
            commit_seq: 42,
            observed_at: "2026-12-14T20:00:00Z".to_string(),
            provider: Some("claude".to_string()),
            transcript_revision: Some(17),
            raw_snapshot: json!({
                "found": true,
                "commit_seq": 42,
                "observed_at": "2026-12-14T20:00:00Z",
                "heads": [],
                "heads_truncated": false,
                "legacy_facts": {
                    "catalog": {
                        "session_id": sid,
                        "provider": "claude",
                        "origin_kind": "shadow",
                        "project": "ask-user-hot-plane",
                        "device_id": "Cinder",
                        "environment": "e2e-machine",
                        "started_at": "2026-12-14T19:59:00Z",
                        "first_user_message_preview": "choose-path-abc123",
                        "user_messages": 1,
                        "assistant_messages": 1,
                        "tool_calls": 1,
                        "transcript_revision": 17,
                    },
                    "card": {
                        "first_user_message_preview": "choose-path-abc123",
                        "user_messages": 1,
                        "assistant_messages": 1,
                        "tool_calls": 1,
                        "transcript_revision": 17,
                    },
                    "transcript_coordinates": {
                        "transcript_revision": 17,
                    },
                    "pending_interaction": pending_interaction,
                },
            }),
        };

        let mut live = base_snap(Value::Null);
        let facts = &mut live.raw_snapshot["legacy_facts"];
        facts["transcript_coordinates"] = Value::Null;
        facts["catalog"]["transcript_revision"] = Value::Null;
        assert_eq!(workspace_transcript_revision(facts), Some(17));
        facts["console_control"] = json!({"machine_online": true});
        let online = project_owned_session_state_delta(&live);
        live.raw_snapshot["legacy_facts"]["console_control"]["machine_online"] = json!(false);
        let offline = project_owned_session_state_delta(&live);
        assert_ne!(
            online["workspace_revision"]["fingerprint"],
            offline["workspace_revision"]["fingerprint"]
        );

        // 1. Pending AskUserQuestion interaction
        let pending_snap = base_snap(json!({
            "id": pause_id,
            "session_id": sid,
            "provider": "claude",
            "kind": "structured_question",
            "status": "pending",
            "can_respond": true,
            "occurred_at": "2026-12-14T19:59:30Z",
            "last_seen_at": "2026-12-14T19:59:30Z",
            "resolved_at": null,
            "expires_at": null,
            "projection": {
                "id": pause_id,
                "kind": "structured_question",
                "title": "How should I fix the drag feel?",
                "summary": "Waiting for your answer.",
                "questions": [{
                    "id": "q1",
                    "question": "How should I fix the drag feel?",
                    "options": [{"label": "Use dnd-kit"}, {"label": "Keep inset line"}],
                }],
            },
        }));
        let delta = project_owned_session_state_delta(&pending_snap);
        assert_eq!(delta["transcript_revision"], json!(17));
        assert!(
            delta["workspace_revision"].is_object(),
            "workspace_revision must be an object, got: {}",
            delta["workspace_revision"]
        );
        assert_eq!(delta["workspace_revision"]["pause_request_count"], json!(1));
        assert!(delta["workspace_revision"]["fingerprint"]
            .as_str()
            .is_some());

        let sess = &delta["session"];
        let schema_raw = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../schemas/openapi.json"

        ));
        let schema: Value = serde_json::from_str(schema_raw).expect("openapi schema parses");
        let expected_session_keys: std::collections::BTreeSet<String> =
            schema["components"]["schemas"]["SessionResponse"]["properties"]
                .as_object()
                .expect("SessionResponse properties")
                .keys()
                .cloned()
                .collect();
        let actual_session_keys: std::collections::BTreeSet<String> = sess
            .as_object()
            .expect("state delta session object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(actual_session_keys, expected_session_keys);
        let expected_capability_keys: std::collections::BTreeSet<String> =
            schema["components"]["schemas"]["SessionCapabilitiesResponse"]["properties"]
                .as_object()
                .expect("SessionCapabilitiesResponse properties")
                .keys()
                .cloned()
                .collect();
        let actual_capability_keys: std::collections::BTreeSet<String> = sess["capabilities"]
            .as_object()
            .expect("state delta capabilities object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(actual_capability_keys, expected_capability_keys);
        assert!(
            sess["capabilities"].is_object(),
            "state_delta.session must always carry capabilities to avoid crashing SessionDetailPage"
        );
        assert_eq!(sess["first_user_message"], json!("choose-path-abc123"));
        assert_eq!(sess["timeline_title"], json!("choose-path-abc123"));
        assert_eq!(sess["title_source"], json!("prompt"));
        assert!(sess["runtime_display"].is_object());
        assert_eq!(
            sess["runtime_display"]["pause_request"]["status"],
            json!("pending")
        );
        assert_eq!(
            sess["runtime_display"]["pause_request"]["can_respond"],
            json!(true)
        );

        // 2. Resolved interaction clears pause_request
        let resolved_snap = base_snap(Value::Null);
        let resolved_delta = project_owned_session_state_delta(&resolved_snap);
        assert!(resolved_delta["session"]["capabilities"].is_object());
        assert!(resolved_delta["session"]["runtime_display"]["pause_request"].is_null());
        assert_eq!(
            resolved_delta["workspace_revision"]["pause_request_count"],
            json!(0)
        );
    }

    #[test]
    fn timeline_card_projection_populates_first_user_message_and_timeline_title() {
        let sid = Uuid::new_v4().to_string();
        let row = json!({
            "thread_id": sid,
            "heads": [],
            "heads_truncated": false,
            "facts": {
                "catalog": {
                    "session_id": sid,
                    "provider": "claude",
                    "origin_kind": "shadow",
                    "project": "runtime-stream-1234",
                    "environment": "e2e-machine",
                    "started_at": "2026-12-14T19:55:00Z",
                    "first_user_message_preview": "older-stream-session-1234",
                    "user_messages": 1,
                    "assistant_messages": 0,
                    "tool_calls": 0,
                },
                "card": {
                    "first_user_message_preview": "older-stream-session-1234",
                    "user_messages": 1,
                    "assistant_messages": 0,
                    "tool_calls": 0,
                },
            },
        });
        let card = crate::routes_workspace::build_timeline_card_from_catalog_row(
            row,
            10,
            "2026-12-14T20:00:00Z",
            &HashMap::new(),
            None,
        )
        .expect("projected card");
        assert_eq!(card["head"]["id"], sid);
        assert_eq!(
            card["head"]["first_user_message"],
            json!("older-stream-session-1234")
        );
        assert_eq!(
            card["head"]["timeline_title"],
            json!("older-stream-session-1234")
        );
        assert_eq!(card["head"]["title_source"], json!("prompt"));
        assert!(card["head"]["capabilities"].is_object());
        let head = &card["head"];
        assert!(head["timeline_card"]["status"]["seen_at_prefix"].is_string());
        assert!(head["timeline_card"]["ownership"]["label"].is_string());
        assert!(matches!(
            head["runtime_display"]["signal_tier"].as_str(),
            Some("phase_signal" | "none" | "process_binding" | "transcript_progress")
        ));
        assert!(matches!(
            head["runtime_display"]["truth_tier"].as_str(),
            Some("managed-local" | "none" | "fresh" | "stale")
        ));
    }

    #[tokio::test]
    async fn workspace_sse_pushes_rendered_rows_after_ingest() {
        let tmp = std::env::temp_dir().join(format!("longhouse-stream-delta-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "default",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let id = Uuid::new_v4();
        let sid = id.to_string();
        seed_session(&db_path, 1, &sid, "codex", "test");
        let before = lookup_owned_session(&state, &sid, 1)
            .await
            .unwrap()
            .unwrap();
        let seq = before.commit_seq + 1;
        crate::projectors::tests::seed_storage_v2_session_with_render(
            &state,
            id,
            "question",
            "fresh answer",
        )
        .await;
        let bus = CatalogEventBus::new(8);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let query = WorkspaceStreamQuery {
            known_workspace_fingerprint: project_owned_session_state_delta(&before)
                ["workspace_revision"]["fingerprint"].as_str().map(str::to_owned),
            skip_initial: Some(true),
            projection_delta: Some(true),
            ..Default::default()
        };
        let mut stream = Box::pin(build_workspace_sse_stream(
            state.clone(),
            1,
            before,
            query,
            None,
            wake,
            state.control_registry.subscribe_connect_events(),
            state.preview_hub.subscribe(),
            guard,
        ));
        // The live envelope behind this commit carried the engine's trace.
        let trace = crate::transcript_latency::ShipTrace::parse(
            "v1 o=1000 l=1010 a=1012 q=1020 s=1025 t=1047 n=30",
        )
        .unwrap();
        let received = std::time::Instant::now();
        state
            .utility
            .transcript_latency
            .note_envelope(&sid, &trace, Some(1000), received);
        state
            .utility
            .transcript_latency
            .note_committed(&sid, received, Some(seq));
        bus.publish(CatalogChangeEvent {
            commit_seq: seq,
            kind: CatalogEventKind::TranscriptAppended,
            owner_id: Some(1),
            session_id: Some(sid),
            device_id: None,
        });
        let mut frames = Vec::new();
        for _ in 0..4 {
            let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            frames.push(format!("{frame:?}"));
        }
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(frames[2].contains("follows"), "{frames:?}");
        // The wake frame carries the envelope's trace for the browser to echo.
        assert!(
            frames[2].contains("trace") && frames[2].contains("37.0"),
            "{frames:?}"
        );
        // A transcript write alone moves no input row.
        assert!(!frames[2].contains("inputs_moved"), "{frames:?}");
        assert!(
            frames[3].contains("projection_delta")
                && frames[3].contains("anchor_cursor")
                && frames[3].contains("fresh answer")
                && frames[3].contains(r#"inputs_moved\":false"#),
            "{frames:?}"
        );
    }

    /// A receipt change moves an input row with no new transcript revision: a
    /// stream that asked for input rows gets the tail pushed anyway.
    #[tokio::test]
    async fn workspace_sse_pushes_input_rows_on_a_receipt_change() {
        let tmp = std::env::temp_dir().join(format!("longhouse-stream-inputs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "default",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let id = Uuid::new_v4();
        let sid = id.to_string();
        seed_session(&db_path, 1, &sid, "codex", "test");
        crate::projectors::tests::seed_storage_v2_session_with_render(
            &state, id, "question", "answer",
        )
        .await;
        let before = lookup_owned_session(&state, &sid, 1)
            .await
            .unwrap()
            .unwrap();
        let next_seq = before.commit_seq + 1;
        let upsert = state
            .catalog
            .call(
                "session.input.receipt.upsert.v2",
                json!({"receipt": {
                    "owner_id": 1,
                    "session_id": sid,
                    "thread_id": Value::Null,
                    "provider": "codex",
                    "device_id": "test-mac",
                    "client_request_id": "web-unrecorded-steer",
                    "intent": "steer",
                    "status": "delivered",
                    "text": "unrecorded steer",
                    "archive_session_input_id": Value::Null,
                    "control_command_id": Value::Null,
                    "delivery_request_id": Value::Null,
                    "error": Value::Null,
                    "expires_at": Value::Null,
                    "enqueue_archive_projection": false,
                }}),
            )
            .await
            .unwrap();
        assert!(upsert.is_object(), "{upsert}");
        let bus = CatalogEventBus::new(8);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let query = WorkspaceStreamQuery {
            known_workspace_fingerprint: project_owned_session_state_delta(&before)
                ["workspace_revision"]["fingerprint"].as_str().map(str::to_owned),
            skip_initial: Some(true),
            projection_delta: Some(true),
            inputs: Some("rows".into()),
            ..Default::default()
        };
        let mut stream = Box::pin(build_workspace_sse_stream(
            state.clone(),
            1,
            before,
            query,
            None,
            wake,
            state.control_registry.subscribe_connect_events(),
            state.preview_hub.subscribe(),
            guard,
        ));
        bus.publish(CatalogChangeEvent {
            commit_seq: next_seq,
            kind: CatalogEventKind::ConsoleTurnUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        let mut frames = Vec::new();
        for _ in 0..4 {
            let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            frames.push(format!("{frame:?}"));
        }
        // A second receipt write that changed no input row: nothing to read.
        bus.publish(CatalogChangeEvent {
            commit_seq: next_seq + 1,
            kind: CatalogEventKind::ConsoleTurnUpdated,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let unchanged = format!("{frame:?}");
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(
            unchanged.contains("input_rows") && unchanged.contains("unchanged"),
            "{unchanged}"
        );
        assert!(!unchanged.contains("projection_delta"), "{unchanged}");
        assert!(
            frames[2].contains("console_turn")
                && frames[2].contains("follows")
                && frames[2].contains("inputs_moved"),
            "{frames:?}"
        );
        assert!(
            frames[3].contains("projection_delta")
                && frames[3].contains("unrecorded steer")
                && frames[3].contains("anchored")
                && frames[3].contains("inputs_seq")
                && frames[3].contains(r#"inputs_moved\":true"#),
            "{frames:?}"
        );
        // The stream says which receipts it attached at, in the fingerprint a
        // read of the same receipts carries.
        let sig = |frame: &str| -> Option<String> {
            let at = frame.find("inputs_sig")? + "inputs_sig".len();
            let hex: String = frame[at..]
                .chars()
                .skip_while(|c| !c.is_ascii_hexdigit())
                .take_while(char::is_ascii_hexdigit)
                .collect();
            (hex.len() == 16).then_some(hex)
        };
        assert!(frames[0].contains("connected"), "{frames:?}");
        assert!(sig(&frames[0]).is_some(), "{frames:?}");
        assert_eq!(sig(&frames[0]), sig(&frames[3]), "{frames:?}");
    }

    #[tokio::test]
    async fn workspace_sse_ignores_spurious_generic_mutation_and_honors_skip_initial() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-ws-noop-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "workspace-sse-noop",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );

        let sid = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid, "codex", "managed-local-detail");

        let bus = CatalogEventBus::new(8);
        let wake = CatalogWakeSource::from_event_stream(bus.subscribe());
        let initial_snap = lookup_owned_session(&state, &sid, 1)
            .await
            .unwrap()
            .unwrap();
        let fingerprint = project_owned_session_state_delta(&initial_snap)["workspace_revision"]
            ["fingerprint"]
            .as_str()
            .unwrap()
            .to_owned();
        for known_workspace_fingerprint in [None, Some("outdated".into())] {
            let mut stale = Box::pin(build_workspace_sse_stream(
                state.clone(),
                1,
                lookup_owned_session(&state, &sid, 1)
                    .await
                    .unwrap()
                    .unwrap(),
                WorkspaceStreamQuery {
                    skip_initial: Some(true),
                    known_workspace_fingerprint,
                    ..Default::default()
                },
                None,
                CatalogWakeSource::from_event_stream(bus.subscribe()),
                state.control_registry.subscribe_connect_events(),
                state.preview_hub.subscribe(),
                state.sse_limiter.try_acquire(1).unwrap(),
            ));
            for expected in ["connected", "host_lifecycle", "workspace_changed"] {
                let event = tokio::time::timeout(Duration::from_secs(2), stale.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(format!("{event:?}").contains(expected));
            }
        }
        let guard = state.sse_limiter.try_acquire(1).unwrap();
        let query = WorkspaceStreamQuery {
            known_workspace_fingerprint: Some(fingerprint),
            skip_initial: Some(true),
            projection_delta: Some(true),
            include_state: Some(true),
            ..WorkspaceStreamQuery::default()
        };
        let mut stream = Box::pin(build_workspace_sse_stream(
            state.clone(),
            1,
            initial_snap,
            query,
            None,
            wake,
            state.control_registry.subscribe_connect_events(),
            state.preview_hub.subscribe(),
            guard,
        ));

        // 1. With skip_initial=true (no epoch mismatch), only connected + host_lifecycle are emitted.
        let ev0 = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let ev1 = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(format!("{ev0:?}").contains("connected"));
        assert!(format!("{ev1:?}").contains("host_lifecycle"));
        assert!(
            tokio::time::timeout(Duration::from_millis(120), stream.next())
                .await
                .is_err(),
            "skip_initial=true must not emit an initial workspace_changed frame"
        );

        // 2. Unrelated background GenericMutation (e.g. search-v2 claim/ack with session_id=None)
        // must NOT emit a spurious workspace_changed / state_delta when session state is unchanged.
        bus.publish(CatalogChangeEvent {
            commit_seq: 100,
            kind: CatalogEventKind::GenericMutation,
            owner_id: Some(1),
            session_id: None,
            device_id: None,
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), stream.next())
                .await
                .is_err(),
            "unchanged GenericMutation must not emit spurious state_delta"
        );

        // 3. Explicit TranscriptAppended for this session emits workspace_changed + full state_delta
        // carrying capabilities and object workspace_revision.
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE sessions SET transcript_revision = 105, commit_seq = 105 WHERE session_id = ?1",
                [&sid],
            )
            .unwrap();
        }
        bus.publish(CatalogChangeEvent {
            commit_seq: 105,
            kind: CatalogEventKind::TranscriptAppended,
            owner_id: Some(1),
            session_id: Some(sid.clone()),
            device_id: None,
        });
        let changed = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("explicit ingest should emit workspace_changed")
            .unwrap()
            .unwrap();
        let delta = tokio::time::timeout(Duration::from_millis(500), stream.next())
            .await
            .expect("include_state=true should emit state_delta")
            .unwrap()
            .unwrap();
        let changed_str = format!("{changed:?}").replace("\\\"", "\"");
        let delta_str = format!("{delta:?}").replace("\\\"", "\"");
        // No render objects in this fixture. Don't make the browser wait for a missing delta.
        assert!(!changed_str.contains("projection_delta"));
        assert!(
            changed_str.contains("\"transcript_revision\":105"),
            "changed_str={changed_str}"
        );
        assert!(
            delta_str.contains("\"capabilities\":"),
            "delta_str={delta_str}"
        );
        assert!(
            delta_str.contains("\"fingerprint\":"),
            "delta_str={delta_str}"
        );

        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Post one OpenCode Helm tool preview the way the engine's bridge does (`preview_kind`
    /// plus the real tool name), read the session's workspace stream the way a client and
    /// the terminal-truth gate do, and return every preview kind the stream carried and the
    /// kind of the stored preview a workspace snapshot serves.
    async fn served_kinds_for_posted_preview(
        posted_kind: &str,
        tool_name: &str,
    ) -> (Vec<String>, Value) {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-preview-kind-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "preview-kind",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let sid = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid, "opencode", "preview-kind");
        let app = crate::build_router(state.clone(), false);

        let stream_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/timeline/sessions/{sid}/workspace/stream?skip_initial=true&preview_kinds=thinking"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream_resp.status(), StatusCode::OK);
        let mut body = stream_resp.into_body().into_data_stream();
        let mut buffer = String::new();
        let mut frames: Vec<(String, Value)> = Vec::new();
        let next_frames = |buffer: &mut String| {
            let mut out = Vec::new();
            while let Some(end) = buffer.find("\n\n") {
                let block: String = buffer.drain(..end + 2).collect();
                let name = block
                    .lines()
                    .find_map(|l| l.strip_prefix("event:"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                let data = block
                    .lines()
                    .find_map(|l| l.strip_prefix("data:"))
                    .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
                    .unwrap_or(Value::Null);
                out.push((name, data));
            }
            out
        };
        // The stream is open once it has said `host_lifecycle`.
        while !frames.iter().any(|(name, _)| name == "host_lifecycle") {
            let chunk = tokio::time::timeout(Duration::from_secs(2), body.next())
                .await
                .expect("workspace stream opens")
                .unwrap()
                .unwrap();
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            frames.extend(next_frames(&mut buffer));
        }

        let run_id = Uuid::new_v4().to_string();
        let event = json!({
            "runtime_key": format!("opencode:{sid}"),
            "session_id": sid,
            "provider": "opencode",
            "device_id": "dev-a",
            "run_id": run_id,
            "source": "opencode_server_bridge",
            "kind": "progress_signal",
            "occurred_at": Utc::now().to_rfc3339(),
            "dedupe_key": format!("opencode-progress:{sid}:{run_id}:msg_1:1"),
            "payload": {
                "progress_kind": "opencode_helm_stream",
                "turn_id": "msg_1",
                "seq": 1,
                "run_id": run_id,
                "live_text": "spawn one helper",
                "turn_completed": false,
                "managed_transport": "opencode_server_bridge",
                "execution_lifetime": "interactive",
                "provider_session_id": "ses_1",
                "preview_kind": posted_kind,
                "tool_name": tool_name,
                "tool_call_id": "call_1",
                "tool_input": {"description": "spawn one helper", "prompt": "say hi", "subagent_type": "general"},
                "tool_state": "running",
            },
        });
        let post = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/agents/runtime/events/batch")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({"events": [event]}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::OK);

        // One post reaches the stream twice: the live preview itself, and the catalog commit's
        // wake, which re-reads the session's stored preview. Read until both have arrived.
        let is_live = |data: &Value| {
            data["change_kind"] == "transcript_preview" && data["catalog_commit_seq"].is_null()
        };
        let is_wake = |data: &Value| data["catalog_commit_seq"].is_i64();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(frames.iter().any(|(_, d)| is_live(d)) && frames.iter().any(|(_, d)| is_wake(d))) {
            let chunk = tokio::time::timeout_at(deadline, body.next())
                .await
                .unwrap_or_else(|_| {
                    panic!("a live frame and a catalog wake frame arrive: {frames:?}")
                })
                .unwrap()
                .unwrap();
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            frames.extend(next_frames(&mut buffer));
        }

        let snapshot = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri(format!("/api/agents/sessions/{sid}/workspace"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(snapshot.status(), StatusCode::OK);
        let snapshot: Value = serde_json::from_slice(
            &axum::body::to_bytes(snapshot.into_body(), 1024 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();

        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
        let stream_kinds = frames
            .iter()
            .filter_map(|(_, data)| {
                data["transcript_preview"]["kind"]
                    .as_str()
                    .map(str::to_string)
            })
            .collect();
        (
            stream_kinds,
            snapshot["session"]["transcript_preview"]["kind"].clone(),
        )
    }

    #[tokio::test]
    async fn workspace_stream_serves_the_preview_kind_the_engine_posted() {
        // The stored preview used to drop the kind and re-derive it from the tool name, so a
        // subagent call the engine posted as a plain tool reached the stream once as `tool`
        // (live) and again as `subagent` (catalog wake), and the terminal-truth mutation
        // `opencode-helm-subagent-as-tool` stopped failing.
        for posted in ["tool", "subagent"] {
            let (stream, stored) = served_kinds_for_posted_preview(posted, "task").await;
            assert!(!stream.is_empty(), "the preview reaches the stream");
            assert!(
                stream.iter().all(|kind| kind == posted),
                "every frame carries the kind the engine posted ({posted}): {stream:?}"
            );
            assert_eq!(
                stored,
                json!(posted),
                "the stored preview keeps the posted kind"
            );
        }
    }

    #[tokio::test]
    async fn control_ws_runtime_events_publish_live_preview() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-control-preview-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "control-preview",
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
            None,
        );
        let sid = Uuid::new_v4().to_string();
        seed_session(&db_path, 1, &sid, "claude", "control-preview");

        let mut preview_rx = state.preview_hub.subscribe();
        let app = crate::build_router(state.clone(), false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let (mut ws, _) =
            tokio_tungstenite::connect_async(format!("ws://{addr}/api/agents/control/ws"))
                .await
                .unwrap();
        ws.send(TungMessage::Text(
            json!({"type": "hello", "device_id": "control-preview"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        let mut saw_hello_ack = false;
        for _ in 0..2 {
            let msg = tokio::time::timeout(Duration::from_secs(2), ws.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let TungMessage::Text(text) = msg {
                if let Ok(value) = serde_json::from_str::<Value>(&text) {
                    if value["type"] == "hello_ack" {
                        saw_hello_ack = true;
                    }
                }
            }
        }
        assert!(saw_hello_ack, "control websocket must acknowledge hello");

        ws.send(TungMessage::Text(
            json!({
                "type": "runtime_events",
                "events": [{
                    "runtime_key": format!("claude:{sid}"),
                    "session_id": sid,
                    "provider": "claude",
                    "device_id": "control-preview",
                    "source": "claude_print",
                    "kind": "progress_signal",
                    "occurred_at": Utc::now().to_rfc3339(),
                    "dedupe_key": "control-ws-preview-1",
                    "payload": {
                        "progress_kind": "claude_print_stream",
                        "seq": 1,
                        "live_text": "Hello over the control socket",
                        "event": {"type": "assistant", "message": {"content": []}},
                    },
                }],
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(2), preview_rx.recv())
            .await
            .expect("control web socket preview timed out")
            .expect("preview channel closed");
        assert_eq!(ev.session_id, sid);
        assert_eq!(ev.owner_id, 1);
        assert_eq!(
            ev.transcript_preview["text"],
            json!("Hello over the control socket")
        );
        assert_eq!(ev.transcript_preview["kind"], json!("reply"));

        state.lifecycle.cancel.cancel();
        let _ = ws.close(None).await;
        server.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
