//! Phase 3f in-process Runtime Admission, Machine Control Channel WebSocket,
//! and Live Session SSE Stream for `longhouse-runtime`:
//! - `RuntimeAdmission` (open from boot, flips to draining on SIGTERM, broadcasts via watch)
//! - `GET /api/agents/control/ws` (single-binary mode only; origin check, pre-upgrade auth,
//!   1012 on drain, hello/hello_ack, heartbeat/heartbeat_ack with 35s liveness timeout,
//!   yield/displace with 4409, owner+device-scoped command_result)
//! - `GET /api/agents/sessions/stream` (SSE emitting `connected`, `host_lifecycle`,
//!   machine-safe `session_delta` / `session_remove`, 30s `heartbeat`, clean exit on drain)

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use futures_util::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, watch, RwLock};
use uuid::Uuid;

use longhouse_catalogd::events::{CatalogStreamItem, CatalogTryRecv};
use longhouse_core::machine_link::LINK_GRACE_SECONDS;
use longhouse_core::state_projector::project_catalog_session_facts;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::control_dispatch::{apply_machine_report, machine_report_frame};
use crate::routes_auth::credential_revoked;
use crate::AppState;

const CONTROL_HELLO_TIMEOUT_SECS: u64 = 10;
const CONTROL_HEARTBEAT_TIMEOUT_SECS: u64 = 35;
const CONTROL_WS_SEND_TIMEOUT_SECS: u64 = 5;
const CONTROL_OUTBOUND_QUEUE_CAP: usize = 256;
const CONTROL_LIVE_PREVIEW_QUEUE_MAX: usize = 64;
const CONTROL_LIVE_PREVIEW_MAX_EVENTS_PER_FRAME: usize = 64;
const SESSION_SSE_FALLBACK_TICK_SECS: u64 = 30;
const SESSION_SSE_UDS_FALLBACK_TICK_SECS: u64 = 1;
const CLOSE_DEVICE_TAKEN: u16 = 4409;
const CLOSE_UNAUTHORIZED: u16 = 4401;
const CLOSE_SERVICE_RESTART: u16 = 1012;

/// Write admission and process identity, served on `/api/health`, the control
/// channel hello ack and each SSE `connected` frame (`schemas/host_link.yml`).
///
/// `runtime_epoch` is a random per-process id that clients compare only for
/// equality: a new epoch means a different process answered, so caches are
/// invalidated and backoff reset, but it never ends an "updating" claim by
/// itself. Only serving evidence does (`admission: open`, a reopen event or an
/// accepted write). A planned restart is a claim with a horizon: it may calm an
/// outage for a bounded time and must never hide one.
#[derive(Debug)]
pub struct RuntimeAdmission {
    pub runtime_epoch: String,
    open: AtomicBool,
    drain_tx: watch::Sender<bool>,
}

impl Default for RuntimeAdmission {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeAdmission {
    pub fn new() -> Self {
        let (drain_tx, _rx) = watch::channel(false);
        Self {
            // 32-char hex matching Python uuid4().hex
            runtime_epoch: Uuid::new_v4().simple().to_string(),
            open: AtomicBool::new(true),
            drain_tx,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    pub fn admission_str(&self) -> &'static str {
        if self.is_open() {
            "open"
        } else {
            "draining"
        }
    }

    pub fn state_str(&self) -> &'static str {
        if self.is_open() {
            "serving"
        } else {
            "updating"
        }
    }

    pub fn subscribe_drain(&self) -> watch::Receiver<bool> {
        self.drain_tx.subscribe()
    }

    pub fn begin_drain(&self) {
        self.open.store(false, Ordering::Release);
        self.drain_tx.send_replace(true);
    }

    /// Matches Python `RuntimeAdmission.host_lifecycle()` and Engine `HostLifecycle`.
    pub fn host_lifecycle_frame(&self) -> Value {
        json!({
            "type": "host.lifecycle",
            "state": self.state_str(),
            "runtime_epoch": self.runtime_epoch,
            "admission": self.admission_str(),
        })
    }
}

#[derive(Debug)]
enum ControlOutbound {
    Text(Value),
    Displaced,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ConnectedMachine {
    pub owner_id: i64,
    pub device_id: String,
    pub machine_name: String,
    pub engine_build: Option<String>,
    pub supports: Vec<String>,
    pub provider_models: Value,
    pub provider_readiness: Value,
    pub connected_at: String,
    pub connection_id: String,
    tx: mpsc::Sender<ControlOutbound>,
}

impl ConnectedMachine {
    pub(crate) fn console_providers(&self) -> std::collections::BTreeSet<&str> {
        self.supports
            .iter()
            .filter_map(|cap| cap.strip_suffix(".turn_start"))
            .filter(|p| {
                *p == p.trim().to_ascii_lowercase()
                    && crate::routes_session_chat::provider_supports_console(p)
            })
            .collect()
    }

    // Missing or unknown readiness is inconclusive. Only a positive failure
    // blocks a new launch. Historical auth_failed clears on a successful turn,
    // so it must allow retry. Existing sessions keep their control path.
    pub(crate) fn launch_blocker(&self, provider: &str) -> Option<&str> {
        self.provider_readiness
            .get(provider)?
            .get("state")?
            .as_str()
            .filter(|s| matches!(*s, "not_authenticated" | "cli_missing"))
    }
}

pub(crate) fn check_console_launch(
    machine: Option<&ConnectedMachine>,
    provider: &str,
) -> Result<(), Response> {
    let capability = format!("{provider}.turn_start");
    if let Some(m) = machine {
        if let Some(reason) = m.launch_blocker(provider) {
            return Err(crate::http_util::json_err(
                StatusCode::CONFLICT,
                json!({
                    "code": "provider_not_ready", "reason":reason,
                    "message": m.provider_readiness[provider]["remediation"].as_str().unwrap_or("Provider is unavailable on this machine"),
                }),
            ));
        }
        if m.console_providers().contains(provider) {
            return Ok(());
        }
    }
    Err(crate::http_util::json_err(
        StatusCode::CONFLICT,
        json!({
            "code":"adapter_unavailable", "message": format!("Machine Agent does not advertise {capability}"),
        }),
    ))
}

#[derive(Debug)]
pub enum ControlReply {
    Json(Value),
    Binary(Vec<u8>),
}

type PendingCommandMap =
    HashMap<(i64, String, String), oneshot::Sender<Result<ControlReply, &'static str>>>;

#[derive(Debug)]
pub struct ControlRegistry {
    channels: RwLock<HashMap<(i64, String), ConnectedMachine>>,
    /// Owner+device-scoped pending command results: `(owner_id, device_id, command_id)`.
    /// Protected by `std::sync::Mutex` so cancelled futures remove their entry synchronously on Drop.
    pending_commands: std::sync::Mutex<PendingCommandMap>,
    /// Broadcasts `(owner_id, device_id, connected)` on machine connect/disconnect.
    connect_events: broadcast::Sender<(i64, String, bool)>,
    // Readiness changes refresh pickers without replaying reconnect recovery.
    readiness_events: broadcast::Sender<i64>,
}

impl Default for ControlRegistry {
    fn default() -> Self {
        let (connect_events, _) = broadcast::channel(256);
        Self {
            channels: RwLock::new(HashMap::new()),
            pending_commands: std::sync::Mutex::new(HashMap::new()),
            connect_events,
            readiness_events: broadcast::channel(256).0,
        }
    }
}

struct PendingCommandCleanup<'a> {
    pending: &'a std::sync::Mutex<PendingCommandMap>,
    key: Option<(i64, String, String)>,
}

impl Drop for PendingCommandCleanup<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut guard) = self.pending.lock() {
                guard.remove(&key);
            }
        }
    }
}

impl ControlRegistry {
    async fn register(
        &self,
        owner_id: i64,
        device_id: String,
        machine_name: String,
        engine_build: Option<String>,
        supports: Vec<String>,
        provider_models: Value,
        provider_readiness: Value,
        yield_if_connected: bool,
    ) -> Option<(String, mpsc::Receiver<ControlOutbound>)> {
        let mut guard = self.channels.write().await;
        let key = (owner_id, device_id.clone());
        if yield_if_connected && guard.contains_key(&key) {
            return None;
        }
        let displaced = guard.remove(&key);
        if displaced.is_some() {
            // Fail pending commands from the previous connection BEFORE exposing the new
            // connection in `channels` so newly issued commands are never falsely failed.
            self.fail_pending_for_machine(owner_id, &device_id, "channel_replaced");
        }
        let (tx, rx) = mpsc::channel(CONTROL_OUTBOUND_QUEUE_CAP);
        let conn_id = Uuid::new_v4().simple().to_string();
        guard.insert(
            key,
            ConnectedMachine {
                owner_id,
                device_id: device_id.clone(),
                machine_name,
                engine_build,
                supports,
                provider_models,
                provider_readiness,
                connected_at: Utc::now().to_rfc3339(),
                connection_id: conn_id.clone(),
                tx,
            },
        );
        drop(guard);

        if let Some(prev) = displaced {
            let _ = prev.tx.try_send(ControlOutbound::Displaced);
        }
        let _ = self.connect_events.send((owner_id, device_id, true));
        Some((conn_id, rx))
    }

    fn fail_pending_for_machine(&self, owner_id: i64, device_id: &str, reason: &'static str) {
        let mut pending = self
            .pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(i64, String, String)> = pending
            .keys()
            .filter(|(o, d, _)| *o == owner_id && d == device_id)
            .cloned()
            .collect();
        for k in keys {
            if let Some(tx) = pending.remove(&k) {
                let _ = tx.send(Err(reason));
            }
        }
    }

    /// True when this connection still held the machine, false when another had
    /// already replaced it.
    pub async fn unregister(&self, owner_id: i64, device_id: &str, connection_id: &str) -> bool {
        let mut guard = self.channels.write().await;
        let key = (owner_id, device_id.to_string());
        let removed = if let Some(existing) = guard.get(&key) {
            if existing.connection_id == connection_id {
                guard.remove(&key);
                true
            } else {
                false
            }
        } else {
            false
        };
        drop(guard);
        if removed {
            self.fail_pending_for_machine(owner_id, device_id, "machine_disconnected");
            let _ = self
                .connect_events
                .send((owner_id, device_id.to_string(), false));
        }
        removed
    }

    pub async fn broadcast_lifecycle(&self, frame: Value) {
        let guard = self.channels.read().await;
        for machine in guard.values() {
            let _ = machine.tx.try_send(ControlOutbound::Text(frame.clone()));
        }
    }

    pub async fn connected_count(&self) -> usize {
        self.channels.read().await.len()
    }

    pub async fn list_for_owner(&self, owner_id: i64) -> Vec<ConnectedMachine> {
        self.channels
            .read()
            .await
            .values()
            .filter(|m| m.owner_id == owner_id)
            .cloned()
            .collect()
    }

    pub async fn get_machine(&self, owner_id: i64, device_id: &str) -> Option<ConnectedMachine> {
        self.channels
            .read()
            .await
            .get(&(owner_id, device_id.to_string()))
            .cloned()
    }

    async fn update_readiness(
        &self,
        owner_id: i64,
        device_id: &str,
        connection_id: &str,
        mut frame: Value,
    ) {
        let (Some(supports), true, true) = (
            frame["supports"].as_array(),
            frame["provider_readiness"].is_object(),
            frame["provider_models"].is_object(),
        ) else {
            return;
        };
        let Some(supports) = supports
            .iter()
            .map(|cap| cap.as_str().map(String::from))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let mut guard = self.channels.write().await;
        let Some(machine) = guard.get_mut(&(owner_id, device_id.to_owned())) else {
            return;
        };
        if machine.connection_id != connection_id {
            return;
        }
        let changed = machine.supports != supports
            || machine.provider_readiness != frame["provider_readiness"]
            || machine.provider_models != frame["provider_models"];
        machine.supports = supports;
        machine.provider_models = frame["provider_models"].take();
        machine.provider_readiness = frame["provider_readiness"].take();
        drop(guard);
        if changed {
            let _ = self.readiness_events.send(owner_id);
        }
    }

    pub fn subscribe_readiness(&self) -> broadcast::Receiver<i64> {
        self.readiness_events.subscribe()
    }

    pub async fn update_provider_models(
        &self,
        owner_id: i64,
        device_id: &str,
        provider_models: Value,
    ) {
        if !provider_models.is_object() {
            return;
        }
        let mut guard = self.channels.write().await;
        if let Some(machine) = guard.get_mut(&(owner_id, device_id.to_string())) {
            machine.provider_models = provider_models;
        }
    }

    pub fn subscribe_connect_events(&self) -> broadcast::Receiver<(i64, String, bool)> {
        self.connect_events.subscribe()
    }

    /// Hands a result to the command waiting on it. False when nothing waits:
    /// the command timed out, or this is a follow-up the Machine Agent sent
    /// after the first result (a Claude Helm send naming its transcript row).
    pub async fn resolve_command_result(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: &str,
        payload: Value,
    ) -> bool {
        self.resolve_command_reply(owner_id, device_id, command_id, ControlReply::Json(payload))
    }

    pub async fn resolve_command_binary(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: &str,
        bytes: Vec<u8>,
    ) -> bool {
        self.resolve_command_reply(owner_id, device_id, command_id, ControlReply::Binary(bytes))
    }

    fn resolve_command_reply(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: &str,
        reply: ControlReply,
    ) -> bool {
        let key = (owner_id, device_id.to_string(), command_id.to_string());
        let tx = self
            .pending_commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        match tx {
            Some(tx) => {
                let _ = tx.send(Ok(reply));
                true
            }
            None => false,
        }
    }

    pub async fn send_command(
        &self,
        owner_id: i64,
        device_id: &str,
        command_type: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, &'static str> {
        let command_id = Uuid::new_v4().simple().to_string();
        self.send_command_with_id(
            owner_id,
            device_id,
            command_id,
            command_type,
            payload,
            timeout,
        )
        .await
    }

    pub async fn send_command_with_id(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: String,
        command_type: &str,
        payload: Value,
        timeout: Duration,
    ) -> Result<Value, &'static str> {
        let inferred_sid = payload
            .get("session_id")
            .and_then(Value::as_str)
            .map(String::from);
        self.send_command_for_session(
            owner_id,
            device_id,
            command_id,
            command_type,
            inferred_sid.as_deref(),
            payload,
            Some(timeout),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_command_for_session(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: String,
        command_type: &str,
        session_id: Option<&str>,
        payload: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, &'static str> {
        match self
            .send_command_for_session_raw(
                owner_id,
                device_id,
                command_id,
                command_type,
                session_id,
                payload,
                timeout,
            )
            .await?
        {
            ControlReply::Json(val) => Ok(val),
            ControlReply::Binary(_) => Err("unexpected_binary_reply"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_command_for_session_raw(
        &self,
        owner_id: i64,
        device_id: &str,
        command_id: String,
        command_type: &str,
        session_id: Option<&str>,
        payload: Value,
        timeout: Option<Duration>,
    ) -> Result<ControlReply, &'static str> {
        let tx = {
            let guard = self.channels.read().await;
            guard
                .get(&(owner_id, device_id.to_string()))
                .map(|m| m.tx.clone())
        }
        .ok_or("machine_offline")?;

        let key = (owner_id, device_id.to_string(), command_id.clone());
        let (resp_tx, resp_rx) = oneshot::channel();
        {
            let mut pending = self
                .pending_commands
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.insert(key.clone(), resp_tx);
        }
        let mut _cleanup = PendingCommandCleanup {
            pending: &self.pending_commands,
            key: Some(key),
        };
        let mut msg = json!({
            "type": "command",
            "command_id": command_id,
            "command_type": command_type,
            "payload": payload,
        });
        if let Some(sid) = session_id {
            msg["session_id"] = json!(sid);
        }
        if tx.try_send(ControlOutbound::Text(msg)).is_err() {
            return Err("machine_disconnected");
        }
        // Without a bound the wait ends on the reply or on the channel's end:
        // `unregister` and a replacing channel fail every pending command.
        let reply = match timeout {
            Some(bound) => match tokio::time::timeout(bound, resp_rx).await {
                Ok(reply) => reply,
                Err(_) => return Err("command_timeout"),
            },
            None => resp_rx.await,
        };
        match reply {
            Ok(Ok(val)) => {
                _cleanup.key = None;
                Ok(val)
            }
            Ok(Err(reason)) => {
                _cleanup.key = None;
                Err(reason)
            }
            Err(_) => Err("command_cancelled"),
        }
    }
}

pub async fn control_ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    req: Request,
) -> Response {
    // Reject browser Origin before upgrade (native Machine Agents send no Origin).
    if req.headers().contains_key("origin") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"detail": "Browser origins may not open the machine control channel"})),
        )
            .into_response();
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !state.admission.is_open() {
        // Close with 1012 (Service Restart) so the Machine Agent treats this as a planned update.
        return ws.on_upgrade(|mut socket| async move {
            close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle").await;
        });
    }
    let token_device_id = principal.device_id.clone();
    let owner_id = principal.owner_id;
    // Everything a machine reports travels here, so a revoked token must lose
    // the connection it opened, not only the next one.
    let token = principal
        .token_hash
        .and_then(|_| req.headers().get("x-agents-token")?.to_str().ok())
        .map(|token| token.trim().to_string());
    let revoked = credential_revoked(state.clone(), token);
    let auth_disabled = state.auth.auth_disabled;

    let guard = state.lifecycle.acquire_in_flight();
    ws.on_upgrade(move |socket| async move {
        let _guard = guard;
        handle_control_socket(
            socket,
            state,
            owner_id,
            token_device_id,
            auth_disabled,
            revoked,
        )
        .await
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

/// One connection's life in the catalog: opened, dropped, and the end of the
/// grace after it, each waking every open page. One task, so the close can
/// never land before the open it ends. `dropped` carries when the connection
/// was lost; it is discarded instead when the connection was replaced (the new
/// one owns the row) or this host is stopping (the next process gives every
/// machine a full grace from its own start).
async fn record_machine_link(
    state: AppState,
    owner_id: i64,
    device_id: String,
    connection_id: String,
    dropped: oneshot::Receiver<DateTime<Utc>>,
) {
    let record = async |method: &str, at: DateTime<Utc>| {
        let params = json!({
            "owner_id": owner_id,
            "device_id": device_id,
            "connection_id": connection_id,
            "at": at.to_rfc3339(),
        });
        // A row left open would read as online with nobody there.
        while let Err(err) = state.catalog.call(method, params.clone()).await {
            tracing::warn!(%device_id, method, error = %err, "could not record a machine link");
            if !err.retryable {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    state.utility.funnel.machine_connected();
    record("machine.link.open.v2", Utc::now()).await;
    let Ok(at) = dropped.await else { return };
    record("machine.link.close.v2", at).await;
    announce_lapsed_links(&state).await;
}

/// Nothing else happens when a grace runs out, so this is what turns
/// "Reconnecting" into "Offline" on a page that is already open.
pub async fn announce_lapsed_links(state: &AppState) {
    tokio::time::sleep(Duration::from_secs(LINK_GRACE_SECONDS as u64 + 1)).await;
    let now = json!({"at": Utc::now().to_rfc3339()});
    if let Err(err) = state.catalog.call("machine.link.lapse.v2", now).await {
        tracing::warn!(error = %err, "could not announce lapsed machine links");
    }
}

async fn handle_control_socket(
    mut socket: WebSocket,
    state: AppState,
    owner_id: i64,
    token_device_id: Option<String>,
    auth_disabled: bool,
    revoked: impl Future<Output = ()>,
) {
    let hello_msg = match tokio::time::timeout(
        Duration::from_secs(CONTROL_HELLO_TIMEOUT_SECS),
        socket.recv(),
    )
    .await
    {
        Ok(Some(Ok(Message::Text(txt)))) => txt,
        _ => {
            close_ws(&mut socket, 1008, "Timed out waiting for hello message").await;
            return;
        }
    };

    let hello: Value = match serde_json::from_str::<Value>(&hello_msg) {
        Ok(v) if v.get("type").and_then(Value::as_str) == Some("hello") => v,
        _ => {
            close_ws(&mut socket, 1008, "Expected hello message").await;
            return;
        }
    };

    let hello_device = hello
        .get("device_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hello_machine_name = hello
        .get("machine_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let device_id = match (token_device_id, hello_device, auth_disabled) {
        (Some(tok_dev), Some(h_dev), _) if tok_dev == h_dev => tok_dev,
        (Some(tok_dev), None, _) => tok_dev,
        (None, Some(h_dev), true) => h_dev.to_string(),
        (None, None, true) => hello_machine_name.unwrap_or("test-machine").to_string(),
        _ => {
            close_ws(
                &mut socket,
                CLOSE_UNAUTHORIZED,
                "Device token does not match hello device_id",
            )
            .await;
            return;
        }
    };

    let machine_name = hello_machine_name.unwrap_or(&device_id).to_string();
    let engine_build = hello
        .get("engine_build")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let supports: Vec<String> = hello
        .get("supports")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let provider_models = hello
        .get("provider_models")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let provider_readiness = hello
        .get("provider_readiness")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let yield_if_connected = hello.get("yield").and_then(Value::as_bool) == Some(true);

    let Some((conn_id, mut outbound_rx)) = state
        .control_registry
        .register(
            owner_id,
            device_id.clone(),
            machine_name,
            engine_build,
            supports,
            provider_models,
            provider_readiness,
            yield_if_connected,
        )
        .await
    else {
        close_ws(
            &mut socket,
            CLOSE_DEVICE_TAKEN,
            "another Machine Agent is connected as this machine",
        )
        .await;
        return;
    };

    let lifecycle = state.admission.host_lifecycle_frame();
    let hello_ack = json!({
        "type": "hello_ack",
        "runtime_epoch": state.admission.runtime_epoch,
        "admission": state.admission.admission_str(),
    });
    if socket
        .send(Message::Text(lifecycle.to_string().into()))
        .await
        .is_err()
        || socket
            .send(Message::Text(hello_ack.to_string().into()))
            .await
            .is_err()
    {
        state
            .control_registry
            .unregister(owner_id, &device_id, &conn_id)
            .await;
        return;
    }

    let (dropped, dropped_rx) = oneshot::channel();
    state.lifecycle.spawn_task(record_machine_link(
        state.clone(),
        owner_id,
        device_id.clone(),
        conn_id.clone(),
        dropped_rx,
    ));

    let (preview_tx, preview_rx) = mpsc::channel::<Vec<Value>>(CONTROL_LIVE_PREVIEW_QUEUE_MAX);
    let preview_task = tokio::spawn(run_control_preview_worker(
        state.clone(),
        owner_id,
        device_id.clone(),
        preview_rx,
    ));

    // Applying a report waits on the catalog's writer, and commands and
    // heartbeats must not wait with it. Dropped with the connection: a machine
    // that got no answer reports again on its next one.
    let mut reports = tokio::task::JoinSet::new();
    let mut revoked = std::pin::pin!(revoked);
    let mut drain_rx = state.admission.subscribe_drain();
    let cancel = state.lifecycle.cancel.clone();
    let heartbeat_timeout = Duration::from_secs(CONTROL_HEARTBEAT_TIMEOUT_SECS);
    let send_timeout = Duration::from_secs(CONTROL_WS_SEND_TIMEOUT_SECS);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = tokio::time::timeout(
                    send_timeout,
                    socket.send(Message::Text(state.admission.host_lifecycle_frame().to_string().into())),
                )
                .await;
                let _ = tokio::time::timeout(
                    send_timeout,
                    close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle"),
                )
                .await;
                break;
            }
            _ = drain_rx.changed() => {
                if *drain_rx.borrow() {
                    let _ = tokio::time::timeout(
                        send_timeout,
                        socket.send(Message::Text(state.admission.host_lifecycle_frame().to_string().into())),
                    )
                    .await;
                    let _ = tokio::time::timeout(
                        send_timeout,
                        close_ws(&mut socket, CLOSE_SERVICE_RESTART, "host.lifecycle"),
                    )
                    .await;
                    break;
                }
            }
            () = &mut revoked => {
                let _ = tokio::time::timeout(
                    send_timeout,
                    close_ws(&mut socket, CLOSE_UNAUTHORIZED, "Device token is no longer valid"),
                )
                .await;
                break;
            }
            Some(Ok(ack)) = reports.join_next() => {
                let ack: Value = ack;
                if !matches!(
                    tokio::time::timeout(send_timeout, socket.send(Message::Text(ack.to_string().into()))).await,
                    Ok(Ok(()))
                ) {
                    break;
                }
            }
            outbound = outbound_rx.recv() => {
                match outbound {
                    Some(ControlOutbound::Text(frame)) => {
                        if !matches!(
                            tokio::time::timeout(send_timeout, socket.send(Message::Text(frame.to_string().into()))).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    Some(ControlOutbound::Displaced) => {
                        let _ = tokio::time::timeout(
                            send_timeout,
                            close_ws(&mut socket, CLOSE_DEVICE_TAKEN, "replaced by newer Machine Agent connection"),
                        )
                        .await;
                        break;
                    }
                    None => break,
                }
            }
            inbound = tokio::time::timeout(heartbeat_timeout, socket.recv()) => {
                match inbound {
                    Ok(Some(Ok(Message::Text(txt)))) => {
                        if let Ok(mut val) = serde_json::from_str::<Value>(&txt) {
                            let message_type =
                                val.get("type").and_then(Value::as_str).map(String::from);
                            match message_type.as_deref() {
                                Some("readiness_update") => {
                                    state.control_registry.update_readiness(owner_id, &device_id, &conn_id, val).await;
                                }
                                Some("heartbeat") => {
                                    let ack = json!({
                                        "type": "heartbeat_ack",
                                        "ts": val.get("ts").cloned().unwrap_or_else(|| json!(Utc::now().timestamp_millis())),
                                    });
                                    if !matches!(
                                        tokio::time::timeout(send_timeout, socket.send(Message::Text(ack.to_string().into()))).await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                }
                                Some("ping") => {
                                    let pong = json!({
                                        "type": "pong",
                                        "ts": val.get("ts").cloned().unwrap_or_else(|| json!(Utc::now().timestamp_millis())),
                                    });
                                    if !matches!(
                                        tokio::time::timeout(send_timeout, socket.send(Message::Text(pong.to_string().into()))).await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                }
                                Some("command_result") => {
                                    if let Some(cid) = val
                                        .get("command_id")
                                        .and_then(Value::as_str)
                                        .map(String::from)
                                    {
                                        let late = late_command_result_message(&val);
                                        let waited = state
                                            .control_registry
                                            .resolve_command_result(owner_id, &device_id, &cid, val)
                                            .await;
                                        if let (false, Some(message)) = (waited, late) {
                                            tokio::spawn(apply_late_command_result(
                                                state.clone(),
                                                owner_id,
                                                device_id.clone(),
                                                message,
                                            ));
                                        }
                                    }
                                }
                                Some("runtime_events") => {
                                    let events = val.get_mut("events").and_then(|value| {
                                        if value.is_array() {
                                            Some(std::mem::take(value))
                                        } else {
                                            None
                                        }
                                    });
                                    if let Some(Value::Array(events)) = events {
                                        let valid = (1..=CONTROL_LIVE_PREVIEW_MAX_EVENTS_PER_FRAME)
                                            .contains(&events.len())
                                            && events.iter().all(|event| {
                                                event.as_object().is_some_and(|object| {
                                                    object
                                                        .get("kind")
                                                        .and_then(Value::as_str)
                                                        == Some("progress_signal")
                                                })
                                            });
                                        if valid {
                                            if let Err(err) = preview_tx.try_send(events) {
                                                tracing::debug!(
                                                    device_id = %device_id,
                                                    error = ?err,
                                                    "dropped control live preview frame"
                                                );
                                            }
                                        } else {
                                            tracing::debug!(
                                                device_id = %device_id,
                                                "ignored invalid control live preview frame"
                                            );
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Some(Ok(Message::Binary(bytes)))) => {
                        if let Some((report_id, body)) = machine_report_frame(&bytes) {
                            // The engine waits for an answer before it sends the
                            // next one, so a second is not an engine of ours.
                            if reports.is_empty() {
                                reports.spawn(answer_machine_report(
                                    state.clone(),
                                    owner_id,
                                    device_id.clone(),
                                    report_id,
                                    body.to_vec(),
                                ));
                            }
                        } else if let Some(frame) = crate::control_dispatch::decode_inline_file_frame(&bytes) {
                            state
                                .control_registry
                                .resolve_command_binary(
                                    owner_id,
                                    &device_id,
                                    &frame.command_id,
                                    frame.data,
                                )
                                .await;
                        }
                    }
                    Ok(Some(Ok(Message::Ping(payload)))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => break,
                    Err(_) => {
                        // Silent socket timed out after CONTROL_HEARTBEAT_TIMEOUT_SECS; release slot.
                        close_ws(&mut socket, 1001, "Control channel heartbeat timed out").await;
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    drop(preview_tx);
    preview_task.abort();
    let _ = preview_task.await;
    let held = state
        .control_registry
        .unregister(owner_id, &device_id, &conn_id)
        .await;
    if held && !cancel.is_cancelled() && state.admission.is_open() {
        let _ = dropped.send(Utc::now());
    }
}

async fn answer_machine_report(
    state: AppState,
    owner_id: i64,
    device_id: String,
    report_id: u64,
    body: Vec<u8>,
) -> Value {
    let mut ack = json!({"type": "machine_report_ack", "report_id": report_id});
    match apply_machine_report(&state, owner_id, &device_id, body).await {
        Ok(evidence) => ack["evidence"] = evidence.into(),
        Err(error) => ack["error"] = error.into(),
    }
    ack
}

/// The catalog's view of a command result nothing waited for, or `None` when
/// it must not be applied: a managed-control result whose outcome is
/// indeterminate leaves its operation open rather than settling it.
fn late_command_result_message(frame: &Value) -> Option<Value> {
    let command_id = frame.get("command_id").and_then(Value::as_str)?;
    if command_id.starts_with("managed-control:") {
        let indeterminate = match frame.get("ok").and_then(Value::as_bool) {
            Some(false) => {
                frame
                    .pointer("/error/code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    == Some("command_indeterminate")
            }
            Some(true) => frame
                .get("result")
                .and_then(Value::as_object)
                .is_none_or(|result| !result.contains_key("exit_code")),
            None => false,
        };
        if indeterminate {
            return None;
        }
    }
    let fields = frame.as_object()?;
    Some(Value::Object(
        fields
            .iter()
            .filter(|(key, _)| {
                matches!(
                    key.as_str(),
                    "type" | "command_id" | "ok" | "result" | "error" | "session_id"
                )
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    ))
}

/// A result that arrived after its command stopped waiting settles what the
/// command left behind: its machine control operation, or the input receipt of
/// a send (a Claude Helm send's follow-up names the transcript row it became).
async fn apply_late_command_result(
    state: AppState,
    owner_id: i64,
    device_id: String,
    message: Value,
) {
    let command_id = message
        .get("command_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let payload = json!({"owner_id": owner_id, "device_id": device_id, "message": message});
    match state
        .catalog
        .call("control.command_result.apply.v2", payload)
        .await
    {
        Ok(applied) => {
            // Read outside the macro: inside it `Value` names tracing's trait.
            let matched = applied
                .get("matched")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let match_kind = applied
                .get("match_kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            tracing::debug!(
                device_id = %device_id,
                command_id = %command_id,
                matched,
                match_kind = %match_kind,
                "applied late control command result"
            );
        }
        Err(error) => tracing::warn!(
            device_id = %device_id,
            command_id = %command_id,
            error = ?error,
            "failed to apply late control command result"
        ),
    }
}

async fn run_control_preview_worker(
    state: AppState,
    owner_id: i64,
    device_id: String,
    mut rx: mpsc::Receiver<Vec<Value>>,
) {
    while let Some(events) = rx.recv().await {
        let payload = json!({"events": events, "owner_id": owner_id});
        match state
            .catalog
            .call("session.runtime.apply.v2", payload)
            .await
        {
            Ok(val) => {
                if val.get("forbidden").and_then(Value::as_bool) == Some(true) {
                    tracing::debug!(
                        device_id = %device_id,
                        "control live preview batch rejected: session owner mismatch"
                    );
                    continue;
                }
                if let Some(next_turns) = val.get("console_next_turns").and_then(Value::as_array) {
                    if !next_turns.is_empty() {
                        crate::control_dispatch::trigger_console_next_turns(
                            &state, owner_id, next_turns,
                        )
                        .await;
                    }
                }
                if let Some(previews) = val.get("live_previews").and_then(Value::as_array) {
                    crate::routes_agents::publish_live_previews(&state, owner_id, previews);
                }
            }
            Err(err) => {
                tracing::debug!(
                    device_id = %device_id,
                    error = ?err,
                    "control live preview apply failed"
                );
            }
        }
    }
}

/// Machine-safe projection matching `project_machine_session_delta` and Desktop
/// `SessionProjectionStream.swift` (`session_id` + `source: "runtime_host"` required).
fn project_machine_delta_row(
    row: &Value,
    commit_seq: i64,
    observed_at: &str,
) -> Option<(String, Value)> {
    let cat = row.pointer("/facts/catalog")?;
    let sid = cat.get("session_id").and_then(Value::as_str)?.to_string();
    let card = row.pointer("/facts/card");
    let proj = project_catalog_session_facts(row, commit_seq, observed_at);
    let title = card
        .and_then(|c| c.get("summary_title"))
        .or_else(|| cat.get("summary_title"))
        .or_else(|| cat.get("anchor_title"));
    let title_state = if title.and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        "ready"
    } else {
        "pending"
    };
    let runtime_phase = &proj.session_state.activity.state;
    let display_phase = proj
        .session_state
        .presentation
        .primary
        .as_ref()
        .map(|b| b.key.as_str())
        .unwrap_or(runtime_phase.as_str());
    let delta = json!({
        "session_id": sid,
        "source": "runtime_host",
        "commit_seq": commit_seq,
        "provider": cat.get("provider"),
        "project": cat.get("project"),
        "device_id": cat.get("device_id"),
        "environment": cat.get("environment"),
        "cwd": cat.get("cwd"),
        "git_branch": cat.get("git_branch"),
        "started_at": cat.get("started_at"),
        "ended_at": cat.get("ended_at"),
        "last_activity_at": proj.last_activity_at,
        "timeline_anchor_at": proj.timeline_anchor_at,
        "timeline_title": title,
        "title_state": title_state,
        "runtime_phase": runtime_phase,
        "display_phase": display_phase,
        "user_messages": card.and_then(|c| c.get("user_messages")).or_else(|| cat.get("user_messages")).unwrap_or(&json!(0)),
        "assistant_messages": card.and_then(|c| c.get("assistant_messages")).or_else(|| cat.get("assistant_messages")).unwrap_or(&json!(0)),
        "tool_calls": card.and_then(|c| c.get("tool_calls")).or_else(|| cat.get("tool_calls")).unwrap_or(&json!(0)),
        "session_state": proj.session_state,
        "is_sidechain": cat.get("is_sidechain").and_then(Value::as_bool).unwrap_or(false),
    });
    Some((sid, delta))
}

/// Whether two machine stream rows differ only in `commit_seq`.
///
/// Every catalog commit renumbers every row, top level and inside
/// `session_state`, so comparing whole rows resent the full list on each commit:
/// about 1.2 MB/s per open stream on dogfood, nearly all of it unchanged rows.
fn same_apart_from_commit_seq(previous: &Value, next: &Value) -> bool {
    fn same_object_apart_from_commit_seq(
        previous: &Value,
        next: &Value,
        nested: Option<&str>,
    ) -> bool {
        let (Some(previous), Some(next)) = (previous.as_object(), next.as_object()) else {
            return previous == next;
        };
        previous.len() == next.len()
            && previous.iter().all(|(key, value)| {
                let Some(other) = next.get(key) else {
                    return false;
                };
                if key == "commit_seq" {
                    return true;
                }
                if nested == Some(key.as_str()) {
                    return same_object_apart_from_commit_seq(value, other, None);
                }
                value == other
            })
    }
    same_object_apart_from_commit_seq(previous, next, Some("session_state"))
}

const MAX_SSE_STREAMS_GLOBAL: usize = 64;
const MAX_SSE_STREAMS_PER_OWNER: usize = 16;

#[derive(Debug, Default)]
pub struct SseStreamLimiter {
    counts: std::sync::Mutex<(usize, HashMap<i64, usize>)>,
}

pub struct SseStreamGuard {
    limiter: std::sync::Arc<SseStreamLimiter>,
    owner_id: i64,
}

impl Drop for SseStreamGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.limiter.counts.lock() {
            guard.0 = guard.0.saturating_sub(1);
            if let Some(c) = guard.1.get_mut(&self.owner_id) {
                *c = c.saturating_sub(1);
                if *c == 0 {
                    guard.1.remove(&self.owner_id);
                }
            }
        }
    }
}

impl SseStreamLimiter {
    pub fn try_acquire(self: &std::sync::Arc<Self>, owner_id: i64) -> Option<SseStreamGuard> {
        let mut guard = self.counts.lock().ok()?;
        let owner_count = guard.1.get(&owner_id).copied().unwrap_or(0);
        if guard.0 >= MAX_SSE_STREAMS_GLOBAL || owner_count >= MAX_SSE_STREAMS_PER_OWNER {
            return None;
        }
        guard.0 += 1;
        *guard.1.entry(owner_id).or_insert(0) += 1;
        Some(SseStreamGuard {
            limiter: std::sync::Arc::clone(self),
            owner_id,
        })
    }
}

#[derive(Debug, Deserialize)]
pub struct SessionStreamQuery {
    pub device_id: Option<String>,
    pub days_back: Option<i64>,
    pub limit: Option<i64>,
    pub skip_initial_replay: Option<bool>,
}

pub async fn agent_sessions_stream_handler(
    State(state): State<AppState>,
    Query(query): Query<SessionStreamQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let days_back = query.days_back.unwrap_or(14);
    if !(1..=90).contains(&days_back) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "days_back must be between 1 and 90"})),
        )
            .into_response();
    }
    let limit = query.limit.unwrap_or(40);
    if !(1..=100).contains(&limit) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be between 1 and 100"})),
        )
            .into_response();
    }
    let skip_initial = query.skip_initial_replay.unwrap_or(false);
    let device_id = query.device_id;
    let owner_id = principal.owner_id;

    let Some(sse_guard) = state.sse_limiter.try_acquire(owner_id) else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", "5")],
            Json(json!({"detail": "Too many concurrent session SSE streams"})),
        )
            .into_response();
    };

    let stream = build_session_sse_stream(
        state,
        owner_id,
        device_id,
        days_back,
        limit,
        skip_initial,
        sse_guard,
    );
    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(30))
            .event(Event::default().event("heartbeat").data("{}")),
    );
    let mut resp = sse.into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-limit-cap"),
        HeaderValue::from_static("100"),
    );
    resp
}

fn build_session_sse_stream(
    state: AppState,
    owner_id: i64,
    device_id: Option<String>,
    days_back: i64,
    limit: i64,
    skip_initial: bool,
    sse_guard: SseStreamGuard,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        let _guard = sse_guard;
        let connected = Event::default().event("connected").data(
            json!({
                "source": "runtime_host",
                "stream_epoch": state.admission.runtime_epoch,
                "runtime_epoch": state.admission.runtime_epoch,
                "admission": state.admission.admission_str(),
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

        let mut drain_rx = state.admission.subscribe_drain();
        let cancel = state.lifecycle.cancel.clone();
        // Subscribe BEFORE taking the initial snapshot so no commit is missed between
        // initial read and first wait; fall back to 1s polling only in UDS mode.
        let mut catalog_events = state.catalog.subscribe_events();
        let mut fallback_tick =
            tokio::time::interval(Duration::from_secs(if catalog_events.is_some() {
                SESSION_SSE_FALLBACK_TICK_SECS
            } else {
                SESSION_SSE_UDS_FALLBACK_TICK_SECS
            }));
        fallback_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        fallback_tick.tick().await;

        let mut last_commit_seq: i64 = -1;
        let mut seen: HashMap<String, Value> = HashMap::new();
        let mut first = true;

        loop {
            // Deltas after a catalog commit are push-timed from it; the first
            // read and fallback ticks are not pushes.
            let mut woke_at = None;
            if !first {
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
                    bus_item = async {
                        match catalog_events.as_mut() {
                            Some(stream) => stream.recv().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match bus_item {
                            Some(CatalogStreamItem::Event(ev)) => {
                                let mut should_refresh =
                                    (ev.owner_id.is_none() || ev.owner_id == Some(owner_id))
                                        && ev.commit_seq > last_commit_seq;
                                if let Some(stream) = catalog_events.as_mut() {
                                    loop {
                                        match stream.try_recv() {
                                            CatalogTryRecv::Item(CatalogStreamItem::Event(more)) => {
                                                if (more.owner_id.is_none()
                                                    || more.owner_id == Some(owner_id))
                                                    && more.commit_seq > last_commit_seq
                                                {
                                                    should_refresh = true;
                                                }
                                            }
                                            CatalogTryRecv::Item(CatalogStreamItem::Lagged { .. }) => {
                                                should_refresh = true;
                                            }
                                            CatalogTryRecv::Empty | CatalogTryRecv::Closed => break,
                                        }
                                    }
                                }
                                if !should_refresh {
                                    continue;
                                }
                                woke_at = Some(Instant::now());
                            }
                            Some(CatalogStreamItem::Lagged { .. }) => {}
                            None => break,
                        }
                    }
                    _ = fallback_tick.tick() => {}
                }
            }
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }
            let rpc_params = json!({
                "project": Value::Null,
                "provider": Value::Null,
                "environment": Value::Null,
                "include_test": false,
                "hide_autonomous": true,
                "include_automation": false,
                "include_hidden": false,
                "device_id": device_id,
                "days_back": days_back,
                "limit": limit,
                "offset": 0,
                "owner_id": owner_id,
                "include_state_heads": true,
            });
            if let Ok(snap) = state
                .catalog
                .call("session.timeline.list.v2", rpc_params)
                .await
            {
                let seq = snap
                    .get("commit_seq")
                    .and_then(|v| {
                        v.as_i64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                    })
                    .unwrap_or(0);
                let observed_at = snap
                    .get("observed_at")
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| Utc::now().to_rfc3339());
                if !first && seq <= last_commit_seq {
                    continue;
                }
                last_commit_seq = seq;

                let mut next_seen: HashMap<String, Value> = HashMap::new();
                if let Some(rows) = snap.get("rows").and_then(Value::as_array) {
                    for row in rows {
                        if let Some((sid, delta)) =
                            project_machine_delta_row(row, seq, &observed_at)
                        {
                            next_seen.insert(sid, delta);
                        }
                    }
                }

                let emit = !first || !skip_initial;
                if emit {
                    for (sid, delta) in &next_seen {
                        if !seen
                            .get(sid)
                            .is_some_and(|previous| same_apart_from_commit_seq(previous, delta))
                        {
                            let ev = Event::default()
                                .event("session_delta")
                                .data(delta.to_string());
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                            if let Some(at) = woke_at {
                                state.projectors.record_stream_push(
                                    "machine_sessions",
                                    sid,
                                    at.elapsed(),
                                );
                            }
                        }
                    }
                    for old_sid in seen.keys() {
                        if !next_seen.contains_key(old_sid) {
                            let ev = Event::default().event("session_remove").data(
                                json!({"session_id": old_sid, "source": "runtime_host"})
                                    .to_string(),
                            );
                            if tx.send(Ok(ev)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                seen = next_seen;
                first = false;
            } else if first {
                first = false;
            }
        }
    });
    tokio_stream_from_mpsc(rx)
}

fn tokio_stream_from_mpsc<T>(rx: mpsc::Receiver<T>) -> impl Stream<Item = T> {
    futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    })
}

#[cfg(test)]
impl ControlRegistry {
    /// Connect a fake machine and return every command it is sent.
    pub(crate) async fn connect_fake_machine(
        &self,
        owner_id: i64,
        device_id: &str,
        supports: &[&str],
    ) -> std::sync::Arc<std::sync::Mutex<Vec<Value>>> {
        let ready = json!({"claude": {"state": "ready"}, "codex": {"state": "ready"}});
        let (_connection, mut rx) = self
            .register(
                owner_id,
                device_id.to_string(),
                device_id.to_string(),
                None,
                supports.iter().map(|s| s.to_string()).collect(),
                json!({}),
                ready,
                false,
            )
            .await
            .expect("fake machine connects");
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = received.clone();
        tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                if let ControlOutbound::Text(value) = message {
                    sink.lock().unwrap().push(value);
                }
            }
        });
        received
    }
}

#[cfg(test)]
mod machine_delta_tests {
    use super::same_apart_from_commit_seq;
    use serde_json::json;

    #[test]
    fn a_row_whose_only_change_is_commit_seq_is_not_resent() {
        let previous = json!({
            "session_id": "s1",
            "commit_seq": 10,
            "runtime_phase": "idle",
            "session_state": {"commit_seq": 10, "activity": {"state": "idle"}},
        });
        let renumbered = json!({
            "session_id": "s1",
            "commit_seq": 11,
            "runtime_phase": "idle",
            "session_state": {"commit_seq": 11, "activity": {"state": "idle"}},
        });
        assert!(same_apart_from_commit_seq(&previous, &renumbered));

        let mut changed = renumbered.clone();
        changed["session_state"]["activity"]["state"] = json!("running");
        assert!(!same_apart_from_commit_seq(&previous, &changed));

        let mut retitled = renumbered.clone();
        retitled["runtime_phase"] = json!("running");
        assert!(!same_apart_from_commit_seq(&previous, &retitled));

        let mut extra = renumbered;
        extra["timeline_title"] = json!("new");
        assert!(!same_apart_from_commit_seq(&previous, &extra));
    }
}

#[cfg(test)]
mod late_command_result_tests {
    use super::late_command_result_message;
    use serde_json::json;

    #[test]
    fn a_follow_up_naming_its_row_is_applied_with_only_the_catalog_fields() {
        let frame = json!({
            "type": "command_result",
            "command_id": "managed-control:6b0c0d3e-0000-4000-8000-000000000000:send_text:abc",
            "ok": true,
            "result": {"exit_code": 0, "transcript_event_id": "row-7"},
            "session_id": "6b0c0d3e-0000-4000-8000-000000000000",
            "device_id": "laptop",
        });
        let message = late_command_result_message(&frame).expect("applied");
        assert_eq!(message["result"]["transcript_event_id"], "row-7");
        assert!(message.get("device_id").is_none());
    }

    #[test]
    fn an_indeterminate_managed_control_result_is_not_applied() {
        let no_exit = json!({"command_id": "managed-control:x", "ok": true, "result": {}});
        let indeterminate = json!({
            "command_id": "managed-control:x",
            "ok": false,
            "error": {"code": "command_indeterminate"},
        });
        assert!(late_command_result_message(&no_exit).is_none());
        assert!(late_command_result_message(&indeterminate).is_none());
        let other = json!({"command_id": "op-1", "ok": true, "result": {}});
        assert!(late_command_result_message(&other).is_some());
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;
    #[tokio::test]
    async fn current_connection_alone_can_change_launch_readiness() {
        let registry = ControlRegistry::default();
        let (id, _rx) = registry
            .register(
                1,
                "dev".into(),
                "demo".into(),
                None,
                vec!["claude.turn_start".into()],
                json!({}),
                json!({"claude":{"state":"not_authenticated","remediation":"Sign in"}}),
                false,
            )
            .await
            .unwrap();
        let mut changes = registry.subscribe_readiness();
        let mut connections = registry.subscribe_connect_events();
        let entry = |machine: &ConnectedMachine| {
            crate::routes_workspace::build_machine_directory_entry(
                "dev",
                None,
                Some(machine),
                &Default::default(),
            )
        };
        let update = json!({"provider_readiness":{"claude":{"state":"ready"}},"supports":["claude.turn_start"],"provider_models":{}});
        registry
            .update_readiness(1, "dev", "stale", update.clone())
            .await;
        assert!(changes.try_recv().is_err());
        let before = entry(&registry.get_machine(1, "dev").await.unwrap());
        assert_eq!(before["launch"]["blocked_by"], "providers_not_ready");
        assert_eq!(before["launch"]["providers"], json!([]));
        assert_eq!(
            before["launch"]["unavailable_providers"][0]["remediation"],
            "Sign in"
        );
        registry.update_readiness(1, "dev", &id, update).await;
        assert_eq!(changes.try_recv().unwrap(), 1);
        assert!(connections.try_recv().is_err());
        let after = entry(&registry.get_machine(1, "dev").await.unwrap());
        assert_eq!(after["launch"]["default_provider"], "claude");
        assert_eq!(after["provider_readiness"]["claude"]["state"], "ready");
        let mut machine = registry.get_machine(1, "dev").await.unwrap();
        assert!(check_console_launch(Some(&machine), "claude").is_ok());
        machine.provider_readiness = json!({"claude":{"state":"auth_failed"}});
        assert!(check_console_launch(Some(&machine), "claude").is_ok());
        let refused = &entry(&machine)["launch"];
        assert_eq!(refused["providers"][0]["provider"], "claude");
        assert_eq!(refused["unavailable_providers"][0]["reason"], "auth_failed");
        machine.supports = vec!["CLAUDE.turn_start".into()];
        assert!(check_console_launch(Some(&machine), "claude").is_err());
        assert_eq!(entry(&machine)["launch"]["providers"], json!([]));
        machine.supports.clear();
        machine.provider_readiness = json!({"claude":{"state":"cli_missing"}});
        assert_eq!(
            entry(&machine)["launch"]["unavailable_providers"][0]["reason"],
            "cli_missing"
        );
        assert!(check_console_launch(Some(&machine), "claude").is_err());
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    #[tokio::test]
    async fn a_machine_reports_on_its_connection_until_its_token_is_revoked() {
        let root = std::env::temp_dir().join(format!("longhouse-report-{}", Uuid::new_v4()));
        let tenant = crate::control_dispatch::tests::make_test_tenant(&root, "report");
        let state = tenant.app_state();
        let (revoke, revoked) = oneshot::channel::<()>();
        let revoked = std::sync::Arc::new(std::sync::Mutex::new(Some(revoked)));
        let connect = {
            let state = state.clone();
            move |ws: WebSocketUpgrade| async move {
                let revoked = revoked.lock().unwrap().take().expect("one connection");
                ws.on_upgrade(|socket| async move {
                    let revoked = async { drop(revoked.await) };
                    handle_control_socket(socket, state, 1, None, true, revoked).await;
                })
            }
        };
        let app = axum::Router::new().route("/", axum::routing::get(connect));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let (mut machine, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        machine
            .send(WsMessage::text(r#"{"type":"hello","device_id":"laptop"}"#))
            .await
            .unwrap();
        let report = |id: u64, json: &str| {
            let body = zstd::encode_all(json.as_bytes(), 3).unwrap();
            WsMessage::binary([&[0; 16], &id.to_be_bytes()[..], &body].concat())
        };
        let mut answers = Vec::new();
        for (id, body) in [(1, r#"{"version":"0.1.99"}"#), (2, "[]")] {
            machine.send(report(id, body)).await.unwrap();
            answers.push(loop {
                let message = machine.next().await.unwrap().unwrap();
                let frame: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                if frame["type"] == "machine_report_ack" {
                    break frame;
                }
            });
        }
        assert_eq!(answers[0]["report_id"], 1);
        assert_eq!(answers[0]["evidence"], "no_evidence", "{}", answers[0]);
        assert!(answers[0]["error"].is_null());
        assert_eq!(answers[1]["report_id"], 2);
        assert!(answers[1]["error"].is_string(), "{}", answers[1]);
        let version: String = rusqlite::Connection::open(root.join("report/live.db"))
            .unwrap()
            .query_row(
                "SELECT version FROM live_heartbeat_stamps WHERE device_id = 'laptop'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(version, "0.1.99");

        revoke.send(()).unwrap();
        let close = machine.next().await.unwrap().unwrap();
        assert!(
            matches!(&close, WsMessage::Close(Some(frame)) if u16::from(frame.code) == CLOSE_UNAUTHORIZED),
            "{close:?}"
        );
        server.abort();
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&root);
    }
}
