//! GET /api/timeline/sessions/stream. A batch shares one catalog read.
//! Each subscriber keeps its own baseline, wake queue and delivery state.

use std::collections::HashMap;
use std::convert::Infallible;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::extract::{Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use futures_util::{Stream, StreamExt};
use longhouse_core::state_projector::format_utc;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use super::{
    authorize_browser_caller, now_ms, parse_i64_value, timeline_event_relevant,
    tokio_stream_from_mpsc, utc_now_z, BrowserAuthResult, CatalogWakeSource, WakeSignal,
    SSE_CHANNEL_CAPACITY,
};
use crate::control_channel::{ConnectedMachine, SseStreamGuard};
use crate::http_util::{json_err, str_field};
use crate::routes_auth::credential_revoked;
use crate::AppState;

#[cfg(test)]
mod tests;

const TIMELINE_DEBOUNCE_MS: u64 = 50;
const TIMELINE_HEARTBEAT_SECS: u64 = 30;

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

pub(super) async fn timeline_sessions_stream_handler(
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
