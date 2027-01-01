//! The Runtime Host's live event streams (server-sent events).
//!
//! - Every stream subscribes to `state.catalog.subscribe_events()` (or falls back to a 1 s
//!   tick over UDS) BEFORE taking its first snapshot, tracks `last_commit_seq`, wakes on a
//!   matching `CatalogStreamItem::Event`, and takes a fresh snapshot on
//!   `CatalogStreamItem::Lagged`.
//! - Every stream task selects on both `state.lifecycle.cancel.cancelled()` and
//!   `state.admission.subscribe_drain()`, so dropping a `TenantContext` ends all of them.
//! - Handlers read no environment and keep no process-global tenant state.

mod timeline;
pub(crate) use timeline::TimelineReads;
use timeline::timeline_sessions_stream_handler;

use crate::routes_workspace::fetch_machines_directory_body;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use chrono::Utc;
use futures_util::stream::{Stream, StreamExt};
use longhouse_catalogd::events::{
    CatalogChangeEvent, CatalogEventKind, CatalogEventStream, CatalogStreamItem, CatalogTryRecv,
};

use longhouse_core::state_projector::{format_utc, parse_dt, project_catalog_session_facts};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::control_channel::SseStreamGuard;
use crate::http_util::{json_err, str_field};
use crate::routes_auth::{authenticate_user, credential_revoked, presented_credential};
use crate::routes_utility::require_canary_token;
use crate::routes_workspace::projection::{
    build_session_delta_json, connected_machines_map_for_facts, hex_encode,
    inject_console_control_facts, workspace_revision_for_state, workspace_transcript_revision,
};
use crate::AppState;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const MACHINES_PING_SECS: u64 = 15;
const WORKSPACE_HEARTBEAT_SECS: u64 = 15;
const CANARY_HEARTBEAT_SECS: u64 = 5;
const UDS_FALLBACK_TICK_SECS: u64 = 1;
const SSE_CHANNEL_CAPACITY: usize = 64;

// ---------------------------------------------------------------------------
// Canary markers
// ---------------------------------------------------------------------------

/// Live canary producer observation broadcast on a per-tenant channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryMarker {
    pub session_id: String,
    pub canary_seq: i64,
    pub canary_emitted_at_ms: i64,
    pub server_fanout_at_ms: i64,
    pub pubsub_seq: i64,
}

/// One tenant's canary markers, from ingest to `/api/telemetry/canary-stream`.
pub struct CanaryMarkers {
    tx: broadcast::Sender<CanaryMarker>,
    next_seq: AtomicU64,
}

impl Default for CanaryMarkers {
    fn default() -> Self {
        Self {
            tx: broadcast::channel(256).0,
            next_seq: AtomicU64::new(1),
        }
    }
}

impl CanaryMarkers {
    pub fn publish(&self, session_id: String, canary_seq: i64, canary_emitted_at_ms: i64) {
        // No listener is normal: the stream is only open while a canary runs.
        let _ = self.tx.send(CanaryMarker {
            session_id,
            canary_seq,
            canary_emitted_at_ms,
            server_fanout_at_ms: now_ms(),
            pubsub_seq: self.next_seq.fetch_add(1, Ordering::Relaxed) as i64,
        });
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CanaryMarker> {
        self.tx.subscribe()
    }
}

// ---------------------------------------------------------------------------
// Public Router
// ---------------------------------------------------------------------------

/// Router mounting the real-time SSE endpoints.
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
}

// ---------------------------------------------------------------------------
// Shared Auth, Time, and Catalog Wake Helpers
// ---------------------------------------------------------------------------

/// The caller's owner id, and what they signed in with (a stream ends when it stops resolving).
async fn authorize_browser_caller(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<(i64, Option<String>), Response> {
    let caller = authenticate_user(headers, state).await?;
    let credential = (!caller.auth_disabled)
        .then(|| presented_credential(headers))
        .flatten();
    Ok((caller.owner_id, credential))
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
/// in a single pass so `project_catalog_session_facts` and `build_session_delta_json` only
/// run once per wakeup.
///
/// The signature excludes volatile global `commit_seq` and wall-clock `observed_at`
/// fallbacks so unrelated tenant mutations (e.g. background search/title projector ticks)
/// do not emit spurious `workspace_changed` / `state_delta` frames.
fn project_owned_session_state_delta_with_sig(snap: &OwnedSessionSnapshot) -> (String, Value) {
    let snapshot = &snap.raw_snapshot;
    let row = json!({
        "facts": snapshot.get("legacy_facts").unwrap_or(&json!({})),
        "heads_truncated": snapshot.get("heads_truncated").unwrap_or(&Value::Bool(false)),
        "heads": snapshot.get("heads").unwrap_or(&json!([])),
    });
    let legacy_facts = &row["facts"];
    let proj = project_catalog_session_facts(&row, snap.commit_seq, &snap.observed_at);
    let mut session_payload = build_session_delta_json(
        &snap.effective_session_id,
        legacy_facts,
        &proj,
        &snap.observed_at,
    );
    let workspace_revision = workspace_revision_for_state(
        &snap.effective_session_id,
        snap.commit_seq,
        legacy_facts,
        &proj.session_state,
        proj.last_activity_at.as_deref(),
    );
    let transcript_revision = snap
        .transcript_revision
        .unwrap_or(proj.session_state.transcript.transcript_revision);

    // Mask only global or wall-clock fallbacks. A real card timestamp and
    // the session's runtime_version must still participate in the signature.
    let commit_seq = session_payload["session_state"]["commit_seq"].take();
    let mut saved_fallbacks = Vec::new();
    let has_time = |path: &str| {
        legacy_facts
            .pointer(path)
            .and_then(|v| parse_dt(v, true))
            .is_some()
    };
    if !has_time("/catalog/started_at") {
        if !has_time("/card/started_at") {
            saved_fallbacks.push(("started_at", session_payload["started_at"].take()));
        }
        if !has_time("/card/last_activity_at") && !has_time("/catalog/last_activity_at") {
            for key in ["last_activity_at", "timeline_anchor_at"] {
                saved_fallbacks.push((key, session_payload[key].take()));
            }
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(transcript_revision.to_le_bytes());
    hasher.update(b"|");
    let _ = serde_json::to_writer(Sha256Writer(&mut hasher), &session_payload);
    hasher.update(b"|");
    let _ = serde_json::to_writer(Sha256Writer(&mut hasher), &row["heads"]);
    let sig = hex_encode(&hasher.finalize());

    session_payload["session_state"]["commit_seq"] = commit_seq;
    for (key, value) in saved_fallbacks {
        session_payload[key] = value;
    }
    let mut delta = json!({"transcript_revision": transcript_revision});
    delta["session"] = session_payload;
    delta["workspace_revision"] = workspace_revision;
    (sig, delta)
}

#[cfg(test)]
fn project_owned_session_state_delta(snap: &OwnedSessionSnapshot) -> Value {
    project_owned_session_state_delta_with_sig(snap).1
}

fn timeline_event_relevant(ev: &CatalogChangeEvent, owner_id: i64) -> bool {
    !ev.owner_id.is_some_and(|id| id != owner_id)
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
        Ok(caller) => caller,
        Err(resp) => return resp,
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
    pub preview_kinds: Option<String>,
    pub include_state: Option<bool>,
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

/// How long the changes of a session's workers gather before one
/// `workers_changed` frame names them all. A dozen workers write several times a
/// second between them.
const WORKERS_CHANGED_GATHER: Duration = Duration::from_millis(150);

/// The worker whose transcript this commit moved, when it works for `session_id`.
///
/// It is not a change to that session: nothing of its own state is read or
/// sent, only the worker's id, and the client reads the worker's rows.
fn changed_worker<'a>(
    ev: &'a CatalogChangeEvent,
    owner_id: i64,
    session_id: &str,
) -> Option<&'a str> {
    let works_for_it = ev.kind == CatalogEventKind::TranscriptAppended
        && ev.owner_id.is_none_or(|id| id == owner_id)
        && ev.ancestors.iter().any(|id| id == session_id);
    ev.session_id.as_deref().filter(|_| works_for_it)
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
        Ok(caller) => caller,
        Err(resp) => return resp,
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

        // 1. Emit `connected` + `host_lifecycle`. A client asks for the transcript
        // on `connected`: a change between its read and this attach reaches
        // no event.
        let connected = json!({
            "session_id": session_id,
            "stream_epoch": stream_epoch,
            "server_now_ms": now_ms(),
            "runtime_epoch": state.admission.runtime_epoch,
            "admission": state.admission.admission_str(),
            "transcript_revision": transcript_revision,
        });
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
        let mut changed_workers = std::collections::BTreeSet::<String>::new();
        let workers_due = tokio::time::sleep(WORKERS_CHANGED_GATHER);
        tokio::pin!(workers_due);

        loop {
            if tx.is_closed() || !state.admission.is_open() || cancel.is_cancelled() {
                break;
            }

            let mut matched_kind: Option<&'static str> = None;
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
                () = &mut workers_due, if !changed_workers.is_empty() => {
                    let frame = Event::default().event("workers_changed").data(
                        json!({
                            "session_id": session_id,
                            "worker_session_ids": std::mem::take(&mut changed_workers),
                            "server_now_ms": now_ms(),
                        })
                        .to_string(),
                    );
                    if tx.send(Ok(frame)).await.is_err() {
                        return;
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
                            let gathering = !changed_workers.is_empty();
                            if let Some(id) = changed_worker(&ev, owner_id, &session_id) {
                                changed_workers.insert(id.to_string());
                            }
                            if workspace_event_matches(&ev, owner_id, &session_id)
                                && ev.commit_seq > last_commit_seq
                            {
                                woke_seq = woke_seq.max(ev.commit_seq);
                                matched_kind = Some(change_kind_for_catalog_event(ev.kind));
                                if ev.session_id.as_deref() == Some(session_id.as_str()) {
                                    explicit_session_match = true;
                                }
                            }
                            let (more, lagged) = wake.try_drain_all();
                            if let Some(m) = lagged {
                                lagged_missed = Some(m);
                            }
                            for e in more {
                                if let Some(id) = changed_worker(&e, owner_id, &session_id) {
                                    changed_workers.insert(id.to_string());
                                }
                                if workspace_event_matches(&e, owner_id, &session_id)
                                    && e.commit_seq > last_commit_seq
                                {
                                    woke_seq = woke_seq.max(e.commit_seq);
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
                            if !gathering && !changed_workers.is_empty() {
                                let due = tokio::time::Instant::now() + WORKERS_CHANGED_GATHER;
                                workers_due.as_mut().reset(due);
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
    // Factor 1: X-Canary-Token.
    if let Err(resp) = require_canary_token(req.headers(), &state.utility.config) {
        return resp;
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
    let canary_rx = state.canary_markers.subscribe();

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
// Unit & Integration Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{header, Method, Request as HttpRequest};
    use futures_util::{SinkExt, StreamExt};
    use longhouse_catalogd::events::CatalogEventBus;
    use tokio_tungstenite::tungstenite::Message as TungMessage;
    use tower::ServiceExt;

    use crate::auth::AuthConfig;
    use crate::context::{
        CatalogConfig, HostContext, HostContextConfig, SearchConfig, TenantConfig, TenantContext,
    };
    use crate::normalizer_pool::NormalizerPoolConfig;
    use crate::routes_health::BuildInfo;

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

    pub(super) fn make_tenant(
        root: &Path,
        tenant_id: &str,
        auth: AuthConfig,
    ) -> (TenantContext, AppState, std::path::PathBuf) {
        let dir = root.join(tenant_id);
        std::fs::create_dir_all(&dir).unwrap();
        let objects_root = dir.join("objects-v2");
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&objects_root).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let db_path = dir.join("live.db");
        let cfg = TenantConfig {
            shares_process: false,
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
            utility: crate::routes_utility::UtilityConfig {
                canary_token: Some("secret-canary-tok".to_string()),
                ..Default::default()
            },
            auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
            frontend: crate::routes_frontend::FrontendConfig::default(),
            storage: crate::routes_storage::StorageConfig::default(),
        };
        let tenant = TenantContext::open(test_host(), cfg).unwrap();
        let state = tenant.app_state();
        (tenant, state, db_path)
    }

    pub(super) fn seed_session(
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

    #[tokio::test]
    async fn workspace_and_canary_streams_enforce_owner_isolation_and_cancel_cleanly() {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-streams-owner-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let secret = "test-jwt-secret-streams-123";
        let (_tenant, state, db_path) = make_tenant(
            &tmp,
            "owner-iso",
            AuthConfig {
                auth_disabled: false,
                jwt_secret: Some(secret.to_string()),
                default_owner_id: 1,
                control_plane_auth: false,
            },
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
        let canary_rx = state.canary_markers.subscribe();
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
        state.canary_markers.publish(owner1_canary.clone(), 42, emitted_ms);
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
                ancestors: Vec::new(),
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
            ancestors: Vec::new(),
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
            ancestors: Vec::new(),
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
                ancestors: Vec::new(),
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
    fn workspace_delta_matches_the_get_projection_and_tracks_only_session_changes() {
        let sid = Uuid::new_v4().to_string();
        let mut snap = OwnedSessionSnapshot {
            effective_session_id: sid.clone(),
            commit_seq: 42,
            observed_at: "2026-12-14T20:00:00Z".into(),
            provider: Some("claude".into()),
            transcript_revision: Some(17),
            raw_snapshot: json!({
                "legacy_facts": {
                    "catalog": {
                        "session_id": sid, "provider": "claude", "origin_kind": "console",
                        "started_at": "2026-12-14T19:59:00Z", "permission_mode": "bypass"
                    },
                    "card": {"project": "demo", "device_id": "test"},
                    "console_prompt_preview": "Check the build",
                    "next_turn": {"model": "test-model", "effort": "high"},
                    "provider_facts": [{
                        "kind": "session.permission_mode", "at": "2026-12-14T19:59:10Z",
                        "source_position": 1, "payload": {"permission_mode": "plan"}
                    }],
                    "latest_run": {"id": "run-1", "started_at": "2026-12-14T19:59:00Z"},
                    "runtime": {"runtime_version": 7},
                    "machine_link": {"connected": true, "changed_at": "2026-12-14T19:00:00Z"},
                    "activity_asserted_at": "2026-12-14T19:59:55Z"
                },
                "heads": [{
                    "family": "activity", "session_id": sid, "subject_key": "run:run-1",
                    "source": "claude_hook", "source_epoch": "run-1", "evidence_hash": "abc",
                    "received_at": "2026-12-14T19:59:50Z", "valid_until": "2026-12-14T20:05:00Z",
                    "value": {
                        "authority_class": "provider_runtime", "kind": "running", "raw_kind": "running",
                        "session_id": sid, "provider": "claude", "run_id": "run-1", "source": "claude_hook",
                        "observed_at": "2026-12-14T19:59:50Z", "valid_until": "2026-12-14T20:05:00Z"
                    }
                }]
            }),
        };
        // The timeline head uses the same SessionResponse builder as workspace GET.
        let mut card = crate::routes_workspace::build_timeline_card_from_catalog_row(
            snap.raw_snapshot.clone(),
            snap.commit_seq,
            &snap.observed_at,
            &HashMap::new(),
            None,
        )
        .expect("projected card");
        inject_console_control_facts(&mut snap.raw_snapshot["legacy_facts"], &HashMap::new());
        let (signature, delta) = project_owned_session_state_delta_with_sig(&snap);
        let session = &delta["session"];
        assert_eq!(session["project"], "demo");
        assert_eq!(session["first_user_message"], "Check the build");
        assert_eq!(session["selected_model"], "test-model");
        assert_eq!(session["selected_effort"], "high");
        assert_eq!(session["permission_mode"], "plan");
        assert_eq!(session["confidence"], "live");

        assert_eq!(card["head"]["runtime_version"], 42);
        assert_eq!(session["runtime_version"], 7);
        card["head"]["runtime_version"] = json!(7);
        assert_eq!(session, &card["head"]);

        snap.commit_seq += 1;
        assert_eq!(
            signature,
            project_owned_session_state_delta_with_sig(&snap).0
        );
        snap.raw_snapshot["legacy_facts"]["runtime"]["runtime_version"] = json!(8);
        assert_ne!(
            signature,
            project_owned_session_state_delta_with_sig(&snap).0
        );

        let facts = &mut snap.raw_snapshot["legacy_facts"];
        facts["catalog"]["started_at"] = Value::Null;
        facts["next_turn"] = json!({"model": "other-model", "effort": "low"});
        let (fallback_sig, fallback) = project_owned_session_state_delta_with_sig(&snap);
        assert_eq!(fallback["session"]["selected_model"], "other-model");
        assert_eq!(fallback["session"]["selected_effort"], "low");
        snap.observed_at = "2026-12-14T20:00:01Z".into();
        assert_eq!(
            fallback_sig,
            project_owned_session_state_delta_with_sig(&snap).0
        );
        snap.raw_snapshot["legacy_facts"]["card"]["started_at"] = json!("2026-12-14T19:59:10Z");
        let (card_sig, card_delta) = project_owned_session_state_delta_with_sig(&snap);
        assert_eq!(card_delta["session"]["started_at"], "2026-12-14T19:59:10Z");
        assert_ne!(fallback_sig, card_sig);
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

        // The provider's mode wins over the launch record's, as on the workspace route:
        // two answers for one session made the phone's header flash.
        live.raw_snapshot["legacy_facts"]["catalog"]["permission_mode"] = json!("bypass");
        let launched = project_owned_session_state_delta(&live);
        assert_eq!(launched["session"]["permission_mode"], json!("bypass"));
        live.raw_snapshot["legacy_facts"]["provider_facts"] = json!([{
            "kind": "session.permission_mode",
            "at": "2026-12-14T19:59:10Z",
            "source_position": 1,
            "payload": {"permission_mode": "plan"},
        }]);
        let reported = project_owned_session_state_delta(&live);
        assert_eq!(reported["session"]["permission_mode"], json!("plan"));

        // 1. Pending AskUserQuestion interaction
        let pending_snap = base_snap(json!({
            "id": pause_id,
            "session_id": sid,
            "runtime_key": "run-1",
            "request_key": "internal",
            "reply_transport": "managed_push",
            "response_payload": null,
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
                "request_key": "internal",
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
        let card = crate::routes_workspace::build_timeline_card_from_catalog_row(
            pending_snap.raw_snapshot.clone(),
            pending_snap.commit_seq,
            &pending_snap.observed_at,
            &HashMap::new(),
            None,
        )
        .expect("projected pending question");
        let pause = &sess["runtime_display"]["pause_request"];
        assert_eq!(&card["head"]["runtime_display"]["pause_request"], pause);
        assert_eq!(
            card["head"]["runtime_display"]["detail"],
            "Waiting for your answer."
        );
        assert_eq!(pause["status"], "pending");
        assert_eq!(pause["can_respond"], true);
        assert_eq!(pause["runtime_key"], "run-1");
        assert_eq!(pause["questions"][0]["options"][0]["label"], "Use dnd-kit");
        let fields =
            &schema["components"]["schemas"]["SessionPauseRequestProjectionResponse"]["properties"];
        for key in pause.as_object().unwrap().keys() {
            assert!(fields.get(key).is_some(), "internal pause field: {key}");
        }
        let flat = project_owned_session_state_delta(&base_snap(pause.clone()));
        assert_eq!(&flat["session"]["runtime_display"]["pause_request"], pause);

        // 2. Resolved interaction clears pause_request
        let resolved_snap = base_snap(json!({
            "id": pause_id, "kind": "structured_question", "status": "resolved"
        }));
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
    async fn workspace_sse_announces_an_ingest_with_its_trace() {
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
            ancestors: Vec::new(),
        });
        let mut frames = Vec::new();
        for _ in 0..3 {
            let frame = tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            frames.push(format!("{frame:?}"));
        }
        state.lifecycle.cancel.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(frames[2].contains("ingest"), "{frames:?}");
        // The wake frame carries the envelope's trace for the browser to echo.
        assert!(
            frames[2].contains("trace") && frames[2].contains("37.0"),
            "{frames:?}"
        );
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
            ancestors: Vec::new(),
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(150), stream.next())
                .await
                .is_err(),
            "unchanged GenericMutation must not emit spurious state_delta"
        );

        // A worker's commits name the worker and say nothing of this session,
        // and a burst of them is one frame. Another session's worker is silent.
        for (seq, worker, ancestors) in [
            (101, "worker-a", vec![sid.clone()]),
            (102, "worker-b", vec!["worker-a".to_string(), sid.clone()]),
            (103, "worker-a", vec![sid.clone()]),
            (104, "stranger", vec!["another".to_string()]),
        ] {
            bus.publish(CatalogChangeEvent {
                commit_seq: seq,
                kind: CatalogEventKind::TranscriptAppended,
                owner_id: Some(1),
                session_id: Some(worker.to_string()),
                device_id: None,
                ancestors,
            });
        }
        let workers = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("a worker's commit reaches its parent's stream")
            .unwrap()
            .unwrap();
        let workers = format!("{workers:?}").replace("\\\"", "\"");
        assert!(workers.contains("workers_changed"), "{workers}");
        assert!(
            workers.contains("\"worker_session_ids\":[\"worker-a\",\"worker-b\"]"),
            "{workers}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(400), stream.next())
                .await
                .is_err(),
            "one burst is one frame, and it re-reads nothing of the parent"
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
            ancestors: Vec::new(),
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
