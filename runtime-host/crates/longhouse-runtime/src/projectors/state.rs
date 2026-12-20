//! Per-tenant `ProjectorsRuntimeState`, RAII task lifecycle guard, latency/lag
//! ring buffers, push ring, and health/telemetry snapshots.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use uuid::Uuid;

use crate::catalog_backend::CatalogBackend;
use crate::speed_slos::{
    Histogram, SloLedger, SparseHistogram, CATALOG_WRITER_QUEUE_WAIT_SECONDS, RETENTION_S,
    STREAM_PUSH_SECONDS,
};

use super::apns::{ApnsDeliveryOutcome, ApnsPushRequest};
use super::config::ProjectorsConfig;
use super::telemetry::compute_storage_totals_from_summary;
use super::{
    round1, round2, round3, APNS_QUEUE_CAPACITY, MAX_TITLE_QUEUE_ENTRIES, PUSH_RING_PER_SESSION,
    PUSH_RING_SESSIONS,
};

const TITLE_MAX_CONCURRENCY: usize = 4;
/// Sessions waiting for the render shadow ahead of its sweep; past this the sweep finds them.
const MAX_URGENT_SHADOW_SESSIONS: usize = 1_024;
const MAX_TRACKED_ROUTES: usize = 256;
const MAX_EXEMPLARS: usize = 20;
const LOOP_STALL_THRESHOLD_MS: f64 = 112.0;

// ---------------------------------------------------------------------------
// RAII Task Lifecycle Guard & Per-Tenant ProjectorsRuntimeState
// ---------------------------------------------------------------------------

pub(super) struct TaskCountGuard {
    counter: Arc<AtomicUsize>,
}

impl TaskCountGuard {
    pub(super) fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for TaskCountGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug, Clone, Default)]
struct RouteLatency<H> {
    latency: H,
    error_5xx_count: u64,
    total_ms: f64,
}

#[derive(Debug, Clone)]
struct ExemplarEntry {
    route: Arc<str>,
    status: u16,
    value_ms: f64,
    minute: i64,
}

#[derive(Debug, Clone, Default)]
struct SpeedMinute {
    routes: HashMap<Arc<str>, RouteLatency<SparseHistogram>>,
    lag: SparseHistogram,
    server_paint: SparseHistogram,
    arrival_paint: SparseHistogram,
    stalls: u64,
    exemplars: Vec<ExemplarEntry>,
}

impl SpeedMinute {
    fn record(&mut self, minute: i64, name: Arc<str>, route: &str, elapsed_ms: f64, status: u16) {
        let ms = if elapsed_ms.is_finite() {
            elapsed_ms.max(0.0)
        } else {
            0.0
        };
        let bucket = self.routes.entry(name.clone()).or_default();
        bucket.latency.observe_ms(ms);
        bucket.error_5xx_count += u64::from(status >= 500);
        bucket.total_ms += ms;
        // A window's top requests must also be among their own minute's top requests.
        if ms >= 50.0 {
            let pos = self.exemplars.partition_point(|e| e.value_ms >= ms);
            if pos < MAX_EXEMPLARS {
                self.exemplars.insert(
                    pos,
                    ExemplarEntry {
                        route: if name.as_ref() == route {
                            name
                        } else {
                            Arc::from(route)
                        },
                        status,
                        value_ms: ms,
                        minute,
                    },
                );
                self.exemplars.truncate(MAX_EXEMPLARS);
            }
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct SpeedLedgerState {
    minutes: BTreeMap<i64, Arc<SpeedMinute>>,
    route_names: HashSet<Arc<str>>,
    last_writer_stats: Option<Value>,
    slos: SloLedger,
}

impl SpeedLedgerState {
    fn minute(&mut self, minute: i64) -> &mut SpeedMinute {
        while self
            .minutes
            .first_key_value()
            .is_some_and(|(&t, _)| t <= minute - RETENTION_S)
        {
            self.minutes.pop_first();
        }
        Arc::make_mut(self.minutes.entry(minute).or_default())
    }
}

/// Bounded LRU-by-session ring buffer storing recent stream & APNs pushes.
#[derive(Debug, Default)]
struct SessionPushRing {
    order: VecDeque<String>,
    by_session: HashMap<String, VecDeque<Value>>,
}

impl SessionPushRing {
    fn push(&mut self, session_id: &str, entry: Value) {
        if let Some(ring) = self.by_session.get_mut(session_id) {
            if ring.len() >= PUSH_RING_PER_SESSION {
                ring.pop_front();
            }
            ring.push_back(entry);
            if let Some(pos) = self.order.iter().position(|id| id == session_id) {
                self.order.remove(pos);
            }
            self.order.push_back(session_id.to_string());
            return;
        }
        while self.by_session.len() >= PUSH_RING_SESSIONS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_session.remove(&oldest);
            } else {
                break;
            }
        }
        let mut ring = VecDeque::with_capacity(PUSH_RING_PER_SESSION);
        ring.push_back(entry);
        self.by_session.insert(session_id.to_string(), ring);
        self.order.push_back(session_id.to_string());
    }

    fn get(&self, session_id: &str) -> Vec<Value> {
        self.by_session
            .get(session_id)
            .map(|ring| ring.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone)]
pub(super) struct CachedApnsToken {
    pub(super) jwt: String,
    pub(super) expires_at_unix: i64,
}

#[derive(Debug, Default)]
pub(super) struct TitleRuntimeState {
    pub(super) enqueued_sessions: VecDeque<String>,
    pub(super) enqueued_set: HashSet<String>,
    pub(super) fallback_applied_order: VecDeque<String>,
    pub(super) fallback_applied_set: HashSet<String>,
    pub(super) scheduled_workers: usize,
    pub(super) scheduled_workers_peak: usize,
    pub(super) relay_unconfigured_until: Option<Instant>,
    pub(super) last_catalog_health: Option<Value>,
    pub(super) titles_completed: u64,
    pub(super) titles_failed: u64,
    pub(super) titles_fallback_applied: u64,
}

#[derive(Debug, Clone)]
pub(super) struct StorageTelemetryState {
    pub(super) catalog_summary: Option<Value>,
    pub(super) disk_bytes: Option<u64>,
    pub(super) disk_files: Option<u64>,
    pub(super) objects_dir_bytes: Option<u64>,
    pub(super) sqlite_bytes: Option<u64>,
    pub(super) refreshed_at_unix: Option<i64>,
    pub(super) refreshed_at_mono: Option<Instant>,
    pub(super) last_error: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct IoLedgerState {
    pub(super) envelopes: u64,
    pub(super) source_bytes: u64,
    pub(super) stored_bytes: u64,
    pub(super) wire_bytes: u64,
    pub(super) coalesced_preview_frames: u64,
    pub(super) samples: VecDeque<Value>,
}

/// Per-tenant runtime state for all background projectors, APNs queue, speed
/// ledger, title health, storage telemetry, and IO ledger.
///
/// Contains ZERO process-global state and holds NO references back to
/// `TenantContext`, `TenantLifecycle`, or `AppState` (guaranteeing zero `Arc`
/// drop cycles).
pub struct ProjectorsRuntimeState {
    config: ProjectorsConfig,
    start_id: String,
    started_at_unix: i64,
    active_tasks: Arc<AtomicUsize>,
    pub(super) speed: Mutex<SpeedLedgerState>,
    pushes: Mutex<SessionPushRing>,
    pub(super) titles: Mutex<TitleRuntimeState>,
    pub(super) title_wake: Notify,
    urgent_shadow: Mutex<BTreeSet<String>>,
    pub(super) shadow_wake: Notify,
    pub(super) storage_telemetry: Mutex<Option<StorageTelemetryState>>,
    pub(super) io_ledger: Mutex<IoLedgerState>,
    apns_tx: mpsc::Sender<ApnsPushRequest>,
    pub(super) apns_rx: Mutex<Option<mpsc::Receiver<ApnsPushRequest>>>,
    pub(super) apns_token_cache: Mutex<Option<CachedApnsToken>>,
    apns_sent_total: AtomicU64,
    apns_failed_total: AtomicU64,
    apns_dropped_full_total: AtomicU64,
    apns_dropped_closed_total: AtomicU64,
}

impl ProjectorsRuntimeState {
    pub fn new(config: ProjectorsConfig) -> Self {
        let (apns_tx, apns_rx) = mpsc::channel(APNS_QUEUE_CAPACITY);
        let start_id = Uuid::new_v4().simple().to_string()[..12].to_string();
        Self {
            config,
            start_id,
            started_at_unix: Utc::now().timestamp(),
            active_tasks: Arc::new(AtomicUsize::new(0)),
            speed: Mutex::new(SpeedLedgerState::default()),
            pushes: Mutex::new(SessionPushRing::default()),
            titles: Mutex::new(TitleRuntimeState::default()),
            title_wake: Notify::new(),
            urgent_shadow: Mutex::new(BTreeSet::new()),
            shadow_wake: Notify::new(),
            storage_telemetry: Mutex::new(None),
            io_ledger: Mutex::new(IoLedgerState::default()),
            apns_tx,
            apns_rx: Mutex::new(Some(apns_rx)),
            apns_token_cache: Mutex::new(None),
            apns_sent_total: AtomicU64::new(0),
            apns_failed_total: AtomicU64::new(0),
            apns_dropped_full_total: AtomicU64::new(0),
            apns_dropped_closed_total: AtomicU64::new(0),
        }
    }

    pub fn config(&self) -> &ProjectorsConfig {
        &self.config
    }

    /// Number of currently running tenant-scoped projector tasks.
    pub fn active_task_count(&self) -> usize {
        self.active_tasks.load(Ordering::Acquire)
    }

    pub(super) fn acquire_task_guard(&self) -> TaskCountGuard {
        TaskCountGuard::new(Arc::clone(&self.active_tasks))
    }

    /// Record one `/api/` request under its route template (or `UNMATCHED_ROUTE`).
    pub fn record_request_latency(&self, method: &str, route: &str, elapsed_ms: f64, status: u16) {
        self.record_request_at(Utc::now().timestamp(), method, route, elapsed_ms, status);
    }

    pub(super) fn record_request_at(
        &self,
        now_unix: i64,
        method: &str,
        route: &str,
        elapsed_ms: f64,
        status: u16,
    ) {
        let minute = (now_unix / 60) * 60;

        let mut speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());
        speed
            .slos
            .observe_request(now_unix, method, route, status, elapsed_ms);
        // Share template strings across minutes and cap distinct names per tenant.
        let key = if speed.route_names.len() >= MAX_TRACKED_ROUTES
            && !speed.route_names.contains(route)
        {
            "other"
        } else {
            route
        };
        let name = speed.route_names.get(key).cloned().unwrap_or_else(|| {
            let name: Arc<str> = Arc::from(key);
            speed.route_names.insert(name.clone());
            name
        });
        speed
            .minute(minute)
            .record(minute, name, route, elapsed_ms, status);
    }

    /// Record one Tokio timer wake lag measurement (in milliseconds).
    pub fn record_event_loop_lag_ms(&self, lag_ms: f64) {
        self.record_lag_at(Utc::now().timestamp(), lag_ms);
    }

    pub(super) fn record_lag_at(&self, now_unix: i64, lag_ms: f64) {
        let clamped = if lag_ms.is_finite() && lag_ms >= 0.0 {
            lag_ms
        } else {
            0.0
        };
        let mut speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());
        let row = speed.minute(now_unix - now_unix.rem_euclid(60));
        row.lag.observe_ms(clamped);
        row.stalls += u64::from(clamped >= LOOP_STALL_THRESHOLD_MS);
    }

    /// Count one latency sample toward every speed SLO that takes it.
    pub fn record_speed_sample(&self, metric: &str, labels: &[(&str, &str)], ms: f64) {
        let now_unix = Utc::now().timestamp();
        let mut speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());
        speed.slos.observe(now_unix, metric, labels, ms);
        if metric == crate::speed_slos::TIMELINE_PAINT_SECONDS {
            let row = speed.minute(now_unix - now_unix.rem_euclid(60));
            if labels.contains(&("hop", "arrival")) {
                row.arrival_paint.observe_ms(ms);
            } else if labels.contains(&("hop", "server")) {
                row.server_paint.observe_ms(ms);
            }
        }
    }

    /// One SSE frame for `session_id` handed to its stream, `elapsed` after
    /// the catalog wake behind it.
    pub fn record_stream_push(&self, stream: &str, session_id: &str, elapsed: Duration) {
        let push_ms = elapsed.as_secs_f64() * 1000.0;
        self.record_speed_sample(STREAM_PUSH_SECONDS, &[("stream", stream)], push_ms);
        let written_at_ms = Utc::now().timestamp_millis();
        let entry = json!({
            "stream": stream,
            "push_ms": round1(push_ms),
            "published_at_ms": written_at_ms - elapsed.as_millis() as i64,
            "written_at_ms": written_at_ms,
        });
        let mut pushes = self.pushes.lock().unwrap_or_else(|e| e.into_inner());
        pushes.push(session_id, entry);
    }

    /// Keep the newest catalog writer stats, and count the queue waits since
    /// the previous poll toward the SLOs. catalogd's counts are cumulative
    /// since it opened, so the first poll is only a baseline and a restarted
    /// catalogd counts whole.
    pub(super) fn record_writer_stats(&self, stats: Value) {
        let queue_waits = |s: &Value| -> Vec<u64> {
            s.pointer("/histograms/queue_wait/counts")
                .and_then(Value::as_array)
                .map(|counts| counts.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default()
        };
        let process = |s: &Value| (s.get("pid").cloned(), s.get("runtime_boot_id").cloned());
        let mut guard = self.speed.lock().unwrap_or_else(|e| e.into_inner());
        let speed = &mut *guard;
        if let Some(previous) = &speed.last_writer_stats {
            let mut waits = queue_waits(&stats);
            if process(previous) == process(&stats) {
                for (n, before) in waits.iter_mut().zip(queue_waits(previous)) {
                    *n = n.saturating_sub(before);
                }
            }
            speed.slos.add_counts(
                Utc::now().timestamp(),
                CATALOG_WRITER_QUEUE_WAIT_SECONDS,
                &[],
                &waits,
            );
        }
        speed.last_writer_stats = Some(stats);
    }

    /// The selfcheck's `speed` verdict over the last hour.
    pub fn speed_selfcheck(&self) -> Value {
        let speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());
        speed.slos.selfcheck(Utc::now().timestamp())
    }

    pub(super) fn record_apns_push_outcome(&self, req: &ApnsPushRequest, outcome: &ApnsDeliveryOutcome) {
        if outcome.accepted {
            self.apns_sent_total.fetch_add(1, Ordering::Relaxed);
        } else {
            self.apns_failed_total.fetch_add(1, Ordering::Relaxed);
        }
        let Some(sid) = req.session_id.as_deref().filter(|s| !s.trim().is_empty()) else {
            return;
        };
        let entry = json!({
            "stream": format!("apns:{}", req.push_type.as_str()),
            "environment": req.environment.as_str(),
            "accepted": outcome.accepted,
            "status_code": outcome.status_code,
            "reason": outcome.reason,
            "unregistered": outcome.unregistered,
            "written_at_ms": Utc::now().timestamp_millis(),
        });
        let mut pushes = self.pushes.lock().unwrap_or_else(|e| e.into_inner());
        pushes.push(sid, entry);
    }

    /// Bounded per-tenant push log for `GET /api/agents/observability/sessions/{session_id}/pushes`.
    pub fn recent_pushes(&self, session_id: &str) -> Vec<Value> {
        let pushes = self.pushes.lock().unwrap_or_else(|e| e.into_inner());
        pushes.get(session_id)
    }

    /// Bounded per-tenant push log with optional catalogd fallback when the local
    /// in-memory ring has no entries for `session_id` (e.g. immediately after restart).
    pub async fn recent_pushes_with_catalog_fallback(
        &self,
        catalog: &CatalogBackend,
        session_id: &str,
    ) -> Vec<Value> {
        let local = self.recent_pushes(session_id);
        if !local.is_empty() {
            return local;
        }
        if let Ok(resp) = catalog
            .call(
                "notification.session.pushes.list.v2",
                json!({ "session_id": session_id, "limit": PUSH_RING_PER_SESSION }),
            )
            .await
        {
            if let Some(arr) = resp.get("pushes").and_then(Value::as_array) {
                return arr.iter().take(PUSH_RING_PER_SESSION).cloned().collect();
            }
        }
        Vec::new()
    }

    /// Non-blocking enqueue onto the tenant's bounded APNs push queue.
    /// Returns `false` if the queue is full (never blocks request handlers).
    ///
    /// Rules for whatever produces a request (the attention policy is not built
    /// in this host yet): the server owns one attention projection and clients
    /// never re-derive eligibility. One buzz per human decision: only when the
    /// user can act now (blocked, needs an answer, plus one reminder after 15
    /// minutes); `needs_user` alone is usually the provider's normal idle prompt
    /// and is not an alerting state. Time Sensitive (`time_sensitive`) is
    /// opt-in and reserved for blocked and needs-answer; never a critical alert.
    /// Presence suppresses, absence only permits (never proof the user is away),
    /// and terminal focus and iOS background presence are never inferred. Every
    /// suppressed or queued decision writes a `notification_events` row with the
    /// reason. Each event class has its own debounce stamp: sharing one caused
    /// cross-suppression between blocked and long-run pushes. Session attention
    /// and ops alerts never share a channel.
    pub fn enqueue_apns_push(&self, req: ApnsPushRequest) -> bool {
        match self.apns_tx.try_send(req) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.apns_dropped_full_total.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.apns_dropped_closed_total
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// Record a session needing title reconciliation and wake the title loop.
    pub fn record_title_enqueue(&self, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() {
            return;
        }
        {
            let mut guard = self.titles.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.enqueued_set.contains(sid) {
                while guard.enqueued_sessions.len() >= MAX_TITLE_QUEUE_ENTRIES {
                    if let Some(evicted) = guard.enqueued_sessions.pop_front() {
                        guard.enqueued_set.remove(&evicted);
                    } else {
                        break;
                    }
                }
                guard.enqueued_sessions.push_back(sid.to_string());
                guard.enqueued_set.insert(sid.to_string());
            }
        }
        self.title_wake.notify_one();
    }

    /// Ask the render shadow to take a session ahead of its sweep: ingest
    /// committed a witnessed envelope the timeline does not serve yet.
    pub fn request_render_shadow(&self, session_id: &str) {
        {
            let mut urgent = self.urgent_shadow.lock().unwrap_or_else(|e| e.into_inner());
            if urgent.len() < MAX_URGENT_SHADOW_SESSIONS {
                urgent.insert(session_id.to_string());
            }
        }
        self.shadow_wake.notify_one();
    }

    /// Take up to `limit` sessions ingest asked the render shadow for.
    pub(crate) fn take_urgent_shadow_sessions(&self, limit: usize) -> Vec<String> {
        let mut urgent = self.urgent_shadow.lock().unwrap_or_else(|e| e.into_inner());
        let taken: Vec<String> = urgent.iter().take(limit).cloned().collect();
        for session_id in &taken {
            urgent.remove(session_id);
        }
        taken
    }

    /// Record committed transcript envelope IO counters for the per-tenant IO ledger.
    pub fn record_ingest_io(&self, source_bytes: u64, stored_bytes: u64, wire_bytes: u64) {
        let mut io = self.io_ledger.lock().unwrap_or_else(|e| e.into_inner());
        io.envelopes = io.envelopes.saturating_add(1);
        io.source_bytes = io.source_bytes.saturating_add(source_bytes);
        io.stored_bytes = io.stored_bytes.saturating_add(stored_bytes);
        io.wire_bytes = io.wire_bytes.saturating_add(wire_bytes);
    }

    /// The in-process half of `GET /api/speed`: the ledger, request routes, the
    /// ingest hop, the event loop, exemplars and catalog writer timings. The
    /// route adds what it measures elsewhere (machine ship, web
    /// vitals, the canary). Default `"1h"` window.
    pub fn speed_snapshot(&self) -> Value {
        self.speed_snapshot_for_window("1h")
    }

    /// Snapshot matching `GET /api/speed` (`SpeedResponse`) for `"1h"`, `"24h"`, or `"7d"`.
    pub fn speed_snapshot_for_window(&self, window: &str) -> Value {
        self.speed_snapshot_at(window, Utc::now().timestamp_millis())
    }

    pub(super) fn speed_snapshot_at(&self, window: &str, now_ms: i64) -> Value {
        let (norm_window, window_seconds): (&str, i64) = match window {
            "24h" => ("24h", 24 * 3_600),
            "7d" => ("7d", 7 * 24 * 3_600),
            _ => ("1h", 3_600),
        };
        let speed = self.speed.lock().unwrap_or_else(|e| e.into_inner());

        let now = now_ms / 1000;
        // Take the same cut of the SLO and route ledgers. Merge the histograms
        // outside the lock so a week-long query does not hold up new requests.
        // As in SloLedger, one hour covers this minute and the preceding 59.
        let rows: Vec<_> = speed
            .minutes
            .range((now - window_seconds + 1)..=now)
            .map(|(&minute, row)| (minute, row.clone()))
            .collect();
        let slos = speed.slos.rows(now, window_seconds).0;
        let writer_stats = speed.last_writer_stats.clone();
        drop(speed);

        let oldest_minute = rows.first().map(|(minute, _)| *minute);
        let newest_minute = rows.last().map(|(minute, _)| *minute);
        let minutes = rows.len() as i64;
        let divisor_minutes = minutes.max(1) as f64;
        let mut routes: HashMap<&str, RouteLatency<Histogram>> = HashMap::new();
        let mut lag = Histogram::default();
        let mut stalls = 0;
        let mut server_paint = Histogram::default();
        let mut arrival_paint = Histogram::default();
        let mut slowest: Vec<&ExemplarEntry> = Vec::new();
        let mut ingest = Histogram::default();
        for (_, row) in &rows {
            row.lag.merge_into(&mut lag);
            row.server_paint.merge_into(&mut server_paint);
            row.arrival_paint.merge_into(&mut arrival_paint);
            stalls += row.stalls;
            slowest.extend(&row.exemplars);
            for (name, part) in &row.routes {
                let bucket = routes.entry(name.as_ref()).or_default();
                part.latency.merge_into(&mut bucket.latency);
                bucket.error_5xx_count += part.error_5xx_count;
                bucket.total_ms += part.total_ms;
                if name.contains("envelopes") || name.as_ref() == "ingest" {
                    part.latency.merge_into(&mut ingest);
                }
            }
        }
        let slowest_first =
            |a: &&ExemplarEntry, b: &&ExemplarEntry| b.value_ms.total_cmp(&a.value_ms);
        if slowest.len() > MAX_EXEMPLARS {
            slowest.select_nth_unstable_by(MAX_EXEMPLARS, slowest_first);
            slowest.truncate(MAX_EXEMPLARS);
        }
        slowest.sort_by(slowest_first);

        // Build per-route rows sorted busiest-first (capped at 25).
        let mut all_routes: Vec<Value> = Vec::with_capacity(routes.len());
        let mut total_req_n: u64 = 0;
        let mut total_req_s: f64 = 0.0;

        for (route_name, bucket) in routes {
            let total_count = bucket.latency.n();
            let p50 = bucket.latency.reported_ms(0.50);
            let p95 = bucket.latency.reported_ms(0.95);
            let p99 = bucket.latency.reported_ms(0.99);
            let err_pct = round2(100.0 * (bucket.error_5xx_count as f64) / (total_count as f64));
            let total_s = round1(bucket.total_ms / 1000.0);
            total_req_n = total_req_n.saturating_add(total_count);
            total_req_s += bucket.total_ms / 1000.0;
            all_routes.push(json!({
                "route": route_name,
                "method": "ANY",
                "n": total_count,
                "rate_per_min": round3((total_count as f64) / divisor_minutes),
                "error_pct": err_pct,
                "p50_ms": p50,
                "p95_ms": p95,
                "p99_ms": p99,
                "total_s": total_s,
            }));
        }
        all_routes.sort_by(|a, b| {
            b.get("n")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .cmp(&a.get("n").and_then(Value::as_u64).unwrap_or(0))
        });
        all_routes.truncate(25);

        let event_loop = json!({
            "n": lag.n(),
            "p50_ms": lag.reported_ms(0.50),
            "p95_ms": lag.reported_ms(0.95),
            "p99_ms": lag.reported_ms(0.99),
            "stalls": stalls,
            "stall_ms": LOOP_STALL_THRESHOLD_MS.round() as i64,
        });

        let exemplars: Vec<Value> = slowest.into_iter().map(|e| {
            json!({
                "metric": "http_request_seconds",
                "labels": {"route": e.route.as_ref(), "status_class": format!("{}xx", e.status/100)},
                "value_ms": round2(e.value_ms),
                "ref_kind": "route",
                "ref_id": e.route.as_ref(),
                "minute": e.minute,
            })
        }).collect();

        let hop = |name: &str, title: &str, source: &str, samples: &Histogram, note: &str| {
            json!({
                "hop": name,
                "title": title,
                "source": source,
                "n": samples.n(),
                "p50_ms": samples.reported_ms(0.50),
                "p95_ms": samples.reported_ms(0.95),
                "p99_ms": samples.reported_ms(0.99),
                "diagnostic": false,
                "note": note,
            })
        };
        let write_path = [hop(
            "ingest_request",
            "Ingest request",
            "runtime_http_request_ms",
            &ingest,
            "transcript upload, receive to response",
        )];
        let read_path = [
            hop(
                "server_paint",
                "Server write to paint",
                "timeline_paint_seconds{hop=server}",
                &server_paint,
                "network and browser, clock skew corrected",
            ),
            hop(
                "arrival_paint",
                "Arrival to paint",
                "timeline_paint_seconds{hop=arrival}",
                &arrival_paint,
                "browser clock only",
            ),
        ];

        let catalog_writer = match &writer_stats {
            Some(stats) => {
                let writer = stats.get("writer").unwrap_or(stats);
                json!({
                    "available": true,
                    "depth": writer.get("depth"),
                    "max_depth": writer.get("max_depth"),
                    "peak_depth": writer.get("peak_depth"),
                    "active_label": writer.get("active_label"),
                    "active_age_ms": writer.get("active_age_ms"),
                    "rejected_busy": writer.get("rejected_busy"),
                    "expired_before_execution": writer.get("expired_before_execution"),
                    "accepting": writer.get("accepting"),
                    "queue_wait": { "n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null },
                    "exec": { "n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null },
                    "labels": [],
                })
            }
            None => json!({
                "available": false,
                "depth": Value::Null,
                "max_depth": Value::Null,
                "peak_depth": Value::Null,
                "active_label": Value::Null,
                "active_age_ms": Value::Null,
                "rejected_busy": Value::Null,
                "expired_before_execution": Value::Null,
                "accepting": Value::Null,
                "queue_wait": { "n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null },
                "exec": { "n": 0, "p50_ms": Value::Null, "p95_ms": Value::Null, "p99_ms": Value::Null },
                "labels": [],
            }),
        };

        json!({
            "slos": slos,
            "window": norm_window,
            "window_seconds": window_seconds,
            "generated_at_ms": now_ms,
            "ledger": {
                "available": true,
                "start_id": self.start_id,
                "oldest_minute": oldest_minute,
                "newest_minute": newest_minute,
                "minutes": minutes,
                "window_minutes": minutes,
            },
            "write_path": write_path,
            "read_path": read_path,
            "route_groups": [{
                "id": "runtime",
                "title": "Runtime requests",
                "description": "In-process request latency tracked by longhouse-runtime.",
                "n": total_req_n,
                "rate_per_min": round3((total_req_n as f64) / divisor_minutes),
                "total_s": round1(total_req_s),
                "routes": all_routes,
            }],
            "event_loop": event_loop,
            "exemplars": exemplars,
            "catalog_writer": catalog_writer,
        })
    }

    /// Snapshot matching `GET /api/agents/observability/checks/session_titles`
    /// (`ProductHealthCheckSummaryResponse`).
    pub fn title_health_snapshot(&self) -> Value {
        self.title_health_snapshot_for_window("15m")
    }

    pub fn title_health_snapshot_for_window(&self, window: &str) -> Value {
        let generated_at = Utc::now().to_rfc3339();
        let guard = self.titles.lock().unwrap_or_else(|e| e.into_inner());
        let relay_unconfigured = guard
            .relay_unconfigured_until
            .is_some_and(|until| Instant::now() < until);

        if let Some(off_reason) = self.config.title_generation_off_reason(relay_unconfigured) {
            return json!({
                "check": "session_titles",
                "verdict": "ok",
                "coverage": "full",
                "window": window,
                "generated_at": generated_at,
                "headline": "Session titles are off here; titles fall back to the first prompt.",
                "signals": {
                    "titles_off_reason": off_reason,
                    "fallback_titles_applied": guard.titles_fallback_applied,
                    "scheduled_workers": guard.scheduled_workers,
                    "scheduled_workers_peak": guard.scheduled_workers_peak,
                    "worker_limit": TITLE_MAX_CONCURRENCY,
                },
            });
        }

        let Some(health) = guard.last_catalog_health.as_ref() else {
            return json!({
                "check": "session_titles",
                "verdict": "unknown",
                "coverage": "none",
                "window": window,
                "generated_at": generated_at,
                "headline": "Session title dependency has not reported yet.",
                "signals": {
                    "scheduled_workers": guard.scheduled_workers,
                    "scheduled_workers_peak": guard.scheduled_workers_peak,
                    "worker_limit": TITLE_MAX_CONCURRENCY,
                },
            });
        };

        let deps = health.get("dependencies").and_then(Value::as_array);
        let Some(dependencies) = deps.filter(|d| !d.is_empty()) else {
            return json!({
                "check": "session_titles",
                "verdict": "unknown",
                "coverage": "none",
                "window": window,
                "generated_at": generated_at,
                "headline": "Session title dependency has not reported yet.",
                "signals": {
                    "scheduled_workers": guard.scheduled_workers,
                    "scheduled_workers_peak": guard.scheduled_workers_peak,
                    "worker_limit": TITLE_MAX_CONCURRENCY,
                },
            });
        };

        let blocked = health
            .get("blocked_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let opened = health
            .get("open_dependencies")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let open_deps: Vec<&Value> = dependencies
            .iter()
            .filter(|d| d.get("state").and_then(Value::as_str).unwrap_or("") != "healthy")
            .collect();
        let open_availability = open_deps
            .iter()
            .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("availability"))
            .count();
        let open_authentication = open_deps
            .iter()
            .filter(|d| d.get("failure_class").and_then(Value::as_str) == Some("authentication"))
            .count();
        let open_unclassified = open_deps
            .len()
            .saturating_sub(open_availability + open_authentication);
        let terminal = health
            .get("terminal_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let pending = health
            .get("pending_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let overdue = health
            .get("overdue_sessions")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let degraded = health.get("status").and_then(Value::as_str) == Some("degraded");

        let (verdict, headline) = if opened > 0 {
            (
                "degraded",
                format!(
                    "Session title generation is degraded; {blocked} session{} blocked.",
                    if blocked == 1 { "" } else { "s" }
                ),
            )
        } else if terminal > 0 {
            (
                "degraded",
                format!(
                    "Session title generation has {terminal} terminal obligation{}.",
                    if terminal == 1 { "" } else { "s" }
                ),
            )
        } else if degraded {
            let msg = if overdue > 0 {
                format!(
                    "Session title generation is behind; {overdue} obligation{} overdue.",
                    if overdue == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "Session title generation is behind; {pending} obligation{} pending.",
                    if pending == 1 { "" } else { "s" }
                )
            };
            ("degraded", msg)
        } else {
            (
                "ok",
                "Session title generation dependency is healthy.".to_string(),
            )
        };

        json!({
            "check": "session_titles",
            "verdict": verdict,
            "coverage": "full",
            "window": window,
            "generated_at": generated_at,
            "headline": headline,
            "signals": {
                "open_dependencies": opened,
                "open_availability_dependencies": open_availability,
                "open_authentication_dependencies": open_authentication,
                "open_unclassified_dependencies": open_unclassified,
                "blocked_sessions": blocked,
                "pending_sessions": pending,
                "overdue_sessions": overdue,
                "terminal_sessions": terminal,
                "terminal_shared_failure_sessions": health.get("terminal_shared_failure_sessions").and_then(Value::as_i64).unwrap_or(0),
                "oldest_pending_age_seconds": health.get("oldest_pending_age_seconds").cloned().unwrap_or(Value::Null),
                "oldest_overdue_age_seconds": health.get("oldest_overdue_age_seconds").cloned().unwrap_or(Value::Null),
                "backlog_degraded_after_seconds": health.get("backlog_degraded_after_seconds").and_then(Value::as_i64).unwrap_or(0),
                "scheduled_workers": guard.scheduled_workers,
                "scheduled_workers_peak": guard.scheduled_workers_peak,
                "closing_clients": 0,
                "worker_limit": TITLE_MAX_CONCURRENCY,
                "titles_completed": guard.titles_completed,
                "titles_failed": guard.titles_failed,
            },
        })
    }

    /// Cached storage telemetry snapshot for health, admission ceiling, and metrics.
    pub fn storage_telemetry_snapshot(&self) -> Option<Value> {
        let guard = self
            .storage_telemetry
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let st = guard.as_ref()?;
        let fresh_window = Duration::from_secs(
            self.config
                .storage_telemetry_interval_secs
                .saturating_mul(2)
                .max(2),
        );
        let fresh = st
            .refreshed_at_mono
            .is_some_and(|t| t.elapsed() <= fresh_window)
            && st.catalog_summary.is_some();

        let (objects_total_bytes, history_source_bytes) = st
            .catalog_summary
            .as_ref()
            .map(compute_storage_totals_from_summary)
            .unwrap_or((None, None));
        let total_stored_bytes =
            objects_total_bytes.map(|obj_b| obj_b.saturating_add(st.disk_bytes.unwrap_or(0)));

        Some(json!({
            "fresh": fresh,
            "refreshed_at_unix": st.refreshed_at_unix,
            "last_error": st.last_error,
            "disk_bytes": st.disk_bytes,
            "disk_files": st.disk_files,
            "objects_dir_bytes": st.objects_dir_bytes,
            "sqlite_bytes": st.sqlite_bytes,
            "total_stored_bytes": total_stored_bytes,
            "total_bytes": total_stored_bytes.or(st.disk_bytes),
            "history_source_bytes": history_source_bytes,
            "summary": st.catalog_summary,
        }))
    }

    /// Per-tenant IO ledger snapshot (ingest counters + latest & bounded recent samples).
    pub fn io_ledger_snapshot(&self) -> Value {
        let io = self.io_ledger.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "ingest": {
                "envelopes": io.envelopes,
                "source_bytes": io.source_bytes,
                "stored_bytes": io.stored_bytes,
                "wire_bytes": io.wire_bytes,
                "coalesced_preview_frames": io.coalesced_preview_frames,
            },
            "total": io.samples.len(),
            "sample_count": io.samples.len(),
            "latest": io.samples.back().cloned().unwrap_or(Value::Null),
            "samples": io.samples.iter().cloned().collect::<Vec<_>>(),
            "apns": {
                "sent_total": self.apns_sent_total.load(Ordering::Relaxed),
                "failed_total": self.apns_failed_total.load(Ordering::Relaxed),
                "dropped_full_total": self.apns_dropped_full_total.load(Ordering::Relaxed),
                "dropped_closed_total": self.apns_dropped_closed_total.load(Ordering::Relaxed),
            },
        })
    }
}
