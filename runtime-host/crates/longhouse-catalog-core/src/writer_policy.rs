//! Pure single-writer lane scheduling, admission backpressure, and telemetry policy.
//!
//! Mirrors `zerg.catalogd.writer_lanes` and `zerg.catalogd.writer_stats` with
//! zero I/O or OS dependencies so every fairness and backpressure invariant is
//! unit-tested deterministically.
//!
//! What limits one host's import rate, and what was tried (import bench, 2 GB
//! real corpus, transcript MB/s; wire is 2.67x with base64, 1.17x with UTF-8
//! `data`): one session about 11 MB/s (a source's envelopes are strictly serial);
//! one uploader 38-42 MB/s (in-flight cap); one host 53-62 MB/s, set by this
//! single writer thread at 97-100% busy, about 25 ms per `commit_raw_object`.
//! Several tenants on one machine topped out near 89 MB/s at four, then fell
//! (per-core speed, shared disk).
//!
//! Ruled out with numbers, so do not retry them without new evidence: more
//! cores and fourfold larger envelopes (no change while one process was the
//! limit); group commit of eight envelopes (WAL bytes per envelope 578 to 388
//! KiB, time 23.4 to 23.9 ms, so WAL writes are not the cost); a 256 MB page
//! cache plus 8 GB mmap (23.4 to about 22 ms, not worth the memory; on a 15.6 GB
//! network-disk VM 64 MiB cache plus 1 GiB mmap took write p90 from 67 ms to
//! 1027 ms through read amplification); more
//! raw workers per lane for the parse; moving projectors to their own process
//! (within noise across nine runs); concurrent-writer SQLite forks (Turso MVCC,
//! `BEGIN CONCURRENT`, HC-tree: not production-ready drop-ins).
//!
//! Priority scheduling inside a lane is also out: writer instrumentation showed
//! `queue wait 0ms` on 900 ms holds, so the cost was execution, not waiting. A
//! lane stays FIFO; separate lanes (interactive, primary, history, derived) are
//! the only priority. Hot reads should be pinned to indexes that match what the
//! caller knows (`INDEXED BY`) because production planner statistics were once
//! stale: one session-id lookup held the writer 142 ms until it used an index
//! (under 1 ms after). A retired session (source replacement) is never a parent:
//! a retired predecessor sharing the successor's provider-native id left 26
//! subagents unbound and cost about 0.9 s of writer hold per append.
//!
//! Decision (2026-11-12): stop here. The remaining lever is committing only the
//! raw ledger row and deriving session, render, projector and lineage state in
//! batches afterwards, about 1.5x by estimate (25 to 15 ms per envelope),
//! unmeasured. The cost is a committed-but-not-derived state every reader must
//! handle, an inline path for live sessions beside a deferred one for imports,
//! idempotent replay after a crash and conflict checks moved out of the commit:
//! a large permanent surface for a gain only uploaders above about 150 Mbit/s
//! see, once, on first import. Splitting live state, ledger and search into
//! separate SQLite files, and a different writer language, fall to the same
//! argument. Revisit if an onboarding user's import is slow on a link faster
//! than the host, or many machines shipping to one tenant make the writer limit
//! live traffic. Pipelining inside one session (the 11 MB/s tier) was left out
//! on purpose: it needs two pending batches per source in the engine's durable
//! state and matters only for single sessions over about 100 MB.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};

pub const FAIR_SHARE: usize = 16;
pub const CATALOG_WRITER_MAX_DEPTH_DEFAULT: usize = 128;
pub const CATALOG_WRITER_DERIVED_MAX_DEPTH_DEFAULT: usize = 8;
pub const WRITER_HISTOGRAM_WINDOW: usize = 256;
pub const WRITER_RECENT_EXEC_WINDOW: usize = 64;
pub const WRITER_RETRY_AFTER_MIN_MS: u64 = 1_000;
pub const WRITER_RETRY_AFTER_MAX_MS: u64 = 15_000;
pub const AFTER_OPEN_WINDOW_S: f64 = 300.0;
pub const LONG_HOLD_MS: f64 = 5_000.0;

pub const EMBEDDING_PROJECTOR_ID: &str = "embeddings-5090578d9565-256d-p3";
pub const SEARCH_REPROJECT_SETTLE_SECS: i64 = 60;
pub const PERMANENT_FAILURE_RETRY_SECS: i64 = 3_600;
pub const SEARCH_CLAIM_WALK_BACKLOG: i64 = 2_000;
pub const SEARCH_CLAIM_WALK_RESTART_SECS: f64 = 30.0;

/// Exact 43 log-spaced latency bucket bounds from `zerg.speed.buckets.LATENCY_BUCKETS_SECONDS`.
pub const LATENCY_BUCKETS_SECONDS: [f64; 43] = [
    0.001, 0.0013, 0.00169, 0.0022, 0.00286, 0.00371, 0.00483, 0.00627, 0.00816, 0.0106, 0.0138,
    0.0179, 0.0233, 0.0303, 0.0394, 0.0512, 0.0665, 0.0865, 0.112, 0.146, 0.19, 0.247, 0.321,
    0.418, 0.543, 0.706, 0.917, 1.19, 1.55, 2.02, 2.62, 3.41, 4.43, 5.76, 7.48, 9.73, 12.6, 16.4,
    21.4, 27.8, 36.1, 47.0, 60.0,
];

/// Valid `render.shadow.record.v2` outcome strings.
pub const SHADOW_OUTCOMES: &[&str] = &[
    "match",
    "mismatch",
    "revision_skew",
    "host_rendered",
    "no_witness",
    "raw_only",
    "too_large",
    "media_missing",
    "error",
];

pub fn is_valid_shadow_outcome(outcome: &str) -> bool {
    SHADOW_OUTCOMES.contains(&outcome)
}

pub fn is_permanent_projector_error(error_code: &str) -> bool {
    error_code.ends_with("_permanent")
}

pub fn is_valid_revision(value: i64) -> bool {
    value >= 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterLane {
    Interactive,
    Primary,
    /// Backfill yields to live work: commits from a machine's repair lane
    /// (`ingest_lane=repair`, header `X-Longhouse-Storage-Lane: repair`) land
    /// here, after primary work, one turn per `FAIR_SHARE` primary items,
    /// alternating with derived work and capped at half the queue. A full lane
    /// answers a retryable `resource_exhausted` and the engine resends.
    History,
    Derived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionVerdict {
    Accepted,
    Busy,
}

/// Pure 4-lane fair-share queue implementing `WriterLanes._next`.
#[derive(Debug)]
pub struct LaneQueue<T> {
    interactive: VecDeque<T>,
    primary: VecDeque<T>,
    history: VecDeque<T>,
    derived: VecDeque<T>,
    primary_streak: usize,
    history_turn: bool,
}

impl<T> Default for LaneQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LaneQueue<T> {
    pub fn new() -> Self {
        Self {
            interactive: VecDeque::new(),
            primary: VecDeque::new(),
            history: VecDeque::new(),
            derived: VecDeque::new(),
            primary_streak: 0,
            history_turn: true,
        }
    }

    pub fn push(&mut self, lane: WriterLane, item: T) {
        match lane {
            WriterLane::Interactive => self.interactive.push_back(item),
            WriterLane::Primary => self.primary.push_back(item),
            WriterLane::History => self.history.push_back(item),
            WriterLane::Derived => self.derived.push_back(item),
        }
    }

    /// Only extend a primary batch if the ordinary scheduler would pick this item.
    pub fn pop_primary_if(&mut self, accept: impl FnOnce(&T) -> bool) -> Option<T> {
        if self.interactive.is_empty() && self.primary_due() && accept(self.primary.front()?) {
            self.pop_next()
        } else {
            None
        }
    }

    fn primary_due(&self) -> bool {
        !self.primary.is_empty()
            && ((self.history.is_empty() && self.derived.is_empty()) || self.primary_streak < FAIR_SHARE)
    }

    pub fn pop_next(&mut self) -> Option<T> {
        if let Some(item) = self.interactive.pop_front() {
            return Some(item);
        }
        let has_background = !self.history.is_empty() || !self.derived.is_empty();
        if self.primary_due() {
            self.primary_streak += 1;
            return self.primary.pop_front();
        }
        if has_background {
            self.primary_streak = 0;
            let take_history =
                !self.history.is_empty() && (self.derived.is_empty() || self.history_turn);
            self.history_turn = !take_history;
            return if take_history {
                self.history.pop_front()
            } else {
                self.derived.pop_front()
            };
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.interactive.is_empty()
            && self.primary.is_empty()
            && self.history.is_empty()
            && self.derived.is_empty()
    }

    pub fn clear(&mut self) -> Vec<T> {
        let mut out = Vec::new();
        out.extend(self.interactive.drain(..));
        out.extend(self.primary.drain(..));
        out.extend(self.history.drain(..));
        out.extend(self.derived.drain(..));
        out
    }
}

#[derive(Debug, Clone, Default)]
struct AfterOpenStats {
    max_exec_ms: f64,
    max_label: Option<String>,
    held_ms: f64,
    writes: u64,
    holds_over_5s: u64,
}

/// Pure admission & latency-histogram state mirroring `CatalogWriterStats`.
#[derive(Debug)]
pub struct WriterAdmissionState {
    queue_wait: BTreeMap<String, VecDeque<f64>>,
    exec: BTreeMap<String, VecDeque<f64>>,
    counts: BTreeMap<String, u64>,
    exec_total_ms: BTreeMap<String, f64>,
    recent_exec_ms: VecDeque<f64>,
    depth: usize,
    derived_depth: usize,
    derived_rejected: u64,
    history_depth: usize,
    history_rejected: u64,
    peak_depth: usize,
    active_label: Option<String>,
    active_since_ms: Option<f64>,
    rejected_busy: u64,
    expired_before_execution: u64,
    opened_at_unix_s: f64,
    after_open: AfterOpenStats,
    queue_wait_buckets: Vec<u64>,
    exec_buckets: Vec<u64>,
    queue_wait_sum_s: f64,
    exec_sum_s: f64,
    write_chars: BTreeMap<String, u64>,
    label_exec_buckets: BTreeMap<String, Vec<u64>>,
    label_exec_sum_s: BTreeMap<String, f64>,
}

impl WriterAdmissionState {
    pub fn new(opened_at_unix_s: f64) -> Self {
        let num_buckets = LATENCY_BUCKETS_SECONDS.len() + 1;
        Self {
            queue_wait: BTreeMap::new(),
            exec: BTreeMap::new(),
            counts: BTreeMap::new(),
            exec_total_ms: BTreeMap::new(),
            recent_exec_ms: VecDeque::with_capacity(WRITER_RECENT_EXEC_WINDOW),
            depth: 0,
            derived_depth: 0,
            derived_rejected: 0,
            history_depth: 0,
            history_rejected: 0,
            peak_depth: 0,
            active_label: None,
            active_since_ms: None,
            rejected_busy: 0,
            expired_before_execution: 0,
            opened_at_unix_s,
            after_open: AfterOpenStats::default(),
            queue_wait_buckets: vec![0; num_buckets],
            exec_buckets: vec![0; num_buckets],
            queue_wait_sum_s: 0.0,
            exec_sum_s: 0.0,
            write_chars: BTreeMap::new(),
            label_exec_buckets: BTreeMap::new(),
            label_exec_sum_s: BTreeMap::new(),
        }
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn admit(
        &mut self,
        max_depth: usize,
        lane: WriterLane,
        derived_max_depth: usize,
    ) -> AdmissionVerdict {
        let primary_depth = self.depth.saturating_sub(self.derived_depth);
        match lane {
            WriterLane::Derived => {
                if self.derived_depth >= derived_max_depth || primary_depth * 2 >= max_depth {
                    self.rejected_busy += 1;
                    self.derived_rejected += 1;
                    return AdmissionVerdict::Busy;
                }
                self.derived_depth += 1;
            }
            WriterLane::History => {
                let half = (max_depth / 2).max(1);
                let live_primary = primary_depth.saturating_sub(self.history_depth);
                if self.history_depth >= half || live_primary * 2 >= max_depth {
                    self.rejected_busy += 1;
                    self.history_rejected += 1;
                    return AdmissionVerdict::Busy;
                }
                self.history_depth += 1;
            }
            WriterLane::Primary | WriterLane::Interactive => {
                if primary_depth >= max_depth {
                    self.rejected_busy += 1;
                    return AdmissionVerdict::Busy;
                }
            }
        }
        self.depth += 1;
        if self.depth > self.peak_depth {
            self.peak_depth = self.depth;
        }
        AdmissionVerdict::Accepted
    }

    pub fn record_dequeue(&mut self, lane: WriterLane) {
        self.depth = self.depth.saturating_sub(1);
        match lane {
            WriterLane::Derived => self.derived_depth = self.derived_depth.saturating_sub(1),
            WriterLane::History => self.history_depth = self.history_depth.saturating_sub(1),
            WriterLane::Primary | WriterLane::Interactive => {}
        }
    }

    pub fn suggested_retry_after_ms(&self) -> u64 {
        let mean_ms = if self.recent_exec_ms.is_empty() {
            0.0
        } else {
            self.recent_exec_ms.iter().sum::<f64>() / (self.recent_exec_ms.len() as f64)
        };
        let estimate = ((self.depth as f64) * mean_ms) as u64;
        estimate.clamp(WRITER_RETRY_AFTER_MIN_MS, WRITER_RETRY_AFTER_MAX_MS)
    }

    pub fn record_expired_before_execution(&mut self) {
        self.expired_before_execution += 1;
    }

    pub fn mark_active(&mut self, label: &str, mono_now_ms: f64) {
        self.active_label = Some(label.to_string());
        self.active_since_ms = Some(mono_now_ms);
    }

    pub fn record_write_chars(&mut self, label: &str, chars: u64) {
        *self.write_chars.entry(label.to_string()).or_insert(0) += chars;
    }

    pub fn record(&mut self, label: &str, queue_wait_ms: f64, exec_ms: f64, now_unix_s: f64) {
        let qw = self
            .queue_wait
            .entry(label.to_string())
            .or_insert_with(|| VecDeque::with_capacity(WRITER_HISTOGRAM_WINDOW));
        if qw.len() == WRITER_HISTOGRAM_WINDOW {
            qw.pop_front();
        }
        qw.push_back(queue_wait_ms);

        let ex = self
            .exec
            .entry(label.to_string())
            .or_insert_with(|| VecDeque::with_capacity(WRITER_HISTOGRAM_WINDOW));
        if ex.len() == WRITER_HISTOGRAM_WINDOW {
            ex.pop_front();
        }
        ex.push_back(exec_ms);

        *self.counts.entry(label.to_string()).or_insert(0) += 1;
        *self.exec_total_ms.entry(label.to_string()).or_insert(0.0) += exec_ms;

        if self.recent_exec_ms.len() == WRITER_RECENT_EXEC_WINDOW {
            self.recent_exec_ms.pop_front();
        }
        self.recent_exec_ms.push_back(exec_ms);

        let queue_wait_s = queue_wait_ms / 1000.0;
        let exec_s = exec_ms / 1000.0;
        let qw_bucket = bisect_left(&LATENCY_BUCKETS_SECONDS, queue_wait_s);
        let ex_bucket = bisect_left(&LATENCY_BUCKETS_SECONDS, exec_s);
        self.queue_wait_buckets[qw_bucket] += 1;
        self.exec_buckets[ex_bucket] += 1;
        self.queue_wait_sum_s += queue_wait_s;
        self.exec_sum_s += exec_s;

        let num_buckets = LATENCY_BUCKETS_SECONDS.len() + 1;
        let label_buckets = self
            .label_exec_buckets
            .entry(label.to_string())
            .or_insert_with(|| vec![0; num_buckets]);
        label_buckets[ex_bucket] += 1;
        *self
            .label_exec_sum_s
            .entry(label.to_string())
            .or_insert(0.0) += exec_s;

        let started = now_unix_s - exec_s;
        if started >= self.opened_at_unix_s && started < self.opened_at_unix_s + AFTER_OPEN_WINDOW_S
        {
            self.after_open.writes += 1;
            self.after_open.held_ms += exec_ms;
            if exec_ms >= LONG_HOLD_MS {
                self.after_open.holds_over_5s += 1;
            }
            if exec_ms > self.after_open.max_exec_ms {
                self.after_open.max_exec_ms = exec_ms;
                self.after_open.max_label = Some(label.to_string());
            }
        }
        self.active_label = None;
        self.active_since_ms = None;
    }

    pub fn snapshot_json(&self, mono_now_ms: f64, now_unix_s: f64) -> Map<String, Value> {
        let mut labels = Map::new();
        for (label, count) in &self.counts {
            let total = round2(*self.exec_total_ms.get(label).unwrap_or(&0.0));
            labels.insert(
                label.clone(),
                json!({
                    "n": count,
                    "total_exec_ms": total,
                    "queue_wait_ms": percentiles_json(self.queue_wait.get(label)),
                    "exec_ms": percentiles_json(self.exec.get(label)),
                }),
            );
        }
        let active_age_ms = match self.active_since_ms {
            Some(since) => round2((mono_now_ms - since).max(0.0)),
            None => 0.0,
        };
        let mut write_chars_map = Map::new();
        for (k, v) in &self.write_chars {
            write_chars_map.insert(k.clone(), json!(v));
        }

        let after_open = json!({
            "opened_at": round3(self.opened_at_unix_s),
            "window_s": AFTER_OPEN_WINDOW_S,
            "complete": now_unix_s >= self.opened_at_unix_s + AFTER_OPEN_WINDOW_S,
            "max_exec_ms": round2(self.after_open.max_exec_ms),
            "max_label": self.after_open.max_label,
            "held_ms": round2(self.after_open.held_ms),
            "writes": self.after_open.writes,
            "holds_over_5s": self.after_open.holds_over_5s,
        });

        let mut map = Map::new();
        map.insert("depth".into(), json!(self.depth));
        map.insert("derived_depth".into(), json!(self.derived_depth));
        map.insert("derived_rejected".into(), json!(self.derived_rejected));
        map.insert("history_depth".into(), json!(self.history_depth));
        map.insert("history_rejected".into(), json!(self.history_rejected));
        map.insert("peak_depth".into(), json!(self.peak_depth));
        map.insert("active_label".into(), json!(self.active_label));
        map.insert("active_age_ms".into(), json!(active_age_ms));
        map.insert("rejected_busy".into(), json!(self.rejected_busy));
        map.insert(
            "expired_before_execution".into(),
            json!(self.expired_before_execution),
        );
        map.insert("after_open".into(), after_open);
        map.insert("labels".into(), Value::Object(labels));
        map.insert("write_chars_by_op".into(), Value::Object(write_chars_map));
        map
    }

    pub fn ping_writer_admission_json(
        &self,
        max_depth: usize,
        mono_now_ms: f64,
        now_unix_s: f64,
    ) -> Value {
        let snap = self.snapshot_json(mono_now_ms, now_unix_s);
        let mut out = Map::new();
        out.insert("depth".into(), snap["depth"].clone());
        out.insert("derived_depth".into(), snap["derived_depth"].clone());
        out.insert("derived_rejected".into(), snap["derived_rejected"].clone());
        out.insert("peak_depth".into(), snap["peak_depth"].clone());
        out.insert("max_depth".into(), json!(max_depth));
        out.insert("active_label".into(), snap["active_label"].clone());
        out.insert("active_age_ms".into(), snap["active_age_ms"].clone());
        out.insert("rejected_busy".into(), snap["rejected_busy"].clone());
        out.insert(
            "expired_before_execution".into(),
            snap["expired_before_execution"].clone(),
        );
        if !self.counts.is_empty() {
            out.insert("labels".into(), snap["labels"].clone());
        }
        if !self.write_chars.is_empty() {
            out.insert(
                "write_chars_by_op".into(),
                snap["write_chars_by_op"].clone(),
            );
        }
        Value::Object(out)
    }

    pub fn histograms_json(&self) -> Value {
        let bounds: Vec<f64> = LATENCY_BUCKETS_SECONDS.to_vec();
        let mut exec_by_label = Map::new();
        for (label, counts) in &self.label_exec_buckets {
            exec_by_label.insert(
                label.clone(),
                json!({
                    "counts": counts,
                    "sum": round6(*self.label_exec_sum_s.get(label).unwrap_or(&0.0)),
                }),
            );
        }
        json!({
            "queue_wait": {
                "bounds": bounds,
                "counts": self.queue_wait_buckets,
                "sum": round6(self.queue_wait_sum_s),
            },
            "exec": {
                "bounds": LATENCY_BUCKETS_SECONDS.to_vec(),
                "counts": self.exec_buckets,
                "sum": round6(self.exec_sum_s),
            },
            "exec_by_label": Value::Object(exec_by_label),
        })
    }
}

fn bisect_left(bounds: &[f64], value: f64) -> usize {
    let mut lo = 0;
    let mut hi = bounds.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if bounds[mid] < value {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn percentiles_json(samples: Option<&VecDeque<f64>>) -> Value {
    let Some(dq) = samples else {
        return json!({"p50": 0.0, "p95": 0.0, "p99": 0.0, "max": 0.0});
    };
    if dq.is_empty() {
        return json!({"p50": 0.0, "p95": 0.0, "p99": 0.0, "max": 0.0});
    }
    let mut ordered: Vec<f64> = dq.iter().copied().collect();
    ordered.sort_by(|a, b| a.total_cmp(b));
    let n = ordered.len();
    let at = |q: usize| -> f64 {
        let idx = ((n * q) / 100).min(n - 1);
        round2(ordered[idx])
    };
    json!({
        "p50": at(50),
        "p95": at(95),
        "p99": at(99),
        "max": round2(ordered[n - 1]),
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_queue_respects_interactive_fair_share_and_alternation() {
        let mut q = LaneQueue::new();
        for i in 0..20 {
            q.push(WriterLane::Primary, format!("p{i}"));
        }
        q.push(WriterLane::History, "h1".into());
        q.push(WriterLane::History, "h2".into());
        q.push(WriterLane::Derived, "d1".into());
        q.push(WriterLane::Interactive, "i1".into());

        // Interactive always runs first.
        assert_eq!(q.pop_next().as_deref(), Some("i1"));
        // Next 16 items are Primary (FAIR_SHARE).
        for i in 0..FAIR_SHARE {
            assert_eq!(q.pop_next().as_deref(), Some(format!("p{i}").as_str()));
        }
        // Background gets a turn, starting with History.
        assert_eq!(q.pop_next().as_deref(), Some("h1"));
        // Remaining 4 Primary items run before next background turn.
        for i in FAIR_SHARE..20 {
            assert_eq!(q.pop_next().as_deref(), Some(format!("p{i}").as_str()));
        }
        // Background alternates to Derived, then back to History.
        assert_eq!(q.pop_next().as_deref(), Some("d1"));
        assert_eq!(q.pop_next().as_deref(), Some("h2"));
        assert_eq!(q.pop_next(), None);
    }

    #[test]
    fn admission_backpressures_derived_and_history_before_primary() {
        let mut st = WriterAdmissionState::new(1000.0);
        // max_depth = 4, derived_max_depth = 2
        // 2 primary fills half the primary queue -> derived should be refused.
        assert_eq!(st.admit(4, WriterLane::Primary, 2), AdmissionVerdict::Accepted);
        assert_eq!(st.admit(4, WriterLane::Primary, 2), AdmissionVerdict::Accepted);
        assert_eq!(st.admit(4, WriterLane::Derived, 2), AdmissionVerdict::Busy);
        assert_eq!(st.admit(4, WriterLane::History, 2), AdmissionVerdict::Busy);
        // Primary still has room up to 4.
        assert_eq!(st.admit(4, WriterLane::Primary, 2), AdmissionVerdict::Accepted);
        assert_eq!(st.admit(4, WriterLane::Interactive, 2), AdmissionVerdict::Accepted);
        assert_eq!(st.admit(4, WriterLane::Primary, 2), AdmissionVerdict::Busy);
    }

    #[test]
    fn retry_after_clamps_to_bounds() {
        let mut st = WriterAdmissionState::new(1000.0);
        assert_eq!(st.suggested_retry_after_ms(), WRITER_RETRY_AFTER_MIN_MS);
        st.admit(128, WriterLane::Primary, 8);
        st.admit(128, WriterLane::Primary, 8);
        st.record("op", 1.0, 20_000.0, 1005.0);
        assert_eq!(st.suggested_retry_after_ms(), WRITER_RETRY_AFTER_MAX_MS);
    }

    #[test]
    fn bisect_left_matches_python() {
        assert_eq!(bisect_left(&LATENCY_BUCKETS_SECONDS, 0.0005), 0);
        assert_eq!(bisect_left(&LATENCY_BUCKETS_SECONDS, 0.001), 0);
        assert_eq!(bisect_left(&LATENCY_BUCKETS_SECONDS, 0.0011), 1);
        assert_eq!(bisect_left(&LATENCY_BUCKETS_SECONDS, 60.0), 42);
        assert_eq!(bisect_left(&LATENCY_BUCKETS_SECONDS, 60.1), 43);
    }
}
