//! Path-keyed scheduler for daemon shipping work.
//!
//! Ensures at most one in-flight task per session file path while allowing
//! bounded concurrency across unrelated files. Ready work is weighted so live
//! watcher events get more slots without starving retry/scan work.

use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ready-work priority, ordered from highest urgency to lowest.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum WorkPriority {
    Live,
    Retry,
    Scan,
}

const FAIR_SEQUENCE: [WorkPriority; 3] =
    [WorkPriority::Live, WorkPriority::Retry, WorkPriority::Scan];
const RECENT_SCAN_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1_000;

/// Per-priority concurrency cap for Live work. Live can always burst up to
/// this number even when backlog work is hot.
pub const LIVE_IN_FLIGHT_CAP: usize = 8;

/// Number of `max_in_flight` slots reserved for Live work. Retry+Scan combined
/// cannot take more than `max_in_flight - LIVE_RESERVED` slots, so a backlog
/// burst (e.g. reconciliation scan after a long sleep) cannot drain all worker
/// slots and stall live shipping. On hosts where `max_in_flight` is smaller
/// than `LIVE_RESERVED`, Retry+Scan still get one slot so they can drain.
const LIVE_RESERVED: usize = LIVE_IN_FLIGHT_CAP;

/// Concurrency budget shared by the Retry and Scan lanes.
///
/// Retry and Scan share sixteen background slots. The Runtime Host's explicit
/// backpressure and the live-latency guard still shrink archive request sizes,
/// but do not reduce this concurrency budget. At eight, an import from a fast
/// link kept about 5.6 envelopes in flight and shipped about 40 MB/s while the
/// host could take more. In-flight data must be at least bandwidth x RTT
/// (1 Gbit/s at 158 ms is about 20 MB), so stop-and-wait backfill ran far
/// below link speed; `SCAN_IN_FLIGHT_CAP` below is tied to this constant
/// because raising only one of the two lanes does nothing. Going from 8 to 16
/// (with the host's catalog RPC gate 8 to 32 and two repair workers per lane)
/// gave about 30% more per uploader on the import bench, run-to-run spread about
/// 15%. One uploader tops out near 40 MB/s of transcript at about 34 ms of CPU
/// per MB, so one core ships about 30 MB/s.
pub const BACKLOG_CAP: usize = 16;
const SCAN_IN_FLIGHT_CAP: usize = BACKLOG_CAP;

/// Live capacity plus the full backlog budget. CPU count remains useful for
/// local worker pools, but must not prevent an ordinary laptop from holding
/// both reservations in flight.
pub const SHIPPING_IN_FLIGHT_CAP: usize = LIVE_IN_FLIGHT_CAP + BACKLOG_CAP;

pub fn shipping_max_in_flight(workers: usize) -> usize {
    workers.max(SHIPPING_IN_FLIGHT_CAP)
}
#[cfg(test)]
const LIVE_LATENCY_WARN_MS: u64 = 5_000;
#[cfg(test)]
const LIVE_LATENCY_SLA_MS: u64 = 10_000;
#[cfg(test)]
const LIVE_ENQUEUE_CRITICAL_MS: u64 = 2_000;
#[cfg(test)]
const LIVE_ENQUEUE_WARN_MS: u64 = 1_000;
#[cfg(test)]
const LIVE_PRESSURE_COOLDOWN: Duration = Duration::from_secs(30);
#[cfg(test)]
const LIVE_PRESSURE_CRITICAL_COOLDOWN: Duration = Duration::from_secs(60);

/// Archive replay request size controller. The lane starts conservatively,
/// shrinks hard under host pressure, and expands only when the direct Runtime
/// Host timing signals are comfortably below the interactive-write target.
pub const ARCHIVE_BATCH_TARGET_MIN_BYTES: u64 = 64 * 1024;
pub const ARCHIVE_BATCH_TARGET_BASE_BYTES: u64 = 256 * 1024;

const BACKPRESSURE_DEFAULT_COOLDOWN: Duration = Duration::from_secs(5);
const BACKPRESSURE_MAX_COOLDOWN: Duration = Duration::from_secs(60);

/// Archive-pressure limiter for the backlog (Retry+Scan) lane.
///
/// What it still controls: how large an archive replay request may be, and
/// whether a huge remaining range is eligible at all. Both react to the two
/// signals the Runtime Host actually sends — explicit archive-admission
/// backpressure (with its retry-after window) and observed live-lane p95
/// latency — each of which opens a cooldown that decays on its own.
///
/// What it no longer controls: backlog concurrency. See `BACKLOG_CAP`.
pub struct AdaptiveLimiter {
    state: Mutex<AdaptiveLimiterState>,
}

#[derive(Debug)]
struct AdaptiveLimiterState {
    total_backpressure: u64,
    last_backpressure_retry_after_ms: Option<u64>,
    backpressure_cooldown_until: Option<Instant>,
    last_live_latency_p95_ms: Option<u64>,
    last_live_enqueue_to_job_p95_ms: Option<u64>,
    live_pressure_cooldown_until: Option<Instant>,
}

/// Snapshot of limiter state for engine status JSON / flight recorder.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LimiterSnapshot {
    pub current_cap: usize,
    pub pressure_state: &'static str,
    pub huge_range_eligible: bool,
    pub huge_range_suppressed_reason: Option<&'static str>,
    pub archive_target_batch_bytes: u64,
    pub live_latency_guard_state: &'static str,
    pub last_live_latency_p95_ms: Option<u64>,
    pub last_live_enqueue_to_job_p95_ms: Option<u64>,
    pub live_pressure_cooldown_remaining_ms: Option<u64>,
    pub total_backpressure: u64,
    pub last_backpressure_retry_after_ms: Option<u64>,
    pub backpressure_cooldown_remaining_ms: Option<u64>,
}

/// Snapshot of scheduler pressure for engine status JSON / local health.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SchedulerSnapshot {
    pub max_in_flight: usize,
    pub live_reserved: usize,
    pub live_in_flight_cap: usize,
    pub backlog_cap: usize,
    pub ready_live: usize,
    pub ready_retry: usize,
    pub ready_scan: usize,
    pub in_flight_live: usize,
    pub in_flight_retry: usize,
    pub in_flight_scan: usize,
    pub ready_backlog: usize,
    pub in_flight_backlog: usize,
    pub ready_retry_bytes: u64,
    pub ready_scan_bytes: u64,
    pub in_flight_retry_bytes: u64,
    pub in_flight_scan_bytes: u64,
    pub ready_backlog_bytes: u64,
    pub in_flight_backlog_bytes: u64,
}

impl AdaptiveLimiter {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(AdaptiveLimiterState {
                total_backpressure: 0,
                last_backpressure_retry_after_ms: None,
                backpressure_cooldown_until: None,
                last_live_latency_p95_ms: None,
                last_live_enqueue_to_job_p95_ms: None,
                live_pressure_cooldown_until: None,
            }),
        })
    }

    pub fn current_cap(&self) -> usize {
        BACKLOG_CAP
    }

    /// Feed an explicit Runtime Host archive-admission backpressure signal:
    /// the host rejected reconstructable backlog work before write execution.
    /// Remember the retry-after window and shrink archive requests until it
    /// expires.
    pub fn observe_backpressure(&self, retry_after: Option<Duration>) {
        let now = Instant::now();
        let retry_after = retry_after
            .unwrap_or(BACKPRESSURE_DEFAULT_COOLDOWN)
            .min(BACKPRESSURE_MAX_COOLDOWN);
        let retry_after_ms = retry_after.as_millis().min(u128::from(u64::MAX)) as u64;
        let mut state = self.state.lock();
        state.total_backpressure = state.total_backpressure.saturating_add(1);
        state.last_backpressure_retry_after_ms = Some(retry_after_ms);
        state.backpressure_cooldown_until = now.checked_add(retry_after);
        tracing::info!(
            target: "longhouse_engine::adaptive_limiter",
            retry_after_ms,
            "archive backpressure observed; archive requests cooled down"
        );
    }
    pub fn reset_backpressure_cooldown(&self) {
        self.state.lock().backpressure_cooldown_until = None;
    }

    /// Feed the live-lane SLA guard. Archive work should consume only leftover
    /// capacity; when live p95 degrades, cut archive pressure before waiting
    /// for host backpressure.
    #[cfg(test)]
    pub fn observe_live_latency(
        &self,
        latency_p95_ms: Option<u64>,
        enqueue_to_job_p95_ms: Option<u64>,
    ) {
        if latency_p95_ms.is_none() && enqueue_to_job_p95_ms.is_none() {
            return;
        }

        let now = Instant::now();
        let mut state = self.state.lock();
        state.last_live_latency_p95_ms = latency_p95_ms;
        state.last_live_enqueue_to_job_p95_ms = enqueue_to_job_p95_ms;

        let latency_warn = latency_p95_ms.is_some_and(|value| value >= LIVE_LATENCY_WARN_MS);
        let latency_critical = latency_p95_ms.is_some_and(|value| value >= LIVE_LATENCY_SLA_MS);
        let enqueue_warn = enqueue_to_job_p95_ms.is_some_and(|value| value >= LIVE_ENQUEUE_WARN_MS);
        let enqueue_critical =
            enqueue_to_job_p95_ms.is_some_and(|value| value >= LIVE_ENQUEUE_CRITICAL_MS);

        if !(latency_warn || enqueue_warn) {
            return;
        }

        let critical = latency_critical || enqueue_critical;
        let cooldown = if critical {
            LIVE_PRESSURE_CRITICAL_COOLDOWN
        } else {
            LIVE_PRESSURE_COOLDOWN
        };
        state.live_pressure_cooldown_until = now.checked_add(cooldown);

        tracing::info!(
            target: "longhouse_engine::adaptive_limiter",
            live_latency_p95_ms = ?latency_p95_ms,
            live_enqueue_to_job_p95_ms = ?enqueue_to_job_p95_ms,
            critical,
            "live lane latency guard reduced archive pressure"
        );
    }

    fn huge_range_policy(
        state: &AdaptiveLimiterState,
        now: Instant,
    ) -> (bool, &'static str, Option<&'static str>) {
        if state
            .live_pressure_cooldown_until
            .is_some_and(|until| until > now)
        {
            return (
                false,
                "live_latency_pressure",
                Some("live_latency_pressure"),
            );
        }
        if state
            .backpressure_cooldown_until
            .is_some_and(|until| until > now)
        {
            return (
                false,
                "backpressure_cooldown",
                Some("backpressure_cooldown"),
            );
        }
        (true, "normal", None)
    }

    #[cfg(test)]
    pub fn huge_range_eligible(&self) -> bool {
        let state = self.state.lock();
        let (eligible, _, _) = Self::huge_range_policy(&state, Instant::now());
        eligible
    }

    fn archive_target_batch_bytes_for_state(state: &AdaptiveLimiterState, now: Instant) -> u64 {
        // Either cooldown means the host just told us to back off, so shrink
        // to the minimum until it expires. Both windows decay on their own,
        // which is the property the old EWMA branch lacked: one backpressure
        // event pinned the batch size to the minimum for the life of the
        // process, because nothing could ever lower the EWMA again.
        if state
            .live_pressure_cooldown_until
            .is_some_and(|until| until > now)
            || state
                .backpressure_cooldown_until
                .is_some_and(|until| until > now)
        {
            return ARCHIVE_BATCH_TARGET_MIN_BYTES;
        }
        ARCHIVE_BATCH_TARGET_BASE_BYTES
    }

    #[cfg(test)]
    pub fn archive_target_batch_bytes(&self) -> u64 {
        let state = self.state.lock();
        Self::archive_target_batch_bytes_for_state(&state, Instant::now())
    }

    pub fn snapshot(&self) -> LimiterSnapshot {
        let state = self.state.lock();
        let now = Instant::now();
        let (huge_range_eligible, pressure_state, huge_range_suppressed_reason) =
            Self::huge_range_policy(&state, now);
        let archive_target_batch_bytes = Self::archive_target_batch_bytes_for_state(&state, now);
        let remaining = |until: Option<Instant>| {
            until.and_then(|until| {
                until
                    .checked_duration_since(now)
                    .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
            })
        };
        let live_pressure_cooldown_remaining_ms = remaining(state.live_pressure_cooldown_until);
        LimiterSnapshot {
            current_cap: BACKLOG_CAP,
            pressure_state,
            huge_range_eligible,
            huge_range_suppressed_reason,
            archive_target_batch_bytes,
            live_latency_guard_state: if live_pressure_cooldown_remaining_ms.is_some() {
                "pressure"
            } else {
                "healthy"
            },
            last_live_latency_p95_ms: state.last_live_latency_p95_ms,
            last_live_enqueue_to_job_p95_ms: state.last_live_enqueue_to_job_p95_ms,
            live_pressure_cooldown_remaining_ms,
            total_backpressure: state.total_backpressure,
            last_backpressure_retry_after_ms: state.last_backpressure_retry_after_ms,
            backpressure_cooldown_remaining_ms: remaining(state.backpressure_cooldown_until),
        }
    }
}

/// One unit of daemon work keyed to a single file path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PathJob {
    pub path: PathBuf,
    pub provider: &'static str,
    pub priority: WorkPriority,
    pub observation: ObservationTrace,
}

/// Timing metadata for the code path that noticed work before a ship job ran.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservationTrace {
    pub source: &'static str,
    pub observed_at_ms: i64,
    pub latest_observed_at_ms: Option<i64>,
    pub wake_received_at_ms: Option<i64>,
    /// When the job was (last) queued to run.
    pub enqueued_at_ms: i64,
    /// When the scheduler first took this observation. Kept when the path is
    /// re-queued, so `enqueued_at_ms - admitted_at_ms` is the time the bytes
    /// waited on this file's previous job (one job runs per file, and the
    /// Runtime Host accepts a source's ranges only in order) or a local retry.
    pub admitted_at_ms: Option<i64>,
    pub session_id: Option<String>,
    pub turn_id: Option<String>,
    pub wake_reason: Option<String>,
    pub file_len_hint: Option<u64>,
}

impl ObservationTrace {
    pub(crate) fn merge_for_retry(&mut self, candidate: Self) {
        if should_replace_observation(self, &candidate) {
            *self = candidate;
        }
    }
}

#[derive(Clone, Debug)]
struct ReadyJob {
    provider: &'static str,
    priority: WorkPriority,
    observation: ObservationTrace,
    estimated_bytes: Option<u64>,
}

#[derive(Clone, Debug)]
struct InFlightJob {
    provider: &'static str,
    priority: WorkPriority,
    observation: ObservationTrace,
    estimated_bytes: Option<u64>,
    rerun_priority: Option<WorkPriority>,
    rerun_observation: Option<ObservationTrace>,
    rerun_estimated_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct FairQueueKey {
    /// `false` for prioritized continuations so they sort ahead of normal entries.
    not_prioritized: bool,
    /// Newer timestamps sort first.
    observed_at_desc: Reverse<i64>,
    /// Deterministic tie-breaker when timestamps match.
    path: PathBuf,
}

#[derive(Default)]
struct ProviderQueueBucket {
    ordered: BTreeSet<FairQueueKey>,
    keys: HashMap<PathBuf, FairQueueKey>,
}

impl ProviderQueueBucket {
    fn insert(&mut self, path: PathBuf, observed_at_ms: i64, prioritized: bool) {
        let key = FairQueueKey {
            not_prioritized: !prioritized,
            observed_at_desc: Reverse(observed_at_ms),
            path: path.clone(),
        };
        if let Some(previous) = self.keys.insert(path, key.clone()) {
            self.ordered.remove(&previous);
        }
        self.ordered.insert(key);
    }

    fn pop_first(&mut self) -> Option<PathBuf> {
        let key = self.ordered.pop_first()?;
        self.keys.remove(&key.path);
        Some(key.path)
    }

    fn remove(&mut self, path: &Path) {
        if let Some(previous) = self.keys.remove(path) {
            self.ordered.remove(&previous);
        }
    }

    fn is_empty(&self) -> bool {
        self.ordered.is_empty()
    }
}

/// Newest-first within each provider (with prioritized continuations ahead of
/// normal entries), round-robin across whichever providers currently have work.
#[derive(Default)]
struct ProviderFairQueue {
    queues: BTreeMap<&'static str, ProviderQueueBucket>,
    rotation: VecDeque<&'static str>,
}

impl ProviderFairQueue {
    fn push(&mut self, provider: &'static str, path: PathBuf, observed_at_ms: i64) {
        let queue = self.queues.entry(provider).or_default();
        if queue.is_empty() {
            self.rotation.push_back(provider);
        }
        queue.insert(path, observed_at_ms, false);
    }

    fn pop_front(&mut self) -> Option<PathBuf> {
        while let Some(provider) = self.rotation.pop_front() {
            let (path, still_active) = match self.queues.get_mut(provider) {
                Some(queue) => {
                    let path = queue.pop_first();
                    (path, !queue.is_empty())
                }
                None => (None, false),
            };

            if still_active {
                self.rotation.push_back(provider);
            } else {
                self.queues.remove(provider);
            }

            if path.is_some() {
                return path;
            }
        }
        None
    }

    /// Put a continuation ahead of later work from the same provider while
    /// leaving that provider's global rotation position unchanged.
    fn prioritize_within_provider(
        &mut self,
        provider: &'static str,
        path: &Path,
        observed_at_ms: i64,
    ) {
        let queue = self.queues.entry(provider).or_default();
        queue.insert(path.to_path_buf(), observed_at_ms, true);
        if !self.rotation.contains(&provider) {
            self.rotation.push_back(provider);
        }
    }

    fn remove(&mut self, provider: &'static str, path: &Path) {
        let emptied = match self.queues.get_mut(provider) {
            Some(queue) => {
                queue.remove(path);
                queue.is_empty()
            }
            None => false,
        };
        if emptied {
            self.queues.remove(provider);
            self.rotation.retain(|candidate| candidate != &provider);
        }
    }
}

/// Bounded scheduler that dedupes work by file path.
pub struct PathScheduler {
    max_in_flight: usize,
    fairness_cursor: usize,
    ready_live: VecDeque<PathBuf>,
    ready_retry: ProviderFairQueue,
    ready_scan_recent: ProviderFairQueue,
    ready_scan_old: ProviderFairQueue,
    ready_jobs: HashMap<PathBuf, ReadyJob>,
    in_flight: HashMap<PathBuf, InFlightJob>,
    limiter: Arc<AdaptiveLimiter>,
}

impl PathScheduler {
    #[cfg(test)]
    pub fn new(max_in_flight: usize) -> Self {
        Self::with_limiter(max_in_flight, AdaptiveLimiter::new())
    }

    pub fn with_limiter(max_in_flight: usize, limiter: Arc<AdaptiveLimiter>) -> Self {
        Self {
            max_in_flight: max_in_flight.max(1),
            fairness_cursor: 0,
            ready_live: VecDeque::new(),
            ready_retry: ProviderFairQueue::default(),
            ready_scan_recent: ProviderFairQueue::default(),
            ready_scan_old: ProviderFairQueue::default(),
            ready_jobs: HashMap::new(),
            in_flight: HashMap::new(),
            limiter,
        }
    }

    /// Enqueue work for a path.
    ///
    /// If the path is already queued, the highest-priority source wins.
    /// If the path is already in flight, a rerun is recorded for completion.
    #[cfg(test)]
    pub fn enqueue(&mut self, path: PathBuf, provider: &'static str, priority: WorkPriority) {
        self.enqueue_observed(path, provider, priority, "unspecified", now_ms());
    }

    /// Enqueue work with the source/timestamp that first observed it.
    pub fn enqueue_observed(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        priority: WorkPriority,
        observation_source: &'static str,
        observed_at_ms: i64,
    ) {
        self.enqueue_observed_with_estimated_bytes(
            path,
            provider,
            priority,
            observation_source,
            observed_at_ms,
            None,
        );
    }

    pub fn enqueue_observed_with_estimated_bytes(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        priority: WorkPriority,
        observation_source: &'static str,
        observed_at_ms: i64,
        estimated_bytes: Option<u64>,
    ) {
        let observation = ObservationTrace {
            source: observation_source,
            observed_at_ms,
            latest_observed_at_ms: None,
            wake_received_at_ms: None,
            enqueued_at_ms: now_ms(),
            admitted_at_ms: None,
            session_id: None,
            turn_id: None,
            wake_reason: None,
            file_len_hint: None,
        };
        self.enqueue_observation_with_estimated_bytes(
            path,
            provider,
            priority,
            observation,
            estimated_bytes,
        );
    }

    /// Enqueue work observed through a coalesced filesystem watcher batch.
    pub fn enqueue_observed_window(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        priority: WorkPriority,
        observation_source: &'static str,
        observed_at_ms: i64,
        latest_observed_at_ms: i64,
    ) {
        let observation = ObservationTrace {
            source: observation_source,
            observed_at_ms,
            latest_observed_at_ms: Some(latest_observed_at_ms.max(observed_at_ms)),
            wake_received_at_ms: None,
            enqueued_at_ms: now_ms(),
            admitted_at_ms: None,
            session_id: None,
            turn_id: None,
            wake_reason: None,
            file_len_hint: None,
        };
        self.enqueue_observation(path, provider, priority, observation);
    }

    pub fn enqueue_observation(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        priority: WorkPriority,
        observation: ObservationTrace,
    ) {
        self.enqueue_observation_with_estimated_bytes(path, provider, priority, observation, None);
    }

    pub fn enqueue_observation_with_estimated_bytes(
        &mut self,
        path: PathBuf,
        provider: &'static str,
        priority: WorkPriority,
        mut observation: ObservationTrace,
        estimated_bytes: Option<u64>,
    ) {
        observation.enqueued_at_ms = now_ms();
        observation
            .admitted_at_ms
            .get_or_insert(observation.enqueued_at_ms);
        let urgent_managed_wake =
            priority == WorkPriority::Live && observation.source == "wake_socket";
        if let Some(ready) = self.ready_jobs.get_mut(&path) {
            let mut reposition_from = None;
            let mut reposition_same_lane = None;
            if priority < ready.priority {
                reposition_from = Some((ready.provider, ready.priority));
                ready.priority = priority;
                ready.observation = observation;
                ready.estimated_bytes = estimated_bytes;
            } else if priority == ready.priority
                && should_replace_observation(&ready.observation, &observation)
            {
                let previous_observed_at_ms = ready.observation.observed_at_ms;
                ready.observation = observation;
                if estimated_bytes.is_some() {
                    ready.estimated_bytes = estimated_bytes;
                }
                if urgent_managed_wake
                    || (priority != WorkPriority::Live
                        && ready.observation.observed_at_ms != previous_observed_at_ms)
                {
                    reposition_same_lane = Some(ready.provider);
                }
            } else if estimated_bytes.is_some() {
                ready.estimated_bytes = estimated_bytes;
            }
            if let Some((provider, previous_priority)) = reposition_from {
                self.remove_ready_path(provider, &path, previous_priority);
                self.push_ready_path(path, priority, urgent_managed_wake);
            } else if let Some(provider) = reposition_same_lane {
                if priority != WorkPriority::Live {
                    self.remove_ready_path(provider, &path, priority);
                }
                self.push_ready_path(path, priority, urgent_managed_wake);
            }
            return;
        }

        if let Some(in_flight) = self.in_flight.get_mut(&path) {
            in_flight.rerun_priority = merge_priority(in_flight.rerun_priority, Some(priority));
            if estimated_bytes.is_some() {
                in_flight.rerun_estimated_bytes = estimated_bytes;
            }
            match in_flight.rerun_observation.as_mut() {
                Some(current) if should_replace_observation(current, &observation) => {
                    *current = observation;
                }
                None => {
                    in_flight.rerun_observation = Some(observation);
                }
                Some(_) => {}
            }
            return;
        }

        self.ready_jobs.insert(
            path.clone(),
            ReadyJob {
                provider,
                priority,
                observation,
                estimated_bytes,
            },
        );
        self.push_ready_path(path, priority, urgent_managed_wake);
    }

    /// Return the next job that can start, respecting both the configured
    /// in-flight concurrency cap and a simple weighted round-robin policy.
    pub fn pop_launchable(&mut self) -> Option<PathJob> {
        if self.in_flight_count(WorkPriority::Live) < LIVE_IN_FLIGHT_CAP {
            if let Some(job) = self.pop_ready_queue(WorkPriority::Live) {
                return Some(job);
            }
        }

        if self.in_flight.len() >= self.max_in_flight {
            return None;
        }

        for step in 0..FAIR_SEQUENCE.len() {
            let idx = (self.fairness_cursor + step) % FAIR_SEQUENCE.len();
            let priority = FAIR_SEQUENCE[idx];
            if !self.can_launch_priority(priority) {
                continue;
            }
            if let Some(job) = self.pop_ready_queue(priority) {
                self.fairness_cursor = (idx + 1) % FAIR_SEQUENCE.len();
                return Some(job);
            }
        }

        None
    }

    /// Return live work only. Used while a foreground session is active so
    /// reconciliation and retry work cannot steal launch slots between polls.
    pub fn pop_launchable_live(&mut self) -> Option<PathJob> {
        if self.in_flight_count(WorkPriority::Live) < LIVE_IN_FLIGHT_CAP {
            return self.pop_ready_queue(WorkPriority::Live);
        }
        None
    }

    /// Mark a path as completed. If the path was re-enqueued while running, or
    /// the task requests a follow-up pass, the path is queued again.
    pub fn complete(&mut self, path: &Path, task_rerun: Option<WorkPriority>) {
        let Some(in_flight) = self.in_flight.remove(path) else {
            return;
        };

        if let Some(priority) = merge_priority(in_flight.rerun_priority, task_rerun) {
            let prioritize_scan_continuation = in_flight.priority == WorkPriority::Scan
                && priority == WorkPriority::Scan
                && task_rerun == Some(WorkPriority::Scan);
            let observation = in_flight.rerun_observation.unwrap_or(in_flight.observation);
            let estimated_bytes = in_flight
                .rerun_estimated_bytes
                .or(in_flight.estimated_bytes);
            self.enqueue_observation_with_estimated_bytes(
                path.to_path_buf(),
                in_flight.provider,
                priority,
                observation,
                estimated_bytes,
            );
            if prioritize_scan_continuation {
                let observed_at_ms = self.ready_jobs[path].observation.observed_at_ms;
                self.scan_queue_for(path).prioritize_within_provider(
                    in_flight.provider,
                    path,
                    observed_at_ms,
                );
            }
        }
    }

    /// Transfer a coalesced observation to the daemon's deferred retry without
    /// scheduling another job before the retry deadline.
    pub fn complete_without_rerun(&mut self, path: &Path) -> Option<ObservationTrace> {
        self.in_flight.remove(path)?.rerun_observation
    }

    pub fn has_in_flight(&self) -> bool {
        !self.in_flight.is_empty()
    }

    pub fn has_path(&self, path: &Path) -> bool {
        self.ready_jobs.contains_key(path) || self.in_flight.contains_key(path)
    }

    pub fn has_pending_work(&self) -> bool {
        !self.ready_jobs.is_empty() || !self.in_flight.is_empty()
    }

    pub fn has_pending_priority(&self, priority: WorkPriority) -> bool {
        self.ready_jobs.values().any(|job| job.priority == priority)
            || self
                .in_flight
                .values()
                .any(|job| job.priority == priority || job.rerun_priority == Some(priority))
    }

    pub fn snapshot(&self) -> SchedulerSnapshot {
        let ready_live = self.ready_count(WorkPriority::Live);
        let ready_retry = self.ready_count(WorkPriority::Retry);
        let ready_scan = self.ready_count(WorkPriority::Scan);
        let in_flight_live = self.in_flight_count(WorkPriority::Live);
        let in_flight_retry = self.in_flight_count(WorkPriority::Retry);
        let in_flight_scan = self.in_flight_count(WorkPriority::Scan);
        let ready_retry_bytes = self.ready_bytes(WorkPriority::Retry);
        let ready_scan_bytes = self.ready_bytes(WorkPriority::Scan);
        let in_flight_retry_bytes = self.in_flight_bytes(WorkPriority::Retry);
        let in_flight_scan_bytes = self.in_flight_bytes(WorkPriority::Scan);
        SchedulerSnapshot {
            max_in_flight: self.max_in_flight,
            live_reserved: LIVE_RESERVED,
            live_in_flight_cap: LIVE_IN_FLIGHT_CAP,
            backlog_cap: self.backlog_cap(),
            ready_live,
            ready_retry,
            ready_scan,
            in_flight_live,
            in_flight_retry,
            in_flight_scan,
            ready_backlog: ready_retry + ready_scan,
            in_flight_backlog: in_flight_retry + in_flight_scan,
            ready_retry_bytes,
            ready_scan_bytes,
            in_flight_retry_bytes,
            in_flight_scan_bytes,
            ready_backlog_bytes: ready_retry_bytes.saturating_add(ready_scan_bytes),
            in_flight_backlog_bytes: in_flight_retry_bytes.saturating_add(in_flight_scan_bytes),
        }
    }

    #[cfg(test)]
    fn ready_len(&self) -> usize {
        self.ready_jobs.len()
    }

    #[cfg(test)]
    fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    fn pop_ready_queue(&mut self, expected_priority: WorkPriority) -> Option<PathJob> {
        loop {
            let path = match expected_priority {
                WorkPriority::Live => self.ready_live.pop_front(),
                WorkPriority::Retry => self.ready_retry.pop_front(),
                WorkPriority::Scan => self
                    .ready_scan_recent
                    .pop_front()
                    .or_else(|| self.ready_scan_old.pop_front()),
            }?;
            let Some(ready) = self.ready_jobs.get(&path).cloned() else {
                continue;
            };

            if ready.priority != expected_priority {
                continue;
            }

            self.ready_jobs.remove(&path);
            self.in_flight.insert(
                path.clone(),
                InFlightJob {
                    provider: ready.provider,
                    priority: ready.priority,
                    observation: ready.observation.clone(),
                    estimated_bytes: ready.estimated_bytes,
                    rerun_priority: None,
                    rerun_observation: None,
                    rerun_estimated_bytes: None,
                },
            );

            return Some(PathJob {
                path,
                provider: ready.provider,
                priority: ready.priority,
                observation: ready.observation,
            });
        }
    }

    fn push_ready_path(
        &mut self,
        path: PathBuf,
        priority: WorkPriority,
        urgent_managed_wake: bool,
    ) {
        match priority {
            WorkPriority::Live if urgent_managed_wake => {
                self.ready_live.retain(|candidate| candidate != &path);
                self.ready_live.push_front(path);
            }
            WorkPriority::Live => self.ready_live.push_back(path),
            WorkPriority::Retry => {
                let ready = &self.ready_jobs[&path];
                let provider = ready.provider;
                let observed_at_ms = ready.observation.observed_at_ms;
                self.ready_retry.push(provider, path, observed_at_ms);
            }
            WorkPriority::Scan => {
                let ready = &self.ready_jobs[&path];
                let provider = ready.provider;
                let observed_at_ms = ready.observation.observed_at_ms;
                self.scan_queue_for(&path)
                    .push(provider, path, observed_at_ms);
            }
        }
    }

    fn remove_ready_path(&mut self, provider: &'static str, path: &Path, priority: WorkPriority) {
        match priority {
            WorkPriority::Live => self.ready_live.retain(|candidate| candidate != path),
            WorkPriority::Retry => self.ready_retry.remove(provider, path),
            WorkPriority::Scan => {
                self.ready_scan_recent.remove(provider, path);
                self.ready_scan_old.remove(provider, path);
            }
        }
    }

    fn can_launch_priority(&self, priority: WorkPriority) -> bool {
        let backlog_has_room = self.in_flight_backlog_count() < self.backlog_cap();
        match priority {
            WorkPriority::Live => self.in_flight_count(WorkPriority::Live) < LIVE_IN_FLIGHT_CAP,
            WorkPriority::Retry => backlog_has_room,
            // Scan shares the backlog budget with Retry and is bounded by the
            // same cap, so reconciliation cannot exceed all archive capacity.
            WorkPriority::Scan => {
                backlog_has_room && self.in_flight_count(WorkPriority::Scan) < SCAN_IN_FLIGHT_CAP
            }
        }
    }

    fn backlog_cap(&self) -> usize {
        // `LIVE_RESERVED` is a hard floor for live-latency safety. The
        // adaptive limiter controls Retry+Scan as one background workload.
        self.max_in_flight
            .saturating_sub(LIVE_RESERVED)
            .max(1)
            .min(self.limiter.current_cap())
    }

    fn in_flight_backlog_count(&self) -> usize {
        self.in_flight_count(WorkPriority::Retry) + self.in_flight_count(WorkPriority::Scan)
    }

    fn in_flight_count(&self, priority: WorkPriority) -> usize {
        self.in_flight
            .values()
            .filter(|job| job.priority == priority)
            .count()
    }

    fn ready_bytes(&self, priority: WorkPriority) -> u64 {
        self.ready_jobs
            .values()
            .filter(|job| job.priority == priority)
            .filter_map(|job| job.estimated_bytes)
            .fold(0u64, u64::saturating_add)
    }

    fn in_flight_bytes(&self, priority: WorkPriority) -> u64 {
        self.in_flight
            .values()
            .filter(|job| job.priority == priority)
            .filter_map(|job| job.estimated_bytes)
            .fold(0u64, u64::saturating_add)
    }

    fn ready_count(&self, priority: WorkPriority) -> usize {
        self.ready_jobs
            .values()
            .filter(|job| job.priority == priority)
            .count()
    }

    fn scan_queue_for(&mut self, path: &Path) -> &mut ProviderFairQueue {
        let observed_at_ms = self.ready_jobs[path].observation.observed_at_ms;
        if observed_at_ms >= now_ms().saturating_sub(RECENT_SCAN_WINDOW_MS) {
            &mut self.ready_scan_recent
        } else {
            &mut self.ready_scan_old
        }
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn merge_priority(a: Option<WorkPriority>, b: Option<WorkPriority>) -> Option<WorkPriority> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn should_replace_observation(current: &ObservationTrace, candidate: &ObservationTrace) -> bool {
    (candidate.source == "wake_socket" && current.source != "wake_socket")
        || (candidate.source == "wake_socket"
            && current.source == "wake_socket"
            && candidate.observed_at_ms > current.observed_at_ms)
        || (current.session_id.is_none() && candidate.session_id.is_some())
        || (current.wake_received_at_ms.is_none() && candidate.wake_received_at_ms.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ready_path_promotes_to_higher_priority_without_dup_launch() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue(path.clone(), "claude", WorkPriority::Scan);
        scheduler.enqueue(path.clone(), "claude", WorkPriority::Live);

        assert_eq!(scheduler.ready_len(), 1);
        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.path, path);
        assert_eq!(job.priority, WorkPriority::Live);
        assert!(scheduler.pop_launchable().is_none());
    }

    #[test]
    fn test_retry_and_reconciliation_share_the_backlog_cap() {
        let mut scheduler = PathScheduler::new(32);

        for index in 0..=BACKLOG_CAP {
            scheduler.enqueue(
                PathBuf::from(format!("/tmp/backlog-{index}.jsonl")),
                "codex",
                if index % 2 == 0 {
                    WorkPriority::Retry
                } else {
                    WorkPriority::Scan
                },
            );
        }

        let first = scheduler.pop_launchable().unwrap();
        for _ in 1..BACKLOG_CAP {
            assert!(scheduler.pop_launchable().is_some());
        }
        assert!(
            scheduler.pop_launchable().is_none(),
            "Retry+Scan share one backlog budget"
        );

        scheduler.complete(&first.path, None);
        assert!(scheduler.pop_launchable().is_some());
        assert_eq!(scheduler.snapshot().in_flight_backlog, BACKLOG_CAP);
    }

    #[test]
    fn test_live_work_can_launch_while_background_archive_work_is_running() {
        let mut scheduler = PathScheduler::new(32);

        scheduler.enqueue(
            PathBuf::from("/tmp/retry.jsonl"),
            "codex",
            WorkPriority::Retry,
        );
        let retry = scheduler.pop_launchable().unwrap();
        assert_eq!(retry.priority, WorkPriority::Retry);

        scheduler.enqueue(
            PathBuf::from("/tmp/live.jsonl"),
            "codex",
            WorkPriority::Live,
        );
        let live = scheduler.pop_launchable().unwrap();
        assert_eq!(live.priority, WorkPriority::Live);
    }

    #[test]
    fn test_scheduler_snapshot_counts_ready_and_in_flight_by_lane() {
        let mut scheduler = PathScheduler::new(32);
        // One clock reading for every job: ready queues pop newest first, so
        // two separate readings that straddle a millisecond would decide which
        // retry launches. `retry-a` is the newer one on purpose.
        let observed_at_ms = now_ms();

        scheduler.enqueue(
            PathBuf::from("/tmp/live-a.jsonl"),
            "codex",
            WorkPriority::Live,
        );
        scheduler.enqueue_observed_with_estimated_bytes(
            PathBuf::from("/tmp/retry-a.jsonl"),
            "codex",
            WorkPriority::Retry,
            "spool_pending",
            observed_at_ms,
            Some(1_000),
        );
        scheduler.enqueue_observed_with_estimated_bytes(
            PathBuf::from("/tmp/retry-b.jsonl"),
            "codex",
            WorkPriority::Retry,
            "spool_pending",
            observed_at_ms - 1,
            Some(2_000),
        );
        scheduler.enqueue_observed_with_estimated_bytes(
            PathBuf::from("/tmp/scan-a.jsonl"),
            "codex",
            WorkPriority::Scan,
            "reconciliation_scan",
            observed_at_ms,
            Some(4_000),
        );

        let live = scheduler.pop_launchable().unwrap();
        assert_eq!(live.priority, WorkPriority::Live);
        let retry = scheduler.pop_launchable().unwrap();
        assert_eq!(retry.priority, WorkPriority::Retry);
        assert_eq!(retry.path, PathBuf::from("/tmp/retry-a.jsonl"));

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.ready_live, 0);
        assert_eq!(snapshot.ready_retry, 1);
        assert_eq!(snapshot.ready_scan, 1);
        assert_eq!(snapshot.in_flight_live, 1);
        assert_eq!(snapshot.in_flight_retry, 1);
        assert_eq!(snapshot.in_flight_scan, 0);
        assert_eq!(snapshot.ready_backlog, 2);
        assert_eq!(snapshot.in_flight_backlog, 1);
        assert_eq!(snapshot.ready_retry_bytes, 2_000);
        assert_eq!(snapshot.ready_scan_bytes, 4_000);
        assert_eq!(snapshot.in_flight_retry_bytes, 1_000);
        assert_eq!(snapshot.in_flight_scan_bytes, 0);
        assert_eq!(snapshot.ready_backlog_bytes, 6_000);
        assert_eq!(snapshot.in_flight_backlog_bytes, 1_000);
        assert_eq!(snapshot.backlog_cap, BACKLOG_CAP);
    }

    #[test]
    fn test_ready_path_keeps_wake_observation_for_same_priority() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observed(
            path.clone(),
            "codex",
            WorkPriority::Live,
            "manual_flush",
            100,
        );
        scheduler.enqueue_observation(
            path.clone(),
            "codex",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 110,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(111),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("progress".to_string()),
                file_len_hint: Some(456),
            },
        );

        assert_eq!(scheduler.ready_len(), 1);
        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.observation.source, "wake_socket");
        assert_eq!(job.observation.session_id.as_deref(), Some("session-123"));
        assert_eq!(job.observation.wake_reason.as_deref(), Some("progress"));
    }

    #[test]
    fn test_managed_wake_jumps_a_generic_live_backlog() {
        let mut scheduler = PathScheduler::new(2);
        for index in 0..100 {
            scheduler.enqueue_observed(
                PathBuf::from(format!("/tmp/backlog-{index}.db")),
                "cursor",
                WorkPriority::Live,
                "fsevent",
                index,
            );
        }
        let managed = PathBuf::from("/tmp/managed.db");
        scheduler.enqueue_observation(
            managed.clone(),
            "cursor",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 200,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(201),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("turn_completed".to_string()),
                file_len_hint: Some(4096),
            },
        );

        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.path, managed);
        assert_eq!(job.observation.source, "wake_socket");
    }

    #[test]
    fn test_managed_wake_repositions_an_already_queued_live_path() {
        let mut scheduler = PathScheduler::new(2);
        let managed = PathBuf::from("/tmp/managed.db");
        scheduler.enqueue_observed(
            managed.clone(),
            "cursor",
            WorkPriority::Live,
            "fsevent",
            100,
        );
        scheduler.enqueue_observed(
            PathBuf::from("/tmp/other.db"),
            "cursor",
            WorkPriority::Live,
            "fsevent",
            101,
        );
        scheduler.enqueue_observation(
            managed.clone(),
            "cursor",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 200,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(201),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("turn_completed".to_string()),
                file_len_hint: Some(4096),
            },
        );

        assert_eq!(scheduler.pop_launchable().unwrap().path, managed);
        assert_eq!(scheduler.ready_len(), 1);
    }

    #[test]
    fn test_ready_path_keeps_newest_wake_observation_for_same_priority() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observation(
            path.clone(),
            "codex",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 100,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(150),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: None,
                wake_reason: Some("binding".to_string()),
                file_len_hint: Some(100),
            },
        );
        scheduler.enqueue_observation(
            path,
            "codex",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 200,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(201),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("turn_completed".to_string()),
                file_len_hint: Some(456),
            },
        );

        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.observation.source, "wake_socket");
        assert_eq!(job.observation.observed_at_ms, 200);
        assert_eq!(
            job.observation.wake_reason.as_deref(),
            Some("turn_completed")
        );
        assert_eq!(job.observation.file_len_hint, Some(456));
    }

    #[test]
    fn test_inflight_path_is_rerun_after_completion() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observed(path.clone(), "codex", WorkPriority::Scan, "scan", 100);
        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.priority, WorkPriority::Scan);
        assert_eq!(scheduler.in_flight_len(), 1);

        scheduler.enqueue_observed(path.clone(), "codex", WorkPriority::Live, "fsevent", 200);
        assert_eq!(scheduler.ready_len(), 0);

        scheduler.complete(&path, None);
        assert_eq!(scheduler.in_flight_len(), 0);
        assert_eq!(scheduler.ready_len(), 1);

        let rerun = scheduler.pop_launchable().unwrap();
        assert_eq!(rerun.priority, WorkPriority::Live);
        assert_eq!(rerun.observation.source, "fsevent");
        assert_eq!(rerun.observation.observed_at_ms, 200);
    }

    /// Bytes written while the file's previous job is on the wire are taken at
    /// once and queued only when that job completes. The trace keeps both
    /// stamps, so the wait reads as waiting on the file, not as watcher flush.
    #[test]
    fn a_rerun_keeps_when_it_was_admitted_and_is_queued_when_the_path_frees() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observed(path.clone(), "claude", WorkPriority::Live, "fsevent", 100);
        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(
            first.observation.admitted_at_ms,
            Some(first.observation.enqueued_at_ms),
            "a path that was free is queued the moment it is admitted"
        );

        let before_admission = now_ms();
        scheduler.enqueue_observed(path.clone(), "claude", WorkPriority::Live, "fsevent", 200);
        std::thread::sleep(Duration::from_millis(30));
        scheduler.complete(&path, None);

        let rerun = scheduler.pop_launchable().unwrap();
        let admitted = rerun.observation.admitted_at_ms.unwrap();
        assert!(admitted >= before_admission);
        assert!(
            rerun.observation.enqueued_at_ms - admitted >= 30,
            "the wait on the in-flight job is enqueued - admitted: {:?}",
            rerun.observation
        );
        assert_eq!(rerun.observation.observed_at_ms, 200);
    }

    #[test]
    fn failed_inflight_path_can_drop_external_rerun_until_retry_deadline() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue(path.clone(), "codex", WorkPriority::Live);
        let _job = scheduler.pop_launchable().unwrap();
        scheduler.enqueue_observed(path.clone(), "codex", WorkPriority::Live, "fsevent", 200);

        let observed = scheduler.complete_without_rerun(&path).unwrap();
        assert_eq!(observed.source, "fsevent");

        assert!(scheduler.pop_launchable().is_none());
        assert!(!scheduler.has_path(&path));
    }

    #[test]
    fn test_filesystem_observation_preserves_coalesced_window() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observed_window(path, "codex", WorkPriority::Live, "fsevent", 100, 150);

        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.observation.source, "fsevent");
        assert_eq!(job.observation.observed_at_ms, 100);
        assert_eq!(job.observation.latest_observed_at_ms, Some(150));
    }

    #[test]
    fn test_inflight_path_keeps_wake_observation_for_rerun() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue_observed(
            path.clone(),
            "codex",
            WorkPriority::Live,
            "outbox_signal",
            100,
        );
        let _ = scheduler.pop_launchable().unwrap();

        scheduler.enqueue_observation(
            path.clone(),
            "codex",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 110,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(111),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("turn_completed".to_string()),
                file_len_hint: Some(456),
            },
        );
        scheduler.complete(&path, None);

        let rerun = scheduler.pop_launchable().unwrap();
        assert_eq!(rerun.priority, WorkPriority::Live);
        assert_eq!(rerun.observation.source, "wake_socket");
        assert_eq!(rerun.observation.session_id.as_deref(), Some("session-123"));
        assert_eq!(
            rerun.observation.wake_reason.as_deref(),
            Some("turn_completed")
        );
        assert_eq!(rerun.observation.file_len_hint, Some(456));
    }

    #[test]
    fn test_inflight_path_preserves_wake_observation_over_outbox_rerun() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue(path.clone(), "codex", WorkPriority::Live);
        let _ = scheduler.pop_launchable().unwrap();

        scheduler.enqueue_observation(
            path.clone(),
            "codex",
            WorkPriority::Live,
            ObservationTrace {
                source: "wake_socket",
                observed_at_ms: 110,
                latest_observed_at_ms: None,
                wake_received_at_ms: Some(111),
                enqueued_at_ms: 0,
                admitted_at_ms: None,
                session_id: Some("session-123".to_string()),
                turn_id: Some("turn-123".to_string()),
                wake_reason: Some("progress".to_string()),
                file_len_hint: Some(456),
            },
        );
        scheduler.enqueue_observed(
            path.clone(),
            "codex",
            WorkPriority::Live,
            "outbox_signal",
            120,
        );
        scheduler.complete(&path, None);

        let rerun = scheduler.pop_launchable().unwrap();
        assert_eq!(rerun.observation.source, "wake_socket");
        assert_eq!(rerun.observation.session_id.as_deref(), Some("session-123"));
        assert_eq!(rerun.observation.wake_reason.as_deref(), Some("progress"));
    }

    #[test]
    fn test_complete_merges_task_and_external_rerun_priority() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        scheduler.enqueue(path.clone(), "antigravity", WorkPriority::Retry);
        let _ = scheduler.pop_launchable().unwrap();

        scheduler.enqueue(path.clone(), "antigravity", WorkPriority::Scan);
        scheduler.complete(&path, Some(WorkPriority::Live));

        let rerun = scheduler.pop_launchable().unwrap();
        assert_eq!(rerun.priority, WorkPriority::Live);
    }

    #[test]
    fn test_scheduler_respects_in_flight_cap() {
        let mut scheduler = PathScheduler::new(1);
        let path_a = PathBuf::from("/tmp/a.jsonl");
        let path_b = PathBuf::from("/tmp/b.jsonl");
        let now = now_ms();

        scheduler.enqueue_observed(path_a.clone(), "claude", WorkPriority::Retry, "retry", now);
        scheduler.enqueue_observed(path_b.clone(), "claude", WorkPriority::Retry, "retry", now);

        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, path_a);
        assert!(scheduler.pop_launchable().is_none());

        scheduler.complete(&path_a, None);
        let second = scheduler.pop_launchable().unwrap();
        assert_eq!(second.path, path_b);
    }

    #[test]
    fn test_has_pending_work_covers_ready_and_inflight() {
        let mut scheduler = PathScheduler::new(1);
        let path = PathBuf::from("/tmp/a.jsonl");

        assert!(!scheduler.has_pending_work());

        scheduler.enqueue(path.clone(), "codex", WorkPriority::Live);
        assert!(scheduler.has_pending_work());

        let _job = scheduler.pop_launchable().unwrap();
        assert!(scheduler.has_pending_work());

        scheduler.complete(&path, None);
        assert!(!scheduler.has_pending_work());
    }

    #[test]
    fn test_pending_priority_includes_inflight_reruns() {
        let mut scheduler = PathScheduler::new(2);
        let path = PathBuf::from("/tmp/retry-then-scan.jsonl");
        scheduler.enqueue(path.clone(), "codex", WorkPriority::Retry);
        let _job = scheduler.pop_launchable().unwrap();
        scheduler.enqueue(path, "codex", WorkPriority::Scan);

        assert!(scheduler.has_pending_priority(WorkPriority::Retry));
        assert!(scheduler.has_pending_priority(WorkPriority::Scan));
        assert!(!scheduler.has_pending_priority(WorkPriority::Live));
    }

    #[test]
    fn test_opencode_scan_continuation_yields_across_providers_but_stays_local_first() {
        let mut scheduler = PathScheduler::new(4);
        let opencode = PathBuf::from("/tmp/opencode.db");
        let later_opencode = PathBuf::from("/tmp/opencode-later.db");
        let codex = PathBuf::from("/tmp/codex.jsonl");
        scheduler.enqueue(opencode.clone(), "opencode", WorkPriority::Scan);
        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, opencode);

        scheduler.enqueue(codex.clone(), "codex", WorkPriority::Scan);
        scheduler.enqueue(later_opencode.clone(), "opencode", WorkPriority::Scan);
        scheduler.complete(&opencode, Some(WorkPriority::Scan));

        let other_provider = scheduler.pop_launchable().unwrap();
        assert_eq!(other_provider.path, codex);
        scheduler.complete(&other_provider.path, None);

        let continuation = scheduler.pop_launchable().unwrap();
        assert_eq!(continuation.path, opencode);
        assert_eq!(continuation.priority, WorkPriority::Scan);
        scheduler.complete(&continuation.path, None);
        assert_eq!(scheduler.pop_launchable().unwrap().path, later_opencode);
    }

    #[test]
    fn test_scan_round_robins_providers_and_preserves_provider_order() {
        let mut scheduler = PathScheduler::new(4);
        let codex_new = PathBuf::from("/tmp/codex-new.jsonl");
        let codex_old = PathBuf::from("/tmp/codex-old.jsonl");
        let claude_new = PathBuf::from("/tmp/claude-new.jsonl");
        let claude_old = PathBuf::from("/tmp/claude-old.jsonl");
        let now = now_ms();

        for (path, provider, observed_at_ms) in [
            (codex_new.clone(), "codex", now),
            (codex_old.clone(), "codex", now - 1_000),
            (claude_new.clone(), "claude", now),
            (claude_old.clone(), "claude", now - 1_000),
        ] {
            scheduler.enqueue_observed(path, provider, WorkPriority::Scan, "scan", observed_at_ms);
        }

        for expected in [codex_new, claude_new, codex_old, claude_old] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn recent_scan_work_across_providers_precedes_old_scan_work() {
        let mut scheduler = PathScheduler::new(16);
        let now = now_ms();
        let old = now - RECENT_SCAN_WINDOW_MS - 1;
        let recent_a = PathBuf::from("/tmp/recent-a.jsonl");
        let recent_b = PathBuf::from("/tmp/recent-b.jsonl");
        let old_a = PathBuf::from("/tmp/old-a.jsonl");

        scheduler.enqueue_observed(old_a.clone(), "claude", WorkPriority::Scan, "scan", old);
        scheduler.enqueue_observed(recent_a.clone(), "codex", WorkPriority::Scan, "scan", now);
        scheduler.enqueue_observed(recent_b.clone(), "codex", WorkPriority::Scan, "scan", now);

        for expected in [recent_a, recent_b, old_a] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn recent_scan_work_round_robins_providers() {
        let mut scheduler = PathScheduler::new(16);
        let now = now_ms();
        let claude_a = PathBuf::from("/tmp/claude-a.jsonl");
        let claude_b = PathBuf::from("/tmp/claude-b.jsonl");
        let codex_a = PathBuf::from("/tmp/codex-a.jsonl");
        let codex_b = PathBuf::from("/tmp/codex-b.jsonl");

        for (path, provider) in [
            (claude_a.clone(), "claude"),
            (claude_b.clone(), "claude"),
            (codex_a.clone(), "codex"),
            (codex_b.clone(), "codex"),
        ] {
            scheduler.enqueue_observed(path, provider, WorkPriority::Scan, "scan", now);
        }

        for expected in [claude_a, codex_a, claude_b, codex_b] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn old_scan_work_drains_after_recent_work_is_empty() {
        let mut scheduler = PathScheduler::new(16);
        let old = PathBuf::from("/tmp/old.jsonl");
        let recent = PathBuf::from("/tmp/recent.jsonl");

        scheduler.enqueue_observed(
            old.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            now_ms() - RECENT_SCAN_WINDOW_MS - 1,
        );
        scheduler.enqueue_observed(
            recent.clone(),
            "codex",
            WorkPriority::Scan,
            "scan",
            now_ms(),
        );

        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, recent);
        scheduler.complete(&first.path, None);
        assert_eq!(scheduler.pop_launchable().unwrap().path, old);
    }

    /// A first import of years of history: discovery lists newest first, and
    /// each provider's queue ships in that order, so the sessions a person is
    /// most likely to open arrive before the ones from last year.
    #[test]
    fn a_backlog_discovered_newest_first_ships_newest_first() {
        let mut scheduler = PathScheduler::new(16);
        let base = now_ms() - RECENT_SCAN_WINDOW_MS - 10_000_000;
        let discovered: Vec<PathBuf> = (0..6)
            .map(|age| PathBuf::from(format!("/tmp/history-{age}.jsonl")))
            .collect();
        for (age, path) in discovered.iter().enumerate() {
            scheduler.enqueue_observed(
                path.clone(),
                "claude",
                WorkPriority::Scan,
                "scan",
                base - (age as i64) * 1_000_000,
            );
        }
        for expected in &discovered {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(&job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn live_work_preempts_recent_and_old_scan_work() {
        let mut scheduler = PathScheduler::new(16);
        scheduler.enqueue_observed(
            PathBuf::from("/tmp/old.jsonl"),
            "claude",
            WorkPriority::Scan,
            "scan",
            now_ms() - RECENT_SCAN_WINDOW_MS - 1,
        );
        scheduler.enqueue_observed(
            PathBuf::from("/tmp/recent.jsonl"),
            "codex",
            WorkPriority::Scan,
            "scan",
            now_ms(),
        );
        let live = PathBuf::from("/tmp/live.jsonl");
        scheduler.enqueue(live.clone(), "claude", WorkPriority::Live);

        let job = scheduler.pop_launchable().unwrap();
        assert_eq!(job.path, live);
        assert_eq!(job.priority, WorkPriority::Live);
    }

    #[test]
    fn old_opencode_continuation_does_not_preempt_recent_scan_work() {
        let mut scheduler = PathScheduler::new(16);
        let old = PathBuf::from("/tmp/opencode.db");
        let recent = PathBuf::from("/tmp/recent.jsonl");
        let old_timestamp = now_ms() - RECENT_SCAN_WINDOW_MS - 1;

        scheduler.enqueue_observed(
            old.clone(),
            "opencode",
            WorkPriority::Scan,
            "scan",
            old_timestamp,
        );
        assert_eq!(scheduler.pop_launchable().unwrap().path, old);
        scheduler.enqueue_observed(
            recent.clone(),
            "codex",
            WorkPriority::Scan,
            "scan",
            now_ms(),
        );
        scheduler.complete(&old, Some(WorkPriority::Scan));

        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, recent);
        scheduler.complete(&first.path, None);
        assert_eq!(scheduler.pop_launchable().unwrap().path, old);
    }

    #[test]
    fn test_retry_round_robins_dynamically_discovered_providers() {
        let mut scheduler = PathScheduler::new(4);
        let codex_a = PathBuf::from("/tmp/codex-a.jsonl");
        let codex_b = PathBuf::from("/tmp/codex-b.jsonl");
        let future_provider = PathBuf::from("/tmp/future-provider.jsonl");
        let now = now_ms();

        scheduler.enqueue_observed(codex_a.clone(), "codex", WorkPriority::Retry, "retry", now);
        scheduler.enqueue_observed(codex_b.clone(), "codex", WorkPriority::Retry, "retry", now);
        scheduler.enqueue_observed(
            future_provider.clone(),
            "provider-added-later",
            WorkPriority::Retry,
            "retry",
            now,
        );

        for expected in [codex_a, future_provider, codex_b] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn test_priority_promotion_cannot_resurrect_a_stale_queue_position() {
        let mut scheduler = PathScheduler::new(4);
        let now = now_ms();
        let newest = PathBuf::from("/tmp/newest.jsonl");
        let middle = PathBuf::from("/tmp/middle.jsonl");
        let oldest = PathBuf::from("/tmp/oldest.jsonl");

        scheduler.enqueue_observed(newest.clone(), "codex", WorkPriority::Scan, "scan", now);
        scheduler.enqueue_observed(
            middle.clone(),
            "codex",
            WorkPriority::Scan,
            "scan",
            now - 1_000,
        );
        scheduler.enqueue_observed(
            oldest.clone(),
            "codex",
            WorkPriority::Scan,
            "scan",
            now - 2_000,
        );
        // Promote `oldest` out of Scan into Retry while keeping its older timestamp.
        scheduler.enqueue_observed(
            oldest.clone(),
            "codex",
            WorkPriority::Retry,
            "retry",
            now - 2_000,
        );

        let promoted = scheduler.pop_launchable().unwrap();
        assert_eq!(promoted.path, oldest);
        assert_eq!(promoted.priority, WorkPriority::Retry);
        scheduler.complete(&promoted.path, Some(WorkPriority::Scan));

        for expected in [newest, middle, oldest] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
        assert!(scheduler.pop_launchable().is_none());
    }

    #[test]
    fn scan_queues_order_newest_first_even_when_enqueued_out_of_order_and_break_ties_by_path() {
        let mut scheduler = PathScheduler::new(16);
        let old_base = now_ms() - RECENT_SCAN_WINDOW_MS - 10_000_000;
        let older = PathBuf::from("/tmp/history-older.jsonl");
        let tie_b = PathBuf::from("/tmp/history-tie-b.jsonl");
        let tie_a = PathBuf::from("/tmp/history-tie-a.jsonl");
        let newest = PathBuf::from("/tmp/history-newest.jsonl");

        // Enqueue oldest first, then tied pair out of order, then newest last
        // (matching deferred retries / post-hold drains re-entering behind older paths).
        scheduler.enqueue_observed(
            older.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base - 5_000,
        );
        scheduler.enqueue_observed(
            tie_b.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base,
        );
        scheduler.enqueue_observed(
            tie_a.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base,
        );
        scheduler.enqueue_observed(
            newest.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base + 5_000,
        );

        for expected in [newest, tie_a, tie_b, older] {
            let job = scheduler.pop_launchable().unwrap();
            assert_eq!(job.path, expected);
            scheduler.complete(&job.path, None);
        }
    }

    #[test]
    fn non_opencode_scan_continuation_stays_ahead_of_older_files_while_yielding_across_providers() {
        let mut scheduler = PathScheduler::new(4);
        let old_base = now_ms() - RECENT_SCAN_WINDOW_MS - 10_000_000;
        let claude_large = PathBuf::from("/tmp/claude-large.jsonl");
        let claude_older = PathBuf::from("/tmp/claude-older.jsonl");
        let codex_file = PathBuf::from("/tmp/codex-file.jsonl");

        scheduler.enqueue_observed(
            claude_large.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base + 1_000,
        );
        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, claude_large);

        scheduler.enqueue_observed(
            codex_file.clone(),
            "codex",
            WorkPriority::Scan,
            "scan",
            old_base,
        );
        scheduler.enqueue_observed(
            claude_older.clone(),
            "claude",
            WorkPriority::Scan,
            "scan",
            old_base - 5_000,
        );
        // Simulate has_more continuation for Claude.
        scheduler.complete(&claude_large, Some(WorkPriority::Scan));

        // Round-robin still yields to Codex first.
        let other = scheduler.pop_launchable().unwrap();
        assert_eq!(other.path, codex_file);
        scheduler.complete(&other.path, None);

        // Claude continuation runs ahead of older Claude files.
        let continuation = scheduler.pop_launchable().unwrap();
        assert_eq!(continuation.path, claude_large);
        scheduler.complete(&continuation.path, None);

        assert_eq!(scheduler.pop_launchable().unwrap().path, claude_older);
    }

    /// `backlog_cap` is what Retry and Scan share, and the snapshot has to
    /// report the number the scheduler actually launches against -- the
    /// smaller of the live reservation's leftovers and `BACKLOG_CAP`.
    #[test]
    fn test_snapshot_backlog_cap_is_the_actual_combined_launch_limit() {
        let mut scheduler = PathScheduler::new(SHIPPING_IN_FLIGHT_CAP);

        for index in 0..BACKLOG_CAP {
            scheduler.enqueue(
                PathBuf::from(format!("/tmp/retry-{index}.jsonl")),
                "codex",
                WorkPriority::Retry,
            );
        }

        for _ in 0..BACKLOG_CAP {
            assert!(scheduler.pop_launchable().is_some());
        }
        assert!(scheduler.pop_launchable().is_none());

        let snapshot = scheduler.snapshot();
        assert_eq!(snapshot.backlog_cap, BACKLOG_CAP);
        assert_eq!(snapshot.in_flight_backlog, snapshot.backlog_cap);
    }

    #[test]
    fn test_background_scan_is_capped_even_with_capacity_available() {
        let mut scheduler = PathScheduler::new(SHIPPING_IN_FLIGHT_CAP);
        let live = PathBuf::from("/tmp/live.jsonl");

        for index in 0..=SCAN_IN_FLIGHT_CAP {
            scheduler.enqueue(
                PathBuf::from(format!("/tmp/scan-{index}.jsonl")),
                "codex",
                WorkPriority::Scan,
            );
        }

        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.priority, WorkPriority::Scan);
        for _ in 1..SCAN_IN_FLIGHT_CAP {
            assert_eq!(
                scheduler.pop_launchable().unwrap().priority,
                WorkPriority::Scan
            );
        }
        assert!(scheduler.pop_launchable().is_none());

        scheduler.enqueue(live.clone(), "codex", WorkPriority::Live);
        let urgent = scheduler.pop_launchable().unwrap();
        assert_eq!(urgent.path, live);
        assert_eq!(urgent.priority, WorkPriority::Live);

        scheduler.complete(&first.path, None);
        let second_scan = scheduler.pop_launchable().unwrap();
        assert_eq!(second_scan.priority, WorkPriority::Scan);
    }

    #[test]
    fn ordinary_cpu_counts_keep_eight_backlog_slots_and_live_reserve() {
        for workers in [4, 8] {
            let scheduler = PathScheduler::new(shipping_max_in_flight(workers));
            let snapshot = scheduler.snapshot();
            assert_eq!(snapshot.max_in_flight, SHIPPING_IN_FLIGHT_CAP);
            assert_eq!(snapshot.live_reserved, LIVE_RESERVED);
            assert_eq!(snapshot.backlog_cap, BACKLOG_CAP);
        }
    }

    #[test]
    fn test_retry_replay_is_capped_even_with_capacity_available() {
        let mut scheduler = PathScheduler::new(4);
        let retry_a = PathBuf::from("/tmp/retry-a.jsonl");
        let retry_b = PathBuf::from("/tmp/retry-b.jsonl");
        let live = PathBuf::from("/tmp/live.jsonl");
        let now = now_ms();

        scheduler.enqueue_observed(retry_a.clone(), "codex", WorkPriority::Retry, "retry", now);
        scheduler.enqueue_observed(retry_b.clone(), "codex", WorkPriority::Retry, "retry", now);

        let first = scheduler.pop_launchable().unwrap();
        assert_eq!(first.path, retry_a);
        assert_eq!(first.priority, WorkPriority::Retry);
        assert!(scheduler.pop_launchable().is_none());

        scheduler.enqueue(live.clone(), "codex", WorkPriority::Live);
        let urgent = scheduler.pop_launchable().unwrap();
        assert_eq!(urgent.path, live);
        assert_eq!(urgent.priority, WorkPriority::Live);

        scheduler.complete(&retry_a, None);
        let second_retry = scheduler.pop_launchable().unwrap();
        assert_eq!(second_retry.path, retry_b);
        assert_eq!(second_retry.priority, WorkPriority::Retry);
    }

    #[test]
    fn test_retry_waits_when_archive_pool_is_full() {
        let mut scheduler = PathScheduler::new(1);
        let scan = PathBuf::from("/tmp/scan.jsonl");
        let retry = PathBuf::from("/tmp/retry.jsonl");

        scheduler.enqueue(scan.clone(), "codex", WorkPriority::Scan);
        assert_eq!(
            scheduler.pop_launchable().unwrap().priority,
            WorkPriority::Scan
        );

        scheduler.enqueue(retry.clone(), "codex", WorkPriority::Retry);
        assert!(scheduler.pop_launchable().is_none());

        scheduler.complete(&scan, None);
        let next = scheduler.pop_launchable().unwrap();
        assert_eq!(next.path, retry);
        assert_eq!(next.priority, WorkPriority::Retry);
    }

    #[test]
    fn test_live_work_can_overflow_full_archive_pool() {
        let mut scheduler = PathScheduler::new(1);

        scheduler.enqueue(
            PathBuf::from("/tmp/scan.jsonl"),
            "codex",
            WorkPriority::Scan,
        );
        assert!(scheduler.pop_launchable().is_some());

        for idx in 0..3 {
            scheduler.enqueue(
                PathBuf::from(format!("/tmp/live-{idx}.jsonl")),
                "codex",
                WorkPriority::Live,
            );
            assert_eq!(
                scheduler.pop_launchable().unwrap().priority,
                WorkPriority::Live
            );
        }
    }

    #[test]
    fn test_live_work_has_dedicated_lane_beyond_full_archive_pool() {
        let mut scheduler = PathScheduler::new(1);

        scheduler.enqueue(
            PathBuf::from("/tmp/scan.jsonl"),
            "codex",
            WorkPriority::Scan,
        );
        assert_eq!(
            scheduler.pop_launchable().unwrap().priority,
            WorkPriority::Scan
        );

        scheduler.enqueue(
            PathBuf::from("/tmp/retry.jsonl"),
            "codex",
            WorkPriority::Retry,
        );
        assert!(scheduler.pop_launchable().is_none());

        scheduler.enqueue(
            PathBuf::from("/tmp/live.jsonl"),
            "codex",
            WorkPriority::Live,
        );
        let live = scheduler.pop_launchable().unwrap();
        assert_eq!(live.priority, WorkPriority::Live);
        assert_eq!(live.path, PathBuf::from("/tmp/live.jsonl"));
    }

    #[test]
    fn test_live_only_launch_skips_background_work() {
        let mut scheduler = PathScheduler::new(4);
        let scan_path = PathBuf::from("/tmp/scan.jsonl");
        let retry_path = PathBuf::from("/tmp/retry.jsonl");
        scheduler.enqueue(scan_path.clone(), "codex", WorkPriority::Scan);
        scheduler.enqueue(retry_path.clone(), "codex", WorkPriority::Retry);

        assert!(scheduler.pop_launchable_live().is_none());

        scheduler.enqueue(
            PathBuf::from("/tmp/live.jsonl"),
            "codex",
            WorkPriority::Live,
        );
        let live = scheduler.pop_launchable_live().unwrap();
        assert_eq!(live.priority, WorkPriority::Live);
        assert_eq!(live.path, PathBuf::from("/tmp/live.jsonl"));

        // Replay and reconciliation share the one-slot cold-start backlog cap.
        let retry_job = scheduler.pop_launchable().unwrap();
        assert_eq!(retry_job.priority, WorkPriority::Retry);
        assert!(scheduler.pop_launchable().is_none());
        scheduler.complete(&retry_job.path, None);
        let scan_job = scheduler.pop_launchable().unwrap();
        assert_eq!(scan_job.priority, WorkPriority::Scan);
        assert!(scheduler.pop_launchable().is_none());
    }

    #[test]
    fn test_scheduler_gives_retry_and_scan_turns_after_live_burst() {
        let mut scheduler = PathScheduler::new(10);

        for idx in 0..LIVE_IN_FLIGHT_CAP {
            scheduler.enqueue(
                PathBuf::from(format!("/tmp/live-{idx}.jsonl")),
                "claude",
                WorkPriority::Live,
            );
        }
        scheduler.enqueue(
            PathBuf::from("/tmp/retry.jsonl"),
            "claude",
            WorkPriority::Retry,
        );
        scheduler.enqueue(
            PathBuf::from("/tmp/scan.jsonl"),
            "claude",
            WorkPriority::Scan,
        );

        for _ in 0..LIVE_IN_FLIGHT_CAP {
            assert_eq!(
                scheduler.pop_launchable().unwrap().priority,
                WorkPriority::Live
            );
        }
        assert_eq!(
            scheduler.pop_launchable().unwrap().priority,
            WorkPriority::Retry
        );
        assert_eq!(
            scheduler.pop_launchable().unwrap().priority,
            WorkPriority::Scan
        );
        assert!(scheduler.pop_launchable().is_none());
    }

    /// Steady well-below-target queue waits should ramp the cap monotonically
    /// from the floor up to the ceiling.
    /// The backlog concurrency cap is a constant now. It used to be an AIMD
    /// controller fed by `X-Ingest-Queue-Wait-Ms`; nothing emits that header,
    /// so the controller was pinned at its cold-start value forever.
    #[test]
    fn backlog_cap_is_constant() {
        let limiter = AdaptiveLimiter::new();
        assert_eq!(limiter.current_cap(), BACKLOG_CAP);
        limiter.observe_backpressure(Some(Duration::from_secs(5)));
        limiter.observe_live_latency(Some(LIVE_LATENCY_SLA_MS), Some(LIVE_ENQUEUE_CRITICAL_MS));
        assert_eq!(limiter.current_cap(), BACKLOG_CAP);
        assert_eq!(limiter.snapshot().current_cap, BACKLOG_CAP);
    }

    #[test]
    fn archive_backpressure_shrinks_requests_and_records_its_cooldown() {
        let limiter = AdaptiveLimiter::new();
        assert!(limiter.huge_range_eligible());
        assert_eq!(
            limiter.archive_target_batch_bytes(),
            ARCHIVE_BATCH_TARGET_BASE_BYTES
        );

        limiter.observe_backpressure(Some(Duration::from_secs(5)));

        let snap = limiter.snapshot();
        assert_eq!(snap.total_backpressure, 1);
        assert_eq!(snap.last_backpressure_retry_after_ms, Some(5_000));
        assert!(snap.backpressure_cooldown_remaining_ms.is_some());
        assert!(!snap.huge_range_eligible);
        assert_eq!(snap.pressure_state, "backpressure_cooldown");
        assert_eq!(
            snap.huge_range_suppressed_reason,
            Some("backpressure_cooldown")
        );
        assert_eq!(
            snap.archive_target_batch_bytes,
            ARCHIVE_BATCH_TARGET_MIN_BYTES
        );
    }

    #[test]
    fn serving_host_clears_backpressure_cooldown_without_losing_history() {
        let limiter = AdaptiveLimiter::new();
        limiter.observe_backpressure(Some(Duration::from_secs(30)));
        assert_eq!(
            limiter.archive_target_batch_bytes(),
            ARCHIVE_BATCH_TARGET_MIN_BYTES
        );

        limiter.reset_backpressure_cooldown();

        let snapshot = limiter.snapshot();
        assert_eq!(
            snapshot.archive_target_batch_bytes,
            ARCHIVE_BATCH_TARGET_BASE_BYTES
        );
        assert!(snapshot.huge_range_eligible);
        assert_eq!(snapshot.total_backpressure, 1);
        assert_eq!(snapshot.last_backpressure_retry_after_ms, Some(30_000));
        assert_eq!(snapshot.backpressure_cooldown_remaining_ms, None);
    }

    /// The old EWMA branch had no way back: one backpressure event pushed the
    /// queue-wait EWMA above target and nothing could ever lower it again, so
    /// archive requests stayed at the minimum for the life of the process.
    /// A cooldown expires on its own.
    #[test]
    fn archive_pressure_lifts_when_the_cooldown_expires() {
        let limiter = AdaptiveLimiter::new();
        limiter.observe_backpressure(Some(Duration::from_millis(50)));
        assert_eq!(
            limiter.archive_target_batch_bytes(),
            ARCHIVE_BATCH_TARGET_MIN_BYTES
        );

        std::thread::sleep(Duration::from_millis(120));

        assert_eq!(
            limiter.archive_target_batch_bytes(),
            ARCHIVE_BATCH_TARGET_BASE_BYTES
        );
        assert!(limiter.huge_range_eligible());
        assert_eq!(limiter.snapshot().pressure_state, "normal");
    }

    #[test]
    fn live_latency_pressure_shrinks_archive_requests() {
        let limiter = AdaptiveLimiter::new();
        limiter.observe_live_latency(Some(LIVE_LATENCY_WARN_MS), Some(100));

        let snap = limiter.snapshot();
        assert_eq!(snap.live_latency_guard_state, "pressure");
        assert_eq!(snap.last_live_latency_p95_ms, Some(LIVE_LATENCY_WARN_MS));
        assert_eq!(snap.last_live_enqueue_to_job_p95_ms, Some(100));
        assert!(snap.live_pressure_cooldown_remaining_ms.is_some());
        assert!(!snap.huge_range_eligible);
        assert_eq!(snap.pressure_state, "live_latency_pressure");
        assert_eq!(
            snap.huge_range_suppressed_reason,
            Some("live_latency_pressure")
        );
        assert_eq!(
            snap.archive_target_batch_bytes,
            ARCHIVE_BATCH_TARGET_MIN_BYTES
        );
    }

    #[test]
    fn healthy_live_latency_leaves_archive_requests_alone() {
        let limiter = AdaptiveLimiter::new();
        limiter.observe_live_latency(Some(100), Some(10));

        let snap = limiter.snapshot();
        assert_eq!(snap.live_latency_guard_state, "healthy");
        assert_eq!(snap.last_live_latency_p95_ms, Some(100));
        assert!(snap.huge_range_eligible);
        assert_eq!(snap.pressure_state, "normal");
        assert_eq!(
            snap.archive_target_batch_bytes,
            ARCHIVE_BATCH_TARGET_BASE_BYTES
        );
    }
}
