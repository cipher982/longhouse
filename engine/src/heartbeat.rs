//! Periodic heartbeat emitter.
//!
//! The daemon reuses this payload for two related jobs:
//!
//! - frequent local status-file writes for ambient UX / debugging
//! - less frequent server heartbeats to `/api/agents/heartbeat`

use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(target_os = "linux")]
use std::fs;
use std::hash::{BuildHasher, Hash, Hasher};
use std::path::Path;
#[cfg(target_os = "macos")]
use std::process::Command;
use std::sync::Arc;
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::DateTime;
use chrono::Datelike;
use chrono::SecondsFormat;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build_identity::BuildIdentity;
use crate::control_channel::granted_control_operations;
use crate::managed_antigravity_scan::AntigravityHookObservation;
use crate::managed_bridge_scan::CodexBridgeObservation;
use crate::managed_claude_scan::ClaudeChannelObservation;
use crate::managed_cursor_helm_scan::CursorHelmObservation;
use crate::managed_identity_contract::ManagedProvider;
use crate::managed_omp_helm_scan::OmpHelmObservation;
use crate::managed_opencode_scan::OpenCodeServerObservation;
use crate::managed_pi_helm_scan::PiHelmObservation;

/// Captured once per daemon process at the first write_status_file call.
/// Compared against the on-disk binary mtime to detect "restart pending".
static DAEMON_STARTED_AT: OnceLock<String> = OnceLock::new();
static MACHINE_BOOT_ID: OnceLock<Option<String>> = OnceLock::new();
use crate::config;
use crate::error_tracker::RecentIssueTracker;
use crate::shipping::client::ShipperClient;
use crate::shipping_stats::RecentShipStatsTracker;
use crate::shipping_stats::ShipLaneSummarySet;
use crate::state::archive_backlog::ArchiveBacklogSnapshot;
use crate::state::pending_source_envelope::{self, StorageV2OutboxSnapshot};
use crate::state::session_phase::PhaseLedgerRow;

const HEARTBEAT_POST_TIMEOUT: Duration = Duration::from_secs(6);
const MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY: usize = 2_048;
const MAX_REDUCER_EVIDENCE_FACTS: usize = 256;
/// Keep a rotating repair slice available while changed facts churn.
const ROTATING_EVIDENCE_REFRESH_BUDGET: usize = MAX_REDUCER_EVIDENCE_FACTS / 4;
const ANTIGRAVITY_READINESS_TTL_SECS: i64 = 120;

/// Latest measurement of pending runtime-event files from one collection pass.
///
/// An absent `observed_at` means the daemon has not completed a pass yet; it is
/// intentionally not encoded as an empty, healthy queue.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct RuntimeEventOutboxSnapshot {
    pub pending_count: usize,
    /// True when the pass hit a cap or skipped files it could not measure, so
    /// this count is only a lower bound on pending work.
    pub pending_count_is_lower_bound: bool,
    pub inspected_count: usize,
    pub saturated: bool,
    pub oldest_pending_at: Option<String>,
    pub observed_at: Option<String>,
}

/// Heartbeat payload sent to the server and written locally.
#[derive(Debug, Serialize, Clone)]
pub struct HeartbeatPayload {
    pub version: String,
    pub daemon_pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_usage: Option<crate::resource_usage::ResourceUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// RFC3339 timestamp of the last successful ship.
    pub last_ship_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// RFC3339 timestamp of the last ship attempt, successful or not.
    pub last_ship_attempt_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ship_result: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ship_latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ship_http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ship_error_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_ship_error_message: Option<String>,
    pub shipping_progress: ShippingProgress,
    #[serde(default)]
    pub archive_backlog: ArchiveBacklogSnapshot,
    #[serde(default)]
    pub storage_v2_outbox: StorageV2OutboxSnapshot,
    #[serde(default)]
    pub runtime_event_outbox: RuntimeEventOutboxSnapshot,
    pub parse_error_count_1h: u32,
    pub ship_attempts_1h: u32,
    pub ship_successes_1h: u32,
    pub ship_rate_limited_1h: u32,
    pub ship_server_errors_1h: u32,
    pub ship_payload_rejections_1h: u32,
    pub ship_payload_too_large_1h: u32,
    pub ship_retryable_client_errors_1h: u32,
    pub ship_connect_errors_1h: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ship_latency_p50_ms_1h: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ship_latency_p95_ms_1h: Option<u64>,
    pub ship_attempts_10m: u32,
    pub ship_successes_10m: u32,
    pub ship_rate_limited_10m: u32,
    pub ship_server_errors_10m: u32,
    pub ship_retryable_client_errors_10m: u32,
    pub ship_connect_errors_10m: u32,
    #[serde(default)]
    pub ship_lanes: ShipLaneSummarySet,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events_per_sec_ewma_10s: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_per_sec_ewma_10s: Option<f64>,
    /// Allocated bytes in the local SQLite shipper database.
    ///
    /// This is page count times page size, so it exposes retained/free-page
    /// growth that outbox counters cannot see without putting filesystem paths
    /// into health payloads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_database_bytes: Option<u64>,
    pub disk_free_bytes: u64,
    pub is_offline: bool,
    #[serde(default)]
    pub managed_sessions: Vec<ManagedSessionLease>,
    /// Phase 5 of session-liveness-honesty: machine-observed pid/cwd
    /// bindings for unmanaged provider-CLI sessions. Empty arrays are a
    /// complete snapshot too: the Runtime Host consumes them to close sessions
    /// whose provider process is confirmed gone.
    #[serde(default)]
    pub unmanaged_session_bindings: Vec<UnmanagedSessionBinding>,
    /// Additive, versioned machine observations grouped by authority. The
    /// Runtime Host validates and retains this envelope but does not reduce it
    /// yet; legacy lease/session fields remain the compatibility authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_evidence: Option<MachineEvidence>,
    /// Resolved local session/execution view. This is the canonical local
    /// identity graph projection for menu bar and local-health consumers:
    /// managed/unmanaged presentation state is derived after joining raw
    /// bridge, channel, transcript, and process observations.
    #[serde(default)]
    pub sessions: Vec<ResolvedLocalSession>,
    /// Stable hash of the canonical session snapshot over identity/control
    /// fields only. Timestamp-only freshness changes intentionally do not
    /// change this digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_digest: Option<String>,
    /// Daemon-local monotonic sequence that increments whenever
    /// `sessions_digest` changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_sequence: Option<u64>,
    /// Phase-2 adaptive backlog limiter snapshot. Drives AIMD off the
    /// `X-Ingest-Queue-Wait-Ms` header on each successful ship; absent on
    /// processes that haven't built a scheduler yet (e.g. legacy heartbeat
    /// callers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adaptive_backlog_limiter: Option<crate::scheduler::LimiterSnapshot>,
    /// Current path-scheduler ready/in-flight pressure by lane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ship_scheduler: Option<crate::scheduler::SchedulerSnapshot>,
    /// Durable, path-free discovery inventory used for onboarding progress.
    #[serde(default)]
    pub history_import: crate::state::source_inventory::HistoryImportSnapshot,
    /// Native-pair update state for this machine.
    ///
    /// Absent until the first check completes, which is the honest encoding of
    /// "not looked yet". Once present, `update_available: null` still means
    /// unknown rather than current; see `update.rs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<crate::update::UpdateStatus>,
}

const HEARTBEAT_LATENCY_SAMPLE_CAPACITY: usize = 128;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HeartbeatSendMetrics {
    pub window_start: Option<String>,
    pub sends_per_minute_by_reason: BTreeMap<String, u64>,
    pub last_send_raw_bytes: Option<u64>,
    pub last_send_wire_bytes: Option<u64>,
    pub post_latency_p50_ms: Option<u64>,
    pub post_latency_p95_ms: Option<u64>,
    pub post_latency_sample_count: usize,
    #[serde(skip)]
    latency_samples_ms: [u64; HEARTBEAT_LATENCY_SAMPLE_CAPACITY],
    #[serde(skip)]
    latency_sample_count: usize,
    #[serde(skip)]
    latency_sample_cursor: usize,
}

impl Default for HeartbeatSendMetrics {
    fn default() -> Self {
        Self {
            window_start: None,
            sends_per_minute_by_reason: BTreeMap::new(),
            last_send_raw_bytes: None,
            last_send_wire_bytes: None,
            post_latency_p50_ms: None,
            post_latency_p95_ms: None,
            post_latency_sample_count: 0,
            latency_samples_ms: [0; HEARTBEAT_LATENCY_SAMPLE_CAPACITY],
            latency_sample_count: 0,
            latency_sample_cursor: 0,
        }
    }
}

impl HeartbeatSendMetrics {
    pub fn record_send(
        &mut self,
        reason: &str,
        raw_bytes: usize,
        wire_bytes: usize,
        latency_ms: u64,
    ) {
        let now = Utc::now();
        let minute = now.format("%Y-%m-%dT%H:%M").to_string();
        let current_minute = self
            .window_start
            .as_deref()
            .map(|value| value.get(..16).unwrap_or(value));
        if current_minute != Some(minute.as_str()) {
            self.window_start = Some(format!("{minute}:00Z"));
            self.sends_per_minute_by_reason.clear();
        }
        *self
            .sends_per_minute_by_reason
            .entry(reason.to_string())
            .or_default() += 1;
        self.last_send_raw_bytes = Some(raw_bytes as u64);
        self.last_send_wire_bytes = Some(wire_bytes as u64);
        self.latency_samples_ms[self.latency_sample_cursor] = latency_ms;
        self.latency_sample_cursor =
            (self.latency_sample_cursor + 1) % HEARTBEAT_LATENCY_SAMPLE_CAPACITY;
        self.latency_sample_count = self
            .latency_sample_count
            .saturating_add(1)
            .min(HEARTBEAT_LATENCY_SAMPLE_CAPACITY);
        let mut ordered = self.latency_samples_ms;
        ordered[..self.latency_sample_count].sort_unstable();
        self.post_latency_sample_count = self.latency_sample_count;
        self.post_latency_p50_ms = Some(percentile(&ordered[..self.latency_sample_count], 50));
        self.post_latency_p95_ms = Some(percentile(&ordered[..self.latency_sample_count], 95));
    }
}

const MAX_EVIDENCE_REFUSAL_HEADER_BYTES: usize = 4096;
const MAX_EVIDENCE_REFUSAL_SUMMARY_CHARS: usize = 512;

/// Render the server's refusal header (`{"refused":N,"groups":[...]}`) as one
/// line a person can act on, e.g. `1 run fact refused (antigravity,
/// source antigravity_hook_state): machine evidence run source is not ...`.
fn evidence_refusal_summary(header: &str) -> Option<String> {
    if header.len() > MAX_EVIDENCE_REFUSAL_HEADER_BYTES {
        return None;
    }
    let body: serde_json::Value = serde_json::from_str(header).ok()?;
    let refused = body.get("refused")?.as_u64()?;
    let groups = body.get("groups")?.as_array()?;
    let first = groups.first()?;
    let text = |key: &str| first.get(key).and_then(serde_json::Value::as_str);
    let family = text("family").unwrap_or("evidence");
    let count = first
        .get("count")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(refused);
    let mut origin = Vec::new();
    if let Some(provider) = text("provider") {
        origin.push(provider.to_string());
    }
    if let Some(source) = text("source") {
        origin.push(format!("source {source}"));
    }
    let origin = if origin.is_empty() {
        String::new()
    } else {
        format!(" ({})", origin.join(", "))
    };
    let noun = if count == 1 { "fact" } else { "facts" };
    let mut summary = format!(
        "{count} {family} {noun} refused{origin}: {}",
        text("reason").unwrap_or("invalid")
    );
    if refused > count {
        summary.push_str(&format!("; {} more refused", refused - count));
    }
    Some(
        summary
            .chars()
            .take(MAX_EVIDENCE_REFUSAL_SUMMARY_CHARS)
            .collect(),
    )
}

fn percentile(sorted: &[u64], percentile: usize) -> u64 {
    let rank = (sorted.len() * percentile).div_ceil(100);
    sorted[rank.saturating_sub(1)]
}

/// Local-only diagnostics for the daemon's heartbeat POST. This is deliberately
/// outside `HeartbeatPayload`: Runtime Host heartbeats must not gain a field
/// whose only consumer is the machine that sent it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HeartbeatTransportStatus {
    pub state: String,
    /// Latest server disposition for the machine-evidence envelope. This is
    /// independent from `state`: a 204 proves heartbeat liveness even when the
    /// catalog refused the bulk evidence.
    pub evidence_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_failure_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Plain-English summary of the facts the server refused in the latest
    /// `partial` or `rejected` acknowledgement, from its refusal header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence_refusal_summary: Option<String>,
    pub send_metrics: HeartbeatSendMetrics,
}

const MAX_HEARTBEAT_ERROR_CHARS: usize = 256;
const MACHINE_EVIDENCE_DISPOSITIONS: &[&str] = &[
    "applied",
    "partial",
    "disabled",
    "failed",
    "no_evidence",
    "oversize_evidence",
    "rejected",
    "unsupported_schema",
];

impl Default for HeartbeatTransportStatus {
    fn default() -> Self {
        Self {
            state: "unknown".to_string(),
            evidence_state: "unknown".to_string(),
            last_attempt_at: None,
            last_success_at: None,
            last_failure_at: None,
            last_error: None,
            evidence_refusal_summary: None,
            send_metrics: HeartbeatSendMetrics::default(),
        }
    }
}

impl HeartbeatTransportStatus {
    pub fn record_attempt(&mut self, at: String) {
        self.last_attempt_at = Some(at);
    }
    pub fn record_send_metrics(
        &mut self,
        reason: &str,
        raw_bytes: usize,
        wire_bytes: usize,
        latency_ms: u64,
    ) {
        self.send_metrics
            .record_send(reason, raw_bytes, wire_bytes, latency_ms);
    }

    /// Record the acknowledgement independently of HTTP transport health.
    ///
    /// Missing or unrecognized values are deliberately `unknown`; only the
    /// explicit `applied` disposition proves that the catalog accepted
    /// machine evidence.
    pub fn record_evidence_ack(&mut self, value: Option<&str>, refused: Option<&str>) -> bool {
        let normalized = value
            .map(str::trim)
            .filter(|value| MACHINE_EVIDENCE_DISPOSITIONS.contains(value))
            .unwrap_or("unknown");
        let changed = self.evidence_state != normalized;
        if changed {
            normalized.clone_into(&mut self.evidence_state);
        }
        self.evidence_refusal_summary = if normalized == "applied" {
            None
        } else {
            refused.and_then(evidence_refusal_summary)
        };
        changed
    }

    /// True when some or all of the evidence was not applied. `partial` counts:
    /// the facts the server refused are still missing from served state.
    pub fn evidence_refused(&self) -> bool {
        matches!(
            self.evidence_state.as_str(),
            "disabled"
                | "failed"
                | "oversize_evidence"
                | "partial"
                | "rejected"
                | "unsupported_schema"
        )
    }

    /// Returns true when this failure transitions the state into degraded.
    pub fn record_failure(&mut self, at: String, error: &str) -> bool {
        let transitioned = self.state != "degraded";
        self.state = "degraded".to_string();
        self.evidence_state = "unknown".to_string();
        self.last_failure_at = Some(at);
        self.last_error = Some(bounded_heartbeat_error(error));
        transitioned
    }

    /// Returns true when this success recovers a prior degraded state.
    pub fn record_success(&mut self, at: String) -> bool {
        let recovered = self.state == "degraded";
        self.state = "healthy".to_string();
        self.last_success_at = Some(at);
        // A recovered POST has no active error; retain the failure timestamp
        // as history so operators can see that the daemon did recover.
        self.last_error = None;
        recovered
    }
}

pub fn bounded_heartbeat_error(error: &str) -> String {
    let mut chars = error.chars();
    let bounded: String = chars.by_ref().take(MAX_HEARTBEAT_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{bounded}...")
    } else {
        bounded
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShippingProgress {
    pub pending_work: bool,
    pub stalled: bool,
    pub seconds_without_progress: u64,
    pub observed_at: String,
}

// Leave a small publication/observer margin inside the 60s product target.
// Native status publication and its consumer add latency after the daemon's
// monotonic observation crosses the boundary.
const SHIPPING_PROGRESS_STALL_THRESHOLD_SECS: u64 = 55;

impl Default for ShippingProgress {
    fn default() -> Self {
        Self {
            pending_work: false,
            stalled: false,
            seconds_without_progress: 0,
            observed_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ShippingProgressObservation {
    last_progress_at: Instant,
    pending_work: bool,
}

impl ShippingProgressObservation {
    pub fn new(now: Instant) -> Self {
        Self {
            last_progress_at: now,
            pending_work: false,
        }
    }

    pub fn record_progress(&mut self, now: Instant) {
        self.last_progress_at = now;
    }

    pub fn has_pending_work(&self) -> bool {
        self.pending_work
    }

    pub fn reset_after_sleep(&mut self, now: Instant) {
        self.last_progress_at = now;
    }

    pub fn observe_pending_work(&mut self, pending_work: bool, now: Instant) {
        if pending_work && !self.pending_work {
            self.last_progress_at = now;
        }
        self.pending_work = pending_work;
    }

    pub fn snapshot(
        &self,
        pending_work: bool,
        in_flight: bool,
        is_offline: bool,
        now: Instant,
    ) -> ShippingProgress {
        let seconds_without_progress = if pending_work && !is_offline {
            now.saturating_duration_since(self.last_progress_at)
                .as_secs()
        } else {
            0
        };
        // Stalled means wedged: work is pending, **nothing is in flight**, and
        // no completion has advanced the clock. Requiring the absence of
        // in-flight work is what separates "wedged" from "slow". A backlog
        // envelope is up to the backlog batch size, and on a real uplink one of
        // those can legitimately take longer than this threshold; reporting
        // that as "no useful progress" told the user to inspect a system that
        // was shipping in coarse steps. Every in-flight request carries its own
        // deadline, so a hung request still surfaces through the error paths
        // rather than through this flag.
        ShippingProgress {
            pending_work,
            stalled: pending_work
                && !in_flight
                && !is_offline
                && seconds_without_progress >= SHIPPING_PROGRESS_STALL_THRESHOLD_SECS,
            seconds_without_progress,
            observed_at: chrono::Utc::now().to_rfc3339(),
        }
    }
}

pub fn payload_has_pending_work(payload: &HeartbeatPayload) -> bool {
    let archive_paused =
        payload.archive_backlog.mode == "paused" || payload.archive_backlog.state == "paused";
    let scheduler_pending = payload.ship_scheduler.as_ref().is_some_and(|scheduler| {
        scheduler.ready_live > 0
            || scheduler.in_flight_live > 0
            || (!archive_paused
                && (scheduler.ready_retry > 0
                    || scheduler.ready_scan > 0
                    || scheduler.in_flight_retry > 0
                    || scheduler.in_flight_scan > 0
                    || scheduler.ready_backlog > 0
                    || scheduler.in_flight_backlog > 0))
    });
    let archive_pending = !archive_paused
        && (payload.archive_backlog.pending_ranges > 0
            || payload.archive_backlog.pending_bytes > 0);
    (!archive_paused && payload.storage_v2_outbox.pending_count > 0)
        || archive_pending
        || scheduler_pending
}

/// One machine-observed binding of an unmanaged provider CLI process to
/// its JSONL transcript. See `server/zerg/routers/heartbeat.py` and
/// `docs/specs/session-liveness-honesty.md` Phase 5.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct UnmanagedSessionBinding {
    pub machine_id: String,
    pub provider: String,
    pub provider_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_inode: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_device: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_mtime: Option<String>,
    pub observed_at: String,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct MachineEvidence {
    pub schema_version: u16,
    pub observed_at: String,
    /// Reducer-grade identities are kept beside the additive fact families so
    /// v1 fact payloads remain readable during the compatibility window.
    #[serde(default)]
    pub identities: Vec<EvidenceIdentity>,
    /// Full identity candidate set used only to prioritize this POST. Kept out
    /// of the local status file and wire envelope.
    #[serde(skip)]
    pub(crate) candidate_identities: Arc<[EvidenceIdentity]>,
    pub run: Vec<RunEvidence>,
    #[serde(default)]
    pub process: Vec<ProcessEvidence>,
    #[serde(default)]
    pub activity: Vec<ActivityEvidence>,
    #[serde(default)]
    pub control: Vec<ControlEvidence>,
    #[serde(default)]
    pub transcript: Vec<TranscriptEvidence>,
    #[serde(default)]
    pub process_snapshot_scopes: Vec<ProcessSnapshotScope>,
    #[serde(default)]
    pub readiness: Vec<ReadinessEvidence>,
    #[serde(default)]
    pub continuation: Vec<ContinuationEvidence>,
}

/// Run-scoped terminal evidence produced only when a provider adapter can
/// prove that the exact execution-owner process recorded for that run is gone.
/// A missing heartbeat, lease, socket, or TUI is never enough.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct RunEvidence {
    pub authority_class: String,
    pub provider: String,
    pub session_id: String,
    pub run_id: String,
    pub state: String,
    pub end_reason: String,
    pub process_role: String,
    pub pid: u32,
    pub process_start_time: String,
    pub boot_id: String,
    pub source: String,
    pub observed_at: String,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct EvidenceIdentity {
    pub fact_family: String,
    pub fact_index: usize,
    pub subject_key: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_epoch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_seq: Option<u64>,
    pub sequenced: bool,
    pub dedupe_key: String,
    pub evidence_hash: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct EvidenceIdentityKey {
    fact_family: String,
    subject_key: String,
    source: String,
    source_epoch: Option<String>,
}

type EvidenceIdentityKeyRef<'a> = (&'a str, &'a str, &'a str, Option<&'a str>);

impl EvidenceIdentityKey {
    fn from_identity(identity: &EvidenceIdentity) -> Self {
        Self {
            fact_family: identity.fact_family.clone(),
            subject_key: identity.subject_key.clone(),
            source: identity.source.clone(),
            source_epoch: identity.source_epoch.clone(),
        }
    }

    fn as_ref_tuple(&self) -> EvidenceIdentityKeyRef<'_> {
        (
            &self.fact_family,
            &self.subject_key,
            &self.source,
            self.source_epoch.as_deref(),
        )
    }

    fn matches_identity(&self, identity: &EvidenceIdentity) -> bool {
        self.fact_family == identity.fact_family
            && self.subject_key == identity.subject_key
            && self.source == identity.source
            && self.source_epoch == identity.source_epoch
    }
}

fn evidence_identity_key_ref(identity: &EvidenceIdentity) -> EvidenceIdentityKeyRef<'_> {
    (
        &identity.fact_family,
        &identity.subject_key,
        &identity.source,
        identity.source_epoch.as_deref(),
    )
}

fn evidence_identity_key_fingerprint(
    identity: &EvidenceIdentity,
    hash_builder: &impl BuildHasher,
) -> u64 {
    let mut hasher = hash_builder.build_hasher();
    evidence_identity_key_ref(identity).hash(&mut hasher);
    hasher.finish()
}

fn acknowledged_evidence_hash<'a>(
    hashes: &'a HashMap<u64, Vec<(EvidenceIdentityKey, String)>>,
    identity: &EvidenceIdentity,
) -> Option<&'a str> {
    let fingerprint = evidence_identity_key_fingerprint(identity, hashes.hasher());
    hashes
        .get(&fingerprint)?
        .iter()
        .find_map(|(key, hash)| key.matches_identity(identity).then_some(hash.as_str()))
}

/// Content hashes acknowledged by the Runtime Host, bounded to rows still
/// present in the latest machine-evidence projection.
#[derive(Debug, Default)]
pub(crate) struct AcknowledgedEvidenceHashes {
    // Fingerprints make per-row probes allocation-free; the full identity key
    // in each bucket keeps fingerprint collisions exact.
    hashes: HashMap<u64, Vec<(EvidenceIdentityKey, String)>>,
    last_pruned: Option<Instant>,
}

/// How often acknowledgments of rows that left the projection are dropped.
///
/// Pruning hashes every candidate key (~5,000) and ran on every status
/// build. A stale acknowledgment only orders a row that left and came back
/// with the same content after changed rows, which the host already holds;
/// the bound keeps memory proportional to the projection.
const ACKNOWLEDGED_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

impl AcknowledgedEvidenceHashes {
    pub(crate) fn prune_to_current(&mut self, candidates: &[EvidenceIdentity]) {
        let acknowledged = self.hashes.values().map(Vec::len).sum::<usize>();
        let due = self
            .last_pruned
            .is_none_or(|at| at.elapsed() >= ACKNOWLEDGED_PRUNE_INTERVAL);
        if !due && acknowledged <= candidates.len().saturating_mul(2) {
            return;
        }
        self.last_pruned = Some(Instant::now());
        let current = candidates
            .iter()
            .map(evidence_identity_key_ref)
            .collect::<HashSet<_>>();
        self.hashes.retain(|_, bucket| {
            bucket.retain(|(key, _)| current.contains(&key.as_ref_tuple()));
            !bucket.is_empty()
        });
    }

    pub(crate) fn record_send_result(
        &mut self,
        result: &std::result::Result<HeartbeatPostAck, String>,
        identities: &[EvidenceIdentity],
    ) {
        if !matches!(
            result,
            Ok(ack)
                // `partial` counts as answered. The header names refused facts
                // only by group, so they are marked with the rest; the rotation
                // re-offers acknowledged identities, so a fixed server still
                // picks them up without an engine change.
                if matches!(ack.evidence_ack.as_deref().map(str::trim), Some("applied" | "partial"))
        ) {
            return;
        }
        for identity in identities {
            let fingerprint = evidence_identity_key_fingerprint(identity, self.hashes.hasher());
            let bucket = self.hashes.entry(fingerprint).or_default();
            if let Some((_, hash)) = bucket
                .iter_mut()
                .find(|(key, _)| key.matches_identity(identity))
            {
                *hash = identity.evidence_hash.clone();
            } else {
                bucket.push((
                    EvidenceIdentityKey::from_identity(identity),
                    identity.evidence_hash.clone(),
                ));
            }
        }
    }

    pub(crate) fn prioritize(&mut self, evidence: &mut MachineEvidence, rotation: usize) {
        evidence.identities = changed_first_evidence_identities(
            &evidence.candidate_identities,
            &self.hashes,
            rotation,
        );
    }

    #[cfg(test)]
    fn identity_changed(&self, identity: &EvidenceIdentity) -> bool {
        acknowledged_evidence_hash(&self.hashes, identity) != Some(identity.evidence_hash.as_str())
    }
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ProcessSnapshotScope {
    pub scope: String,
    pub complete: bool,
    pub captured_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_boot_id: Option<String>,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ReadinessEvidence {
    pub authority_class: String,
    pub provider: String,
    pub session_id: String,
    pub operation: String,
    pub hook_installed: bool,
    pub recent_hook_observed: bool,
    pub claim_observed: bool,
    pub response_observed: bool,
    pub continuation_observed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_event: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_status: Option<String>,
    pub observed_at: String,
    pub valid_until: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_locator: Option<String>,
    #[serde(default)]
    pub reason_codes: Vec<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ContinuationEvidence {
    pub authority_class: String,
    pub provider: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub contract_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub observed_at: String,
    pub valid_until: String,
    pub source: String,
    pub raw_locator: String,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ProcessEvidence {
    pub authority_class: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub alive: bool,
    pub source: String,
    pub observed_at: String,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ActivityEvidence {
    pub authority_class: String,
    pub provider: String,
    pub session_id: String,
    /// Durable run authority. Absent phase-only observations remain
    /// diagnostic and are not eligible for run reduction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub kind: String,
    pub raw_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub source: String,
    pub observed_at: String,
    pub valid_until: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_locator: Option<String>,
    #[serde(default)]
    pub reason_codes: Vec<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ControlEvidence {
    pub authority_class: String,
    pub provider: String,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    /// Immutable adapter connection identity plus its scoped lease epoch.
    /// Scanner observations without both values remain diagnostic-only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_generation: Option<String>,
    pub ownership: String,
    pub state: String,
    /// Whether a human terminal is attached to this session right now.
    ///
    /// Distinct from `state`: a bridge can hold a healthy control path with no
    /// terminal on it. This is the axis that maps to what a user counts as
    /// "sessions I have open", so it must not be inferred from control
    /// liveness. `None` means the provider has no way to observe attachment,
    /// which is different from observing that nothing is attached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_attached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_subscription_status: Option<String>,
    pub lease_ttl_ms: u64,
    #[serde(default)]
    pub granted_operations: Vec<String>,
    pub source: String,
    pub observed_at: String,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct TranscriptEvidence {
    pub authority_class: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub provider_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_inode: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_device: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_offset: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_mtime: Option<String>,
    pub source: String,
    pub observed_at: String,
}

#[allow(clippy::too_many_arguments)]
fn exact_process_exit_evidence(
    provider: ManagedProvider,
    session_id: &str,
    run_id: Option<&str>,
    pid: Option<u32>,
    process_start_time: Option<&str>,
    boot_id: Option<&str>,
    process_snapshot_complete: bool,
    alive: bool,
    observed_at: &str,
) -> Option<RunEvidence> {
    if alive || !process_snapshot_complete {
        return None;
    }
    // Role and source come from the provider schema, the same row the Runtime
    // Host validates against, so the two sides cannot name different owners.
    let (process_role, source) = provider.run_exit_authority();
    let provider = provider.as_str();
    Some(RunEvidence {
        authority_class: "exact_process_exit".to_string(),
        provider: provider.to_string(),
        session_id: session_id.to_string(),
        run_id: nonempty(run_id)?.to_string(),
        state: "ended".to_string(),
        end_reason: "process_gone".to_string(),
        process_role: process_role.to_string(),
        pid: pid?,
        process_start_time: nonempty(process_start_time)?.to_string(),
        boot_id: nonempty(boot_id)?.to_string(),
        source: source.to_string(),
        observed_at: observed_at.to_string(),
    })
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ResolvedLocalSession {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_session_id: Option<String>,
    pub control_path: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase_observed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeline_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_user_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_source: Option<String>,
    pub workspace: ResolvedWorkspace,
    pub process: ResolvedProcess,
    pub bridge: ResolvedBridge,
    pub evidence: ResolvedEvidence,
    #[serde(default)]
    pub reason_codes: Vec<String>,
}

pub fn apply_local_titles(conn: &rusqlite::Connection, sessions: &mut [ResolvedLocalSession]) {
    for session in sessions {
        let Some(session_id) = session.session_id.as_deref() else {
            continue;
        };
        let Ok(Some(title)) = crate::state::session_title::get(conn, session_id) else {
            continue;
        };
        session.timeline_title = Some(title.title);
        session.first_user_message = Some(title.first_user_message);
        session.title_state = Some("pending".to_string());
        session.title_source = Some("prompt".to_string());
    }
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, Default)]
pub struct ResolvedWorkspace {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, Default)]
pub struct ResolvedProcess {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_start_time: Option<String>,
    /// Machine boot identity paired with pid + process-start identity. This is
    /// intentionally opaque because Linux and macOS expose different stable
    /// boot markers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
}

/// Fill the boot identity for process observations before the heartbeat leaves
/// the Machine Agent. A boot id is machine-scoped, but belongs with each
/// process tuple so a receiver never mistakes a recycled PID after reboot for
/// the prior process.
pub(crate) fn apply_machine_boot_identity(sessions: &mut [ResolvedLocalSession]) {
    let boot_id = machine_boot_id();
    apply_boot_identity(sessions, boot_id.as_deref());
}

fn apply_boot_identity(sessions: &mut [ResolvedLocalSession], boot_id: Option<&str>) {
    for session in sessions {
        if session.process.pid.is_some() {
            session.process.boot_id = boot_id.map(str::to_string);
        }
    }
}

pub(crate) fn machine_boot_id() -> Option<String> {
    MACHINE_BOOT_ID.get_or_init(detect_machine_boot_id).clone()
}

#[cfg(target_os = "linux")]
fn detect_machine_boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| format!("linux:{value}"))
}

#[cfg(target_os = "macos")]
fn detect_machine_boot_id() -> Option<String> {
    let output = Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    macos_boot_id_from_sysctl(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn detect_machine_boot_id() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn macos_boot_id_from_sysctl(raw: &str) -> Option<String> {
    let field = |name: &str| {
        raw.split_once(name)
            .and_then(|(_, tail)| tail.split(|ch: char| !ch.is_ascii_digit()).next())
            .filter(|value| !value.is_empty())
    };
    let seconds = field("sec = ")?;
    let micros = field("usec = ")?;
    Some(format!("macos:{seconds}:{micros}"))
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, Default)]
pub struct ResolvedBridge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_server_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_subscription_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_attached: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_presence: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq, Default)]
pub struct ResolvedEvidence {
    pub process_observed: bool,
    pub transcript_observed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook_seen_at: Option<String>,
    #[serde(default)]
    pub join_keys: Vec<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ManagedSessionLease {
    pub session_id: String,
    pub provider: String,
    pub machine_id: String,
    pub sequence: u64,
    pub state: String,
    /// Deprecated local fields retained only for the resolved-session wire
    /// shape. Lease construction never populates activity.
    #[serde(skip)]
    pub phase: Option<String>,
    #[serde(skip)]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_subscription_status: Option<String>,
    pub observed_at: String,
    pub lease_ttl_ms: u64,
}

/// Stats needed to build a heartbeat.
pub struct HeartbeatStats<'a> {
    pub conn: &'a rusqlite::Connection,
    pub parse_tracker: &'a RecentIssueTracker,
    pub ship_stats: &'a RecentShipStatsTracker,
    pub is_offline: bool,
    pub last_ship_at: Option<String>,
}

impl HeartbeatPayload {
    pub fn build(stats: &HeartbeatStats<'_>) -> Self {
        let storage_v2_outbox =
            pending_source_envelope::snapshot(stats.conn).unwrap_or_else(|error| {
                StorageV2OutboxSnapshot {
                    error: Some(error.to_string()),
                    ..StorageV2OutboxSnapshot::default()
                }
            });
        let history_import = crate::state::source_inventory::HistoryImportSnapshot::load_recent(
            stats.conn,
            &storage_v2_outbox,
        );
        let parse_error_count_1h = stats.parse_tracker.count_last_hour();
        let local_database_bytes = allocated_database_bytes(stats.conn).ok();
        let disk_free_bytes = get_disk_free();
        let ship_stats = stats.ship_stats.summary();

        HeartbeatPayload {
            version: BuildIdentity::current().qualified(),
            daemon_pid: std::process::id(),
            resource_usage: Some(crate::resource_usage::sample()),
            last_ship_at: stats.last_ship_at.clone(),
            last_ship_attempt_at: ship_stats.last_ship_attempt_at,
            last_ship_result: ship_stats.last_ship_result,
            last_ship_latency_ms: ship_stats.last_ship_latency_ms,
            last_ship_http_status: ship_stats.last_ship_http_status,
            last_ship_error_kind: ship_stats.last_ship_error_kind,
            last_ship_error_message: ship_stats.last_ship_error_message,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox,
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h,
            ship_attempts_1h: ship_stats.ship_attempts_1h,
            ship_successes_1h: ship_stats.ship_successes_1h,
            ship_rate_limited_1h: ship_stats.ship_rate_limited_1h,
            ship_server_errors_1h: ship_stats.ship_server_errors_1h,
            ship_payload_rejections_1h: ship_stats.ship_payload_rejections_1h,
            ship_payload_too_large_1h: ship_stats.ship_payload_too_large_1h,
            ship_retryable_client_errors_1h: ship_stats.ship_retryable_client_errors_1h,
            ship_connect_errors_1h: ship_stats.ship_connect_errors_1h,
            ship_latency_p50_ms_1h: ship_stats.ship_latency_p50_ms_1h,
            ship_latency_p95_ms_1h: ship_stats.ship_latency_p95_ms_1h,
            ship_attempts_10m: ship_stats.ship_attempts_10m,
            ship_successes_10m: ship_stats.ship_successes_10m,
            ship_rate_limited_10m: ship_stats.ship_rate_limited_10m,
            ship_server_errors_10m: ship_stats.ship_server_errors_10m,
            ship_retryable_client_errors_10m: ship_stats.ship_retryable_client_errors_10m,
            ship_connect_errors_10m: ship_stats.ship_connect_errors_10m,
            ship_lanes: ship_stats.lanes,
            events_per_sec_ewma_10s: ship_stats.events_per_sec_ewma_10s,
            bytes_per_sec_ewma_10s: ship_stats.bytes_per_sec_ewma_10s,
            local_database_bytes,
            disk_free_bytes,
            is_offline: stats.is_offline,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import,
            // Filled in by the daemon's update tick. `None` here is "not
            // looked yet", which is why the field is skipped when absent
            // rather than serialized as a null that could read as current.
            update: None,
        }
    }
}

fn allocated_database_bytes(conn: &rusqlite::Connection) -> anyhow::Result<u64> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let page_count = u64::try_from(page_count).context("database page count is negative")?;
    let page_size = u64::try_from(page_size).context("database page size is negative")?;
    page_count
        .checked_mul(page_size)
        .context("allocated database byte count overflow")
}

/// Deterministic digest for the local session truth graph.
///
/// The digest covers fields that change session identity, ownership, control,
/// or visible state. It deliberately excludes observation timestamps and
/// freshness counters so frequent heartbeats can refresh liveness without
/// forcing the Runtime Host to re-run snapshot cleanup work.
///
/// Activity is folded in explicitly. `ResolvedLocalSession::phase` is always
/// `None` in production — phases live in the ledger, not the resolved session
/// — so without this the digest was blind to every turn boundary and a
/// thinking -> idle transition never triggered a ship. Activity observations
/// only advance when a provider hook actually fires, so this does not make the
/// digest chatty.
pub fn session_snapshot_digest(payload: &HeartbeatPayload) -> String {
    let mut sessions: Vec<String> = payload
        .sessions
        .iter()
        .map(|session| {
            let mut join_keys = session.evidence.join_keys.clone();
            join_keys.sort();
            let mut reason_codes = session.reason_codes.clone();
            reason_codes.sort();
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                session.provider,
                session.session_id.as_deref().unwrap_or(""),
                session.provider_session_id.as_deref().unwrap_or(""),
                session.control_path,
                session.state,
                session.phase.as_deref().unwrap_or(""),
                session.tool_name.as_deref().unwrap_or(""),
                session.workspace.cwd.as_deref().unwrap_or(""),
                session.workspace.label.as_deref().unwrap_or(""),
                session.workspace.branch.as_deref().unwrap_or(""),
                session
                    .process
                    .pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_default(),
                session.process.process_start_time.as_deref().unwrap_or(""),
                session.process.boot_id.as_deref().unwrap_or(""),
                session.process.started_at.as_deref().unwrap_or(""),
                session
                    .bridge
                    .bridge_pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_default(),
                session
                    .bridge
                    .app_server_pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_default(),
                session.bridge.status.as_deref().unwrap_or(""),
                session
                    .bridge
                    .thread_subscription_status
                    .as_deref()
                    .unwrap_or(""),
                session.bridge.launch_mode.as_deref().unwrap_or(""),
                session
                    .bridge
                    .ui_attached
                    .map(|attached| attached.to_string())
                    .unwrap_or_default(),
                session.bridge.ui_presence.as_deref().unwrap_or(""),
                session.evidence.process_observed,
                session.evidence.transcript_observed,
                session.evidence.bridge_state.as_deref().unwrap_or(""),
                join_keys.join(","),
                reason_codes.join(",")
            )
        })
        .collect();
    sessions.sort();
    let mut activity: Vec<String> = payload
        .machine_evidence
        .iter()
        .flat_map(|evidence| evidence.activity.iter())
        .map(|fact| {
            format!(
                "{}|{}|{}|{}|{}",
                fact.provider,
                fact.session_id,
                fact.run_id.as_deref().unwrap_or(""),
                fact.kind,
                fact.tool_name.as_deref().unwrap_or(""),
            )
        })
        .collect();
    activity.sort();
    // Replacing a controller changes command authority even while idle.
    // Observation timestamps refresh evidence, not this semantic identity.
    let mut control: Vec<String> = payload
        .machine_evidence
        .iter()
        .flat_map(|evidence| evidence.control.iter())
        .map(|fact| {
            let mut operations: Vec<&str> =
                fact.granted_operations.iter().map(String::as_str).collect();
            operations.sort_unstable();
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{:?}|{}|{}|{:?}",
                fact.provider,
                fact.session_id,
                fact.run_id.as_deref().unwrap_or(""),
                fact.provider_session_id.as_deref().unwrap_or(""),
                fact.connection_id.as_deref().unwrap_or(""),
                fact.lease_generation.as_deref().unwrap_or(""),
                fact.ownership,
                fact.state,
                fact.terminal_attached,
                fact.bridge_status.as_deref().unwrap_or(""),
                fact.thread_subscription_status.as_deref().unwrap_or(""),
                operations,
            )
        })
        .collect();
    control.sort_unstable();
    let signature = format!(
        "sessions=[{}]|activity=[{}]|control=[{}]",
        sessions.join(";"),
        activity.join(";"),
        control.join(";")
    );
    let mut hasher = Sha256::new();
    hasher.update(signature.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Stable digest for retained native-resume contracts.
///
/// Contract scans refresh `observed_at` and `valid_until` on every pass. Those
/// timestamps describe evidence freshness and must not make the daemon POST a
/// heartbeat every five seconds. Identity, provider state, and availability
/// changes do need to reach the Runtime Host immediately, so only those stable
/// fields participate here.
pub fn continuation_evidence_digest(payload: &HeartbeatPayload) -> String {
    let mut contracts: Vec<String> = payload
        .machine_evidence
        .iter()
        .flat_map(|evidence| evidence.continuation.iter())
        .map(|fact| {
            serde_json::to_string(&(
                &fact.authority_class,
                &fact.provider,
                &fact.session_id,
                &fact.provider_session_id,
                &fact.cwd,
                &fact.contract_state,
                &fact.unavailable_reason,
                &fact.source,
                &fact.raw_locator,
            ))
            .expect("typed continuation evidence must serialize")
        })
        .collect();
    contracts.sort();
    stable_component(&format!("continuation=[{}]", contracts.join(";")))
}

/// Build lease views from a pre-collected set of bridge observations.
/// Kept pure (no fs/ps side effects) so the reaper and tests can share
/// the same scan pass.
pub(crate) fn leases_from_observations(
    machine_id: &str,
    observations: &[CodexBridgeObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::with_capacity(observations.len());

    for obs in observations {
        if codex_bridge_observation_is_stopped(obs) {
            continue;
        }
        // Retained crash state is evidence for closing its run, not a session:
        // with no bridge, app server or terminal alive there is nothing to
        // control, and a "detached" lease would show it forever (three dead
        // 2026-07-31 launches still listed on 2026-10-04). Same rule as
        // `leases_from_claude_channel_observations`.
        if !obs.bridge_alive && !obs.app_server_alive && !obs.has_tui_attachment {
            continue;
        }
        let thread_failed = matches!(
            obs.thread_subscription_status.as_deref(),
            Some("failed") | Some("provider_thread_switched")
        );
        let has_bridge_error = obs
            .last_error
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty());
        let bridge_ready = obs.status == "ready";

        let detached_ui_control_ready = is_detached_ui_launch(obs)
            && bridge_ready
            && obs.app_server_alive
            && obs
                .thread_id
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
        let provider_thread_switched =
            obs.thread_subscription_status.as_deref() == Some("provider_thread_switched");
        let lease_state = if !obs.bridge_alive || provider_thread_switched {
            "detached"
        } else if (bridge_ready && obs.has_tui_attachment || detached_ui_control_ready)
            && !thread_failed
            && !has_bridge_error
        {
            "attached"
        } else {
            "degraded"
        };

        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "codex".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: lease_state.to_string(),
            phase: None,
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: obs.thread_subscription_status.clone(),
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }

    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

fn codex_bridge_observation_is_stopped(obs: &CodexBridgeObservation) -> bool {
    obs.status.trim().eq_ignore_ascii_case("stopped")
}

/// Build managed-session leases for Claude channel sessions.
///
/// Only live Claude provider processes are emitted. Disappearance withdraws
/// the current control observation; terminal lifecycle remains explicit
/// provider/process evidence rather than a lease-side inference.
pub(crate) fn leases_from_claude_channel_observations(
    machine_id: &str,
    observations: &[ClaudeChannelObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::with_capacity(observations.len());

    for obs in observations {
        if !obs.claude_alive {
            continue;
        }
        let lease_state = if obs.ready && obs.bridge_alive {
            "attached"
        } else {
            "degraded"
        };

        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "claude".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: lease_state.to_string(),
            phase: None,
            tool_name: None,
            bridge_status: Some(if obs.ready && obs.bridge_alive {
                "ready".to_string()
            } else if obs.bridge_alive {
                "not_ready".to_string()
            } else {
                "bridge_down".to_string()
            }),
            thread_subscription_status: None,
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }

    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

/// Build managed-session leases for OpenCode server-bridge sessions.
///
/// OpenCode does not have a separate lease sidecar like Codex. A live
/// `opencode serve` process plus Longhouse's private bridge state is the
/// readiness observation. Dead state files are omitted from the complete
/// heartbeat snapshot so the Runtime Host can detach the prior connection.
pub(crate) fn leases_from_opencode_server_observations(
    machine_id: &str,
    observations: &[OpenCodeServerObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::with_capacity(observations.len());

    for obs in observations {
        if !obs.server_alive {
            continue;
        }
        let state = if obs.health_ready {
            "attached"
        } else {
            "degraded"
        };
        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "opencode".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: state.to_string(),
            phase: None,
            tool_name: None,
            bridge_status: Some(
                if obs.health_ready {
                    "ready"
                } else {
                    "health_unavailable"
                }
                .to_string(),
            ),
            thread_subscription_status: None,
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }

    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

/// Cursor Helm leases: a live `longhouse cursor` launcher (pid alive + control
/// socket present) is the readiness observation. Dead state files are omitted so
/// the Runtime Host detaches the prior connection. There is no separate lease
/// sidecar; the launcher's state file + socket IS the liveness signal.
pub(crate) fn leases_from_cursor_helm_observations(
    machine_id: &str,
    observations: &[CursorHelmObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::with_capacity(observations.len());

    for obs in observations {
        if !obs.live {
            continue;
        }
        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "cursor".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: "attached".to_string(),
            phase: None,
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }

    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

/// Pi Helm leases are live only while the exact launcher, provider process, and
/// authenticated extension channel are all present. A retained stopped state
/// remains evidence for resume but never projects a live control lease.
pub(crate) fn leases_from_pi_helm_observations(
    machine_id: &str,
    observations: &[PiHelmObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::new();
    for obs in observations {
        if !obs.live {
            continue;
        }
        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "pi".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: "attached".to_string(),
            phase: None,
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }
    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

/// OMP leases require both exact process ownership and a ready native control
/// channel. Process-only observations remain available as exit evidence.
///
pub(crate) fn leases_from_omp_helm_observations(
    machine_id: &str,
    observations: &[OmpHelmObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::new();
    for obs in observations {
        if !obs.live || !obs.control_ready {
            continue;
        }
        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "omp".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: "attached".to_string(),
            phase: obs.phase.clone(),
            tool_name: obs.tool_name.clone(),
            bridge_status: Some(obs.status.clone()),
            thread_subscription_status: None,
            observed_at: obs.updated_at.clone().if_empty(observed_at.clone()),
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }
    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

/// Antigravity leases, derived from launcher ownership plus fresh hook evidence.
///
/// Without these the provider never appears in `managed_sessions`, and every
/// server-side reconciliation that promotes control capability iterates that
/// list -- so hook readiness could be shipped and then consumed by nothing.
/// A hook that has been observed recently is the attach evidence here; there
/// is no bridge process to be ready. Shadow sessions have no launcher identity,
/// and historical state files have no fresh presence, so neither can become a
/// managed lease. Omitting a stale owned observation from this complete
/// compatibility snapshot withdraws its former live presence; retained launch
/// and detached-control evidence remain in their typed fact families.
pub(crate) fn leases_from_antigravity_observations(
    machine_id: &str,
    observations: &[AntigravityHookObservation],
    now: DateTime<Utc>,
) -> Vec<ManagedSessionLease> {
    let sequence = now.timestamp_millis().max(0) as u64;
    let observed_at = now.to_rfc3339();
    let mut leases = Vec::with_capacity(observations.len());

    for obs in observations {
        let owned = obs
            .connection_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
            && obs
                .lease_generation
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
        if obs.session_id.trim().is_empty() || !owned || !antigravity_control_is_live(obs, now) {
            continue;
        }
        leases.push(ManagedSessionLease {
            session_id: obs.session_id.clone(),
            provider: "antigravity".to_string(),
            machine_id: machine_id.trim().to_string(),
            sequence,
            state: "attached".to_string(),
            phase: obs.state.clone(),
            tool_name: None,
            // PTY-owned sessions stay ready while the verified provider process
            // lives; legacy process-less state files fall back to hook freshness.
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: if obs.provider_alive {
                observed_at.clone()
            } else {
                obs.updated_at.clone().if_empty(observed_at.clone())
            },
            lease_ttl_ms: 15 * 60 * 1000,
        });
    }

    leases.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    leases
}

#[cfg(test)]
pub fn filter_unmanaged_bindings_owned_by_managed_observations(
    bindings: Vec<UnmanagedSessionBinding>,
    codex_observations: &[CodexBridgeObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
) -> Vec<UnmanagedSessionBinding> {
    filter_unmanaged_bindings_owned_by_managed_observations_with_omp(
        bindings,
        codex_observations,
        claude_observations,
        opencode_observations,
        cursor_observations,
        pi_observations,
        &[],
    )
}

pub fn filter_unmanaged_bindings_owned_by_managed_observations_with_omp(
    bindings: Vec<UnmanagedSessionBinding>,
    codex_observations: &[CodexBridgeObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    omp_observations: &[OmpHelmObservation],
) -> Vec<UnmanagedSessionBinding> {
    let managed_codex = ManagedCodexKeys::from_observations(codex_observations);
    let managed_claude = ManagedClaudeKeys::from_observations(claude_observations);
    let mut managed_pids = HashSet::new();
    for observation in codex_observations {
        if observation.bridge_alive {
            managed_pids.insert(observation.bridge_pid);
        }
        if observation.app_server_alive {
            managed_pids.extend(observation.app_server_pid);
        }
    }
    for observation in claude_observations {
        if observation.claude_alive {
            managed_pids.extend(observation.claude_pid);
        }
        if observation.bridge_alive {
            managed_pids.extend(observation.bridge_pid);
        }
    }
    for observation in opencode_observations {
        if observation.server_alive {
            managed_pids.extend(observation.pid);
        }
    }
    for observation in cursor_observations {
        if observation.live {
            managed_pids.extend(observation.launcher_pid);
            managed_pids.extend(observation.cursor_pid);
        }
    }
    for observation in pi_observations {
        // `live` is control readiness. Process ownership is narrower and still
        // provable while the channel is starting or degraded: the scanner only
        // sets these flags after matching the recorded PID birth identity.
        if observation.launcher_alive {
            managed_pids.extend(observation.launcher_pid);
        }
        if observation.provider_alive {
            managed_pids.extend(observation.provider_pid);
        }
    }
    for observation in omp_observations {
        if observation.launcher_alive {
            managed_pids.extend(observation.launcher_pid);
        }
        if observation.provider_alive {
            managed_pids.extend(observation.provider_pid);
        }
    }

    bindings
        .into_iter()
        .filter(|binding| {
            !binding.pid.is_some_and(|pid| managed_pids.contains(&pid))
                && !binding_owned_by_codex(binding, &managed_codex)
                && !binding_owned_by_claude(binding, &managed_claude)
        })
        .collect()
}

/// Build the additive v1 evidence envelope directly from scanner/ledger facts.
/// This must not consume `ManagedSessionLease` or `ResolvedLocalSession`: both
/// are compatibility projections that already mix independent authorities.
/// Stamp the enumeration time onto every process-snapshot scope.
///
/// The envelope carries when the evidence was *sent*; a scope carries when the
/// machine state was *observed*. Absence authority lasts only as long as that
/// observation is current, so the two cannot share one timestamp.
pub(crate) fn stamp_scope_capture_time(evidence: &mut MachineEvidence, captured_at: &str) {
    let captured_at = captured_at.trim();
    if captured_at.is_empty() {
        return;
    }
    for scope in evidence.process_snapshot_scopes.iter_mut() {
        scope.captured_at = captured_at.to_string();
    }
}

#[cfg(test)]
pub(crate) fn machine_evidence_from_observations(
    machine_id: &str,
    codex_observations: &[CodexBridgeObservation],
    antigravity_observations: &[AntigravityHookObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    unmanaged_bindings: &[UnmanagedSessionBinding],
    phase_rows: &[PhaseLedgerRow],
    managed_snapshot_complete: bool,
    unmanaged_snapshot_complete: bool,
    now: DateTime<Utc>,
    continuation_observations: Option<&[crate::managed_resume_scan::ResumeContractObservation]>,
    evidence_rotation: usize,
) -> MachineEvidence {
    machine_evidence_from_observations_with_omp(
        machine_id,
        codex_observations,
        antigravity_observations,
        claude_observations,
        opencode_observations,
        cursor_observations,
        pi_observations,
        &[],
        unmanaged_bindings,
        phase_rows,
        managed_snapshot_complete,
        unmanaged_snapshot_complete,
        now,
        continuation_observations,
        evidence_rotation,
    )
}

/// Machine evidence for a status build, reusing the last build's
/// observation-derived families while their inputs are unchanged.
///
/// Most rebuilds are phase changes (15 ms debounce while a session works):
/// the managed observations are the same snapshot as the previous build, yet
/// every run, process, control, transcript, readiness and continuation fact
/// (~5,000 on cinder, mostly retained history) and its identity was derived
/// again. With `reuse_key` naming that snapshot, those families are reused
/// for up to [`MACHINE_EVIDENCE_REUSE_MAX_AGE`] and only activity (the phase
/// rows) is rebuilt. Reused facts keep the `observed_at` of the build that
/// derived them, which is truthful: that is when they were observed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn machine_evidence_reusing_observations(
    reuse_key: u64,
    machine_id: &str,
    codex_observations: &[CodexBridgeObservation],
    antigravity_observations: &[AntigravityHookObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    omp_observations: &[OmpHelmObservation],
    unmanaged_bindings: &[UnmanagedSessionBinding],
    phase_rows: &[PhaseLedgerRow],
    managed_snapshot_complete: bool,
    unmanaged_snapshot_complete: bool,
    now: DateTime<Utc>,
    continuation_observations: &[crate::managed_resume_scan::ResumeContractObservation],
    evidence_rotation: usize,
) -> MachineEvidence {
    let reused = REUSABLE_MACHINE_EVIDENCE.lock().ok().and_then(|cache| {
        cache
            .as_ref()
            .filter(|cached| {
                cached.key == reuse_key && cached.at.elapsed() < MACHINE_EVIDENCE_REUSE_MAX_AGE
            })
            .map(|cached| (cached.evidence.clone(), cached.families.clone()))
    });
    let Some((mut evidence, mut families)) = reused else {
        let evidence = machine_evidence_from_observations_with_omp(
            machine_id,
            codex_observations,
            antigravity_observations,
            claude_observations,
            opencode_observations,
            cursor_observations,
            pi_observations,
            omp_observations,
            unmanaged_bindings,
            phase_rows,
            managed_snapshot_complete,
            unmanaged_snapshot_complete,
            now,
            Some(continuation_observations),
            evidence_rotation,
        );
        let families = family_identities(&evidence.candidate_identities);
        if let Ok(mut cache) = REUSABLE_MACHINE_EVIDENCE.lock() {
            *cache = Some(ReusableMachineEvidence {
                key: reuse_key,
                at: Instant::now(),
                evidence: evidence.clone(),
                families,
            });
        }
        return evidence;
    };
    let mut activity = activity_evidence_from_phase_rows(
        phase_rows,
        codex_observations,
        antigravity_observations,
        claude_observations,
        opencode_observations,
        cursor_observations,
        pi_observations,
        omp_observations,
    );
    sort_activity_evidence(&mut activity);
    activity.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    families[ACTIVITY_FAMILY] =
        reducer_evidence_identity_families(machine_id, &[], &[], &activity, &[], &[], &[], &[])
            [ACTIVITY_FAMILY]
            .clone();
    evidence.activity = activity;
    evidence.identities =
        select_rotating_identity_window(&families, evidence_rotation, MAX_REDUCER_EVIDENCE_FACTS);
    evidence.candidate_identities = Arc::from(families.into_iter().flatten().collect::<Vec<_>>());
    let envelope_observed_at = now.to_rfc3339();
    for scope in &mut evidence.process_snapshot_scopes {
        scope.captured_at = envelope_observed_at.clone();
    }
    evidence.observed_at = envelope_observed_at;
    evidence
}

/// How long observation-derived evidence is reused. The managed observation
/// scan runs every 5 s and starts a new snapshot (a new key); this bounds the
/// time-dependent facts (hook liveness, readiness) to the same horizon.
const MACHINE_EVIDENCE_REUSE_MAX_AGE: Duration = Duration::from_secs(5);

/// Index of the activity family in `reducer_evidence_identity_families`.
const ACTIVITY_FAMILY: usize = 1;

const IDENTITY_FAMILY_NAMES: [&str; 7] = [
    "process",
    "activity",
    "control",
    "transcript",
    "readiness",
    "run",
    "continuation",
];

struct ReusableMachineEvidence {
    key: u64,
    at: Instant,
    evidence: MachineEvidence,
    families: [Vec<EvidenceIdentity>; 7],
}

static REUSABLE_MACHINE_EVIDENCE: LazyLock<std::sync::Mutex<Option<ReusableMachineEvidence>>> =
    LazyLock::new(Default::default);

static DETACHED_CONTROL_OBSERVED_AT: LazyLock<
    std::sync::Mutex<HashMap<(String, String, String, String), (DateTime<Utc>, String)>>,
> = LazyLock::new(Default::default);

fn control_observed_at(
    machine_id: &str,
    provider: &str,
    session_id: &str,
    run_id: Option<&str>,
    updated_at: &str,
    state: &str,
    now: DateTime<Utc>,
    envelope_observed_at: &str,
) -> String {
    let key = (
        machine_id.to_string(),
        provider.to_string(),
        session_id.to_string(),
        format!("{}:{}", run_id.unwrap_or_default(), updated_at.trim()),
    );
    let Ok(mut map) = DETACHED_CONTROL_OBSERVED_AT.lock() else {
        return envelope_observed_at.to_string();
    };
    if state != "detached" {
        map.remove(&key);
        return envelope_observed_at.to_string();
    }
    if map.len() > 8192 {
        map.clear();
    }
    if let Some((cached_now, cached_ts)) = map.get(&key) {
        let delta = now.signed_duration_since(*cached_now);
        if delta >= chrono::Duration::zero() && delta <= chrono::Duration::hours(24) {
            return cached_ts.clone();
        }
    }
    map.insert(key, (now, envelope_observed_at.to_string()));
    envelope_observed_at.to_string()
}

/// Lease on an Antigravity control fact; the Runtime Host serves it as current
/// until `observed_at` plus this.
const ANTIGRAVITY_CONTROL_LEASE_TTL_MS: u64 = 15 * 60 * 1000;

/// What each standing fact last said and the timestamps it said it with, keyed
/// by fact family, machine and subject. See `held_restatement_times`.
type RestatementKey = (&'static str, String, String);

static RESTATED_FACTS: LazyLock<
    std::sync::Mutex<HashMap<RestatementKey, (String, DateTime<Utc>, Vec<String>)>>,
> = LazyLock::new(Default::default);

/// The timestamps to send for a standing fact that is restated only when it
/// changes or needs renewing.
///
/// A standing fact (a control lease, a retained launch contract) is
/// re-observed on every scan, and its timestamps are part of its evidence
/// hash, so stamping each scan's time made every heartbeat carry it as a
/// changed fact. `content` is the fact without its timestamps, the rule
/// `continuation_evidence_digest` and the Runtime Host's continuation
/// coalescing use. While it is unchanged, the timestamps it was first stated
/// with are returned; any change, or `renew_after` passing since then, takes
/// `current` (this scan's) at once.
fn held_restatement_times(
    key: RestatementKey,
    content: String,
    observed: DateTime<Utc>,
    renew_after: chrono::Duration,
    current: Vec<String>,
) -> Vec<String> {
    let Ok(mut stated) = RESTATED_FACTS.lock() else {
        return current;
    };
    if let Some((stated_content, stated_observed, stated_times)) = stated.get(&key) {
        let age = observed.signed_duration_since(*stated_observed);
        if *stated_content == content && age >= chrono::Duration::zero() && age < renew_after {
            return stated_times.clone();
        }
    }
    if stated.len() > 16_384 {
        stated.clear();
    }
    stated.insert(key, (content, observed, current.clone()));
    current
}

/// `observed_at` for a control fact, renewed a third of the way into its lease
/// so the served lease (`observed_at + lease_ttl_ms`) never lapses while the
/// engine runs. Unchanged Antigravity hook-scan control was restated every
/// scan (about 69 facts a minute on one machine), and each restatement
/// rewrote the catalog head and woke the session's stream.
fn renewed_control_observed_at(
    machine_id: &str,
    fact: &ControlEvidence,
    now: DateTime<Utc>,
    envelope_observed_at: &str,
) -> String {
    let content = serde_json::to_string(&ControlEvidence {
        observed_at: String::new(),
        ..fact.clone()
    })
    .expect("typed control evidence must serialize");
    held_restatement_times(
        (
            "control",
            machine_id.to_string(),
            format!("{}:{}", fact.provider, fact.session_id),
        ),
        content,
        now,
        chrono::Duration::milliseconds((fact.lease_ttl_ms / 3) as i64),
        vec![envelope_observed_at.to_string()],
    )
    .swap_remove(0)
}

/// Hold a retained launch contract's `observed_at` and `valid_until` while it
/// is unchanged, renewing a third of the way into its validity window.
///
/// The scan restamps every contract each pass. The Runtime Host already
/// coalesces those renewals before they reach the catalog
/// (`fact_reducer.coalesce_renewals`), but on the engine each one was still a
/// changed fact that led the heartbeat's identity window and crowded out real
/// changes. Readers keep a contract for 12 hours past `observed_at` and only
/// rank fresh heads first, so a head renewed with two thirds of its window
/// left serves the same as one restamped every scan.
fn renew_continuation_times(machine_id: &str, fact: &mut ContinuationEvidence) {
    let (Some(observed), Some(valid_until)) = (
        parse_utc(Some(&fact.observed_at)),
        parse_utc(Some(&fact.valid_until)),
    ) else {
        return;
    };
    let window = valid_until.signed_duration_since(observed);
    if window <= chrono::Duration::zero() {
        return;
    }
    let content = serde_json::to_string(&ContinuationEvidence {
        observed_at: String::new(),
        valid_until: String::new(),
        ..fact.clone()
    })
    .expect("typed continuation evidence must serialize");
    let mut times = held_restatement_times(
        (
            "continuation",
            machine_id.to_string(),
            format!("{}:{}:{}", fact.provider, fact.session_id, fact.raw_locator),
        ),
        content,
        observed,
        window / 3,
        vec![fact.observed_at.clone(), fact.valid_until.clone()],
    );
    fact.valid_until = times.pop().unwrap_or_default();
    fact.observed_at = times.pop().unwrap_or_default();
}

/// Regroup the flattened candidate identities into their reducer families.
fn family_identities(candidates: &[EvidenceIdentity]) -> [Vec<EvidenceIdentity>; 7] {
    let mut families: [Vec<EvidenceIdentity>; 7] = Default::default();
    for identity in candidates {
        if let Some(index) = IDENTITY_FAMILY_NAMES
            .iter()
            .position(|name| *name == identity.fact_family)
        {
            families[index].push(identity.clone());
        }
    }
    families
}

fn sort_activity_evidence(activity: &mut [ActivityEvidence]) {
    activity.sort_by(|a, b| (&a.provider, &a.session_id).cmp(&(&b.provider, &b.session_id)));
}

/// Activity facts from the phase ledger. The row's own run id is the
/// authority: the producer observed the phase in that run, so a session that
/// resumed cannot ship the previous run's trailing phase stamped with the new
/// run id. A live observation is the fallback for rows whose producer could
/// not name a run — and it vanishes the moment a launcher exits, which is why
/// the closing `idle` of a managed session depends on the row carrying its
/// own identity.
fn activity_evidence_from_phase_rows(
    phase_rows: &[PhaseLedgerRow],
    codex_observations: &[CodexBridgeObservation],
    antigravity_observations: &[AntigravityHookObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    omp_observations: &[OmpHelmObservation],
) -> Vec<ActivityEvidence> {
    fn run_ids<'a, T>(
        observations: &'a [T],
        session_id: impl Fn(&'a T) -> &'a str,
        run_id: impl Fn(&'a T) -> Option<&'a str>,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        observations
            .iter()
            .filter_map(move |observation| Some((session_id(observation), run_id(observation)?)))
    }
    let managed_run_ids = run_ids(
        codex_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    )
    .chain(run_ids(
        claude_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    .chain(run_ids(
        opencode_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    .chain(run_ids(
        cursor_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    .chain(run_ids(
        pi_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    .chain(run_ids(
        omp_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    // The Antigravity hook writes phase rows without a run; the Helm launcher
    // seeds the run into the hook state. Without it every Helm phase was
    // dropped and the session served "Activity unknown" while it worked.
    .chain(run_ids(
        antigravity_observations,
        |o| &o.session_id,
        |o| o.run_id.as_deref(),
    ))
    .collect::<HashMap<_, _>>();
    phase_rows
        .iter()
        .filter_map(|row| {
            let run_id = match row.run_id.as_deref() {
                Some(run_id) => Some(run_id),
                None => managed_run_ids.get(row.session_id.as_str()).copied(),
            }?;
            Some(activity_evidence_from_phase_row(row, Some(run_id)))
        })
        .collect()
}

pub(crate) fn machine_evidence_from_observations_with_omp(
    machine_id: &str,
    codex_observations: &[CodexBridgeObservation],
    antigravity_observations: &[AntigravityHookObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    omp_observations: &[OmpHelmObservation],
    unmanaged_bindings: &[UnmanagedSessionBinding],
    phase_rows: &[PhaseLedgerRow],
    managed_snapshot_complete: bool,
    unmanaged_snapshot_complete: bool,
    now: DateTime<Utc>,
    continuation_observations: Option<&[crate::managed_resume_scan::ResumeContractObservation]>,
    evidence_rotation: usize,
) -> MachineEvidence {
    let envelope_observed_at = now.to_rfc3339();
    let boot_id = machine_boot_id();
    let mut run = Vec::new();
    let mut process = Vec::new();
    let mut control = Vec::new();
    let mut transcript = Vec::new();
    let mut readiness = antigravity_observations
        .iter()
        .map(|observation| antigravity_readiness_evidence(observation, now))
        .collect::<Vec<_>>();
    // Control facts only for sessions Longhouse launched. The identity is
    // seeded by the Helm launcher, so its presence *is* the ownership claim; a
    // Shadow `agy` the user started has none and stays observe-only.
    for observation in antigravity_observations {
        let (Some(connection_id), Some(lease_generation)) = (
            nonempty(observation.connection_id.as_deref()),
            nonempty(observation.lease_generation.as_deref()),
        ) else {
            continue;
        };
        let attached = antigravity_control_is_live(observation, now);
        let mut fact = ControlEvidence {
            authority_class: "provider_control".to_string(),
            provider: "antigravity".to_string(),
            // PTY-launched sessions record `provider_pid` and own the terminal;
            // legacy hook-only records have no process identity, so report None.
            terminal_attached: if observation.provider_pid.is_some() {
                Some(observation.provider_alive)
            } else {
                None
            },
            session_id: observation.session_id.clone(),
            provider_session_id: observation.provider_session_id.clone(),
            connection_id: Some(connection_id.to_string()),
            lease_generation: Some(lease_generation.to_string()),
            run_id: observation.run_id.clone(),
            granted_operations: granted_control_operations("antigravity", attached),
            ownership: "managed".to_string(),
            state: if attached { "attached" } else { "detached" }.to_string(),
            bridge_status: Some(if attached { "ready" } else { "unavailable" }.to_string()),
            thread_subscription_status: None,
            lease_ttl_ms: ANTIGRAVITY_CONTROL_LEASE_TTL_MS,
            source: "antigravity_hook_scan".to_string(),
            observed_at: String::new(),
        };
        fact.observed_at =
            renewed_control_observed_at(machine_id, &fact, now, &envelope_observed_at);
        control.push(fact);
    }
    let scanned_continuation;
    let continuation_observations = if let Some(observations) = continuation_observations {
        observations
    } else {
        scanned_continuation = crate::config::get_longhouse_home()
            .ok()
            .map(|home| crate::managed_resume_scan::scan_resume_contracts(&home, now))
            .unwrap_or_default();
        &scanned_continuation
    };
    let mut continuation = continuation_observations
        .iter()
        .cloned()
        .map(|observation| ContinuationEvidence {
            authority_class: "retained_launch_contract".to_string(),
            provider: observation.provider,
            session_id: observation.session_id,
            provider_session_id: observation.provider_session_id,
            cwd: observation.cwd,
            contract_state: observation.contract_state,
            unavailable_reason: observation.unavailable_reason,
            observed_at: observation.observed_at,
            valid_until: observation.valid_until,
            source: observation.source,
            raw_locator: observation.raw_locator,
        })
        .map(|mut fact| {
            renew_continuation_times(machine_id, &mut fact);
            fact
        })
        .collect::<Vec<_>>();

    let observed_at = |value: &str| {
        if value.trim().is_empty() {
            envelope_observed_at.clone()
        } else {
            value.to_string()
        }
    };

    for obs in codex_observations {
        let at = observed_at(&obs.updated_at);
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Codex,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.app_server_pid,
            obs.app_server_process_start_time.as_deref(),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.app_server_alive,
            &at,
        ) {
            run.push(terminal);
        }
        process.push(ProcessEvidence {
            authority_class: "exact_process_identity".to_string(),
            provider: "codex".to_string(),
            session_id: Some(obs.session_id.clone()),
            provider_session_id: obs.thread_id.clone(),
            role: "bridge".to_string(),
            pid: Some(obs.bridge_pid),
            process_start_time: obs.bridge_process_start_time.clone(),
            boot_id: boot_id.clone(),
            cwd: obs.cwd.clone(),
            alive: obs.bridge_alive,
            source: "codex_bridge_scan".to_string(),
            observed_at: at.clone(),
        });
        if let Some(pid) = obs.app_server_pid {
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "codex".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: obs.thread_id.clone(),
                role: "app_server".to_string(),
                pid: Some(pid),
                process_start_time: obs.app_server_process_start_time.clone(),
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: obs.app_server_alive,
                source: "codex_bridge_scan".to_string(),
                observed_at: at.clone(),
            });
        }
        if !codex_bridge_observation_is_stopped(obs) && obs.run_id.is_some() {
            let thread_failed = matches!(
                obs.thread_subscription_status.as_deref(),
                Some("failed") | Some("provider_thread_switched")
            );
            let has_bridge_error = obs
                .last_error
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
            let detached_control_ready = is_detached_ui_launch(obs)
                && obs.status == "ready"
                && obs.app_server_alive
                && obs
                    .thread_id
                    .as_deref()
                    .is_some_and(|value| !value.trim().is_empty());
            let provider_thread_switched =
                obs.thread_subscription_status.as_deref() == Some("provider_thread_switched");
            let state = if !obs.bridge_alive || provider_thread_switched {
                "detached"
            } else if (obs.status == "ready" && obs.has_tui_attachment || detached_control_ready)
                && !thread_failed
                && !has_bridge_error
            {
                "attached"
            } else {
                "degraded"
            };
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "codex".to_string(),
                terminal_attached: Some(obs.has_tui_attachment),
                session_id: obs.session_id.clone(),
                provider_session_id: obs.thread_id.clone(),
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: obs.run_id.clone(),
                granted_operations: granted_control_operations("codex", state == "attached"),
                ownership: "managed".to_string(),
                state: state.to_string(),
                bridge_status: Some("ready".to_string()),
                thread_subscription_status: obs.thread_subscription_status.clone(),
                lease_ttl_ms: 15 * 60 * 1000,
                source: "codex_bridge_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "codex",
                    &obs.session_id,
                    obs.run_id.as_deref(),
                    &obs.updated_at,
                    state,
                    now,
                    &envelope_observed_at,
                ),
            });
        }
        if let Some(provider_session_id) = obs
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            transcript.push(TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "codex".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: provider_session_id.to_string(),
                source_path: obs.thread_path.clone(),
                source_inode: None,
                source_device: None,
                source_offset: None,
                source_mtime: None,
                source: "codex_bridge_scan".to_string(),
                observed_at: at,
            });
        }
    }

    for obs in claude_observations {
        let at = observed_at(&obs.updated_at);
        // A Claude exit fact needs the bridge gone too. `claude_pid` falls back
        // to the MCP server's parent pid, and the identity check needs an argv
        // token whose basename is exactly `claude`, so a live session launched
        // through a wrapper (node, shell, npx) can read as dead while its bridge
        // is still running. Emitting `process_gone` there would end a live run.
        //
        // The fact is stamped with the row's last update rather than the
        // envelope time: the host records `ended_at` from it, and an unobserved
        // exit is usually hours older than the heartbeat that notices it.
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Claude,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.claude_pid,
            Some(&obs.started_at),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.claude_alive || obs.bridge_alive,
            &at,
        ) {
            run.push(terminal);
        }
        if let Some(pid) = obs.claude_pid {
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "claude".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: obs.provider_session_id.clone(),
                role: "provider".to_string(),
                pid: Some(pid),
                process_start_time: Some(obs.started_at.clone())
                    .filter(|value| !value.trim().is_empty()),
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: obs.claude_alive,
                source: "claude_channel_scan".to_string(),
                observed_at: at.clone(),
            });
        }
        if let Some(pid) = obs.bridge_pid {
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "claude".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: obs.provider_session_id.clone(),
                role: "bridge".to_string(),
                pid: Some(pid),
                process_start_time: Some(obs.started_at.clone())
                    .filter(|value| !value.trim().is_empty()),
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: obs.bridge_alive,
                source: "claude_channel_scan".to_string(),
                observed_at: at.clone(),
            });
        }
        if let Some(run_id) = &obs.run_id {
            let state = if !obs.claude_alive {
                "detached"
            } else if obs.ready && obs.bridge_alive {
                "attached"
            } else {
                "degraded"
            };
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "claude".to_string(),
                terminal_attached: Some(obs.claude_foreground_tui),
                session_id: obs.session_id.clone(),
                provider_session_id: obs.provider_session_id.clone(),
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: Some(run_id.clone()),
                granted_operations: granted_control_operations("claude", state == "attached"),
                ownership: "managed".to_string(),
                state: state.to_string(),
                bridge_status: Some(
                    if obs.ready && obs.bridge_alive {
                        "ready"
                    } else if obs.bridge_alive {
                        "not_ready"
                    } else {
                        "bridge_down"
                    }
                    .to_string(),
                ),
                thread_subscription_status: None,
                lease_ttl_ms: 15 * 60 * 1000,
                source: "claude_channel_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "claude",
                    &obs.session_id,
                    Some(run_id.as_str()),
                    &obs.updated_at,
                    state,
                    now,
                    &envelope_observed_at,
                ),
            });
        }
        if let Some(provider_session_id) = obs
            .provider_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            transcript.push(TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "claude".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: provider_session_id.to_string(),
                source_path: None,
                source_inode: None,
                source_device: None,
                source_offset: None,
                source_mtime: None,
                source: "claude_channel_scan".to_string(),
                observed_at: at,
            });
        }
    }

    for obs in opencode_observations {
        let at = observed_at(&obs.updated_at);
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Opencode,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.pid,
            Some(&obs.process_start_time),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.server_alive,
            &at,
        ) {
            run.push(terminal);
        }
        if let Some(pid) = obs.pid {
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "opencode".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: Some(obs.provider_session_id.clone()),
                role: "provider".to_string(),
                pid: Some(pid),
                process_start_time: Some(obs.process_start_time.clone())
                    .filter(|value| !value.trim().is_empty()),
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: obs.server_alive,
                source: "opencode_server_scan".to_string(),
                observed_at: at.clone(),
            });
        }
        if let Some(run_id) = &obs.run_id {
            let state = if !obs.server_alive {
                "detached"
            } else if obs.health_ready {
                "attached"
            } else {
                "degraded"
            };
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "opencode".to_string(),
                terminal_attached: Some(obs.has_tui_attachment),
                session_id: obs.session_id.clone(),
                provider_session_id: Some(obs.provider_session_id.clone()),
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: Some(run_id.clone()),
                granted_operations: granted_control_operations("opencode", state == "attached"),
                ownership: "managed".to_string(),
                state: state.to_string(),
                bridge_status: Some(
                    if obs.health_ready {
                        "ready"
                    } else {
                        "health_unavailable"
                    }
                    .to_string(),
                ),
                thread_subscription_status: None,
                lease_ttl_ms: 15 * 60 * 1000,
                source: "opencode_server_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "opencode",
                    &obs.session_id,
                    Some(run_id.as_str()),
                    &obs.updated_at,
                    state,
                    now,
                    &envelope_observed_at,
                ),
            });
        }
        transcript.push(TranscriptEvidence {
            authority_class: "source_cursor".to_string(),
            provider: "opencode".to_string(),
            session_id: Some(obs.session_id.clone()),
            provider_session_id: obs.provider_session_id.clone(),
            source_path: None,
            source_inode: None,
            source_device: None,
            source_offset: None,
            source_mtime: None,
            source: "opencode_server_scan".to_string(),
            observed_at: at,
        });
    }

    for obs in cursor_observations {
        let at = observed_at(&obs.updated_at);
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Cursor,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.launcher_pid,
            obs.launcher_process_start_time.as_deref(),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.launcher_alive,
            &at,
        ) {
            run.push(terminal);
        }
        for (role, pid, start_time, alive) in [
            (
                "launcher",
                obs.launcher_pid,
                obs.launcher_process_start_time.clone(),
                obs.launcher_alive,
            ),
            (
                "provider",
                obs.cursor_pid,
                obs.cursor_process_start_time.clone(),
                obs.cursor_pid.is_some(),
            ),
        ] {
            if let Some(pid) = pid {
                process.push(ProcessEvidence {
                    authority_class: "exact_process_identity".to_string(),
                    provider: "cursor".to_string(),
                    session_id: Some(obs.session_id.clone()),
                    provider_session_id: None,
                    role: role.to_string(),
                    pid: Some(pid),
                    process_start_time: start_time.filter(|value| !value.trim().is_empty()),
                    boot_id: boot_id.clone(),
                    cwd: obs.cwd.clone(),
                    alive,
                    source: "cursor_helm_scan".to_string(),
                    observed_at: at.clone(),
                });
            }
        }
        if let Some(run_id) = &obs.run_id {
            let state = if obs.live { "attached" } else { "detached" };
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "cursor".to_string(),
                // Cursor Helm's launcher is the process the user runs in their
                // terminal, so its liveness is the attachment signal: close the
                // terminal and it dies. Reporting None here instead dropped
                // open-but-idle Cursor terminals into History, since the
                // working-set rule only promotes an explicit true.
                terminal_attached: Some(obs.launcher_alive),
                session_id: obs.session_id.clone(),
                provider_session_id: None,
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: Some(run_id.clone()),
                granted_operations: granted_control_operations("cursor", state == "attached"),
                ownership: "managed".to_string(),
                state: state.to_string(),
                bridge_status: Some(if obs.live { "ready" } else { "unavailable" }.to_string()),
                thread_subscription_status: None,
                lease_ttl_ms: 15 * 60 * 1000,
                source: "cursor_helm_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "cursor",
                    &obs.session_id,
                    Some(run_id.as_str()),
                    &obs.updated_at,
                    state,
                    now,
                    &envelope_observed_at,
                ),
            });
        }
    }

    for obs in pi_observations {
        let at = observed_at(&obs.updated_at);
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Pi,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.provider_pid,
            obs.provider_process_start_time.as_deref(),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.provider_alive,
            &at,
        ) {
            run.push(terminal);
        }
        for (role, pid, start_time, alive) in [
            (
                "launcher",
                obs.launcher_pid,
                obs.launcher_process_start_time.clone(),
                obs.launcher_alive,
            ),
            (
                "provider",
                obs.provider_pid,
                obs.provider_process_start_time.clone(),
                obs.provider_alive,
            ),
        ] {
            if let Some(pid) = pid {
                process.push(ProcessEvidence {
                    authority_class: "exact_process_identity".to_string(),
                    provider: "pi".to_string(),
                    session_id: Some(obs.session_id.clone()),
                    provider_session_id: obs.provider_session_id.clone(),
                    role: role.to_string(),
                    pid: Some(pid),
                    process_start_time: start_time,
                    boot_id: boot_id.clone(),
                    cwd: obs.cwd.clone(),
                    alive,
                    source: "pi_helm_scan".to_string(),
                    observed_at: at.clone(),
                });
            }
        }
        let state = if obs.live { "attached" } else { "detached" };
        if obs.run_id.is_some() {
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "pi".to_string(),
                terminal_attached: Some(obs.launcher_alive),
                session_id: obs.session_id.clone(),
                provider_session_id: obs.provider_session_id.clone(),
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: obs.run_id.clone(),
                granted_operations: granted_control_operations("pi", obs.live),
                ownership: "managed".to_string(),
                state: state.to_string(),
                bridge_status: Some(if obs.live { "ready" } else { "unavailable" }.to_string()),
                thread_subscription_status: None,
                lease_ttl_ms: 15 * 60 * 1000,
                source: "pi_helm_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "pi",
                    &obs.session_id,
                    obs.run_id.as_deref(),
                    &obs.updated_at,
                    state,
                    now,
                    &envelope_observed_at,
                ),
            });
        }
        if let Some(provider_session_id) = obs
            .provider_session_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            transcript.push(TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "pi".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: provider_session_id.to_string(),
                source_path: obs
                    .session_file
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                source_inode: None,
                source_device: None,
                source_offset: None,
                source_mtime: None,
                source: "pi_helm_scan".to_string(),
                observed_at: at,
            });
        }
    }
    for obs in omp_observations {
        let at = observed_at(&obs.updated_at);
        if let Some(terminal) = exact_process_exit_evidence(
            ManagedProvider::Omp,
            &obs.session_id,
            obs.run_id.as_deref(),
            obs.provider_pid,
            obs.provider_process_start_time.as_deref(),
            boot_id.as_deref(),
            managed_snapshot_complete,
            obs.provider_alive,
            &at,
        ) {
            run.push(terminal);
        }
        for (role, pid, start_time, alive) in [
            (
                "launcher",
                obs.launcher_pid,
                obs.launcher_process_start_time.clone(),
                obs.launcher_alive,
            ),
            (
                "provider",
                obs.provider_pid,
                obs.provider_process_start_time.clone(),
                obs.provider_alive,
            ),
        ] {
            if let Some(pid) = pid {
                process.push(ProcessEvidence {
                    authority_class: "exact_process_identity".to_string(),
                    provider: "omp".to_string(),
                    session_id: Some(obs.session_id.clone()),
                    provider_session_id: obs.native_session_id.clone(),
                    role: role.to_string(),
                    pid: Some(pid),
                    process_start_time: start_time,
                    boot_id: boot_id.clone(),
                    cwd: obs.cwd.clone(),
                    alive,
                    source: "omp_helm_scan".to_string(),
                    observed_at: at.clone(),
                });
            }
        }
        let control_ready = obs.live && obs.control_ready;
        if obs.run_id.is_some() {
            control.push(ControlEvidence {
                authority_class: "provider_control".to_string(),
                provider: "omp".to_string(),
                terminal_attached: Some(control_ready),
                session_id: obs.session_id.clone(),
                provider_session_id: obs.native_session_id.clone(),
                connection_id: obs.connection_id.clone(),
                lease_generation: obs.lease_generation.clone(),
                run_id: obs.run_id.clone(),
                granted_operations: granted_control_operations("omp", control_ready),
                ownership: "managed".to_string(),
                state: if control_ready {
                    "attached"
                } else {
                    "detached"
                }
                .to_string(),
                bridge_status: Some(
                    if control_ready {
                        "ready"
                    } else {
                        "unavailable"
                    }
                    .to_string(),
                ),
                thread_subscription_status: None,
                lease_ttl_ms: 15 * 60 * 1000,
                source: "omp_helm_scan".to_string(),
                observed_at: control_observed_at(
                    machine_id,
                    "omp",
                    &obs.session_id,
                    obs.run_id.as_deref(),
                    &obs.updated_at,
                    if control_ready {
                        "attached"
                    } else {
                        "detached"
                    },
                    now,
                    &envelope_observed_at,
                ),
            });
        }
        if let Some(provider_session_id) = obs
            .native_session_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            transcript.push(TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "omp".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: provider_session_id.to_string(),
                source_path: obs
                    .session_file
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned()),
                source_inode: None,
                source_device: None,
                source_offset: None,
                source_mtime: None,
                source: "omp_helm_scan".to_string(),
                observed_at: at,
            });
        }
    }

    for binding in unmanaged_bindings {
        if binding.pid.is_some() {
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: binding.provider.clone(),
                session_id: None,
                provider_session_id: Some(binding.provider_session_id.clone()),
                role: "provider".to_string(),
                pid: binding.pid,
                process_start_time: binding.process_start_time.clone(),
                boot_id: boot_id.clone(),
                cwd: binding.cwd.clone(),
                // A cached binding preserves identity evidence, not current
                // process liveness. Only a complete process scope authorizes
                // the positive alive claim.
                alive: unmanaged_snapshot_complete,
                source: "unmanaged_process_scan".to_string(),
                observed_at: observed_at(&binding.observed_at),
            });
        }
        let source_mtime = nonempty(binding.source_mtime.as_deref());
        if binding.source_offset.is_some() && source_mtime.is_none() {
            continue;
        }
        transcript.push(TranscriptEvidence {
            authority_class: "source_cursor".to_string(),
            provider: binding.provider.clone(),
            session_id: None,
            provider_session_id: binding.provider_session_id.clone(),
            source_path: binding.source_path.clone(),
            source_inode: binding.source_inode,
            source_device: binding.source_device,
            source_offset: binding.source_offset,
            source_mtime: source_mtime.map(str::to_string),
            source: "unmanaged_transcript_scan".to_string(),
            observed_at: source_mtime
                .map(&observed_at)
                .unwrap_or_else(|| observed_at(&binding.observed_at)),
        });
    }

    for obs in antigravity_observations {
        let at = observed_at(&obs.updated_at);
        if obs.provider_pid.is_some() {
            if let Some(terminal) = exact_process_exit_evidence(
                ManagedProvider::Antigravity,
                &obs.session_id,
                obs.run_id.as_deref(),
                obs.provider_pid,
                obs.provider_process_start_time.as_deref(),
                boot_id.as_deref(),
                managed_snapshot_complete,
                obs.provider_alive,
                &at,
            ) {
                run.push(terminal);
            }
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "antigravity".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: obs.provider_session_id.clone(),
                role: "provider".to_string(),
                pid: obs.provider_pid,
                process_start_time: obs.provider_process_start_time.clone(),
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: obs.provider_alive,
                source: "antigravity_hook_state".to_string(),
                observed_at: if obs.provider_alive {
                    envelope_observed_at.clone()
                } else {
                    at.clone()
                },
            });
        } else {
            // Legacy/Shadow hook state without a recorded PTY child pid does not
            // own a provider process.
            process.push(ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "antigravity".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: obs.provider_session_id.clone(),
                role: "provider".to_string(),
                pid: None,
                process_start_time: None,
                boot_id: boot_id.clone(),
                cwd: obs.cwd.clone(),
                alive: false,
                source: "antigravity_hook_state".to_string(),
                observed_at: at.clone(),
            });
        }
        if let Some(provider_session_id) = obs
            .provider_session_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            transcript.push(TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "antigravity".to_string(),
                session_id: Some(obs.session_id.clone()),
                provider_session_id: provider_session_id.to_string(),
                source_path: obs.transcript_path.clone(),
                source_inode: None,
                source_device: None,
                source_offset: None,
                source_mtime: None,
                source: "antigravity_hook_state".to_string(),
                observed_at: at,
            });
        }
    }

    let mut activity = activity_evidence_from_phase_rows(
        phase_rows,
        codex_observations,
        antigravity_observations,
        claude_observations,
        opencode_observations,
        cursor_observations,
        pi_observations,
        omp_observations,
    );

    run.sort_by(|a, b| {
        (&a.provider, &a.session_id, &a.run_id).cmp(&(&b.provider, &b.session_id, &b.run_id))
    });
    process.sort_by(|a, b| {
        (&a.provider, &a.session_id, &a.role, a.pid).cmp(&(
            &b.provider,
            &b.session_id,
            &b.role,
            b.pid,
        ))
    });
    sort_activity_evidence(&mut activity);
    control.sort_by(|a, b| {
        (a.state == "detached", &a.provider, &a.session_id).cmp(&(
            b.state == "detached",
            &b.provider,
            &b.session_id,
        ))
    });
    transcript.sort_by(|a, b| {
        (&a.provider, &a.provider_session_id).cmp(&(&b.provider, &b.provider_session_id))
    });
    readiness.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    continuation.sort_by(|a, b| (&a.provider, &a.session_id).cmp(&(&b.provider, &b.session_id)));
    run.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    process.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    activity.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    control.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    transcript.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    readiness.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);
    continuation.truncate(MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY);

    let identity_families = reducer_evidence_identity_families(
        machine_id,
        &run,
        &process,
        &activity,
        &control,
        &transcript,
        &readiness,
        &continuation,
    );
    let identities = select_rotating_identity_window(
        &identity_families,
        evidence_rotation,
        MAX_REDUCER_EVIDENCE_FACTS,
    );
    let candidate_identities =
        Arc::from(identity_families.into_iter().flatten().collect::<Vec<_>>());

    MachineEvidence {
        schema_version: 3,
        observed_at: envelope_observed_at.clone(),
        identities,
        candidate_identities,
        run,
        process,
        activity,
        control,
        transcript,
        process_snapshot_scopes: vec![
            ProcessSnapshotScope {
                scope: "managed_state_files".to_string(),
                complete: managed_snapshot_complete,
                captured_at: envelope_observed_at.clone(),
                machine_boot_id: boot_id.clone(),
                source: "managed_provider_scan".to_string(),
                failure_reason: (!managed_snapshot_complete)
                    .then(|| "incremental_or_partial_scan".to_string()),
            },
            ProcessSnapshotScope {
                scope: "unmanaged_provider_processes".to_string(),
                complete: unmanaged_snapshot_complete,
                captured_at: envelope_observed_at.clone(),
                machine_boot_id: boot_id,
                source: "unmanaged_process_scan".to_string(),
                failure_reason: (!unmanaged_snapshot_complete)
                    .then(|| "incremental_or_partial_scan".to_string()),
            },
        ],
        readiness,
        continuation,
    }
}

fn reducer_evidence_identity_families(
    machine_id: &str,
    run: &[RunEvidence],
    process: &[ProcessEvidence],
    activity: &[ActivityEvidence],
    control: &[ControlEvidence],
    transcript: &[TranscriptEvidence],
    readiness: &[ReadinessEvidence],
    continuation: &[ContinuationEvidence],
) -> [Vec<EvidenceIdentity>; 7] {
    let mut families = [
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ];

    for (fact_index, fact) in run.iter().enumerate() {
        families[5].push(evidence_identity(
            "run",
            fact_index,
            format!("run:{}", fact.run_id),
            &fact.source,
            Some(fact.run_id.clone()),
            None,
            fact,
        ));
    }

    for (fact_index, fact) in process.iter().enumerate() {
        let (Some(pid), Some(start), Some(boot)) = (
            fact.pid,
            nonempty(fact.process_start_time.as_deref()),
            nonempty(fact.boot_id.as_deref()),
        ) else {
            continue;
        };
        let generation = stable_component(&format!("{}:{pid}:{start}", fact.provider));
        families[0].push(evidence_identity(
            "process",
            fact_index,
            format!(
                "process:{}:{}:{}:{pid}:{generation}",
                stable_component(machine_id),
                fact.provider,
                stable_component(boot),
            ),
            &fact.source,
            Some(generation),
            None,
            fact,
        ));
    }

    for (fact_index, fact) in transcript.iter().enumerate() {
        let epoch_material = format!(
            "transcript-evidence-v2:{}:{}:{}",
            fact.source_path.as_deref().unwrap_or(""),
            fact.source_device
                .map(|value| value.to_string())
                .unwrap_or_default(),
            fact.source_inode
                .map(|value| value.to_string())
                .unwrap_or_default(),
        );
        let source_epoch =
            (!epoch_material.starts_with("::")).then(|| stable_component(&epoch_material));
        families[3].push(evidence_identity(
            "transcript",
            fact_index,
            format!(
                "thread:{}:{}",
                fact.provider,
                stable_component(&fact.provider_session_id)
            ),
            &fact.source,
            source_epoch,
            fact.source_offset,
            fact,
        ));
    }

    for (fact_index, fact) in readiness.iter().enumerate() {
        let claim = nonempty(fact.claim_message_id.as_deref()).map(stable_component);
        let source_epoch = stable_component(&format!(
            "readiness-evidence-v2:{}",
            claim.as_deref().unwrap_or("")
        ));
        families[4].push(evidence_identity(
            "readiness",
            fact_index,
            format!("readiness:{}:{}", fact.session_id, fact.operation),
            &fact.source,
            Some(source_epoch),
            None,
            fact,
        ));
    }

    for (fact_index, fact) in continuation.iter().enumerate() {
        families[6].push(evidence_identity(
            "continuation",
            fact_index,
            format!("resume:{}", fact.session_id),
            &fact.source,
            Some(stable_component(&fact.raw_locator)),
            None,
            fact,
        ));
    }

    for (fact_index, fact) in activity.iter().enumerate() {
        let Some(run_id) = nonempty(fact.run_id.as_deref()) else {
            continue;
        };
        families[1].push(evidence_identity(
            "activity",
            fact_index,
            format!("run:{run_id}"),
            &fact.source,
            Some(run_id.to_string()),
            None,
            fact,
        ));
    }

    for (fact_index, fact) in control.iter().enumerate() {
        let (Some(connection_id), Some(lease_generation)) = (
            nonempty(fact.connection_id.as_deref()),
            nonempty(fact.lease_generation.as_deref()),
        ) else {
            continue;
        };
        families[2].push(evidence_identity(
            "control",
            fact_index,
            format!("connection:{connection_id}:{lease_generation}"),
            &fact.source,
            Some(lease_generation.to_string()),
            None,
            fact,
        ));
    }

    families
}

#[cfg(test)]
fn reducer_evidence_identities(
    machine_id: &str,
    run: &[RunEvidence],
    process: &[ProcessEvidence],
    activity: &[ActivityEvidence],
    control: &[ControlEvidence],
    transcript: &[TranscriptEvidence],
    readiness: &[ReadinessEvidence],
    continuation: &[ContinuationEvidence],
    rotation: usize,
) -> Vec<EvidenceIdentity> {
    let families = reducer_evidence_identity_families(
        machine_id,
        run,
        process,
        activity,
        control,
        transcript,
        readiness,
        continuation,
    );
    select_rotating_identity_window(&families, rotation, MAX_REDUCER_EVIDENCE_FACTS)
}

/// How many identities each family contributes to one heartbeat.
///
/// This is the interleave loop run as a count. Knowing it up front is what lets
/// each family advance by exactly its own window width.
#[cfg(test)]
fn family_shares<T>(families: &[Vec<T>]) -> Vec<usize> {
    family_shares_for_budget(families, MAX_REDUCER_EVIDENCE_FACTS)
}

fn family_shares_for_budget<T>(families: &[Vec<T>], budget: usize) -> Vec<usize> {
    let mut shares = vec![0usize; families.len()];
    let mut total = 0;
    let mut index = 0;
    while total < budget {
        let before = total;
        for (slot, family) in shares.iter_mut().zip(families.iter()) {
            if index >= family.len() {
                continue;
            }
            *slot += 1;
            total += 1;
            if total == budget {
                break;
            }
        }
        if total == before {
            break;
        }
        index += 1;
    }
    shares
}

fn select_rotating_identity_window<T: Clone>(
    families: &[Vec<T>],
    rotation: usize,
    budget: usize,
) -> Vec<T> {
    let shares = family_shares_for_budget(families, budget);
    let mut identities = Vec::with_capacity(budget);
    let mut index = 0;
    while identities.len() < budget {
        let before = identities.len();
        for (family, share) in families.iter().zip(shares.iter()) {
            if identities.len() == budget {
                break;
            }
            if index >= family.len() {
                continue;
            }
            let offset = rotation.wrapping_mul(*share) % family.len();
            let position = (offset + index) % family.len();
            identities.push(family[position].clone());
        }
        if identities.len() == before {
            break;
        }
        index += 1;
    }
    identities
}

fn evidence_family_index(family: &str) -> Option<usize> {
    match family {
        "process" => Some(0),
        "activity" => Some(1),
        "control" => Some(2),
        "transcript" => Some(3),
        "readiness" => Some(4),
        "run" => Some(5),
        "continuation" => Some(6),
        _ => None,
    }
}

fn select_rotating_identity_refs<'a>(
    families: &[Vec<&'a EvidenceIdentity>],
    rotation: usize,
    budget: usize,
    shares: &[usize],
) -> Vec<&'a EvidenceIdentity> {
    let mut identities = Vec::with_capacity(budget);
    let mut index = 0;
    while identities.len() < budget {
        let before = identities.len();
        for (family, share) in families.iter().zip(shares.iter()) {
            if identities.len() == budget {
                break;
            }
            if index >= family.len() {
                continue;
            }
            let offset = rotation.wrapping_mul(*share) % family.len();
            let position = (offset + index) % family.len();
            identities.push(family[position]);
        }
        if identities.len() == before {
            break;
        }
        index += 1;
    }
    identities
}

fn changed_first_evidence_identities(
    candidates: &[EvidenceIdentity],
    acknowledged: &HashMap<u64, Vec<(EvidenceIdentityKey, String)>>,
    rotation: usize,
) -> Vec<EvidenceIdentity> {
    let mut changed_families: [Vec<&EvidenceIdentity>; 7] = std::array::from_fn(|_| Vec::new());
    let mut unchanged_families: [Vec<&EvidenceIdentity>; 7] = std::array::from_fn(|_| Vec::new());
    for identity in candidates {
        let Some(family_index) = evidence_family_index(&identity.fact_family) else {
            continue;
        };
        if acknowledged_evidence_hash(acknowledged, identity)
            != Some(identity.evidence_hash.as_str())
        {
            changed_families[family_index].push(identity);
        } else {
            unchanged_families[family_index].push(identity);
        }
    }

    let changed_count = changed_families.iter().map(Vec::len).sum::<usize>();
    let unchanged_count = unchanged_families.iter().map(Vec::len).sum::<usize>();
    let target_count = (changed_count + unchanged_count).min(MAX_REDUCER_EVIDENCE_FACTS);
    let rotating_budget = ROTATING_EVIDENCE_REFRESH_BUDGET
        .min(unchanged_count)
        .min(target_count);
    let changed_budget = changed_count.min(target_count - rotating_budget);
    let changed_shares = family_shares_for_budget(&changed_families, changed_budget);
    let mut selected =
        select_rotating_identity_refs(&changed_families, rotation, changed_budget, &changed_shares);

    // Changed facts lead, but reserve a rotating repair slice so timestamp
    // churn cannot keep previously acknowledged stable facts out forever.
    if selected.len() < target_count {
        let remaining_budget = target_count - selected.len();
        let unchanged_shares = family_shares_for_budget(&unchanged_families, remaining_budget);
        selected.extend(select_rotating_identity_refs(
            &unchanged_families,
            rotation,
            remaining_budget,
            &unchanged_shares,
        ));
    }

    if selected.len() < target_count {
        let selected_keys = selected
            .iter()
            .map(|identity| evidence_identity_key_ref(identity))
            .collect::<HashSet<_>>();
        let mut remaining_changed_families: [Vec<&EvidenceIdentity>; 7] =
            std::array::from_fn(|_| Vec::new());
        for (family_index, family) in changed_families.iter().enumerate() {
            remaining_changed_families[family_index].extend(
                family.iter().copied().filter(|identity| {
                    !selected_keys.contains(&evidence_identity_key_ref(identity))
                }),
            );
        }
        let remaining_budget = target_count - selected.len();
        let remaining_shares =
            family_shares_for_budget(&remaining_changed_families, remaining_budget);
        selected.extend(select_rotating_identity_refs(
            &remaining_changed_families,
            rotation,
            remaining_budget,
            &remaining_shares,
        ));
    }

    selected
        .into_iter()
        .map(|identity| (*identity).clone())
        .collect()
}
pub(crate) fn prepare_machine_evidence_for_send(
    payload: &mut HeartbeatPayload,
    acknowledged: &mut AcknowledgedEvidenceHashes,
    rotation: usize,
) -> Result<(), String> {
    if let Some(evidence) = payload.machine_evidence.as_mut() {
        acknowledged.prioritize(evidence, rotation);
        compact_machine_evidence_for_send(evidence)?;
    }
    Ok(())
}

fn compact_machine_evidence_for_send(evidence: &mut MachineEvidence) -> Result<(), String> {
    for identity in &evidence.identities {
        if evidence_family_index(&identity.fact_family).is_none() {
            return Err(format!(
                "unsupported machine-evidence family {}",
                identity.fact_family
            ));
        }
    }
    compact_evidence_family("run", &mut evidence.run, &mut evidence.identities)?;
    compact_evidence_family("process", &mut evidence.process, &mut evidence.identities)?;
    compact_evidence_family("activity", &mut evidence.activity, &mut evidence.identities)?;
    compact_evidence_family("control", &mut evidence.control, &mut evidence.identities)?;
    compact_evidence_family(
        "transcript",
        &mut evidence.transcript,
        &mut evidence.identities,
    )?;
    compact_evidence_family(
        "readiness",
        &mut evidence.readiness,
        &mut evidence.identities,
    )?;
    compact_evidence_family(
        "continuation",
        &mut evidence.continuation,
        &mut evidence.identities,
    )?;
    Ok(())
}

fn compact_evidence_family<T>(
    family: &str,
    facts: &mut Vec<T>,
    identities: &mut [EvidenceIdentity],
) -> Result<(), String> {
    let mut remapped_indexes = vec![None; facts.len()];
    for identity in identities
        .iter()
        .filter(|identity| identity.fact_family == family)
    {
        let Some(index) = remapped_indexes.get_mut(identity.fact_index) else {
            return Err(format!(
                "machine-evidence identity index {} is out of bounds for {}",
                identity.fact_index, family
            ));
        };
        *index = Some(usize::MAX);
    }

    let mut old_index = 0;
    let mut compacted_index = 0;
    facts.retain(|_| {
        let keep = remapped_indexes[old_index].is_some();
        if keep {
            remapped_indexes[old_index] = Some(compacted_index);
            compacted_index += 1;
        }
        old_index += 1;
        keep
    });
    for identity in identities
        .iter_mut()
        .filter(|identity| identity.fact_family == family)
    {
        let Some(index) = remapped_indexes
            .get(identity.fact_index)
            .and_then(|index| *index)
        else {
            return Err(format!(
                "machine-evidence identity index {} is missing from {}",
                identity.fact_index, family
            ));
        };
        identity.fact_index = index;
    }
    Ok(())
}

/// Identities computed for unchanged facts, keyed by everything the
/// identity is built from except the fact itself, holding the fact they were
/// computed for.
///
/// The status projection rebuilds every machine-evidence fact (~5,000 on
/// cinder, mostly retained history) several times a second while a session
/// ships, and each identity is a serialize, canonicalize and two SHA-256s.
/// An identity is a pure function of these inputs and the fact, so an equal
/// fact reuses it. Only `fact_index` (position in this build) is fresh.
type EvidenceIdentityMemoKey = (String, String, String, Option<String>, Option<u64>);

static EVIDENCE_IDENTITY_MEMO: LazyLock<
    std::sync::Mutex<
        HashMap<EvidenceIdentityMemoKey, (Box<dyn std::any::Any + Send>, EvidenceIdentity)>,
    >,
> = LazyLock::new(Default::default);

/// Entries kept at once; past this the memo restarts empty. Well above the
/// fact count of a heavily used machine, so steady state never clears it.
const EVIDENCE_IDENTITY_MEMO_MAX: usize = 50_000;

fn evidence_identity<T: Serialize + PartialEq + Clone + Send + 'static>(
    fact_family: &str,
    fact_index: usize,
    subject_key: String,
    source: &str,
    source_epoch: Option<String>,
    source_seq: Option<u64>,
    fact: &T,
) -> EvidenceIdentity {
    let key: EvidenceIdentityMemoKey = (
        fact_family.to_string(),
        subject_key,
        source.to_string(),
        source_epoch,
        source_seq,
    );
    if let Ok(memo) = EVIDENCE_IDENTITY_MEMO.lock() {
        if let Some((memo_fact, identity)) = memo.get(&key) {
            if memo_fact.downcast_ref::<T>() == Some(fact) {
                return EvidenceIdentity {
                    fact_index,
                    ..identity.clone()
                };
            }
        }
    }
    let identity = compute_evidence_identity(
        fact_family,
        fact_index,
        key.1.clone(),
        source,
        key.3.clone(),
        source_seq,
        fact,
    );
    if let Ok(mut memo) = EVIDENCE_IDENTITY_MEMO.lock() {
        if memo.len() >= EVIDENCE_IDENTITY_MEMO_MAX && !memo.contains_key(&key) {
            memo.clear();
        }
        memo.insert(key, (Box::new(fact.clone()), identity.clone()));
    }
    identity
}

fn compute_evidence_identity<T: Serialize>(
    fact_family: &str,
    fact_index: usize,
    subject_key: String,
    source: &str,
    source_epoch: Option<String>,
    source_seq: Option<u64>,
    fact: &T,
) -> EvidenceIdentity {
    let value = serde_json::to_value(fact).expect("typed machine evidence must serialize");
    let bytes = serde_json::to_vec(
        &canonical_evidence_value(value).expect("typed machine evidence cannot contain floats"),
    )
    .expect("canonical machine evidence must serialize");
    let evidence_hash = format!("{:x}", Sha256::digest(bytes));
    let sequenced = source_seq.is_some();
    let position = source_seq
        .map(|value| value.to_string())
        .unwrap_or_else(|| evidence_hash.clone());
    let dedupe_key = stable_component(&format!(
        "{fact_family}:{subject_key}:{source}:{}:{position}",
        source_epoch.as_deref().unwrap_or("")
    ));
    EvidenceIdentity {
        fact_family: fact_family.to_string(),
        fact_index,
        subject_key,
        source: source.to_string(),
        source_epoch,
        source_seq,
        sequenced,
        dedupe_key,
        evidence_hash,
    }
}

fn stable_component(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn canonical_evidence_value(value: serde_json::Value) -> Result<serde_json::Value, &'static str> {
    canonical_evidence_value_for_field(value, None)
}

fn canonical_evidence_value_for_field(
    value: serde_json::Value,
    field: Option<&str>,
) -> Result<serde_json::Value, &'static str> {
    match value {
        serde_json::Value::Array(values) => Ok(serde_json::Value::Array(
            values
                .into_iter()
                .map(|value| canonical_evidence_value_for_field(value, field))
                .collect::<Result<_, _>>()?,
        )),
        // serde_json's default Map is a BTreeMap because the preserve_order
        // feature is disabled, so rebuilding the object defines sorted keys.
        serde_json::Value::Object(values) => Ok(serde_json::Value::Object(
            values
                .into_iter()
                .map(|(key, value)| {
                    let canonical = canonical_evidence_value_for_field(value, Some(&key))?;
                    Ok((key, canonical))
                })
                .collect::<Result<_, &'static str>>()?,
        )),
        serde_json::Value::Number(number) if number.is_f64() => {
            Err("floating-point machine evidence is not canonical")
        }
        serde_json::Value::String(value) if field.is_some_and(canonical_timestamp_field) => {
            // Chrono accepts RFC 3339 leap-second syntax while Python's
            // datetime does not. Preserve unsupported values identically in
            // both implementations instead of silently rewriting evidence.
            let canonical = if !has_canonical_rfc3339_syntax(&value)
                || value.as_bytes().get(17..19) == Some(b"60")
            {
                value
            } else {
                match DateTime::parse_from_rfc3339(&value) {
                    Ok(parsed) => {
                        let utc = parsed.with_timezone(&Utc);
                        if (1..=9999).contains(&utc.year()) {
                            utc.to_rfc3339_opts(SecondsFormat::Micros, true)
                        } else {
                            value
                        }
                    }
                    Err(_) => value,
                }
            };
            Ok(serde_json::Value::String(canonical))
        }
        other => Ok(other),
    }
}

fn has_canonical_rfc3339_syntax(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || !bytes[0..4].iter().all(u8::is_ascii_digit)
        || &bytes[0..4] == b"0000"
        || bytes[4] != b'-'
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || bytes[7] != b'-'
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
        || bytes[10] != b'T'
        || !bytes[11..13].iter().all(u8::is_ascii_digit)
        || bytes[13] != b':'
        || !bytes[14..16].iter().all(u8::is_ascii_digit)
        || bytes[16] != b':'
        || !bytes[17..19].iter().all(u8::is_ascii_digit)
    {
        return false;
    }

    let suffix_start = if bytes[19] == b'.' {
        let Some(offset) = bytes[20..].iter().position(|byte| !byte.is_ascii_digit()) else {
            return false;
        };
        if offset == 0 {
            return false;
        }
        20 + offset
    } else {
        19
    };
    let suffix = &bytes[suffix_start..];
    suffix == b"Z"
        || (suffix.len() == 6
            && matches!(suffix[0], b'+' | b'-')
            && suffix[1..3].iter().all(u8::is_ascii_digit)
            && suffix[3] == b':'
            && suffix[4..6].iter().all(u8::is_ascii_digit))
}

fn canonical_timestamp_field(field: &str) -> bool {
    matches!(
        field,
        "observed_at"
            | "valid_until"
            | "source_mtime"
            | "hook_observed_at"
            | "claimed_at"
            | "response_at"
    )
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// Whether the hook has been seen firing within the short observation TTL.
pub(crate) fn antigravity_hook_is_live(
    observation: &AntigravityHookObservation,
    now: DateTime<Utc>,
) -> bool {
    parse_utc(observation.last_hook_observed_at.as_deref()).is_some_and(|at| {
        now >= at && now - at <= chrono::Duration::seconds(ANTIGRAVITY_READINESS_TTL_SECS)
    })
}

/// Whether a Helm-launched Antigravity session currently holds a live control
/// path. Sessions launched under `antigravity_helm_pty` record `provider_pid` +
/// `provider_process_start_time`: while that exact process lives, the launcher
/// owns its PTY (`IdleWake` send) and process group (`terminate`), and `agy`
/// dispatches hooks on model calls (`steer`, `interrupt`). Legacy state files
/// without a recorded PID fall back to hook freshness.
pub(crate) fn antigravity_control_is_live(
    observation: &AntigravityHookObservation,
    now: DateTime<Utc>,
) -> bool {
    if observation.provider_pid.is_some() {
        observation.provider_alive
    } else {
        antigravity_hook_is_live(observation, now)
    }
}

fn antigravity_readiness_evidence(
    observation: &AntigravityHookObservation,
    now: DateTime<Utc>,
) -> ReadinessEvidence {
    let evidence_observed_at = parse_utc(Some(&observation.updated_at)).unwrap_or(now);
    let hook_time = parse_utc(observation.last_hook_observed_at.as_deref());
    let claim_time = parse_utc(observation.last_claimed_at.as_deref());
    let response_time = parse_utc(observation.last_response_at.as_deref());
    let is_fresh = |value: Option<DateTime<Utc>>| {
        value.is_some_and(|at| {
            now >= at && now - at <= chrono::Duration::seconds(ANTIGRAVITY_READINESS_TTL_SECS)
        })
    };
    let recent_hook_observed = antigravity_hook_is_live(observation, now);
    let claim_observed = is_fresh(claim_time);
    let response_matches_claim =
        observation
            .last_claimed_message_id
            .as_ref()
            .is_some_and(|message_id| {
                observation
                    .last_response_claimed_message_ids
                    .iter()
                    .any(|candidate| candidate == message_id)
            });
    let response_observed = is_fresh(response_time)
        && observation.last_response_status.as_deref() == Some("ok")
        && response_matches_claim;
    let continuation_observed = response_observed && observation.last_continuation_requested;
    let hook_installed = observation.schema_version >= 2 && hook_time.is_some();
    let mut reason_codes = Vec::new();
    if !hook_installed {
        reason_codes.push("hook_identity_unproven".to_string());
    }
    if !recent_hook_observed {
        reason_codes.push("hook_observation_missing_or_expired".to_string());
    }
    if !claim_observed {
        reason_codes.push("claim_missing_or_expired".to_string());
    }
    if !response_observed {
        reason_codes.push("matching_response_missing_or_expired".to_string());
    }
    let valid_until = [hook_time, claim_time, response_time]
        .into_iter()
        .flatten()
        .map(|at| at + chrono::Duration::seconds(ANTIGRAVITY_READINESS_TTL_SECS))
        .min()
        .unwrap_or(evidence_observed_at)
        .to_rfc3339();

    ReadinessEvidence {
        authority_class: "operation_proof".to_string(),
        provider: "antigravity".to_string(),
        session_id: observation.session_id.clone(),
        operation: "send_input".to_string(),
        hook_installed,
        recent_hook_observed,
        claim_observed,
        response_observed,
        continuation_observed,
        hook_event: observation.last_hook_event.clone(),
        hook_observed_at: observation.last_hook_observed_at.clone(),
        claim_message_id: observation.last_claimed_message_id.clone(),
        claimed_at: observation.last_claimed_at.clone(),
        response_event: observation.last_response_event.clone(),
        response_at: observation.last_response_at.clone(),
        response_status: observation.last_response_status.clone(),
        observed_at: observation.updated_at.clone(),
        valid_until,
        source: "antigravity_hook_state".to_string(),
        raw_locator: Some(observation.state_file.display().to_string()),
        reason_codes,
    }
}

fn parse_utc(value: Option<&str>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn activity_evidence_from_phase_row(
    row: &PhaseLedgerRow,
    run_id: Option<&str>,
) -> ActivityEvidence {
    let raw_kind = row.phase.trim().to_string();
    let kind = if crate::managed_phase_contract::is_wire_phase(&raw_kind) {
        raw_kind.clone()
    } else {
        "unknown".to_string()
    };
    let reason_codes = if raw_kind == "finished" {
        // A provider phase alone has neither run nor process authority. Keep
        // the raw observation, but do not turn it into a positive run terminal.
        vec!["run_terminal_authority_missing".to_string()]
    } else if kind == "unknown" {
        vec!["unknown_provider_activity".to_string()]
    } else {
        Vec::new()
    };
    ActivityEvidence {
        authority_class: "provider_runtime".to_string(),
        provider: row.provider.clone(),
        session_id: row.session_id.clone(),
        run_id: run_id.map(str::to_string),
        kind,
        raw_kind,
        tool_name: row.tool_name.clone(),
        detail: None,
        source: row.source.clone(),
        observed_at: row.observed_at.clone(),
        valid_until: row.valid_until.clone(),
        raw_locator: None,
        reason_codes,
    }
}

#[cfg(test)]
pub fn resolved_sessions_from_observations(
    managed_sessions: &[ManagedSessionLease],
    unmanaged_bindings: &[UnmanagedSessionBinding],
    codex_observations: &[CodexBridgeObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
) -> Vec<ResolvedLocalSession> {
    resolved_sessions_from_observations_with_omp(
        managed_sessions,
        unmanaged_bindings,
        codex_observations,
        claude_observations,
        opencode_observations,
        cursor_observations,
        pi_observations,
        &[],
    )
}

pub fn resolved_sessions_from_observations_with_omp(
    managed_sessions: &[ManagedSessionLease],
    unmanaged_bindings: &[UnmanagedSessionBinding],
    codex_observations: &[CodexBridgeObservation],
    claude_observations: &[ClaudeChannelObservation],
    opencode_observations: &[OpenCodeServerObservation],
    cursor_observations: &[CursorHelmObservation],
    pi_observations: &[PiHelmObservation],
    omp_observations: &[OmpHelmObservation],
) -> Vec<ResolvedLocalSession> {
    let codex_by_session: HashMap<&str, &CodexBridgeObservation> = codex_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();
    let claude_by_session: HashMap<&str, &ClaudeChannelObservation> = claude_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();
    let opencode_by_session: HashMap<&str, &OpenCodeServerObservation> = opencode_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();
    let cursor_by_session: HashMap<&str, &CursorHelmObservation> = cursor_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();
    let pi_by_session: HashMap<&str, &PiHelmObservation> = pi_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();
    let omp_by_session: HashMap<&str, &OmpHelmObservation> = omp_observations
        .iter()
        .map(|obs| (obs.session_id.as_str(), obs))
        .collect();

    let mut sessions = Vec::with_capacity(managed_sessions.len() + unmanaged_bindings.len());
    for lease in managed_sessions {
        match lease.provider.as_str() {
            "codex" => sessions.push(resolved_managed_codex_session(
                lease,
                codex_by_session.get(lease.session_id.as_str()).copied(),
            )),
            "claude" => sessions.push(resolved_managed_claude_session(
                lease,
                claude_by_session.get(lease.session_id.as_str()).copied(),
            )),
            "opencode" => sessions.push(resolved_managed_opencode_session(
                lease,
                opencode_by_session.get(lease.session_id.as_str()).copied(),
            )),
            "cursor" => sessions.push(resolved_managed_cursor_session(
                lease,
                cursor_by_session.get(lease.session_id.as_str()).copied(),
            )),
            "pi" => sessions.push(resolved_managed_pi_session(
                lease,
                pi_by_session.get(lease.session_id.as_str()).copied(),
            )),
            "omp" => sessions.push(resolved_managed_omp_session(
                lease,
                omp_by_session.get(lease.session_id.as_str()).copied(),
            )),
            _ => sessions.push(resolved_managed_generic_session(lease)),
        }
    }
    for binding in unmanaged_bindings {
        sessions.push(resolved_unmanaged_session(binding));
    }
    sessions.sort_by(|a, b| {
        a.control_path
            .cmp(&b.control_path)
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| {
                a.session_id
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.session_id.as_deref().unwrap_or(""))
            })
            .then_with(|| {
                a.provider_session_id
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.provider_session_id.as_deref().unwrap_or(""))
            })
    });
    sessions
}

fn resolved_managed_opencode_session(
    lease: &ManagedSessionLease,
    obs: Option<&OpenCodeServerObservation>,
) -> ResolvedLocalSession {
    let provider_session_id = obs.map(|obs| obs.provider_session_id.clone());
    let transcript_observed = provider_session_id.is_some();
    let process_pid = obs.and_then(|obs| obs.pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(pid) = process_pid {
        join_keys.push(format!("opencode_pid={pid}"));
    }

    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: None,
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(obs.and_then(|obs| obs.cwd.clone())),
        process: ResolvedProcess {
            pid: process_pid,
            process_start_time: obs
                .map(|obs| obs.process_start_time.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            boot_id: None,
            started_at: obs
                .map(|obs| obs.started_at.clone())
                .filter(|value| !value.trim().is_empty()),
        },
        bridge: ResolvedBridge {
            bridge_pid: process_pid,
            app_server_pid: None,
            ws_url: None,
            heartbeat_at: obs
                .map(|obs| obs.updated_at.clone())
                .filter(|value| !value.trim().is_empty()),
            status: lease.bridge_status.clone(),
            thread_subscription_status: None,
            launch_mode: obs
                .map(|obs| obs.launch_mode.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .or_else(|| Some("server_bridge".to_string())),
            ui_attached: obs.map(|obs| obs.has_tui_attachment),
            ui_presence: opencode_ui_presence(&lease.state, obs).map(str::to_string),
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.server_alive),
            transcript_observed,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

/// Project UI presence for an OpenCode managed session from its launch mode.
///
/// Crucially this does NOT influence the lease `state`: a live server stays
/// `attached` for control-liveness purposes regardless of UI presence. Only the
/// human-facing presence differs — a live foreground `opencode attach` TUI is a
/// foreground terminal, while unattached/persistent servers are background and
/// reattachable. Legacy state files (empty launch_mode) report no presence.
fn opencode_ui_presence(
    lease_state: &str,
    obs: Option<&OpenCodeServerObservation>,
) -> Option<&'static str> {
    match lease_state {
        "detached" => return Some("detached"),
        "degraded" => return Some("degraded"),
        _ => {}
    }

    let obs = obs?;
    match obs.launch_mode.trim() {
        "attached_tui" if obs.has_tui_attachment => Some("foreground_tui"),
        "attached_tui" => Some("background"),
        "keep_server" | "detached" => Some("background"),
        _ => None,
    }
}

fn resolved_managed_codex_session(
    lease: &ManagedSessionLease,
    obs: Option<&CodexBridgeObservation>,
) -> ResolvedLocalSession {
    let cwd = obs.and_then(|obs| obs.cwd.clone());
    let provider_session_id = obs.and_then(|obs| obs.thread_id.clone());
    let thread_path = obs.and_then(|obs| obs.thread_path.clone());
    let process_pid = obs.and_then(|obs| obs.app_server_pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(thread_path) = thread_path.as_deref() {
        join_keys.push(format!("thread_path={thread_path}"));
    }
    if let Some(pid) = process_pid {
        join_keys.push(format!("app_server_pid={pid}"));
    }

    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: None,
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(cwd),
        process: ResolvedProcess {
            pid: process_pid,
            process_start_time: obs
                .and_then(|obs| obs.app_server_process_start_time.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            boot_id: None,
            started_at: None,
        },
        bridge: ResolvedBridge {
            bridge_pid: obs.map(|obs| obs.bridge_pid),
            app_server_pid: process_pid,
            ws_url: obs.and_then(|obs| obs.ws_url.clone()),
            heartbeat_at: obs.map(|obs| obs.updated_at.clone()),
            status: obs.map(|obs| obs.status.clone()),
            thread_subscription_status: obs.and_then(|obs| obs.thread_subscription_status.clone()),
            launch_mode: obs.and_then(|obs| obs.launch_mode.clone()),
            ui_attached: obs.map(|obs| obs.has_tui_attachment),
            ui_presence: codex_ui_presence(&lease.state, obs).map(str::to_string),
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.app_server_alive || obs.has_tui_attachment),
            transcript_observed: thread_path.is_some(),
            bridge_state: obs.map(|obs| obs.status.clone()),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

/// True when this bridge was launched deliberately headless (`detached_ui`).
///
/// Only a headless launch may reach `attached` without a live terminal. A `tui`
/// launch *is* its terminal: once the TUI is gone the bridge is debris, and
/// letting it satisfy the headless control-ready path is what kept abandoned
/// bridges projecting live control indefinitely.
fn is_detached_ui_launch(obs: &CodexBridgeObservation) -> bool {
    obs.launch_mode.as_deref().map(str::trim) == Some("detached_ui")
}

fn codex_ui_presence(
    lease_state: &str,
    obs: Option<&CodexBridgeObservation>,
) -> Option<&'static str> {
    match lease_state {
        "detached" => return Some("detached"),
        "degraded" => return Some("degraded"),
        _ => {}
    }

    let obs = obs?;
    match obs.launch_mode.as_deref().map(str::trim) {
        Some("tui") if obs.has_tui_attachment => Some("foreground_tui"),
        // A TUI launch without a live terminal can only remain after a crash,
        // signal, or failed clean-exit cleanup. Keep its control liveness, but
        // never present it as an open Helm terminal.
        Some("tui") => Some("background"),
        Some("detached_ui") if lease_state == "attached" => Some("background"),
        _ => None,
    }
}

fn claude_ui_presence(
    lease_state: &str,
    obs: Option<&ClaudeChannelObservation>,
) -> Option<&'static str> {
    match lease_state {
        "detached" => return Some("detached"),
        "degraded" => return Some("degraded"),
        _ => {}
    }

    // Claude has no bridge-owned launch_mode; foreground-ness is read from the
    // live process's controlling terminal via the process scan.
    let obs = obs?;
    if obs.claude_foreground_tui {
        Some("foreground_tui")
    } else if obs.claude_alive {
        Some("background")
    } else {
        None
    }
}

fn resolved_managed_cursor_session(
    lease: &ManagedSessionLease,
    obs: Option<&CursorHelmObservation>,
) -> ResolvedLocalSession {
    // Cursor Helm is terminal-owned: the launcher holds the PTY master and the
    // control socket. Project workspace + UI presence from that observation so
    // local-health / menu bar rows match Codex/Claude/OpenCode shape.
    let cwd = obs.and_then(|obs| obs.cwd.clone());
    let provider_session_id = obs.and_then(|obs| obs.provider_session_id.clone());
    let launcher_pid = obs.and_then(|obs| obs.launcher_pid);
    let cursor_pid = obs.and_then(|obs| obs.cursor_pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(pid) = launcher_pid {
        join_keys.push(format!("launcher_pid={pid}"));
    }
    if let Some(pid) = cursor_pid {
        join_keys.push(format!("cursor_pid={pid}"));
    }
    if let Some(state_file) = obs.map(|obs| obs.state_file.display().to_string()) {
        if !state_file.trim().is_empty() {
            join_keys.push(format!("state_file={state_file}"));
        }
    }

    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: None,
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(cwd),
        process: ResolvedProcess {
            pid: cursor_pid,
            process_start_time: obs
                .and_then(|obs| obs.cursor_process_start_time.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            boot_id: None,
            started_at: obs
                .map(|obs| obs.started_at.clone())
                .filter(|value| !value.trim().is_empty()),
        },
        bridge: ResolvedBridge {
            bridge_pid: launcher_pid,
            app_server_pid: cursor_pid,
            ws_url: None,
            heartbeat_at: obs
                .map(|obs| obs.updated_at.clone())
                .filter(|value| !value.trim().is_empty()),
            status: lease.bridge_status.clone(),
            thread_subscription_status: None,
            launch_mode: obs.map(|_| "tui".to_string()),
            ui_attached: obs.map(|obs| obs.live),
            ui_presence: cursor_ui_presence(&lease.state, obs).map(str::to_string),
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.live && obs.cursor_pid.is_some()),
            transcript_observed: false,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

fn cursor_ui_presence(
    lease_state: &str,
    obs: Option<&CursorHelmObservation>,
) -> Option<&'static str> {
    match lease_state {
        "detached" => return Some("detached"),
        "degraded" => return Some("degraded"),
        _ => {}
    }

    // Live Helm = launcher pid alive + control socket present. That is the
    // terminal-attached control path; there is no detached_ui Cursor mode yet.
    let obs = obs?;
    if obs.live {
        Some("foreground_tui")
    } else {
        None
    }
}

fn resolved_managed_pi_session(
    lease: &ManagedSessionLease,
    obs: Option<&PiHelmObservation>,
) -> ResolvedLocalSession {
    let provider_session_id = obs.and_then(|obs| obs.provider_session_id.clone());
    let transcript_observed = provider_session_id.is_some();
    let process_pid = obs.and_then(|obs| obs.provider_pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(state_file) = obs.map(|obs| obs.state_file.display().to_string()) {
        join_keys.push(format!("state_file={state_file}"));
    }
    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: obs.and_then(|obs| obs.phase.clone()),
        tool_name: obs.and_then(|obs| obs.tool_name.clone()),
        phase_observed_at: obs.map(|obs| obs.updated_at.clone()),
        last_activity_at: obs.map(|obs| obs.updated_at.clone()),
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(obs.and_then(|obs| obs.cwd.clone())),
        process: ResolvedProcess {
            pid: process_pid,
            process_start_time: obs.and_then(|obs| obs.provider_process_start_time.clone()),
            boot_id: None,
            started_at: obs.map(|obs| obs.started_at.clone()),
        },
        bridge: ResolvedBridge {
            bridge_pid: obs.and_then(|obs| obs.launcher_pid),
            app_server_pid: process_pid,
            ws_url: None,
            heartbeat_at: obs.map(|obs| obs.updated_at.clone()),
            status: lease.bridge_status.clone(),
            thread_subscription_status: None,
            launch_mode: Some("tui".to_string()),
            ui_attached: obs.map(|obs| obs.live),
            ui_presence: if lease.state == "attached" {
                Some("foreground_tui".into())
            } else {
                Some(lease.state.clone())
            },
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.provider_alive),
            transcript_observed,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}
fn resolved_managed_omp_session(
    lease: &ManagedSessionLease,
    obs: Option<&OmpHelmObservation>,
) -> ResolvedLocalSession {
    let provider_session_id = obs.and_then(|obs| obs.native_session_id.clone());
    let transcript_observed = provider_session_id.is_some();
    let process_pid = obs.and_then(|obs| obs.provider_pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(state_file) = obs.map(|obs| obs.state_file.display().to_string()) {
        join_keys.push(format!("state_file={state_file}"));
    }
    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: obs.and_then(|obs| obs.phase.clone()),
        tool_name: obs.and_then(|obs| obs.tool_name.clone()),
        phase_observed_at: obs.map(|obs| obs.updated_at.clone()),
        last_activity_at: obs.map(|obs| obs.updated_at.clone()),
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(obs.and_then(|obs| obs.cwd.clone())),
        process: ResolvedProcess {
            pid: process_pid,
            process_start_time: obs.and_then(|obs| obs.provider_process_start_time.clone()),
            boot_id: None,
            started_at: obs.map(|obs| obs.started_at.clone()),
        },
        bridge: ResolvedBridge {
            bridge_pid: obs.and_then(|obs| obs.launcher_pid),
            app_server_pid: process_pid,
            ws_url: None,
            heartbeat_at: obs.map(|obs| obs.updated_at.clone()),
            status: lease.bridge_status.clone(),
            thread_subscription_status: None,
            launch_mode: Some("tui".to_string()),
            ui_attached: obs.map(|obs| obs.live && obs.control_ready),
            ui_presence: if lease.state == "attached" {
                Some("foreground_tui".into())
            } else {
                Some(lease.state.clone())
            },
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.provider_alive),
            transcript_observed,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

fn resolved_managed_claude_session(
    lease: &ManagedSessionLease,
    obs: Option<&ClaudeChannelObservation>,
) -> ResolvedLocalSession {
    let provider_session_id = obs.and_then(|obs| obs.provider_session_id.clone());
    let cwd = obs.and_then(|obs| obs.cwd.clone());
    let process_pid = obs.and_then(|obs| obs.claude_pid);
    let mut join_keys = vec![format!("session_id={}", lease.session_id)];
    if let Some(provider_session_id) = provider_session_id.as_deref() {
        join_keys.push(format!("provider_session_id={provider_session_id}"));
    }
    if let Some(pid) = process_pid {
        join_keys.push(format!("claude_pid={pid}"));
    }
    let transcript_observed = provider_session_id.is_some();

    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: None,
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(cwd),
        process: ResolvedProcess {
            pid: process_pid,
            // Claude's state-file `started_at` is also the identity boundary
            // the scanner validates against before considering this PID live.
            process_start_time: obs
                .map(|obs| obs.started_at.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            boot_id: None,
            started_at: None,
        },
        bridge: ResolvedBridge {
            bridge_pid: obs.and_then(|obs| obs.bridge_pid),
            app_server_pid: None,
            ws_url: None,
            heartbeat_at: obs.map(|obs| obs.updated_at.clone()),
            status: lease.bridge_status.clone(),
            thread_subscription_status: None,
            launch_mode: None,
            ui_attached: None,
            ui_presence: claude_ui_presence(&lease.state, obs).map(str::to_string),
        },
        evidence: ResolvedEvidence {
            process_observed: obs.is_some_and(|obs| obs.claude_alive),
            transcript_observed,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

fn resolved_managed_generic_session(lease: &ManagedSessionLease) -> ResolvedLocalSession {
    ResolvedLocalSession {
        session_id: Some(lease.session_id.clone()),
        provider: lease.provider.clone(),
        provider_session_id: None,
        control_path: "managed".to_string(),
        state: lease.state.clone(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: None,
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: ResolvedWorkspace::default(),
        process: ResolvedProcess::default(),
        bridge: ResolvedBridge::default(),
        evidence: ResolvedEvidence {
            process_observed: false,
            transcript_observed: false,
            bridge_state: lease.bridge_status.clone(),
            hook_seen_at: None,
            join_keys: vec![format!("session_id={}", lease.session_id)],
        },
        reason_codes: Vec::new(),
    }
}

fn resolved_unmanaged_session(binding: &UnmanagedSessionBinding) -> ResolvedLocalSession {
    let mut join_keys = vec![format!(
        "provider_session_id={}",
        binding.provider_session_id
    )];
    if let Some(source_path) = binding.source_path.as_deref() {
        join_keys.push(format!("source_path={source_path}"));
    }
    if let Some(pid) = binding.pid {
        join_keys.push(format!("pid={pid}"));
    }

    ResolvedLocalSession {
        session_id: None,
        provider: binding.provider.clone(),
        provider_session_id: Some(binding.provider_session_id.clone()),
        control_path: "unmanaged".to_string(),
        state: "unmanaged".to_string(),
        phase: None,
        tool_name: None,
        phase_observed_at: None,
        last_activity_at: Some(binding.observed_at.clone()),
        timeline_title: None,
        first_user_message: None,
        title_state: None,
        title_source: None,
        workspace: workspace_from_cwd(binding.cwd.clone()),
        process: ResolvedProcess {
            pid: binding.pid,
            process_start_time: binding.process_start_time.clone(),
            boot_id: None,
            started_at: binding.process_start_time.clone(),
        },
        bridge: ResolvedBridge::default(),
        evidence: ResolvedEvidence {
            process_observed: binding.pid.is_some(),
            transcript_observed: binding.source_path.is_some(),
            bridge_state: None,
            hook_seen_at: Some(binding.observed_at.clone()),
            join_keys,
        },
        reason_codes: Vec::new(),
    }
}

fn workspace_from_cwd(cwd: Option<String>) -> ResolvedWorkspace {
    let label = cwd.as_deref().and_then(|path| {
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
    });
    ResolvedWorkspace {
        cwd,
        label,
        branch: None,
    }
}

#[derive(Default)]
struct ManagedCodexKeys {
    provider_session_ids: HashSet<String>,
    source_paths: HashSet<String>,
    pids: HashSet<u32>,
    process_group_ids: HashSet<i32>,
}

impl ManagedCodexKeys {
    fn from_observations(observations: &[CodexBridgeObservation]) -> Self {
        let mut keys = Self::default();
        for obs in observations {
            if codex_bridge_observation_is_stopped(obs)
                || !(obs.bridge_alive || obs.app_server_alive || obs.has_tui_attachment)
            {
                continue;
            }
            if let Some(thread_id) = normalized_string(obs.thread_id.as_deref()) {
                keys.provider_session_ids.insert(thread_id);
            }
            if let Some(thread_path) = normalized_path_string(obs.thread_path.as_deref()) {
                keys.source_paths.insert(thread_path);
            }
            if let Some(pid) = obs.app_server_pid {
                keys.pids.insert(pid);
            }
            if let Some(pgid) = obs.app_server_pgid.filter(|pgid| *pgid > 0) {
                keys.process_group_ids.insert(pgid);
            }
        }
        keys
    }
}

#[derive(Default)]
struct ManagedClaudeKeys {
    provider_session_ids: HashSet<String>,
    pids: HashSet<u32>,
}

impl ManagedClaudeKeys {
    fn from_observations(observations: &[ClaudeChannelObservation]) -> Self {
        let mut keys = Self::default();
        for obs in observations {
            if !(obs.claude_alive || obs.bridge_alive) {
                continue;
            }
            if let Some(provider_session_id) = normalized_string(obs.provider_session_id.as_deref())
            {
                keys.provider_session_ids.insert(provider_session_id);
            }
            if let Some(pid) = obs.claude_pid {
                keys.pids.insert(pid);
            }
            if let Some(pid) = obs.bridge_pid {
                keys.pids.insert(pid);
            }
        }
        keys
    }
}

fn binding_owned_by_codex(binding: &UnmanagedSessionBinding, keys: &ManagedCodexKeys) -> bool {
    if !binding.provider.eq_ignore_ascii_case("codex") {
        return false;
    }
    if keys
        .provider_session_ids
        .contains(binding.provider_session_id.trim())
    {
        return true;
    }
    if binding.pid.is_some_and(|pid| keys.pids.contains(&pid)) {
        return true;
    }
    if binding
        .pid
        .and_then(current_process_group_id)
        .is_some_and(|pgid| keys.process_group_ids.contains(&pgid))
    {
        return true;
    }
    binding
        .source_path
        .as_deref()
        .and_then(|source_path| normalized_path_string(Some(source_path)))
        .is_some_and(|source_path| keys.source_paths.contains(&source_path))
}

#[cfg(unix)]
fn current_process_group_id(pid: u32) -> Option<i32> {
    let pid = i32::try_from(pid).ok()?;
    let pgid = unsafe { libc::getpgid(pid) };
    if pgid > 0 {
        Some(pgid)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn current_process_group_id(_pid: u32) -> Option<i32> {
    None
}

fn binding_owned_by_claude(binding: &UnmanagedSessionBinding, keys: &ManagedClaudeKeys) -> bool {
    if !binding.provider.eq_ignore_ascii_case("claude") {
        return false;
    }
    if keys
        .provider_session_ids
        .contains(binding.provider_session_id.trim())
    {
        return true;
    }
    binding.pid.is_some_and(|pid| keys.pids.contains(&pid))
}

fn normalized_string(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn normalized_path_string(value: Option<&str>) -> Option<String> {
    normalized_string(value).map(|path| Path::new(&path).to_string_lossy().to_string())
}

trait EmptyStringFallback {
    fn if_empty(self, fallback: String) -> String;
}

impl EmptyStringFallback for String {
    fn if_empty(self, fallback: String) -> String {
        if self.trim().is_empty() {
            fallback
        } else {
            self
        }
    }
}

#[derive(Debug, Clone)]
pub struct HeartbeatPostAck {
    pub evidence_ack: Option<String>,
    /// The server's refusal header, when it refused some or all facts.
    pub evidence_refused: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct HeartbeatPostMetrics {
    pub raw_bytes: usize,
    pub wire_bytes: usize,
    pub latency_ms: u64,
    pub retry_after: Option<Duration>,
}

#[derive(Debug)]
pub struct HeartbeatSendAttempt {
    pub result: std::result::Result<HeartbeatPostAck, String>,
    pub metrics: HeartbeatPostMetrics,
    pub sent_evidence_identities: Vec<EvidenceIdentity>,
}

/// Send heartbeat to server via the existing authenticated client and return
/// the machine-evidence acknowledgement. A successful HTTP response without
/// the acknowledgement is represented as `None` (unknown), never as applied.
#[tracing::instrument(
    level = "info",
    name = "engine.heartbeat.send",
    skip(client, payload),
    fields(
        http.request.method = "POST",
        http.route = "/api/agents/heartbeat",
        longhouse.ship_attempts_1h = payload.ship_attempts_1h as u64,
    )
)]
pub async fn send_heartbeat(
    client: &ShipperClient,
    mut payload: HeartbeatPayload,
) -> HeartbeatSendAttempt {
    const MACHINE_EVIDENCE_ACK_HEADER: &str = "X-Longhouse-Machine-Evidence";
    const MACHINE_EVIDENCE_REFUSED_HEADER: &str = "X-Longhouse-Machine-Evidence-Refused";
    const MACHINE_FRESH_HORIZON_HEADER: &str = "X-Longhouse-Machine-Fresh-Horizon";
    let started = Instant::now();
    let json = match serde_json::to_vec(&payload) {
        Ok(json) => json,
        Err(error) => {
            return HeartbeatSendAttempt {
                result: Err(error.to_string()),
                metrics: HeartbeatPostMetrics {
                    latency_ms: started.elapsed().as_millis() as u64,
                    ..HeartbeatPostMetrics::default()
                },
                sent_evidence_identities: Vec::new(),
            };
        }
    };
    let sent_evidence_identities = payload
        .machine_evidence
        .as_mut()
        .map(|evidence| std::mem::take(&mut evidence.identities))
        .unwrap_or_default();
    drop(payload);
    match client
        .post_heartbeat_json(json, Some(HEARTBEAT_POST_TIMEOUT))
        .await
    {
        Ok(response) => {
            let evidence_ack = response
                .headers
                .get(MACHINE_EVIDENCE_ACK_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let evidence_refused = response
                .headers
                .get(MACHINE_EVIDENCE_REFUSED_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let fresh_horizon_secs = response
                .headers
                .get(MACHINE_FRESH_HORIZON_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|value| *value > 0);
            client.host_link().record_heartbeat_ack(fresh_horizon_secs);
            HeartbeatSendAttempt {
                result: Ok(HeartbeatPostAck {
                    evidence_ack,
                    evidence_refused,
                }),
                metrics: HeartbeatPostMetrics {
                    raw_bytes: response.raw_bytes,
                    wire_bytes: response.wire_bytes,
                    latency_ms: started.elapsed().as_millis() as u64,
                    retry_after: None,
                },
                sent_evidence_identities,
            }
        }
        Err(error) => HeartbeatSendAttempt {
            result: Err(error.to_string()),
            metrics: HeartbeatPostMetrics {
                raw_bytes: error.raw_bytes,
                wire_bytes: error.wire_bytes,
                latency_ms: started.elapsed().as_millis() as u64,
                retry_after: error.error.retry_after(),
            },
            sent_evidence_identities,
        },
    }
}

/// Result of the caller's attempt to read fresh phase-ledger rows. Serializes
/// to `"ok"` / `"read_failed: <err>"` so verify-runtime-truth can tell a
/// genuinely empty ledger apart from a ledger read that threw on emit.
#[derive(Debug, Clone)]
pub enum PhaseLedgerStatus {
    Ok,
    ReadFailed(String),
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProjectionReconciliation {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// A retry is not recovery. Cleared only by a completed full observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<String>,
}

impl ProjectionReconciliation {
    pub fn idle() -> Self {
        Self {
            state: "idle".to_string(),
            reason: None,
            started_at: None,
            failure_reason: None,
        }
    }

    pub fn running(reason: impl Into<String>, started_at: impl Into<String>) -> Self {
        let mut reconciliation = Self::idle();
        reconciliation.start(reason, started_at);
        reconciliation
    }

    pub fn start(&mut self, reason: impl Into<String>, started_at: impl Into<String>) {
        self.state = "reconciling".to_string();
        self.reason = Some(reason.into());
        self.started_at = Some(started_at.into());
    }

    pub fn failed(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            state: "failed".to_string(),
            reason: Some(reason.clone()),
            started_at: None,
            failure_reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StatusFileProjection {
    pub payload: HeartbeatPayload,
    /// Local-only heartbeat POST diagnostics. Kept on the projection so every
    /// status-file write carries the latest daemon-local transport state,
    /// including when an older projection build completes after the POST.
    pub heartbeat_transport: HeartbeatTransportStatus,
    pub host_link: Option<crate::host_link::HostLinkStatus>,
    phase_ledger: Vec<PhaseLedgerRow>,
    phase_ledger_status: PhaseLedgerStatus,
    generated_at: String,
    last_reconciled_at: String,
}

pub fn build_status_file_projection(
    payload: HeartbeatPayload,
    phase_ledger: Vec<PhaseLedgerRow>,
    phase_ledger_status: PhaseLedgerStatus,
) -> StatusFileProjection {
    let generated_at = chrono::Utc::now().to_rfc3339();
    StatusFileProjection {
        payload,
        heartbeat_transport: HeartbeatTransportStatus::default(),
        host_link: None,
        phase_ledger,
        phase_ledger_status,
        generated_at: generated_at.clone(),
        // A projection pulse is not a successful full reconciliation. Keep
        // this empty until the daemon supplies the timestamp from a completed
        // authoritative full scan.
        last_reconciled_at: String::new(),
    }
}

impl StatusFileProjection {
    pub fn set_heartbeat_transport(&mut self, value: HeartbeatTransportStatus) {
        self.heartbeat_transport = value;
    }
    pub fn set_host_link(&mut self, value: crate::host_link::HostLinkStatus) {
        self.host_link = Some(value);
    }
    pub fn set_runtime_event_outbox(&mut self, value: RuntimeEventOutboxSnapshot) {
        self.payload.runtime_event_outbox = value;
    }

    pub fn set_last_reconciled_at(&mut self, value: Option<String>) {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            self.last_reconciled_at = value;
        }
    }
}

impl Serialize for PhaseLedgerStatus {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        match self {
            PhaseLedgerStatus::Ok => ser.serialize_str("ok"),
            PhaseLedgerStatus::ReadFailed(msg) => ser.serialize_str(&format!("read_failed: {msg}")),
        }
    }
}

/// How often an unchanged status file is rewritten just to advance its clocks.
///
/// Readers call the engine pulse fresh for 30 s and stale at 60 s, and the
/// shortest validity window carried in the file is a phase-ledger row's 600 s.
/// `local_status_timer` ticks every 5 s; setting the threshold to 7.5 s keeps
/// steady-state pulses at exactly once every 10 s (5 s < 7.5 s skips, 10 s >=
/// 7.5 s fires) while guaranteeing any out-of-phase event write still receives
/// its next pulse within 12.5 s instead of aliasing out to 15 s. The previous
/// behaviour rewrote the whole file on every tick and every projection (2.8
/// writes/s of 2.9 MB on cinder, 2026-10-11).
pub const STATUS_FILE_PULSE_INTERVAL: Duration = Duration::from_millis(7_500);

/// Owner of `~/.longhouse/agent/engine-status.json` publication.
///
/// Every daemon write site goes through one writer so a meaningful change is
/// published at once while clock-only churn (pulses, rates, rolling-window
/// counters, observation stamps) is coalesced to [`STATUS_FILE_PULSE_INTERVAL`].
#[derive(Debug)]
pub struct StatusFileWriter {
    path: std::path::PathBuf,
    last_semantic_digest: Option<u64>,
    last_written_at: Option<Instant>,
}

impl StatusFileWriter {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            last_semantic_digest: None,
            last_written_at: None,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// Write `status` unless only volatile clocks changed since the last
    /// write and the pulse interval has not elapsed. Returns whether it wrote.
    fn publish(&mut self, status: &serde_json::Value, now: Instant) -> bool {
        let digest = status_semantic_digest(status);
        let pulse_due = self
            .last_written_at
            .is_none_or(|at| now.duration_since(at) >= STATUS_FILE_PULSE_INTERVAL);
        if self.last_semantic_digest == Some(digest) && !pulse_due {
            return false;
        }
        let Ok(json) = serde_json::to_vec(status) else {
            return false;
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // Atomic replace via tmp+rename so a concurrent reader never sees a
        // half-written file.
        let tmp_path = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp_path, json).is_err()
            || std::fs::rename(&tmp_path, &self.path).is_err()
        {
            return false;
        }
        self.last_semantic_digest = Some(digest);
        self.last_written_at = Some(now);
        true
    }
}

/// Keys whose values move on their own with time rather than with machine
/// state: timestamps, validity deadlines, rates, rolling-window counters of
/// attempts and successes, elapsed-time counters, free disk space, projection
/// sequence numbers, heartbeat send telemetry and resource usage. A change
/// confined to these is published on the pulse, not immediately.
fn is_volatile_status_key(key: &str) -> bool {
    let rolling_window = key.ends_with("_1h") || key.ends_with("_10m");
    key.ends_with("_at")
        || key == "last_updated"
        || key == "valid_until"
        || key == "send_metrics"
        || key.contains("_ewma_")
        || (rolling_window && !is_error_counter_key(key))
        || key.ends_with("_ms")
        || key.starts_with("seconds_")
        || key == "disk_free_bytes"
        || key == "sequence"
        || key == "sessions_sequence"
        || key == "resource_usage"
}

/// Rolling-window failure counters feed transport health (a payload
/// rejection is `broken`, a parse error `degraded`), so a change in one is
/// published at once. Mirrored by the Desktop App's presentation key.
fn is_error_counter_key(key: &str) -> bool {
    key.contains("error")
        || key.contains("rejection")
        || key.contains("too_large")
        || key.contains("rate_limited")
}

fn status_semantic_digest(status: &serde_json::Value) -> u64 {
    fn feed(value: &serde_json::Value, hasher: &mut std::collections::hash_map::DefaultHasher) {
        match value {
            serde_json::Value::Object(map) => {
                hasher.write_u8(b'{');
                for (key, value) in map {
                    if is_volatile_status_key(key) {
                        continue;
                    }
                    key.hash(hasher);
                    feed(value, hasher);
                }
                hasher.write_u8(b'}');
            }
            serde_json::Value::Array(items) => {
                hasher.write_u8(b'[');
                hasher.write_usize(items.len());
                for item in items {
                    feed(item, hasher);
                }
                hasher.write_u8(b']');
            }
            other => other.to_string().hash(hasher),
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut status = status.clone();
    // `local_projection.version` mirrors `sessions_sequence`.
    if let Some(projection) = status
        .get_mut("local_projection")
        .and_then(serde_json::Value::as_object_mut)
    {
        projection.remove("version");
    }
    feed(&status, &mut hasher);
    hasher.finish()
}

/// The status file's slice of machine evidence: control facts for sessions
/// this machine currently manages, plus any control path still attached.
///
/// The full evidence envelope (process, run, continuation, transcript,
/// identities, readiness, activity) is heartbeat payload for the Runtime
/// Host and stays out of the local file: on cinder it was 2.3 MB of the
/// 2.9 MB file, almost all of it dead history. Local readers (directed-input
/// qualification) only read `control` for a live session.
fn local_status_machine_evidence(payload: &HeartbeatPayload) -> Option<serde_json::Value> {
    let evidence = payload.machine_evidence.as_ref()?;
    let managed: HashSet<&str> = payload
        .managed_sessions
        .iter()
        .map(|lease| lease.session_id.as_str())
        .collect();
    let control: Vec<&ControlEvidence> = evidence
        .control
        .iter()
        .filter(|fact| managed.contains(fact.session_id.as_str()) || fact.state == "attached")
        .collect();
    Some(serde_json::json!({
        "schema_version": evidence.schema_version,
        "observed_at": evidence.observed_at,
        "control": control,
    }))
}

/// Publish the local status projection to `engine-status.json` through
/// `writer`.
///
/// `phase_ledger` is passed in explicitly (not pulled from a store) so
/// callers can't accidentally emit an empty ledger by forgetting to wire
/// the DB — the absence of fresh rows and the absence of a reader look
/// identical otherwise. `ledger_status` encodes whether the vec is empty
/// because there are no fresh rows or because the read threw, so consumers
/// can surface the distinction. Compute both with
/// `SessionPhaseStore::new(conn).fresh_rows(now)` at the call site.
pub fn write_status_file(
    projection: &mut StatusFileProjection,
    control_channel: Option<serde_json::Value>,
    reconciliation: &ProjectionReconciliation,
    progress_observation: &mut ShippingProgressObservation,
    is_offline: bool,
    writer: &mut StatusFileWriter,
) {
    #[derive(Serialize)]
    struct LocalProjectionFile<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        version: Option<u64>,
        generated_at: &'a str,
        engine_pulse_at: &'a str,
        last_reconciled_at: &'a str,
        reconciliation: &'a ProjectionReconciliation,
    }

    #[derive(Serialize)]
    struct StatusFile<'a> {
        #[serde(flatten)]
        payload: &'a HeartbeatPayload,
        heartbeat_transport: &'a HeartbeatTransportStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        host_link: Option<&'a crate::host_link::HostLinkStatus>,
        local_projection: LocalProjectionFile<'a>,
        /// Build identity compiled into the currently-running engine binary.
        /// Compare this against the on-disk engine binary via `binary_mtime`
        /// (see below) to detect "daemon needs restart" after an
        /// `make install-engine`.
        build: BuildIdentity,
        /// Path of the engine binary the daemon started from (std::env::current_exe).
        /// Stat this path on the reader side and compare mtime against
        /// `daemon_started_at` to detect whether the binary on disk is newer
        /// than the in-memory daemon.
        #[serde(skip_serializing_if = "Option::is_none")]
        binary_path: Option<String>,
        /// Modification time of the binary at the path above, ISO 8601. Captured
        /// fresh on each write. If `binary_mtime > daemon_started_at` the daemon
        /// is running a stale binary and a restart is pending.
        #[serde(skip_serializing_if = "Option::is_none")]
        binary_mtime: Option<String>,
        /// Start time of the current daemon process, ISO 8601. Captured once
        /// at process startup.
        daemon_started_at: String,
        /// Ledger rows whose phase is still within its freshness window.
        /// Same LWW rows that back `session_phase_state` so consumers can
        /// read this file instead of re-opening the SQLite ledger.
        phase_ledger: Vec<PhaseLedgerRow>,
        /// `"ok"` or `"read_failed: ..."`. Lets readers tell an empty-but-
        /// intentional ledger apart from a ledger that the engine couldn't
        /// read this tick.
        phase_ledger_status: PhaseLedgerStatus,
        /// Machine Agent live-control WebSocket status. This is separate from
        /// durable HTTPS shipping health; event shipping can be healthy while
        /// interactive control or Console dispatch is unavailable.
        #[serde(skip_serializing_if = "Option::is_none")]
        control_channel: Option<serde_json::Value>,
        last_updated: String,
    }

    let monotonic_now = Instant::now();
    let pending_work = progress_observation.has_pending_work();
    let in_flight = projection
        .payload
        .ship_scheduler
        .as_ref()
        .is_some_and(|scheduler| {
            scheduler.in_flight_live > 0
                || scheduler.in_flight_retry > 0
                || scheduler.in_flight_scan > 0
                || scheduler.in_flight_backlog > 0
        });
    projection.payload.shipping_progress =
        progress_observation.snapshot(pending_work, in_flight, is_offline, monotonic_now);

    let now_utc = chrono::Utc::now();
    let now = now_utc.to_rfc3339();
    let daemon_started_at = DAEMON_STARTED_AT.get_or_init(|| now.clone()).clone();
    let (binary_path, binary_mtime) = inspect_current_exe();
    let local_evidence = local_status_machine_evidence(&projection.payload);
    // Serialize without the full evidence envelope; it is put back below.
    let evidence = projection.payload.machine_evidence.take();
    let status = StatusFile {
        payload: &projection.payload,
        heartbeat_transport: &projection.heartbeat_transport,
        host_link: projection.host_link.as_ref(),
        local_projection: LocalProjectionFile {
            version: projection.payload.sessions_sequence,
            generated_at: &projection.generated_at,
            engine_pulse_at: &now,
            last_reconciled_at: &projection.last_reconciled_at,
            reconciliation,
        },
        build: BuildIdentity::current(),
        binary_path,
        binary_mtime,
        daemon_started_at,
        phase_ledger: projection.phase_ledger.clone(),
        phase_ledger_status: projection.phase_ledger_status.clone(),
        control_channel,
        last_updated: now.clone(),
    };
    let value = serde_json::to_value(&status);
    projection.payload.machine_evidence = evidence;
    let Ok(mut value) = value else {
        return;
    };
    if let (Some(object), Some(local_evidence)) = (value.as_object_mut(), local_evidence) {
        object.insert("machine_evidence".to_string(), local_evidence);
    }
    writer.publish(&value, monotonic_now);
}

/// Keep a prior coherent projection visibly alive while startup or wake
/// reconciliation is still rebuilding its evidence. This intentionally
/// changes only pulse/process metadata, heartbeat transport diagnostics, and
/// reconciliation state; evidence and `generated_at` remain the last accepted
/// snapshot.
pub fn refresh_existing_status_pulse(
    reconciliation: &ProjectionReconciliation,
    progress_observation: &mut ShippingProgressObservation,
    is_offline: bool,
    writer: &mut StatusFileWriter,
    heartbeat_transport: &HeartbeatTransportStatus,
    host_link: Option<&crate::host_link::HostLinkStatus>,
) {
    let Ok(bytes) = std::fs::read(writer.path()) else {
        return;
    };
    let Ok(mut status) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    status["heartbeat_transport"] =
        serde_json::to_value(heartbeat_transport).unwrap_or(serde_json::Value::Null);
    if let Some(host_link) = host_link {
        status["host_link"] = serde_json::to_value(host_link).unwrap_or(serde_json::Value::Null);
    }
    let now = chrono::Utc::now().to_rfc3339();
    let monotonic_now = Instant::now();
    let pending_work = progress_observation.has_pending_work();
    let daemon_started_at = DAEMON_STARTED_AT.get_or_init(|| now.clone()).clone();
    let (binary_path, binary_mtime) = inspect_current_exe();
    status["daemon_pid"] = serde_json::json!(std::process::id());
    status["last_updated"] = serde_json::json!(now);
    status["build"] =
        serde_json::to_value(BuildIdentity::current()).unwrap_or(serde_json::Value::Null);
    status["daemon_started_at"] = serde_json::json!(daemon_started_at);
    if let Some(binary_path) = binary_path {
        status["binary_path"] = serde_json::json!(binary_path);
    } else if let Some(object) = status.as_object_mut() {
        object.remove("binary_path");
    }
    if let Some(binary_mtime) = binary_mtime {
        status["binary_mtime"] = serde_json::json!(binary_mtime);
    } else if let Some(object) = status.as_object_mut() {
        object.remove("binary_mtime");
    }
    status["local_projection"]["engine_pulse_at"] = serde_json::json!(now);
    status["local_projection"]["reconciliation"] =
        serde_json::to_value(reconciliation).unwrap_or(serde_json::Value::Null);
    status["shipping_progress"] = serde_json::to_value(progress_observation.snapshot(
        pending_work,
        false,
        is_offline,
        monotonic_now,
    ))
    .unwrap_or(serde_json::Value::Null);
    writer.publish(&status, monotonic_now);
}

fn inspect_current_exe() -> (Option<String>, Option<String>) {
    // Returns (binary_path, binary_mtime_iso8601). Both cheap filesystem
    // operations; OK to run per write. If either fails (e.g. the binary was
    // deleted between invocations), we return None and consumers can skip the
    // restart-pending check for this tick.
    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => return (None, None),
    };
    let exe_path = exe.to_string_lossy().into_owned();
    let mtime = std::fs::metadata(&exe)
        .and_then(|md| md.modified())
        .ok()
        .and_then(|st| {
            chrono::DateTime::<chrono::Utc>::from(st)
                .to_rfc3339()
                .into()
        });
    (Some(exe_path), mtime)
}

/// Get free bytes on the filesystem containing Longhouse agent state.
fn get_disk_free() -> u64 {
    config::get_agent_dir()
        .map(|agent_dir| disk_free_bytes(&agent_dir))
        .unwrap_or(0)
}

#[cfg(unix)]
fn disk_free_bytes(path: &std::path::Path) -> u64 {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let path_str = match CString::new(path.to_string_lossy().as_bytes()) {
        Ok(s) => s,
        Err(_) => return 0,
    };

    unsafe {
        let mut stat: MaybeUninit<libc::statvfs> = MaybeUninit::uninit();
        if libc::statvfs(path_str.as_ptr(), stat.as_mut_ptr()) == 0 {
            let s = stat.assume_init();
            (s.f_bavail as u64) * (s.f_frsize as u64)
        } else {
            0
        }
    }
}

#[cfg(not(unix))]
fn disk_free_bytes(_path: &std::path::Path) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db::open_db;
    use std::path::PathBuf;

    #[test]
    fn heartbeat_send_metrics_report_per_minute_counts_bytes_and_percentiles() {
        let mut metrics = HeartbeatSendMetrics::default();
        for latency_ms in [100, 200, 300, 400] {
            metrics.record_send("runtime_truth_change", 1_000, 200, latency_ms);
        }
        metrics.record_send("periodic_heartbeat", 2_000, 500, 100);

        assert_eq!(
            metrics
                .sends_per_minute_by_reason
                .get("runtime_truth_change"),
            Some(&4)
        );
        assert_eq!(
            metrics.sends_per_minute_by_reason.get("periodic_heartbeat"),
            Some(&1)
        );
        assert_eq!(metrics.last_send_raw_bytes, Some(2_000));
        assert_eq!(metrics.last_send_wire_bytes, Some(500));
        assert_eq!(metrics.post_latency_p50_ms, Some(200));
        assert_eq!(metrics.post_latency_p95_ms, Some(400));
        assert_eq!(metrics.post_latency_sample_count, 5);
    }

    #[test]
    fn omp_process_liveness_does_not_create_a_lease_without_control_readiness() {
        let observation = OmpHelmObservation {
            session_id: "omp-session".into(),
            native_session_id: Some("omp-native".into()),
            run_id: Some("omp-run".into()),
            connection_id: Some("connection".into()),
            lease_generation: Some("generation".into()),
            state_file: PathBuf::from("/tmp/omp-state.json"),
            session_file: Some(PathBuf::from("/tmp/omp-session.jsonl")),
            socket_path: Some(PathBuf::from("/tmp/omp.sock")),
            cwd: Some("/tmp".into()),
            launcher_pid: Some(10),
            launcher_process_start_time: Some("launcher".into()),
            provider_pid: Some(11),
            provider_process_start_time: Some("provider".into()),
            started_at: "2026-09-25T00:00:00Z".into(),
            updated_at: "2026-09-25T00:00:01Z".into(),
            phase: Some("unknown".into()),
            tool_name: None,
            status: "degraded".into(),
            launcher_alive: true,
            provider_alive: true,
            live: true,
            control_ready: false,
        };
        assert!(leases_from_omp_helm_observations(
            "cinder",
            std::slice::from_ref(&observation),
            Utc::now(),
        )
        .is_empty());

        let mut ready = observation;
        ready.status = "ready".into();
        ready.control_ready = true;
        let leases = leases_from_omp_helm_observations("cinder", &[ready], Utc::now());
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "attached");
    }
    #[test]
    fn heartbeat_transport_tracks_failure_and_recovery_without_losing_history() {
        let mut status = HeartbeatTransportStatus::default();
        assert_eq!(status.state, "unknown");
        assert!(status.last_attempt_at.is_none());
        assert_eq!(status.evidence_state, "unknown");

        status.record_attempt("2026-09-18T12:00:00Z".to_string());
        assert_eq!(status.state, "unknown");
        assert_eq!(
            status.last_attempt_at.as_deref(),
            Some("2026-09-18T12:00:00Z")
        );

        let huge_error = "response body ".repeat(1_000);
        assert!(status.record_failure("2026-09-18T12:00:01Z".to_string(), &huge_error,));
        assert_eq!(status.state, "degraded");
        assert_eq!(status.evidence_state, "unknown");
        assert_eq!(
            status.last_failure_at.as_deref(),
            Some("2026-09-18T12:00:01Z")
        );
        assert!(status
            .last_error
            .as_ref()
            .is_some_and(|error| error.len() <= 259));

        assert!(status.record_success("2026-09-18T12:00:02Z".to_string()));
        assert_eq!(status.state, "healthy");
        assert_eq!(
            status.last_success_at.as_deref(),
            Some("2026-09-18T12:00:02Z")
        );
        assert!(status.last_error.is_none());
        assert_eq!(
            status.last_failure_at.as_deref(),
            Some("2026-09-18T12:00:01Z")
        );
    }

    #[test]
    fn heartbeat_evidence_ack_is_separate_and_recovers_on_applied_snapshot() {
        let mut status = HeartbeatTransportStatus::default();

        // A successful POST without the new response header is not evidence
        // acceptance.
        status.record_evidence_ack(None, None);
        assert_eq!(status.evidence_state, "unknown");
        assert!(!status.evidence_refused());

        status.record_evidence_ack(Some("rejected"), None);
        status.record_success("2026-09-18T12:00:01Z".to_string());
        assert_eq!(status.state, "healthy");
        assert_eq!(status.evidence_state, "rejected");
        assert!(status.evidence_refused());

        status.record_evidence_ack(Some("applied"), None);
        status.record_success("2026-09-18T12:00:02Z".to_string());
        assert_eq!(status.evidence_state, "applied");
        assert!(!status.evidence_refused());
    }

    #[test]
    fn test_heartbeat_payload_fields() {
        let payload = HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 12345,
            resource_usage: None,
            last_ship_at: Some("2026-02-18T10:00:00Z".to_string()),
            last_ship_attempt_at: Some("2026-02-18T10:00:01Z".to_string()),
            last_ship_result: Some("ok".to_string()),
            last_ship_latency_ms: Some(123),
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot {
                pending_count: 3,
                pending_count_is_lower_bound: true,
                inspected_count: 4,
                saturated: true,
                oldest_pending_at: Some("2026-10-05T12:00:00Z".to_string()),
                observed_at: Some("2026-10-05T12:00:01Z".to_string()),
            },
            parse_error_count_1h: 0,
            ship_attempts_1h: 7,
            ship_successes_1h: 5,
            ship_rate_limited_1h: 1,
            ship_server_errors_1h: 1,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 1,
            ship_latency_p50_ms_1h: Some(123),
            ship_latency_p95_ms_1h: Some(250),
            ship_attempts_10m: 4,
            ship_successes_10m: 3,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 1,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: Some(123_456),
            disk_free_bytes: 1_000_000_000,
            is_offline: false,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        };

        // Must serialize correctly
        let json = serde_json::to_string(&payload).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["version"], "0.1.0");
        assert_eq!(parsed["daemon_pid"], 12345);
        assert_eq!(parsed["ship_attempts_1h"], 7);
        assert_eq!(parsed["ship_successes_1h"], 5);
        assert_eq!(parsed["ship_attempts_10m"], 4);
        assert_eq!(parsed["ship_successes_10m"], 3);
        assert_eq!(parsed["local_database_bytes"], 123_456);
        assert_eq!(parsed["is_offline"], false);
        assert_eq!(parsed["managed_sessions"], serde_json::json!([]));
        assert_eq!(parsed["unmanaged_session_bindings"], serde_json::json!([]));
        assert!(parsed["last_ship_at"].is_string());
        assert!(parsed["last_ship_attempt_at"].is_string());
        assert_eq!(parsed["last_ship_result"], "ok");
        assert_eq!(parsed["runtime_event_outbox"]["pending_count"], 3);
        assert_eq!(
            parsed["runtime_event_outbox"]["pending_count_is_lower_bound"],
            true
        );
        assert_eq!(
            parsed["runtime_event_outbox"]["oldest_pending_at"],
            "2026-10-05T12:00:00Z"
        );
    }

    #[test]
    fn reconciliation_retry_preserves_failure_until_completion() {
        let mut reconciliation = ProjectionReconciliation::failed("unmanaged_binding");
        reconciliation.start("full_reconciliation", "2026-09-15T00:00:00Z");
        assert_eq!(reconciliation.state, "reconciling");
        assert_eq!(
            reconciliation.failure_reason.as_deref(),
            Some("unmanaged_binding")
        );
        reconciliation.start("wake", "2026-09-15T00:00:01Z");
        assert_eq!(
            reconciliation.failure_reason.as_deref(),
            Some("unmanaged_binding")
        );
        reconciliation = ProjectionReconciliation::idle();
        assert_eq!(reconciliation.failure_reason, None);
    }

    #[test]
    fn work_in_flight_is_progress_and_not_a_stall() {
        let start = Instant::now();
        let mut observation = ShippingProgressObservation::new(start);
        observation.observe_pending_work(true, start);

        // A backlog envelope is up to the backlog batch size and can take
        // longer than the stall threshold to upload and acknowledge.
        let uploading = observation.snapshot(true, true, false, start + Duration::from_secs(300));
        assert!(uploading.pending_work);
        assert!(
            !uploading.stalled,
            "an in-flight envelope older than the threshold is slow, not wedged"
        );
        assert_eq!(uploading.seconds_without_progress, 300);

        // The same age with nothing in flight is a real stall.
        let wedged = observation.snapshot(true, false, false, start + Duration::from_secs(300));
        assert!(wedged.stalled);
    }

    #[test]
    fn shipping_progress_is_idle_aware_and_resets_on_progress_sleep_or_offline() {
        let start = Instant::now();
        let mut observation = ShippingProgressObservation::new(start);
        observation.observe_pending_work(true, start);

        let within_budget =
            observation.snapshot(true, false, false, start + Duration::from_secs(54));
        assert!(within_budget.pending_work);
        assert!(!within_budget.stalled);

        let stalled = observation.snapshot(true, false, false, start + Duration::from_secs(55));
        assert!(stalled.stalled);
        assert_eq!(stalled.seconds_without_progress, 55);

        observation.record_progress(start + Duration::from_secs(56));
        let recovered = observation.snapshot(true, false, false, start + Duration::from_secs(57));
        assert!(!recovered.stalled);
        assert_eq!(recovered.seconds_without_progress, 1);

        observation.reset_after_sleep(start + Duration::from_secs(100));
        let after_sleep =
            observation.snapshot(true, false, false, start + Duration::from_secs(101));
        assert!(!after_sleep.stalled);
        assert_eq!(after_sleep.seconds_without_progress, 1);

        let offline = observation.snapshot(true, false, true, start + Duration::from_secs(1_000));
        assert!(!offline.stalled);
        assert_eq!(offline.seconds_without_progress, 0);

        let idle_again =
            observation.snapshot(false, false, false, start + Duration::from_secs(1_000));
        assert!(!idle_again.pending_work);
        assert!(!idle_again.stalled);
        assert_eq!(idle_again.seconds_without_progress, 0);
    }

    #[test]
    fn status_pulse_preserves_hot_progress_without_reaging_cached_work() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("status.json");
        std::fs::write(
            &path,
            r#"{
                "build":{"commit":"old-build"},
                "binary_path":"/old/longhouse-engine",
                "binary_mtime":"old-mtime",
                "daemon_started_at":"old-start",
                "shipping_progress":{"pending_work":false},
                "local_projection":{
                    "generated_at":"old-generated",
                    "last_reconciled_at":"old-reconciled"
                }
            }"#,
        )
        .unwrap();
        let start = Instant::now() - Duration::from_secs(70);
        let mut observation = ShippingProgressObservation::new(start);
        observation.observe_pending_work(true, start);
        let mut writer = StatusFileWriter::new(path.clone());

        refresh_existing_status_pulse(
            &ProjectionReconciliation::idle(),
            &mut observation,
            false,
            &mut writer,
            &HeartbeatTransportStatus::default(),
            None,
        );
        let status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            status["build"],
            serde_json::to_value(BuildIdentity::current()).unwrap()
        );
        assert!(status["binary_path"].is_string());
        assert!(status["binary_mtime"].is_string());
        assert!(status["daemon_started_at"].is_string());
        assert_eq!(status["local_projection"]["generated_at"], "old-generated");
        assert_eq!(
            status["local_projection"]["last_reconciled_at"],
            "old-reconciled"
        );
        assert_eq!(status["shipping_progress"]["stalled"], true);
        assert!(
            status["shipping_progress"]["seconds_without_progress"]
                .as_u64()
                .unwrap()
                >= 70
        );

        // Fresh completion can clear the interval; the old persisted true
        // value must not re-arm it on the next pulse.
        observation.observe_pending_work(false, Instant::now());
        refresh_existing_status_pulse(
            &ProjectionReconciliation::idle(),
            &mut observation,
            false,
            &mut writer,
            &HeartbeatTransportStatus::default(),
            None,
        );
        let status: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(status["shipping_progress"]["pending_work"], false);

        // A later fresh projection may discover work outside the path queue.
        let later = Instant::now();
        observation.observe_pending_work(true, later);
        let pending = observation.snapshot(observation.has_pending_work(), false, false, later);
        assert!(pending.pending_work);
        assert!(!pending.stalled);
        assert_eq!(pending.seconds_without_progress, 0);
    }

    #[test]
    fn evidence_identity_memo_matches_a_fresh_computation() {
        #[derive(Serialize, Clone, PartialEq)]
        struct Fact {
            state: &'static str,
        }
        let subject = format!("memo-test:{}", uuid::Uuid::new_v4());
        let identity = |index, fact: &Fact| {
            evidence_identity("control", index, subject.clone(), "test", None, None, fact)
        };
        let fresh = |index, fact: &Fact| {
            compute_evidence_identity("control", index, subject.clone(), "test", None, None, fact)
        };
        let attached = Fact { state: "attached" };
        let detached = Fact { state: "detached" };

        assert_eq!(identity(0, &attached), fresh(0, &attached));
        // Reused for an equal fact, at its new position.
        assert_eq!(identity(7, &attached), fresh(7, &attached));
        // A changed fact is never answered from the memo.
        let changed = identity(7, &detached);
        assert_eq!(changed, fresh(7, &detached));
        assert_ne!(changed.evidence_hash, fresh(7, &attached).evidence_hash);
    }

    #[test]
    fn status_writer_coalesces_clock_only_changes_to_the_pulse() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("agent").join("engine-status.json");
        let mut writer = StatusFileWriter::new(path.clone());
        let start = Instant::now();
        let status = |pulse: &str, pending: u64, ewma: f64| {
            serde_json::json!({
                "spool_pending_count": pending,
                "events_per_sec_ewma_10s": ewma,
                "managed_sessions": [{"session_id": "s1", "state": "attached", "sequence": 7}],
                "local_projection": {"engine_pulse_at": pulse, "version": 7},
                "resource_usage": {"sampled_at": pulse, "engine": {"cpu_percent": ewma}},
            })
        };

        assert!(writer.publish(&status("t0", 1, 0.5), start));
        let written = std::fs::read(&path).unwrap();
        assert!(!written.contains(&b'\n'), "status file is compact JSON");

        // Clocks, rates, resource usage and sequence numbers
        // alone wait for the pulse.
        let quiet = start + Duration::from_secs(1);
        assert!(!writer.publish(&status("t1", 1, 9.0), quiet));
        let mut resequenced = status("t1", 1, 0.5);
        resequenced["managed_sessions"][0]["sequence"] = serde_json::json!(8);
        resequenced["local_projection"]["version"] = serde_json::json!(8);
        assert!(!writer.publish(&resequenced, quiet));
        let mut more_attempts = status("t1", 1, 0.5);
        more_attempts["ship_attempts_1h"] = serde_json::json!(40);
        assert!(!writer.publish(&more_attempts, quiet));
        assert_eq!(std::fs::read(&path).unwrap(), written);

        // A failure counter moves transport health, so it is a state change.
        let mut rejected = more_attempts.clone();
        rejected["ship_payload_rejections_1h"] = serde_json::json!(1);
        assert!(writer.publish(&rejected, quiet));

        // A state change is published at once.
        assert!(writer.publish(&status("t2", 2, 0.5), quiet));
        let mut detached = status("t2", 2, 0.5);
        detached["managed_sessions"][0]["state"] = serde_json::json!("detached");
        assert!(writer.publish(&detached, quiet));

        // The pulse still advances an unchanged file.
        let pulse = quiet + STATUS_FILE_PULSE_INTERVAL;
        assert!(!writer.publish(&detached, pulse - Duration::from_millis(1)));
        let mut pulsed = detached.clone();
        pulsed["local_projection"]["engine_pulse_at"] = serde_json::json!("t3");
        assert!(writer.publish(&pulsed, pulse));
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["local_projection"]["engine_pulse_at"], "t3");
    }

    #[test]
    fn allocated_database_size_uses_sqlite_pages() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(tmp.path())).unwrap();
        let page_count: u64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .unwrap();
        let page_size: u64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();

        assert_eq!(
            allocated_database_bytes(&conn).unwrap(),
            page_count * page_size
        );
    }

    #[test]
    fn test_heartbeat_payload_includes_managed_session_leases() {
        let payload = HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 12345,
            resource_usage: None,
            last_ship_at: None,
            last_ship_attempt_at: None,
            last_ship_result: None,
            last_ship_latency_ms: None,
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h: 0,
            ship_attempts_1h: 0,
            ship_successes_1h: 0,
            ship_rate_limited_1h: 0,
            ship_server_errors_1h: 0,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 0,
            ship_latency_p50_ms_1h: None,
            ship_latency_p95_ms_1h: None,
            ship_attempts_10m: 0,
            ship_successes_10m: 0,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 0,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: None,
            disk_free_bytes: 0,
            is_offline: false,
            managed_sessions: vec![ManagedSessionLease {
                session_id: "7474a2a1-ab9f-4a10-9726-898e895fedf0".to_string(),
                provider: "codex".to_string(),
                machine_id: "cinder".to_string(),
                sequence: 42,
                state: "attached".to_string(),
                phase: Some("idle".to_string()),
                tool_name: None,
                bridge_status: Some("ready".to_string()),
                thread_subscription_status: Some("subscribed".to_string()),
                observed_at: "2026-04-26T00:00:00Z".to_string(),
                lease_ttl_ms: 900_000,
            }],
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["managed_sessions"][0]["provider"], "codex");
        assert_eq!(parsed["managed_sessions"][0]["state"], "attached");
        assert!(parsed["managed_sessions"][0].get("phase").is_none());
        assert!(parsed["managed_sessions"][0].get("tool_name").is_none());
        assert_eq!(parsed["managed_sessions"][0]["lease_ttl_ms"], 900_000);
    }

    fn test_observation(session_id: &str, ws_url: &str) -> CodexBridgeObservation {
        CodexBridgeObservation {
            session_id: session_id.to_string(),
            run_id: Some(format!("run-{session_id}")),
            connection_id: Some(format!("connection-{session_id}")),
            lease_generation: Some(format!("lease-{session_id}")),
            state_file: PathBuf::from(format!("/tmp/{session_id}.json")),
            schema_version: crate::codex_bridge::BRIDGE_STATE_SCHEMA_VERSION,
            cwd: Some("/tmp/cwd".to_string()),
            launch_mode: Some("tui".to_string()),
            ws_url: Some(ws_url.to_string()),
            status: "ready".to_string(),
            thread_id: Some("thread-1".to_string()),
            thread_path: None,
            active_turn_id: None,
            last_turn_status: Some("completed".to_string()),
            last_error: None,
            thread_subscription_status: Some("subscribed".to_string()),
            stopped_at: None,
            terminal_state: None,
            terminal_reason: None,
            bridge_pid: 12344,
            bridge_process_start_time: Some("Sat Apr 26 00:00:00 2026".to_string()),
            app_server_pid: Some(12345),
            app_server_process_start_time: Some("Sat Apr 26 00:00:00 2026".to_string()),
            app_server_pgid: Some(12345),
            updated_at: "2026-04-26T00:00:00Z".to_string(),
            bridge_alive: true,
            has_tui_attachment: true,
            app_server_alive: true,
        }
    }

    #[test]
    fn leases_from_observations_skip_retained_state_with_no_live_owner() {
        let now = Utc::now();
        // A launch that died while starting: run named, nothing alive.
        let mut dead = test_observation("dead-codex", "ws://127.0.0.1:45690/session");
        dead.status = "starting".to_string();
        dead.thread_id = None;
        dead.app_server_pid = None;
        dead.bridge_alive = false;
        dead.app_server_alive = false;
        dead.has_tui_attachment = false;
        // The bridge died but its app server lives on: control is lost, and
        // that is still worth reporting.
        let mut orphaned = test_observation("orphaned-codex", "ws://127.0.0.1:45691/session");
        orphaned.bridge_alive = false;
        orphaned.has_tui_attachment = false;
        orphaned.app_server_alive = true;

        let leases = leases_from_observations("cinder", &[dead, orphaned], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].session_id, "orphaned-codex");
        assert_eq!(leases[0].state, "detached");
    }

    #[test]
    fn leases_from_observations_do_not_overlay_activity_on_control() {
        use crate::state::session_phase::{SessionPhaseSignal, SessionPhaseStore};

        let db = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(db.path())).unwrap();
        let session_id = "7474a2a1-ab9f-4a10-9726-898e895fedf0";
        let now = Utc::now();
        SessionPhaseStore::new(&conn)
            .record(&SessionPhaseSignal {
                session_id: session_id.to_string(),
                provider: "codex".to_string(),
                phase: "running".to_string(),
                tool_name: Some("Shell".to_string()),
                source: "codex_bridge".to_string(),
                observed_at: now,
                run_id: None,
            })
            .unwrap();

        let obs = test_observation(session_id, "ws://127.0.0.1:45678/session");
        let leases = leases_from_observations("cinder", &[obs], now);

        assert_eq!(leases.len(), 1);
        let lease = &leases[0];
        assert_eq!(lease.session_id, session_id);
        assert_eq!(lease.state, "attached");
        assert_eq!(lease.phase, None);
        assert_eq!(lease.tool_name, None);
    }

    #[test]
    fn leases_from_observations_classifies_detached_ui_ready_bridge_as_attached() {
        let now = Utc::now();

        let mut obs = test_observation(
            "59612f92-0e4c-4031-b236-c4091f13da40",
            "ws://127.0.0.1:45679/session",
        );
        obs.launch_mode = Some("detached_ui".to_string());
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;
        obs.thread_id = Some("thread-detached-ui".to_string());

        let leases = leases_from_observations("cinder", &[obs], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "attached");
        assert_eq!(leases[0].phase, None);
    }

    #[test]
    fn resolved_sessions_project_codex_ui_presence_without_changing_lease_state() {
        let now = Utc::now();

        let mut foreground = test_observation("foreground-codex", "ws://127.0.0.1:45681/session");
        foreground.launch_mode = Some("tui".to_string());
        foreground.has_tui_attachment = true;

        let mut background = test_observation("background-codex", "ws://127.0.0.1:45682/session");
        background.launch_mode = Some("detached_ui".to_string());
        background.has_tui_attachment = false;
        background.app_server_alive = true;
        background.thread_id = Some("thread-background".to_string());

        let mut recovered = test_observation("recovered-codex", "ws://127.0.0.1:45683/session");
        recovered.launch_mode = Some("tui".to_string());
        recovered.has_tui_attachment = false;
        recovered.app_server_alive = true;
        recovered.thread_id = Some("thread-recovered".to_string());

        let observations = vec![foreground, background, recovered];
        let leases = leases_from_observations("cinder", &observations, now);
        let sessions =
            resolved_sessions_from_observations(&leases, &[], &observations, &[], &[], &[], &[]);

        let foreground_session = sessions
            .iter()
            .find(|session| session.session_id.as_deref() == Some("foreground-codex"))
            .unwrap();
        assert_eq!(foreground_session.state, "attached");
        assert_eq!(
            foreground_session.bridge.launch_mode.as_deref(),
            Some("tui")
        );
        assert_eq!(foreground_session.bridge.ui_attached, Some(true));
        assert_eq!(
            foreground_session.bridge.ui_presence.as_deref(),
            Some("foreground_tui")
        );
        assert_eq!(
            foreground_session.process.process_start_time.as_deref(),
            Some("Sat Apr 26 00:00:00 2026")
        );

        let background_session = sessions
            .iter()
            .find(|session| session.session_id.as_deref() == Some("background-codex"))
            .unwrap();
        assert_eq!(background_session.state, "attached");
        assert_eq!(
            background_session.bridge.launch_mode.as_deref(),
            Some("detached_ui")
        );
        assert_eq!(background_session.bridge.ui_attached, Some(false));
        assert_eq!(
            background_session.bridge.ui_presence.as_deref(),
            Some("background")
        );

        // A `tui` launch with no live terminal is not steerable Helm state. It
        // occurs briefly during the documented TUI-crash reattach, and durably
        // whenever teardown was skipped. Both report `degraded`: honest during
        // recovery (it self-corrects the moment the TUI returns) and honest for
        // debris. Only `detached_ui` reaches `attached` without a terminal.
        let recovered_session = sessions
            .iter()
            .find(|session| session.session_id.as_deref() == Some("recovered-codex"))
            .unwrap();
        assert_eq!(recovered_session.state, "degraded");
        assert_eq!(recovered_session.bridge.ui_attached, Some(false));
        assert_eq!(
            recovered_session.bridge.ui_presence.as_deref(),
            Some("degraded")
        );
    }

    #[test]
    fn leases_from_observations_refuse_attached_for_tui_launch_without_terminal() {
        // Regression: an abandoned `tui` bridge stays alive with a live
        // app-server and a thread forever. It used to satisfy the headless
        // control-ready path and project `attached`, which became
        // live_control_available on hosted and pinned dead rows to the shelf.
        let now = Utc::now();

        let mut obs = test_observation("abandoned-tui-codex", "ws://127.0.0.1:45684/session");
        obs.launch_mode = Some("tui".to_string());
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;
        obs.thread_id = Some("thread-abandoned".to_string());

        let leases = leases_from_observations("cinder", &[obs], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "degraded");
    }

    #[test]
    fn leases_from_observations_refuse_attached_for_unknown_launch_mode() {
        // Pre-`launch_mode` state files carry no mode. They must not inherit
        // the headless exemption; without evidence of a terminal they degrade.
        let now = Utc::now();

        let mut obs = test_observation("legacy-codex", "ws://127.0.0.1:45685/session");
        obs.launch_mode = None;
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;
        obs.thread_id = Some("thread-legacy".to_string());

        let leases = leases_from_observations("cinder", &[obs], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "degraded");
    }

    #[test]
    fn resolved_processes_carry_machine_boot_identity() {
        let lease = ManagedSessionLease {
            session_id: "managed-codex".to_string(),
            provider: "codex".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("thinking".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        };
        let observation = test_observation("managed-codex", "ws://127.0.0.1:45681/session");
        let mut sessions =
            resolved_sessions_from_observations(&[lease], &[], &[observation], &[], &[], &[], &[]);

        apply_boot_identity(&mut sessions, Some("macos:1777970400:0"));

        assert_eq!(
            sessions[0].process.boot_id.as_deref(),
            Some("macos:1777970400:0")
        );
    }

    #[test]
    fn claude_ui_presence_maps_foreground_background_and_lease_states() {
        fn claude_obs(alive: bool, foreground: bool) -> ClaudeChannelObservation {
            ClaudeChannelObservation {
                session_id: "claude-presence".to_string(),
                run_id: None,
                connection_id: None,
                lease_generation: None,
                provider_session_id: Some("provider-claude".to_string()),
                state_file: PathBuf::from("/tmp/claude-presence.json"),
                cwd: None,
                claude_pid: Some(123),
                bridge_pid: Some(124),
                ready: true,
                started_at: "2026-05-07T20:03:50Z".to_string(),
                updated_at: "2026-05-07T20:03:50Z".to_string(),
                claude_alive: alive,
                bridge_alive: alive,
                claude_foreground_tui: foreground,
            }
        }

        // Foreground controlling terminal -> attached interactive TUI.
        assert_eq!(
            claude_ui_presence("attached", Some(&claude_obs(true, true))),
            Some("foreground_tui")
        );
        // Live but no foreground terminal -> background.
        assert_eq!(
            claude_ui_presence("attached", Some(&claude_obs(true, false))),
            Some("background")
        );
        // Not alive and no observation -> no presence projected.
        assert_eq!(
            claude_ui_presence("attached", Some(&claude_obs(false, false))),
            None
        );
        assert_eq!(claude_ui_presence("attached", None), None);
        // Lease-level states win over process signal.
        assert_eq!(
            claude_ui_presence("detached", Some(&claude_obs(true, true))),
            Some("detached")
        );
        assert_eq!(
            claude_ui_presence("degraded", Some(&claude_obs(true, true))),
            Some("degraded")
        );
    }

    fn test_opencode_observation(session_id: &str, launch_mode: &str) -> OpenCodeServerObservation {
        OpenCodeServerObservation {
            session_id: session_id.to_string(),
            run_id: Some(format!("run-{session_id}")),
            connection_id: Some(format!("connection-{session_id}")),
            lease_generation: Some(format!("lease-{session_id}")),
            provider_session_id: format!("provider-{session_id}"),
            state_file: PathBuf::from(format!("/tmp/{session_id}.json")),
            cwd: Some("/Users/test/git/acme".to_string()),
            server_url: Some("http://127.0.0.1:12345".to_string()),
            pid: Some(9876),
            started_at: "2026-05-05T11:59:00Z".to_string(),
            updated_at: "2026-05-05T12:00:00Z".to_string(),
            server_alive: true,
            health_ready: true,
            has_tui_attachment: false,
            launch_mode: launch_mode.to_string(),
            owner_wrapper_pid: Some(9000),
            owner_wrapper_start_time: "Mon May  5 11:58:00 2026".to_string(),
            process_start_time: "Mon May  5 11:59:00 2026".to_string(),
        }
    }

    fn opencode_lease(session_id: &str) -> ManagedSessionLease {
        ManagedSessionLease {
            session_id: session_id.to_string(),
            provider: "opencode".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("idle".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        }
    }

    #[test]
    fn opencode_health_failure_keeps_managed_degraded_lease() {
        let mut observation = test_opencode_observation("managed-opencode", "keep_server");
        observation.health_ready = false;

        let leases =
            leases_from_opencode_server_observations("cinder", &[observation], chrono::Utc::now());

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "degraded");
        assert_eq!(
            leases[0].bridge_status.as_deref(),
            Some("health_unavailable")
        );
    }

    #[test]
    fn resolved_sessions_project_opencode_ui_presence_without_changing_lease_state() {
        // attached_tui needs live attach proof for foreground_tui; otherwise
        // the live server remains attached for control but background in UI.
        let lease = opencode_lease("managed-opencode");
        let mut obs = test_opencode_observation("managed-opencode", "attached_tui");
        let sessions = resolved_sessions_from_observations(
            std::slice::from_ref(&lease),
            &[],
            &[],
            &[],
            std::slice::from_ref(&obs),
            &[],
            &[],
        );
        let session = &sessions[0];
        assert_eq!(session.state, "attached");
        assert_eq!(
            session.process.process_start_time.as_deref(),
            Some("Mon May  5 11:59:00 2026")
        );
        assert_eq!(session.bridge.ui_attached, Some(false));
        assert_eq!(session.bridge.ui_presence.as_deref(), Some("background"));

        obs.has_tui_attachment = true;
        let sessions =
            resolved_sessions_from_observations(&[lease], &[], &[], &[], &[obs], &[], &[]);
        let session = &sessions[0];
        assert_eq!(session.state, "attached");
        assert_eq!(session.bridge.ui_attached, Some(true));
        assert_eq!(
            session.bridge.ui_presence.as_deref(),
            Some("foreground_tui")
        );

        // keep_server/detached -> background;
        // every live launch mode keeps lease state "attached" so control
        // liveness (send/interrupt) is never disabled by presence alone.
        let cases = [("keep_server", "background"), ("detached", "background")];
        for (launch_mode, expected_presence) in cases {
            let lease = opencode_lease("managed-opencode");
            let obs = test_opencode_observation("managed-opencode", launch_mode);
            let sessions =
                resolved_sessions_from_observations(&[lease], &[], &[], &[], &[obs], &[], &[]);
            let session = &sessions[0];
            assert_eq!(session.state, "attached", "launch_mode={launch_mode}");
            assert_eq!(session.bridge.ui_attached, Some(false));
            assert_eq!(
                session.bridge.ui_presence.as_deref(),
                Some(expected_presence),
                "launch_mode={launch_mode}"
            );
            assert_eq!(
                session.bridge.launch_mode.as_deref(),
                Some(launch_mode),
                "launch_mode={launch_mode}"
            );
        }
    }

    #[test]
    fn resolved_sessions_opencode_legacy_state_has_no_ui_presence() {
        // Legacy (schema v1) state files carry no launch_mode: presence is
        // unknown rather than mislabeled, and lease state is untouched.
        let lease = opencode_lease("legacy-opencode");
        let obs = test_opencode_observation("legacy-opencode", "");
        let sessions =
            resolved_sessions_from_observations(&[lease], &[], &[], &[], &[obs], &[], &[]);
        let session = &sessions[0];
        assert_eq!(session.state, "attached");
        assert_eq!(session.bridge.ui_presence, None);
        assert_eq!(session.bridge.launch_mode.as_deref(), Some("server_bridge"));
    }

    #[test]
    fn leases_from_observations_classifies_degraded_and_detached() {
        let now = Utc::now();

        let mut degraded = test_observation("degraded-session", "ws://127.0.0.1:45679/session");
        degraded.has_tui_attachment = false;
        degraded.thread_id = None; // alive but no TUI/detached-UI thread -> degraded
        let mut detached = test_observation("detached-session", "ws://127.0.0.1:45680/session");
        detached.bridge_alive = false; // lock not held → detached

        let leases = leases_from_observations("cinder", &[degraded, detached], now);

        assert_eq!(leases.len(), 2);
        let degraded_lease = leases
            .iter()
            .find(|l| l.session_id == "degraded-session")
            .unwrap();
        let detached_lease = leases
            .iter()
            .find(|l| l.session_id == "detached-session")
            .unwrap();
        assert_eq!(degraded_lease.state, "degraded");
        assert_eq!(detached_lease.state, "detached");
    }

    #[test]
    fn leases_from_observations_marks_provider_thread_switch_as_detached() {
        let now = Utc::now();

        let mut obs = test_observation("provider-switch-session", "ws://127.0.0.1:45679/session");
        obs.thread_subscription_status = Some("provider_thread_switched".to_string());

        let leases = leases_from_observations("cinder", &[obs], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].state, "detached");
        assert_eq!(
            leases[0].thread_subscription_status.as_deref(),
            Some("provider_thread_switched")
        );
        assert_eq!(leases[0].phase, None);
    }

    #[test]
    fn leases_from_observations_skips_stopped_codex_bridges() {
        let now = Utc::now();

        let mut stopped = test_observation("stopped-session", "ws://127.0.0.1:45681/session");
        stopped.status = "stopped".to_string();
        stopped.bridge_alive = false;
        stopped.has_tui_attachment = false;
        stopped.app_server_alive = false;

        let live = test_observation("live-session", "ws://127.0.0.1:45682/session");

        let leases = leases_from_observations("cinder", &[stopped, live], now);

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].session_id, "live-session");
    }

    #[test]
    fn leases_from_claude_channel_observations_keep_activity_off_control() {
        use crate::managed_claude_scan::ClaudeChannelObservation;
        use crate::state::session_phase::{SessionPhaseSignal, SessionPhaseStore};

        let db = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(db.path())).unwrap();
        let session_id = "09b68f98-1e31-458e-b78a-6dfd062ead75";
        let now = Utc::now();
        SessionPhaseStore::new(&conn)
            .record(&SessionPhaseSignal {
                session_id: session_id.to_string(),
                provider: "claude".to_string(),
                phase: "needs_user".to_string(),
                tool_name: None,
                source: "claude_hook".to_string(),
                observed_at: now,
                run_id: None,
            })
            .unwrap();

        let live = ClaudeChannelObservation {
            session_id: session_id.to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            provider_session_id: Some(session_id.to_string()),
            state_file: PathBuf::from("/tmp/live.json"),
            cwd: Some("/Users/test/git/acme".to_string()),
            claude_pid: Some(123),
            bridge_pid: Some(124),
            ready: true,
            started_at: "2026-05-07T20:03:50Z".to_string(),
            updated_at: "2026-05-07T20:03:50Z".to_string(),
            claude_alive: true,
            bridge_alive: true,
            claude_foreground_tui: true,
        };
        let dead = ClaudeChannelObservation {
            session_id: "19b68f98-1e31-458e-b78a-6dfd062ead75".to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            provider_session_id: None,
            state_file: PathBuf::from("/tmp/dead.json"),
            cwd: None,
            claude_pid: Some(223),
            bridge_pid: Some(224),
            ready: true,
            started_at: "2026-05-07T20:03:50Z".to_string(),
            updated_at: "2026-05-07T20:03:50Z".to_string(),
            claude_alive: false,
            bridge_alive: false,
            claude_foreground_tui: false,
        };

        let leases = leases_from_claude_channel_observations("cinder", &[live, dead], now);

        assert_eq!(leases.len(), 1);
        let lease = leases
            .iter()
            .find(|lease| lease.session_id == session_id)
            .unwrap();
        assert_eq!(lease.session_id, session_id);
        assert_eq!(lease.provider, "claude");
        assert_eq!(lease.state, "attached");
        assert_eq!(lease.phase, None);
        assert_eq!(lease.bridge_status.as_deref(), Some("ready"));
        assert_eq!(lease.lease_ttl_ms, 900_000);
    }

    fn test_binding(
        provider: &str,
        provider_session_id: &str,
        pid: u32,
    ) -> UnmanagedSessionBinding {
        UnmanagedSessionBinding {
            machine_id: "cinder".to_string(),
            provider: provider.to_string(),
            provider_session_id: provider_session_id.to_string(),
            source_path: Some(format!("/tmp/{provider_session_id}.jsonl")),
            source_inode: None,
            source_device: None,
            pid: Some(pid),
            process_start_time: Some("2026-05-05T12:00:00Z".to_string()),
            cwd: Some("/tmp/project".to_string()),
            source_offset: None,
            source_mtime: None,
            observed_at: "2026-05-05T12:00:02Z".to_string(),
        }
    }

    fn test_pi_observation(
        status: &str,
        live: bool,
        launcher_alive: bool,
        provider_alive: bool,
    ) -> PiHelmObservation {
        PiHelmObservation {
            session_id: "managed-pi".to_string(),
            provider_session_id: Some("pi-native".to_string()),
            run_id: Some("run-managed-pi".to_string()),
            connection_id: Some("connection-managed-pi".to_string()),
            lease_generation: Some("lease-managed-pi".to_string()),
            state_file: PathBuf::from("/tmp/managed-pi.json"),
            session_file: Some(PathBuf::from("/tmp/pi-native.jsonl")),
            socket_path: Some(PathBuf::from("/tmp/pi-native.sock")),
            cwd: Some("/tmp/project".to_string()),
            launcher_pid: Some(200),
            launcher_process_start_time: Some("launcher-birth".to_string()),
            provider_pid: Some(201),
            provider_process_start_time: Some("provider-birth".to_string()),
            started_at: "2026-05-05T12:00:00Z".to_string(),
            updated_at: "2026-05-05T12:00:02Z".to_string(),
            phase: Some("thinking".to_string()),
            tool_name: None,
            status: status.to_string(),
            launcher_alive,
            provider_alive,
            live,
        }
    }

    #[test]
    fn filters_pi_binding_by_birth_verified_identity_before_channel_ready() {
        let observation = test_pi_observation("starting", false, true, true);
        let bindings = vec![
            test_binding("pi", "pi-native", 201),
            test_binding("pi", "real-unmanaged", 999),
        ];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings,
            &[],
            &[],
            &[],
            &[],
            &[observation],
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider_session_id, "real-unmanaged");
    }

    #[test]
    fn keeps_pi_binding_when_recorded_pid_birth_is_missing_or_reused() {
        for observation in [
            test_pi_observation("degraded", false, false, false),
            test_pi_observation("degraded", false, true, false),
        ] {
            let bindings = vec![test_binding("pi", "pi-native", 201)];
            let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
                bindings.clone(),
                &[],
                &[],
                &[],
                &[],
                &[observation],
            );
            assert_eq!(filtered, bindings);
        }
    }

    #[test]
    fn filters_unmanaged_codex_binding_owned_by_bridge_thread() {
        let mut obs = test_observation("managed-codex", "ws://127.0.0.1:45683/session");
        obs.thread_id = Some("thread-managed".to_string());
        obs.thread_path = Some("/tmp/thread-managed.jsonl".to_string());
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;

        let mut by_path = test_binding("codex", "other-thread", 456);
        by_path.source_path = Some("/tmp/thread-managed.jsonl".to_string());
        let bindings = vec![
            test_binding("codex", "thread-managed", 123),
            by_path,
            test_binding("codex", "thread-unmanaged", 789),
        ];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings,
            &[obs],
            &[],
            &[],
            &[],
            &[],
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider_session_id, "thread-unmanaged");
    }

    #[test]
    fn keeps_codex_binding_when_matching_bridge_is_stopped_and_dead() {
        let mut obs = test_observation("stopped-codex", "ws://127.0.0.1:45684/session");
        obs.thread_id = Some("thread-stopped".to_string());
        obs.status = "stopped".to_string();
        obs.bridge_alive = false;
        obs.has_tui_attachment = false;
        obs.app_server_alive = false;

        let bindings = vec![test_binding("codex", "thread-stopped", 123)];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings.clone(),
            &[obs],
            &[],
            &[],
            &[],
            &[],
        );

        assert_eq!(filtered, bindings);
    }

    #[cfg(unix)]
    #[test]
    fn filters_unmanaged_codex_binding_owned_by_bridge_process_group() {
        let current_pid = std::process::id();
        let current_pgid = unsafe { libc::getpgid(i32::try_from(current_pid).unwrap()) };
        assert!(current_pgid > 0);

        let mut obs = test_observation("managed-codex", "ws://127.0.0.1:45684/session");
        obs.thread_id = None;
        obs.thread_path = None;
        obs.app_server_pid = None;
        obs.app_server_pgid = Some(current_pgid);
        obs.bridge_alive = false;
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;

        let bindings = vec![
            test_binding("codex", "same-process-group", current_pid),
            test_binding("codex", "real-unmanaged", u32::MAX),
        ];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings,
            &[obs],
            &[],
            &[],
            &[],
            &[],
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider_session_id, "real-unmanaged");
    }

    #[cfg(unix)]
    #[test]
    fn keeps_unmanaged_codex_binding_when_process_group_does_not_match_bridge() {
        let current_pid = std::process::id();
        let current_pgid = unsafe { libc::getpgid(i32::try_from(current_pid).unwrap()) };
        assert!(current_pgid > 0);

        let mut obs = test_observation("managed-codex", "ws://127.0.0.1:45684/session");
        obs.thread_id = None;
        obs.thread_path = None;
        obs.app_server_pid = None;
        obs.app_server_pgid = Some(current_pgid + 1);
        obs.bridge_alive = false;
        obs.has_tui_attachment = false;
        obs.app_server_alive = true;

        let bindings = vec![test_binding("codex", "real-unmanaged", current_pid)];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings.clone(),
            &[obs],
            &[],
            &[],
            &[],
            &[],
        );

        assert_eq!(filtered, bindings);
    }

    #[test]
    fn filters_unmanaged_claude_binding_owned_by_channel() {
        use crate::managed_claude_scan::ClaudeChannelObservation;

        let obs = ClaudeChannelObservation {
            session_id: "managed-claude".to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            provider_session_id: Some("claude-provider-session".to_string()),
            state_file: PathBuf::from("/tmp/managed-claude.json"),
            cwd: None,
            claude_pid: Some(321),
            bridge_pid: Some(322),
            ready: true,
            started_at: "2026-05-07T20:03:50Z".to_string(),
            updated_at: "2026-05-07T20:03:50Z".to_string(),
            claude_alive: true,
            bridge_alive: true,
            claude_foreground_tui: true,
        };
        let bindings = vec![
            test_binding("claude", "claude-provider-session", 999),
            test_binding("claude", "other-claude-session", 321),
            test_binding("claude", "real-unmanaged", 987),
        ];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings,
            &[],
            &[obs],
            &[],
            &[],
            &[],
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider_session_id, "real-unmanaged");
    }

    #[test]
    fn filters_unmanaged_binding_owned_by_live_opencode_server_pid() {
        let observation = test_opencode_observation("managed-opencode", "keep_server");
        let bindings = vec![
            test_binding("opencode", "managed-provider-session", 9876),
            test_binding("opencode", "real-unmanaged", 7777),
        ];

        let filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            bindings,
            &[],
            &[],
            &[observation],
            &[],
            &[],
        );

        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].provider_session_id, "real-unmanaged");
    }

    #[test]
    fn resolved_sessions_join_managed_codex_evidence_and_unmanaged_bindings() {
        let mut obs = test_observation("managed-codex", "ws://127.0.0.1:45685/session");
        obs.cwd = Some("/Users/test/git/zerg".to_string());
        obs.thread_id = Some("thread-managed".to_string());
        obs.thread_path = Some("/Users/test/.codex/sessions/thread-managed.jsonl".to_string());
        obs.bridge_pid = 111;
        obs.app_server_pid = Some(222);
        obs.app_server_alive = true;

        let lease = ManagedSessionLease {
            session_id: "managed-codex".to_string(),
            provider: "codex".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("thinking".to_string()),
            tool_name: Some("Bash".to_string()),
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: Some("subscribed".to_string()),
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        };
        let unmanaged = test_binding("claude", "claude-unmanaged", 333);

        let sessions =
            resolved_sessions_from_observations(&[lease], &[unmanaged], &[obs], &[], &[], &[], &[]);

        assert_eq!(sessions.len(), 2);
        let managed = sessions
            .iter()
            .find(|session| session.control_path == "managed")
            .unwrap();
        assert_eq!(managed.provider, "codex");
        assert_eq!(
            managed.provider_session_id.as_deref(),
            Some("thread-managed")
        );
        assert_eq!(managed.workspace.label.as_deref(), Some("zerg"));
        assert_eq!(
            managed.workspace.cwd.as_deref(),
            Some("/Users/test/git/zerg")
        );
        assert_eq!(managed.phase, None);
        assert_eq!(managed.tool_name, None);
        assert_eq!(managed.phase_observed_at, None);
        assert_eq!(managed.last_activity_at, None);
        assert_eq!(managed.bridge.bridge_pid, Some(111));
        assert_eq!(managed.bridge.app_server_pid, Some(222));
        assert_eq!(managed.bridge.status.as_deref(), Some("ready"));
        assert_eq!(
            managed.bridge.thread_subscription_status.as_deref(),
            Some("subscribed")
        );
        assert!(managed
            .evidence
            .join_keys
            .iter()
            .any(|key| key == "provider_session_id=thread-managed"));

        let unmanaged = sessions
            .iter()
            .find(|session| session.control_path == "unmanaged")
            .unwrap();
        assert_eq!(unmanaged.provider, "claude");
        assert_eq!(unmanaged.process.pid, Some(333));
        assert_eq!(
            unmanaged.provider_session_id.as_deref(),
            Some("claude-unmanaged")
        );
        assert_eq!(unmanaged.workspace.label.as_deref(), Some("project"));
        assert_eq!(unmanaged.workspace.cwd.as_deref(), Some("/tmp/project"));
        assert_eq!(
            unmanaged.evidence.hook_seen_at.as_deref(),
            Some("2026-05-05T12:00:02Z")
        );
        assert!(unmanaged
            .evidence
            .join_keys
            .iter()
            .any(|key| key == "source_path=/tmp/claude-unmanaged.jsonl"));
    }

    #[test]
    fn resolved_sessions_project_managed_claude_workspace_from_channel_observation() {
        use crate::managed_claude_scan::ClaudeChannelObservation;

        let obs = ClaudeChannelObservation {
            session_id: "managed-claude".to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            provider_session_id: Some("claude-provider-session".to_string()),
            state_file: PathBuf::from("/tmp/managed-claude.json"),
            cwd: Some("/Users/test/git/acme".to_string()),
            claude_pid: Some(321),
            bridge_pid: Some(322),
            ready: true,
            started_at: "2026-05-07T20:03:50Z".to_string(),
            updated_at: "2026-05-07T20:03:50Z".to_string(),
            claude_alive: true,
            bridge_alive: true,
            claude_foreground_tui: true,
        };
        let lease = ManagedSessionLease {
            session_id: "managed-claude".to_string(),
            provider: "claude".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("thinking".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        };

        let sessions =
            resolved_sessions_from_observations(&[lease], &[], &[], &[obs], &[], &[], &[]);

        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.provider, "claude");
        assert_eq!(session.control_path, "managed");
        assert_eq!(session.workspace.label.as_deref(), Some("acme"));
        assert_eq!(
            session.workspace.cwd.as_deref(),
            Some("/Users/test/git/acme")
        );
    }

    fn test_cursor_observation(session_id: &str) -> CursorHelmObservation {
        CursorHelmObservation {
            session_id: session_id.to_string(),
            provider_session_id: Some(format!("provider-{session_id}")),
            run_id: Some(format!("run-{session_id}")),
            connection_id: Some(format!("connection-{session_id}")),
            lease_generation: Some(format!("lease-{session_id}")),
            state_file: PathBuf::from(format!("/tmp/{session_id}.json")),
            socket_path: Some(PathBuf::from(format!("/tmp/{session_id}.sock"))),
            cwd: Some("/Users/test/git/zerg".to_string()),
            launcher_pid: Some(4242),
            launcher_process_start_time: Some("Tue Jul  8 22:50:19 2026".to_string()),
            cursor_pid: Some(4243),
            cursor_process_start_time: Some("Tue Jul  8 22:50:20 2026".to_string()),
            started_at: "2026-07-08T22:50:19Z".to_string(),
            updated_at: "2026-07-08T22:50:19Z".to_string(),
            launcher_alive: true,
            live: true,
        }
    }

    fn cursor_lease(session_id: &str) -> ManagedSessionLease {
        ManagedSessionLease {
            session_id: session_id.to_string(),
            provider: "cursor".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("idle".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: "2026-07-08T22:50:19Z".to_string(),
            lease_ttl_ms: 900_000,
        }
    }

    #[test]
    fn resolved_sessions_project_cursor_workspace_and_ui_presence() {
        let lease = cursor_lease("managed-cursor");
        let obs = test_cursor_observation("managed-cursor");
        let sessions = resolved_sessions_from_observations(
            std::slice::from_ref(&lease),
            &[],
            &[],
            &[],
            &[],
            std::slice::from_ref(&obs),
            &[],
        );
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.provider, "cursor");
        assert_eq!(session.control_path, "managed");
        assert_eq!(session.state, "attached");
        assert_eq!(session.workspace.label.as_deref(), Some("zerg"));
        assert_eq!(
            session.workspace.cwd.as_deref(),
            Some("/Users/test/git/zerg")
        );
        assert_eq!(session.bridge.launch_mode.as_deref(), Some("tui"));
        assert_eq!(session.bridge.ui_attached, Some(true));
        assert_eq!(
            session.bridge.ui_presence.as_deref(),
            Some("foreground_tui")
        );
        assert_eq!(session.bridge.bridge_pid, Some(4242));
        assert_eq!(session.process.pid, Some(4243));
        assert_eq!(
            session.process.process_start_time.as_deref(),
            Some("Tue Jul  8 22:50:20 2026")
        );
        assert!(session.evidence.process_observed);
        assert!(session
            .evidence
            .join_keys
            .iter()
            .any(|key| key.starts_with("launcher_pid=") && key.ends_with("4242")));
        assert!(session
            .evidence
            .join_keys
            .iter()
            .any(|key| key.starts_with("cursor_pid=") && key.ends_with("4243")));
    }

    #[test]
    fn cursor_ui_presence_maps_live_and_lease_states() {
        let live = test_cursor_observation("cursor-live");
        assert_eq!(
            cursor_ui_presence("attached", Some(&live)),
            Some("foreground_tui")
        );
        assert_eq!(
            cursor_ui_presence("detached", Some(&live)),
            Some("detached")
        );
        assert_eq!(
            cursor_ui_presence("degraded", Some(&live)),
            Some("degraded")
        );
        assert_eq!(cursor_ui_presence("attached", None), None);

        let mut dead = live.clone();
        dead.live = false;
        assert_eq!(cursor_ui_presence("attached", Some(&dead)), None);
    }

    #[test]
    fn resolved_sessions_keep_sparse_managed_cursor_without_observation() {
        let lease = cursor_lease("managed-cursor");
        let sessions = resolved_sessions_from_observations(&[lease], &[], &[], &[], &[], &[], &[]);
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.provider, "cursor");
        assert_eq!(session.control_path, "managed");
        assert_eq!(session.workspace, ResolvedWorkspace::default());
        assert_eq!(session.bridge.ui_presence, None);
        assert_eq!(session.bridge.launch_mode, None);
        assert_eq!(session.evidence.process_observed, false);
    }

    #[test]
    fn resolved_sessions_keep_sparse_managed_codex_without_observation() {
        let lease = ManagedSessionLease {
            session_id: "managed-codex".to_string(),
            provider: "codex".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "attached".to_string(),
            phase: Some("idle".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: Some("waiting_for_turn".to_string()),
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        };

        let sessions = resolved_sessions_from_observations(&[lease], &[], &[], &[], &[], &[], &[]);

        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.session_id.as_deref(), Some("managed-codex"));
        assert_eq!(session.provider, "codex");
        assert_eq!(session.control_path, "managed");
        assert_eq!(session.state, "attached");
        assert_eq!(session.phase, None);
        assert_eq!(session.provider_session_id, None);
        assert_eq!(session.bridge.status, None);
        assert_eq!(session.evidence.process_observed, false);
        assert_eq!(session.evidence.transcript_observed, false);
        assert_eq!(
            session.evidence.join_keys,
            vec!["session_id=managed-codex".to_string()]
        );
    }

    #[test]
    fn resolved_sessions_include_managed_opencode_server_bridge_evidence() {
        let lease = ManagedSessionLease {
            session_id: "managed-opencode".to_string(),
            provider: "opencode".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "degraded".to_string(),
            phase: Some("needs_user".to_string()),
            tool_name: None,
            bridge_status: Some("ready".to_string()),
            thread_subscription_status: None,
            observed_at: "2026-05-05T12:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        };
        let obs = OpenCodeServerObservation {
            session_id: "managed-opencode".to_string(),
            run_id: None,
            connection_id: None,
            lease_generation: None,
            provider_session_id: "opencode-native-session".to_string(),
            state_file: PathBuf::from("/tmp/managed-opencode.json"),
            cwd: Some("/Users/test/git/acme".to_string()),
            server_url: Some("http://127.0.0.1:12345".to_string()),
            pid: Some(9876),
            started_at: "2026-05-05T11:59:00Z".to_string(),
            updated_at: "2026-05-05T12:00:00Z".to_string(),
            server_alive: true,
            health_ready: true,
            has_tui_attachment: true,
            launch_mode: "attached_tui".to_string(),
            owner_wrapper_pid: Some(9000),
            owner_wrapper_start_time: "Mon May  5 11:58:00 2026".to_string(),
            process_start_time: "Mon May  5 11:59:00 2026".to_string(),
        };

        let sessions =
            resolved_sessions_from_observations(&[lease], &[], &[], &[], &[obs], &[], &[]);

        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.session_id.as_deref(), Some("managed-opencode"));
        assert_eq!(session.provider, "opencode");
        assert_eq!(session.control_path, "managed");
        assert_eq!(session.state, "degraded");
        assert_eq!(session.phase, None);
        assert_eq!(
            session.provider_session_id.as_deref(),
            Some("opencode-native-session")
        );
        assert_eq!(
            session.workspace.cwd.as_deref(),
            Some("/Users/test/git/acme")
        );
        assert_eq!(session.process.pid, Some(9876));
        assert_eq!(
            session.process.process_start_time.as_deref(),
            Some("Mon May  5 11:59:00 2026")
        );
        assert_eq!(session.evidence.process_observed, true);
        assert_eq!(session.evidence.transcript_observed, true);
        assert_eq!(
            session.evidence.join_keys,
            vec![
                "session_id=managed-opencode".to_string(),
                "provider_session_id=opencode-native-session".to_string(),
                "opencode_pid=9876".to_string(),
            ]
        );
    }

    #[test]
    fn test_heartbeat_payload_no_last_ship() {
        let payload = HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 1,
            resource_usage: None,
            last_ship_at: None,
            last_ship_attempt_at: None,
            last_ship_result: None,
            last_ship_latency_ms: None,
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h: 0,
            ship_attempts_1h: 0,
            ship_successes_1h: 0,
            ship_rate_limited_1h: 0,
            ship_server_errors_1h: 0,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 0,
            ship_latency_p50_ms_1h: None,
            ship_latency_p95_ms_1h: None,
            ship_attempts_10m: 0,
            ship_successes_10m: 0,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 0,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: None,
            disk_free_bytes: 0,
            is_offline: true,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        // last_ship_at should be omitted when None
        assert!(parsed.get("last_ship_at").is_none() || parsed["last_ship_at"].is_null());
    }

    #[test]
    fn reused_observation_evidence_equals_a_fresh_build() {
        let now = DateTime::parse_from_rfc3339("2026-05-08T12:00:02Z")
            .unwrap()
            .with_timezone(&Utc);
        let codex = [test_observation(
            "codex-session",
            "ws://127.0.0.1:45681/reuse",
        )];
        let opencode = [test_opencode_observation(
            "opencode-session",
            "attached_tui",
        )];
        let cursor = [test_cursor_observation("cursor-session")];
        let phase = |phase: &str, run_id: Option<&str>| PhaseLedgerRow {
            session_id: "codex-session".to_string(),
            provider: "codex".to_string(),
            phase: phase.to_string(),
            tool_name: None,
            source: "codex_bridge".to_string(),
            observed_at: "2026-05-08T12:00:00Z".to_string(),
            valid_until: "2026-05-08T12:10:00Z".to_string(),
            run_id: run_id.map(str::to_string),
        };
        let key = u64::from_le_bytes(*b"reusetst");
        let build = |rows: &[PhaseLedgerRow], reuse: bool| {
            if reuse {
                machine_evidence_reusing_observations(
                    key,
                    "cinder",
                    &codex,
                    &[],
                    &[],
                    &opencode,
                    &cursor,
                    &[],
                    &[],
                    &[],
                    rows,
                    true,
                    true,
                    now,
                    &[],
                    3,
                )
            } else {
                machine_evidence_from_observations_with_omp(
                    "cinder",
                    &codex,
                    &[],
                    &[],
                    &opencode,
                    &cursor,
                    &[],
                    &[],
                    &[],
                    rows,
                    true,
                    true,
                    now,
                    Some(&[]),
                    3,
                )
            }
        };
        // Prime the reuse slot, then rebuild with only the phase rows changed
        // (a row without a run id falls back to the observation's run).
        build(&[phase("running", Some("run-codex-session"))], true);
        for rows in [
            vec![phase("thinking", Some("run-codex-session"))],
            vec![phase("idle", None)],
            vec![],
        ] {
            assert_eq!(build(&rows, true), build(&rows, false));
        }
    }

    #[test]
    fn machine_evidence_keeps_provider_fact_families_independent() {
        let now = DateTime::parse_from_rfc3339("2026-05-08T12:00:02Z")
            .unwrap()
            .with_timezone(&Utc);
        let codex = test_observation("codex-session", "ws://127.0.0.1:45681/session");
        let claude = ClaudeChannelObservation {
            session_id: "claude-session".to_string(),
            run_id: Some("run-claude-session".to_string()),
            connection_id: Some("connection-claude-session".to_string()),
            lease_generation: Some("lease-claude-session".to_string()),
            provider_session_id: Some("claude-provider-session".to_string()),
            state_file: PathBuf::from("/tmp/claude-session.json"),
            cwd: Some("/tmp/claude".to_string()),
            claude_pid: Some(201),
            bridge_pid: Some(202),
            ready: true,
            started_at: "2026-05-08T11:59:00Z".to_string(),
            updated_at: "2026-05-08T12:00:00Z".to_string(),
            claude_alive: true,
            bridge_alive: true,
            claude_foreground_tui: true,
        };
        let opencode = test_opencode_observation("opencode-session", "attached_tui");
        let mut cursor = test_cursor_observation("cursor-session");
        cursor.live = false;
        cursor.launcher_alive = true;
        let antigravity = UnmanagedSessionBinding {
            machine_id: "cinder".to_string(),
            provider: "antigravity".to_string(),
            provider_session_id: "antigravity-provider-session".to_string(),
            source_path: Some("/tmp/antigravity.jsonl".to_string()),
            source_inode: Some(7),
            source_device: Some(8),
            // Deliberately overlaps a managed Codex pid. Legacy filtering must
            // remove it from compatibility bindings without erasing the raw
            // Antigravity fact from typed evidence.
            pid: Some(12345),
            process_start_time: Some("Thu May  8 11:58:00 2026".to_string()),
            cwd: Some("/tmp/antigravity".to_string()),
            source_offset: Some(99),
            source_mtime: Some("2026-05-08T12:00:00Z".to_string()),
            observed_at: "2026-05-08T12:00:00Z".to_string(),
        };
        let antigravity_hook = AntigravityHookObservation {
            state_file: PathBuf::from("/tmp/antigravity-session.json"),
            schema_version: 2,
            session_id: "antigravity-session".to_string(),
            connection_id: None,
            lease_generation: None,
            run_id: None,
            provider_pid: None,
            provider_process_group_id: None,
            provider_process_start_time: None,
            provider_alive: false,
            provider_session_id: Some("antigravity-provider-session".to_string()),
            cwd: Some("/tmp/antigravity".to_string()),
            transcript_path: Some("/tmp/antigravity.jsonl".to_string()),
            state: Some("thinking".to_string()),
            updated_at: "2026-05-08T12:00:02Z".to_string(),
            last_hook_event: Some("PreInvocation".to_string()),
            last_hook_observed_at: Some("2026-05-08T12:00:00Z".to_string()),
            last_claimed_message_id: Some("message-1".to_string()),
            last_claimed_at: Some("2026-05-08T12:00:01Z".to_string()),
            last_claim_event: Some("PreInvocation".to_string()),
            last_response_event: Some("PreInvocation".to_string()),
            last_response_at: Some("2026-05-08T12:00:02Z".to_string()),
            last_response_status: Some("ok".to_string()),
            last_response_claimed_message_ids: vec!["message-1".to_string()],
            last_continuation_requested: false,
        };
        let phase = PhaseLedgerRow {
            session_id: "codex-session".to_string(),
            provider: "codex".to_string(),
            phase: "running".to_string(),
            tool_name: Some("Shell".to_string()),
            source: "codex_bridge".to_string(),
            observed_at: "2026-05-08T12:00:00Z".to_string(),
            valid_until: "2026-05-08T12:10:00Z".to_string(),
            run_id: Some("run-codex-session".to_string()),
        };

        let codex_observations = [codex];
        let antigravity_observations = [antigravity_hook];
        let claude_observations = [claude];
        let opencode_observations = [opencode];
        let cursor_observations = [cursor];
        let unmanaged_bindings = [antigravity];
        let legacy_filtered = filter_unmanaged_bindings_owned_by_managed_observations(
            unmanaged_bindings.to_vec(),
            &codex_observations,
            &claude_observations,
            &opencode_observations,
            &cursor_observations,
            &[],
        );
        assert!(legacy_filtered.is_empty());
        let evidence = machine_evidence_from_observations(
            "cinder",
            &codex_observations,
            &antigravity_observations,
            &claude_observations,
            &opencode_observations,
            &cursor_observations,
            &[],
            &unmanaged_bindings,
            std::slice::from_ref(&phase),
            true,
            true,
            now,
            Some(&[]),
            0,
        );

        assert_eq!(evidence.schema_version, 3);
        assert!(evidence.run.is_empty());
        assert!(evidence.identities.iter().any(|identity| {
            identity.fact_family == "activity" && identity.subject_key == "run:run-codex-session"
        }));
        for provider in ["codex", "claude", "opencode", "cursor"] {
            assert!(evidence.identities.iter().any(|identity| {
                identity.fact_family == "control"
                    && identity
                        .subject_key
                        .starts_with(&format!("connection:connection-{provider}-session:"))
            }));
        }
        // The Antigravity observation above carries no launcher-seeded
        // identity, so it is a Shadow session and must produce no control fact.
        assert!(!evidence
            .control
            .iter()
            .any(|fact| fact.provider == "antigravity"));
        assert!(evidence
            .identities
            .iter()
            .filter(|identity| identity.fact_family == "process")
            .all(|identity| {
                identity.subject_key.starts_with("process:")
                    && ["codex", "claude", "opencode", "cursor", "antigravity"]
                        .iter()
                        .any(|provider| identity.subject_key.contains(&format!(":{provider}:")))
            }));
        assert!(evidence.identities.iter().any(|identity| {
            identity.fact_family == "transcript"
                && identity.source_seq == Some(99)
                && identity.sequenced
        }));
        assert!(evidence.identities.iter().all(|identity| {
            identity.dedupe_key.len() == 64 && identity.evidence_hash.len() == 64
        }));
        let process_providers = evidence
            .process
            .iter()
            .map(|fact| fact.provider.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(
            process_providers,
            HashSet::from(["codex", "claude", "opencode", "cursor", "antigravity"])
        );
        assert!(evidence
            .control
            .iter()
            .all(|fact| fact.provider != "antigravity"));
        let control_grants = |provider: &str| {
            evidence
                .control
                .iter()
                .find(|fact| fact.provider == provider)
                .map(|fact| fact.granted_operations.clone())
                .unwrap()
        };
        assert!(evidence
            .control
            .iter()
            .all(|fact| fact.observed_at == "2026-05-08T12:00:02+00:00"));
        assert_eq!(
            control_grants("codex"),
            vec!["interrupt".to_string(), "send_input".to_string()]
        );
        assert_eq!(
            control_grants("claude"),
            vec![
                "interrupt".to_string(),
                "send_input".to_string(),
                "terminate".to_string()
            ]
        );
        assert_eq!(
            control_grants("opencode"),
            vec![
                "interrupt".to_string(),
                "send_input".to_string(),
                "terminate".to_string()
            ]
        );
        assert!(control_grants("cursor").is_empty());
        assert!(evidence.process.iter().any(|fact| {
            fact.provider == "antigravity"
                && fact.source == "antigravity_hook_state"
                && !fact.alive
                && fact.pid.is_none()
        }));
        assert!(evidence.transcript.iter().any(|fact| {
            fact.provider == "antigravity"
                && fact.source == "antigravity_hook_state"
                && fact.source_path.as_deref() == Some("/tmp/antigravity.jsonl")
        }));
        assert!(evidence
            .transcript
            .iter()
            .all(|fact| fact.provider != "cursor"));
        assert!(evidence
            .process
            .iter()
            .any(|fact| { fact.provider == "cursor" && fact.role == "launcher" && fact.alive }));
        assert!(evidence
            .control
            .iter()
            .any(|fact| fact.provider == "cursor" && fact.state == "detached"));
        assert_eq!(evidence.readiness.len(), 1);
        assert!(evidence.readiness[0].recent_hook_observed);
        assert!(evidence.readiness[0].claim_observed);
        assert!(evidence.readiness[0].response_observed);
        assert!(!evidence.readiness[0].continuation_observed);
        assert_eq!(
            evidence.activity,
            vec![ActivityEvidence {
                authority_class: "provider_runtime".to_string(),
                provider: "codex".to_string(),
                session_id: "codex-session".to_string(),
                run_id: Some("run-codex-session".to_string()),
                kind: "running".to_string(),
                raw_kind: "running".to_string(),
                tool_name: Some("Shell".to_string()),
                detail: None,
                source: "codex_bridge".to_string(),
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:10:00Z".to_string(),
                raw_locator: None,
                reason_codes: Vec::new(),
            }]
        );
        assert!(evidence
            .process_snapshot_scopes
            .iter()
            .all(|scope| scope.complete));
        let unknown_activity = activity_evidence_from_phase_row(
            &PhaseLedgerRow {
                session_id: "future-session".to_string(),
                provider: "future-provider".to_string(),
                phase: "provider_custom_phase".to_string(),
                tool_name: None,
                source: "future_hook".to_string(),
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:01:00Z".to_string(),
                run_id: None,
            },
            None,
        );
        assert_eq!(unknown_activity.kind, "unknown");
        assert_eq!(unknown_activity.raw_kind, "provider_custom_phase");
        assert_eq!(
            unknown_activity.reason_codes,
            vec!["unknown_provider_activity"]
        );

        let unauthoritative_terminal = activity_evidence_from_phase_row(
            &PhaseLedgerRow {
                session_id: "terminal-session".to_string(),
                provider: "codex".to_string(),
                phase: "finished".to_string(),
                tool_name: None,
                source: "codex_bridge".to_string(),
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:10:00Z".to_string(),
                run_id: None,
            },
            None,
        );
        assert_eq!(unauthoritative_terminal.kind, "unknown");
        assert_eq!(unauthoritative_terminal.raw_kind, "finished");
        assert_eq!(
            unauthoritative_terminal.reason_codes,
            vec!["run_terminal_authority_missing"]
        );

        let without_activity = machine_evidence_from_observations(
            "cinder",
            &codex_observations,
            &antigravity_observations,
            &claude_observations,
            &opencode_observations,
            &cursor_observations,
            &[],
            &unmanaged_bindings,
            &[],
            false,
            false,
            now,
            Some(&[]),
            0,
        );
        assert!(without_activity.activity.is_empty());
        assert!(without_activity
            .process
            .iter()
            .filter(|fact| fact.source == "unmanaged_process_scan")
            .all(|fact| !fact.alive));
        assert!(evidence
            .process
            .iter()
            .filter(|fact| fact.source == "unmanaged_process_scan")
            .all(|fact| fact.alive));
        assert_eq!(without_activity.control, evidence.control);
        assert_eq!(without_activity.transcript, evidence.transcript);
        assert_eq!(without_activity.readiness, evidence.readiness);
        assert!(without_activity
            .process_snapshot_scopes
            .iter()
            .all(|scope| !scope.complete));

        let serialized = serde_json::to_string(&evidence).unwrap();
        for forbidden in [
            "\"state_file\":",
            "\"ws_url\":",
            "\"server_url\":",
            "\"password\":",
            "\"token\":",
            "\"command\":",
            "\"argv\":",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }

        let reevaluated = antigravity_readiness_evidence(
            &antigravity_observations[0],
            now + chrono::Duration::minutes(5),
        );
        assert!(!reevaluated.recent_hook_observed);
        assert!(!reevaluated.claim_observed);
        assert!(!reevaluated.response_observed);
        assert_eq!(reevaluated.observed_at, evidence.readiness[0].observed_at);
        assert_eq!(reevaluated.valid_until, evidence.readiness[0].valid_until);

        let mut stale_at_observation = antigravity_observations[0].clone();
        stale_at_observation.updated_at = "2026-05-08T12:03:00Z".to_string();
        let stale = antigravity_readiness_evidence(
            &stale_at_observation,
            parse_utc(Some("2026-05-08T12:03:00Z")).unwrap(),
        );
        assert!(!stale.recent_hook_observed);
        assert!(!stale.claim_observed);
        assert!(!stale.response_observed);
        assert_eq!(
            stale,
            antigravity_readiness_evidence(
                &stale_at_observation,
                now + chrono::Duration::minutes(5)
            )
        );
    }

    const EXITED_SESSION_ID: &str = "44444444-4444-4444-8444-444444444444";
    const EXITED_RUN_ID: &str = "55555555-5555-4555-8555-555555555555";

    /// A fake Claude and a fake bridge: `sleep` under the names the channel
    /// scan matches, so the scan reads real process identities.
    #[cfg(unix)]
    fn spawn_fake_claude_pair(dir: &Path) -> (std::process::Child, std::process::Child) {
        let claude_bin = dir.join("claude");
        let bridge_bin = dir.join("longhouse-claude-channel-serve");
        std::os::unix::fs::symlink("/bin/sleep", &claude_bin).unwrap();
        std::os::unix::fs::symlink("/bin/sleep", &bridge_bin).unwrap();
        let claude = std::process::Command::new(&claude_bin)
            .arg("600")
            .spawn()
            .unwrap();
        let bridge = std::process::Command::new(&bridge_bin)
            .arg("600")
            .spawn()
            .unwrap();
        (claude, bridge)
    }

    #[cfg(unix)]
    fn write_fake_claude_state(
        state_dir: &Path,
        claude_pid: u32,
        bridge_pid: u32,
        exited_at: Option<&str>,
    ) {
        std::fs::create_dir_all(state_dir).unwrap();
        let mut payload = serde_json::json!({
            "session_id": EXITED_SESSION_ID,
            "run_id": EXITED_RUN_ID,
            "provider_session_id": "claude-provider-exit",
            "cwd": "/Users/test/git/acme",
            "claude_pid": claude_pid,
            "bridge_pid": bridge_pid,
            "ready": true,
            "started_at": Utc::now().to_rfc3339(),
            "updated_at": Utc::now().to_rfc3339(),
        });
        if let Some(exited_at) = exited_at {
            payload["exited_at"] = serde_json::json!(exited_at);
        }
        std::fs::write(
            state_dir.join(format!("{EXITED_SESSION_ID}.json")),
            payload.to_string(),
        )
        .unwrap();
    }

    /// Run ids that end as `process_gone` in the machine evidence built from
    /// the channel state directory.
    #[cfg(unix)]
    fn process_gone_run_ids(state_dir: &Path) -> Vec<String> {
        let observations = crate::managed_claude_scan::collect_observations_from(state_dir);
        machine_evidence_from_observations(
            "machine-exit-test",
            &[],
            &[],
            &observations,
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            Utc::now(),
            None,
            0,
        )
        .run
        .into_iter()
        .filter(|run| run.end_reason == "process_gone")
        .map(|run| run.run_id)
        .collect()
    }

    #[cfg(unix)]
    #[test]
    fn killed_claude_with_tombstone_ends_its_run_as_process_gone() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("sessions");
        let (mut claude, mut bridge) = spawn_fake_claude_pair(dir.path());
        let (claude_pid, bridge_pid) = (claude.id(), bridge.id());
        claude.kill().unwrap();
        bridge.kill().unwrap();
        claude.wait().unwrap();
        bridge.wait().unwrap();

        // The bridge's exit leaves this tombstone instead of deleting the file.
        write_fake_claude_state(
            &state_dir,
            claude_pid,
            bridge_pid,
            Some(&Utc::now().to_rfc3339()),
        );

        assert_eq!(
            process_gone_run_ids(&state_dir),
            vec![EXITED_RUN_ID.to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn killed_claude_with_deleted_state_leaves_no_run_evidence() {
        // Old behaviour: the bridge deleted its file on exit, so the engine
        // never learns the pids and the run is never ended by process_gone.
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("sessions");
        let (mut claude, mut bridge) = spawn_fake_claude_pair(dir.path());
        let (claude_pid, bridge_pid) = (claude.id(), bridge.id());
        write_fake_claude_state(&state_dir, claude_pid, bridge_pid, None);
        claude.kill().unwrap();
        bridge.kill().unwrap();
        claude.wait().unwrap();
        bridge.wait().unwrap();
        std::fs::remove_file(state_dir.join(format!("{EXITED_SESSION_ID}.json"))).unwrap();

        assert!(process_gone_run_ids(&state_dir).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn live_claude_with_tombstone_is_not_ended() {
        // A tombstone is not evidence on its own: identity governs, and these
        // processes are alive.
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("sessions");
        let (mut claude, mut bridge) = spawn_fake_claude_pair(dir.path());
        write_fake_claude_state(
            &state_dir,
            claude.id(),
            bridge.id(),
            Some(&Utc::now().to_rfc3339()),
        );

        let ended = process_gone_run_ids(&state_dir);
        claude.kill().unwrap();
        bridge.kill().unwrap();
        claude.wait().unwrap();
        bridge.wait().unwrap();

        assert!(ended.is_empty());
    }

    #[test]
    fn exact_process_exit_requires_complete_run_and_process_identity() {
        let terminal = exact_process_exit_evidence(
            ManagedProvider::Claude,
            "session-1",
            Some("run-1"),
            Some(43123),
            Some("2026-07-29T20:45:00Z"),
            Some("boot-cinder"),
            true,
            false,
            "2026-07-29T20:50:00Z",
        )
        .unwrap();
        assert_eq!(terminal.run_id, "run-1");
        assert_eq!(terminal.end_reason, "process_gone");

        assert!(exact_process_exit_evidence(
            ManagedProvider::Claude,
            "session-1",
            Some("run-1"),
            Some(43123),
            Some("2026-07-29T20:45:00Z"),
            Some("boot-cinder"),
            true,
            true,
            "2026-07-29T20:50:00Z",
        )
        .is_none());
        assert!(exact_process_exit_evidence(
            ManagedProvider::Claude,
            "session-1",
            None,
            Some(43123),
            Some("2026-07-29T20:45:00Z"),
            Some("boot-cinder"),
            true,
            false,
            "2026-07-29T20:50:00Z",
        )
        .is_none());
        assert!(exact_process_exit_evidence(
            ManagedProvider::Claude,
            "session-1",
            Some("run-1"),
            Some(43123),
            None,
            Some("boot-cinder"),
            true,
            false,
            "2026-07-29T20:50:00Z",
        )
        .is_none());
        assert!(exact_process_exit_evidence(
            ManagedProvider::Claude,
            "session-1",
            Some("run-1"),
            Some(43123),
            Some("2026-07-29T20:45:00Z"),
            Some("boot-cinder"),
            false,
            false,
            "2026-07-29T20:50:00Z",
        )
        .is_none());
    }

    fn antigravity_observation(live_at: Option<&str>, owned: bool) -> AntigravityHookObservation {
        AntigravityHookObservation {
            state_file: PathBuf::from("/tmp/agy-session.json"),
            schema_version: 3,
            session_id: "agy-session".to_string(),
            connection_id: owned.then(|| "conn-agy".to_string()),
            lease_generation: owned.then(|| "gen-agy".to_string()),
            run_id: owned.then(|| "run-agy".to_string()),
            provider_pid: None,
            provider_process_group_id: None,
            provider_process_start_time: None,
            provider_alive: false,
            provider_session_id: Some("agy-conversation".to_string()),
            cwd: Some("/tmp/agy".to_string()),
            transcript_path: Some("/tmp/agy.jsonl".to_string()),
            state: Some("thinking".to_string()),
            updated_at: "2026-05-08T12:00:10Z".to_string(),
            last_hook_event: Some("PreInvocation".to_string()),
            last_hook_observed_at: live_at.map(str::to_string),
            last_claimed_message_id: None,
            last_claimed_at: None,
            last_claim_event: None,
            last_response_event: None,
            last_response_at: None,
            last_response_status: None,
            last_response_claimed_message_ids: Vec::new(),
            last_continuation_requested: false,
        }
    }

    fn antigravity_control(observations: &[AntigravityHookObservation]) -> Vec<ControlEvidence> {
        let now = parse_utc(Some("2026-05-08T12:00:10Z")).unwrap();
        machine_evidence_from_observations(
            "cinder",
            &[],
            observations,
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        )
        .control
        .into_iter()
        .filter(|fact| fact.provider == "antigravity")
        .collect()
    }

    #[test]
    fn a_launcher_owned_antigravity_session_grants_control_while_its_hook_is_live() {
        let control =
            antigravity_control(&[antigravity_observation(Some("2026-05-08T12:00:08Z"), true)]);
        assert_eq!(control.len(), 1);
        assert_eq!(control[0].connection_id.as_deref(), Some("conn-agy"));
        assert_eq!(control[0].lease_generation.as_deref(), Some("gen-agy"));
        assert_eq!(control[0].state, "attached");
        // Hook-inbox send, the hook's terminate-at-boundary interrupt, and the
        // launcher-recorded process-group terminate; steer rides on send.
        assert_eq!(
            control[0].granted_operations,
            vec![
                "interrupt".to_string(),
                "send_input".to_string(),
                "terminate".to_string()
            ]
        );
    }

    #[test]
    fn a_quiet_hook_grants_nothing_even_though_the_session_is_owned() {
        // Hooks load but none has fired (unregistered, or the session has not
        // reached its first invocation), so the session is healthy and
        // uncontrollable. Granting send here is the failure the whole
        // readiness notion exists to prevent.
        let control = antigravity_control(&[antigravity_observation(None, true)]);
        assert_eq!(control.len(), 1);
        assert_eq!(control[0].state, "detached");
        assert!(control[0].granted_operations.is_empty());
    }

    #[test]
    fn unchanged_continuation_is_restated_only_at_renewal_and_a_change_goes_out_at_once() {
        // The resume-contract scan restamps every contract each pass with a
        // 20-minute `valid_until`. Both timestamps are hashed, so every contract
        // was a changed fact on every heartbeat.
        let start = parse_utc(Some("2026-11-30T13:00:00Z")).unwrap();
        let machine = "continuation-renewal-test";
        let scan = |now: DateTime<Utc>, state: &str| {
            crate::managed_resume_scan::ResumeContractObservation {
                provider: "codex".to_string(),
                session_id: "continuation-renewal".to_string(),
                provider_session_id: Some("thread-renewal".to_string()),
                cwd: Some("/repo".to_string()),
                contract_state: state.to_string(),
                unavailable_reason: None,
                source: "managed_resume_contract_scan".to_string(),
                raw_locator: "codex/continuation-renewal".to_string(),
                observed_at: now.to_rfc3339(),
                valid_until: (now + chrono::Duration::minutes(20)).to_rfc3339(),
            }
        };
        let beat = |now: DateTime<Utc>, state: &str| {
            let evidence = machine_evidence_from_observations(
                machine,
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                true,
                true,
                now,
                Some(&[scan(now, state)]),
                0,
            );
            let identity = evidence
                .candidate_identities
                .iter()
                .find(|identity| identity.fact_family == "continuation")
                .cloned()
                .expect("continuation identity");
            (evidence.continuation[0].clone(), identity)
        };
        let mut host = AcknowledgedEvidenceHashes::default();
        let ack = |host: &mut AcknowledgedEvidenceHashes, identity: &EvidenceIdentity| {
            host.record_send_result(
                &Ok(HeartbeatPostAck {
                    evidence_ack: Some("applied".to_string()),
                    evidence_refused: None,
                }),
                std::slice::from_ref(identity),
            );
        };

        let (first, first_identity) = beat(start, "valid");
        assert_eq!(first.observed_at, start.to_rfc3339());
        ack(&mut host, &first_identity);
        let window = chrono::Duration::minutes(20);
        let renewal_at = start + window / 3;

        let mut at = start + chrono::Duration::seconds(60);
        while at < renewal_at {
            let (unchanged, identity) = beat(at, "valid");
            assert_eq!(unchanged.observed_at, first.observed_at, "at {at}");
            assert_eq!(unchanged.valid_until, first.valid_until, "at {at}");
            assert!(!host.identity_changed(&identity), "at {at}");
            at += chrono::Duration::seconds(60);
        }

        // Renewed with two thirds of its window still left.
        let (renewed, renewed_identity) = beat(renewal_at, "valid");
        assert_eq!(renewed.observed_at, renewal_at.to_rfc3339());
        assert_eq!(renewed.valid_until, (renewal_at + window).to_rfc3339());
        assert!(host.identity_changed(&renewed_identity));
        assert!(parse_utc(Some(&first.valid_until)).unwrap() > renewal_at);
        ack(&mut host, &renewed_identity);

        // A change is stamped with the scan that saw it.
        let changed_at = renewal_at + chrono::Duration::seconds(30);
        let (changed, changed_identity) = beat(changed_at, "invalid");
        assert_eq!(changed.contract_state, "invalid");
        assert_eq!(changed.observed_at, changed_at.to_rfc3339());
        assert!(host.identity_changed(&changed_identity));
    }

    #[test]
    fn unchanged_antigravity_control_is_restated_only_at_renewal_and_a_change_goes_out_at_once() {
        // Every scan used to stamp each Antigravity control fact with the scan
        // time. `observed_at` is hashed, so a fact that said nothing new was a
        // changed fact every heartbeat, and the Runtime Host rewrote its head.
        let start = parse_utc(Some("2026-11-30T12:00:00Z")).unwrap();
        let machine = "agy-renewal-test";
        let mut observation = antigravity_observation(None, true);
        observation.session_id = "agy-renewal".to_string();
        observation.provider_pid = Some(4242);
        observation.provider_alive = true;
        let beat = |observation: &AntigravityHookObservation, now: DateTime<Utc>| {
            let evidence = machine_evidence_from_observations(
                machine,
                &[],
                std::slice::from_ref(observation),
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                true,
                true,
                now,
                Some(&[]),
                0,
            );
            let control = evidence
                .control
                .iter()
                .find(|fact| fact.session_id == "agy-renewal")
                .cloned()
                .expect("owned session has a control fact");
            let identity = evidence
                .candidate_identities
                .iter()
                .find(|identity| {
                    identity.fact_family == "control" && identity.source == "antigravity_hook_scan"
                })
                .cloned()
                .expect("control identity");
            (control, identity)
        };
        // What the Runtime Host has already applied; a fact whose hash matches
        // is not a change, so the heartbeat has nothing new to say about it.
        let mut host = AcknowledgedEvidenceHashes::default();
        let ack = |host: &mut AcknowledgedEvidenceHashes, identity: &EvidenceIdentity| {
            host.record_send_result(
                &Ok(HeartbeatPostAck {
                    evidence_ack: Some("applied".to_string()),
                    evidence_refused: None,
                }),
                std::slice::from_ref(identity),
            );
        };

        let (first, first_identity) = beat(&observation, start);
        assert_eq!(first.state, "attached");
        assert_eq!(first.observed_at, start.to_rfc3339());
        ack(&mut host, &first_identity);
        let lease = chrono::Duration::milliseconds(first.lease_ttl_ms as i64);
        let renewal_at = start + lease / 3;

        // Unchanged heartbeats up to the renewal point restate nothing.
        let mut at = start + chrono::Duration::seconds(60);
        while at < renewal_at {
            let (unchanged, identity) = beat(&observation, at);
            assert_eq!(unchanged.observed_at, first.observed_at, "at {at}");
            assert!(!host.identity_changed(&identity), "at {at}");
            at += chrono::Duration::seconds(60);
        }

        // Renewed a third of the way into the lease, long before it lapses.
        let (renewed, renewed_identity) = beat(&observation, renewal_at);
        assert_eq!(renewed.observed_at, renewal_at.to_rfc3339());
        assert!(host.identity_changed(&renewed_identity));
        assert!(parse_utc(Some(&first.observed_at)).unwrap() + lease > renewal_at);
        ack(&mut host, &renewed_identity);

        // A change is stamped with the scan that saw it, not held.
        let changed_at = renewal_at + chrono::Duration::seconds(30);
        observation.provider_alive = false;
        let (changed, changed_identity) = beat(&observation, changed_at);
        assert_eq!(changed.state, "detached");
        assert_eq!(changed.observed_at, changed_at.to_rfc3339());
        assert!(host.identity_changed(&changed_identity));
    }

    #[test]
    fn pty_owned_antigravity_session_stays_attached_across_long_idle_and_emits_exit_when_dead() {
        let now = parse_utc(Some("2026-05-08T15:00:00Z")).unwrap();
        // Hook last fired 3 hours ago, well past the 120 s hook TTL, while the
        // PTY-owned provider process is still alive.
        let mut live_idle = antigravity_observation(Some("2026-05-08T12:00:08Z"), true);
        live_idle.session_id = "pty-idle-3h".to_string();
        live_idle.updated_at = "2026-05-08T12:00:08Z".to_string();
        live_idle.provider_pid = Some(80908);
        live_idle.provider_process_group_id = Some(80908);
        live_idle.provider_process_start_time = Some("Mon May  8 09:00:00 2026".to_string());
        live_idle.provider_alive = true;

        let leases =
            leases_from_antigravity_observations("devbox", std::slice::from_ref(&live_idle), now);
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].session_id, "pty-idle-3h");
        assert_eq!(leases[0].state, "attached");
        assert_eq!(leases[0].observed_at, now.to_rfc3339());

        let live_evidence = machine_evidence_from_observations(
            "devbox",
            &[],
            std::slice::from_ref(&live_idle),
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert_eq!(live_evidence.control.len(), 1);
        assert_eq!(live_evidence.control[0].state, "attached");
        assert_eq!(live_evidence.control[0].terminal_attached, Some(true));
        assert!(live_evidence.control[0]
            .granted_operations
            .contains(&"send_input".to_string()));
        assert_eq!(live_evidence.process.len(), 1);
        assert_eq!(live_evidence.process[0].pid, Some(80908));
        assert!(live_evidence.process[0].alive);
        assert!(live_evidence.run.is_empty());

        // Once the provider process exits, control detaches immediately and
        // run exit evidence is emitted anchored at `updated_at`.
        let mut exited = live_idle;
        exited.provider_alive = false;
        let dead_evidence = machine_evidence_from_observations(
            "devbox",
            &[],
            &[exited],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert_eq!(dead_evidence.control[0].state, "detached");
        assert_eq!(dead_evidence.control[0].terminal_attached, Some(false));
        assert!(dead_evidence.control[0].granted_operations.is_empty());
        assert!(!dead_evidence.process[0].alive);
        assert_eq!(dead_evidence.run.len(), 1);
        assert_eq!(dead_evidence.run[0].state, "ended");
        assert_eq!(dead_evidence.run[0].end_reason, "process_gone");
        assert_eq!(dead_evidence.run[0].observed_at, "2026-05-08T12:00:08Z");
    }

    #[test]
    fn a_shadow_antigravity_session_produces_no_control_fact_at_all() {
        // No launcher, no identity, nothing to authorize against. Observe-only
        // by construction rather than by a provider-name special case.
        assert!(antigravity_control(&[antigravity_observation(
            Some("2026-05-08T12:00:08Z"),
            false
        )])
        .is_empty());
    }

    #[test]
    fn antigravity_lease_requires_both_launcher_ownership_and_fresh_presence() {
        let now = parse_utc(Some("2026-05-08T12:00:10Z")).unwrap();
        let mut live_owned = antigravity_observation(Some("2026-05-08T12:00:08Z"), true);
        live_owned.session_id = "live-owned".to_string();
        let mut live_shadow = antigravity_observation(Some("2026-05-08T12:00:08Z"), false);
        live_shadow.session_id = "live-shadow".to_string();
        let mut stale_owned = antigravity_observation(Some("2026-05-08T11:57:00Z"), true);
        stale_owned.session_id = "stale-owned".to_string();
        let mut historical_shadow = antigravity_observation(Some("2026-04-08T12:00:08Z"), false);
        historical_shadow.session_id = "historical-shadow".to_string();

        let leases = leases_from_antigravity_observations(
            "cinder",
            &[live_owned, live_shadow, stale_owned, historical_shadow],
            now,
        );

        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].session_id, "live-owned");
        assert_eq!(leases[0].state, "attached");
    }

    #[test]
    fn antigravity_freshness_expires_against_scan_time_not_frozen_file_time() {
        let observation = antigravity_observation(Some("2026-05-08T12:00:08Z"), true);

        assert!(antigravity_hook_is_live(
            &observation,
            parse_utc(Some("2026-05-08T12:00:10Z")).unwrap()
        ));
        assert!(!antigravity_hook_is_live(
            &observation,
            parse_utc(Some("2026-05-08T12:03:00Z")).unwrap()
        ));
    }

    #[test]
    fn rotating_identity_budget_sweeps_every_family_even_when_they_share_it() {
        // The budget is shared, so each family's per-heartbeat window is a
        // fraction of it. Advancing a family by the whole budget would step it
        // further than its window is wide and leave gaps that a common factor
        // can freeze permanently — which is the original starvation bug in a
        // subtler form. Every family must still be swept.
        let contracts = (0..600)
            .map(|index| ContinuationEvidence {
                authority_class: "retained_launch_contract".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index:04}"),
                provider_session_id: Some(format!("thread-{index:04}")),
                cwd: Some("/repo".to_string()),
                contract_state: "valid".to_string(),
                unavailable_reason: None,
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:20:00Z".to_string(),
                source: "managed_resume_contract_scan".to_string(),
                raw_locator: format!("codex/session-{index:04}"),
            })
            .collect::<Vec<_>>();
        // 512 is the adversarial length: it shares a large factor with the
        // 256-row budget, so a budget-sized step would revisit two windows
        // forever.
        let readiness = (0..512)
            .map(|index| ReadinessEvidence {
                authority_class: "operation_proof".to_string(),
                provider: "antigravity".to_string(),
                session_id: format!("readiness-{index:04}"),
                operation: "send".to_string(),
                claim_message_id: Some(format!("claim-{index:04}")),
                hook_installed: true,
                recent_hook_observed: true,
                claim_observed: true,
                response_observed: false,
                continuation_observed: false,
                hook_event: None,
                hook_observed_at: None,
                claimed_at: None,
                response_event: None,
                response_at: None,
                response_status: None,
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:20:00Z".to_string(),
                source: "antigravity_hook_scan".to_string(),
                raw_locator: None,
                reason_codes: Vec::new(),
            })
            .collect::<Vec<_>>();

        let mut seen_contracts = std::collections::HashSet::new();
        let mut seen_readiness = std::collections::HashSet::new();
        let shares = family_shares(&[
            Vec::<u8>::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            readiness.iter().map(|_| 0u8).collect(),
            Vec::new(),
            contracts.iter().map(|_| 0u8).collect(),
        ]);
        let heartbeats = contracts
            .len()
            .div_ceil(shares[6])
            .max(readiness.len().div_ceil(shares[4]))
            + 1;

        for rotation in 0..heartbeats {
            let identities = reducer_evidence_identities(
                "cinder",
                &[],
                &[],
                &[],
                &[],
                &[],
                &readiness,
                &contracts,
                rotation,
            );
            assert!(identities.len() <= MAX_REDUCER_EVIDENCE_FACTS);
            for identity in identities {
                if identity.fact_family == "continuation" {
                    seen_contracts.insert(identity.subject_key);
                } else {
                    seen_readiness.insert(identity.subject_key);
                }
            }
        }

        assert_eq!(seen_contracts.len(), contracts.len());
        assert_eq!(seen_readiness.len(), readiness.len());
    }

    #[test]
    fn rotating_identity_budget_eventually_ships_every_continuation_contract() {
        // A laptop can retain far more launch contracts than one heartbeat's
        // reducer budget. Every family is sorted identically before every
        // heartbeat, so a fixed start index published the same prefix forever
        // and the remainder never reached the Runtime Host at all.
        let contracts = (0..(MAX_REDUCER_EVIDENCE_FACTS * 3))
            .map(|index| ContinuationEvidence {
                authority_class: "retained_launch_contract".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index:04}"),
                provider_session_id: Some(format!("thread-{index:04}")),
                cwd: Some("/repo".to_string()),
                contract_state: "valid".to_string(),
                unavailable_reason: None,
                observed_at: "2026-05-08T12:00:00Z".to_string(),
                valid_until: "2026-05-08T12:20:00Z".to_string(),
                source: "managed_resume_contract_scan".to_string(),
                raw_locator: format!("codex/session-{index:04}"),
            })
            .collect::<Vec<_>>();

        // Consecutive heartbeats, i.e. consecutive counter values. A sweep of
        // the whole family must complete in ceil(len / budget) of them; give it
        // a little slack and require full coverage.
        let mut seen = std::collections::HashSet::new();
        let heartbeats = contracts.len().div_ceil(MAX_REDUCER_EVIDENCE_FACTS) + 1;
        for rotation in 0..heartbeats {
            let identities = reducer_evidence_identities(
                "cinder",
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &contracts,
                rotation,
            );
            assert!(identities.len() <= MAX_REDUCER_EVIDENCE_FACTS);
            for identity in identities {
                seen.insert(identity.subject_key);
            }
        }

        assert_eq!(seen.len(), contracts.len());
    }

    fn compactable_machine_evidence() -> MachineEvidence {
        let run = (0..2)
            .map(|index| RunEvidence {
                authority_class: "terminal_state".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index}"),
                run_id: format!("run-{index}"),
                state: "completed".to_string(),
                end_reason: "provider_exit".to_string(),
                process_role: "provider".to_string(),
                pid: 100 + index,
                process_start_time: format!("start-{index}"),
                boot_id: "boot".to_string(),
                source: "run_scan".to_string(),
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
            })
            .collect::<Vec<_>>();
        let process = (0..2)
            .map(|index| ProcessEvidence {
                authority_class: "exact_process_identity".to_string(),
                provider: "codex".to_string(),
                session_id: Some(format!("session-{index}")),
                provider_session_id: Some(format!("thread-{index}")),
                role: "provider".to_string(),
                pid: Some(200 + index),
                process_start_time: Some(format!("start-{index}")),
                boot_id: Some("boot".to_string()),
                cwd: Some("/repo".to_string()),
                alive: true,
                source: "process_scan".to_string(),
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
            })
            .collect::<Vec<_>>();
        let activity = (0..2)
            .map(|index| ActivityEvidence {
                authority_class: "provider_runtime".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index}"),
                run_id: Some(format!("run-{index}")),
                kind: "thinking".to_string(),
                raw_kind: "thinking".to_string(),
                tool_name: None,
                detail: None,
                source: "phase_ledger".to_string(),
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
                valid_until: format!("2026-05-08T12:01:0{index}Z"),
                raw_locator: None,
                reason_codes: Vec::new(),
            })
            .collect::<Vec<_>>();
        let control = (0..2)
            .map(|index| ControlEvidence {
                authority_class: "managed_control".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index}"),
                run_id: Some(format!("run-{index}")),
                provider_session_id: Some(format!("thread-{index}")),
                connection_id: Some(format!("connection-{index}")),
                lease_generation: Some(format!("generation-{index}")),
                ownership: "machine_owned".to_string(),
                state: "attached".to_string(),
                terminal_attached: Some(true),
                bridge_status: None,
                thread_subscription_status: None,
                lease_ttl_ms: 30_000,
                granted_operations: Vec::new(),
                source: "control_scan".to_string(),
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
            })
            .collect::<Vec<_>>();
        let transcript = (0..2)
            .map(|index| TranscriptEvidence {
                authority_class: "source_cursor".to_string(),
                provider: "codex".to_string(),
                session_id: Some(format!("session-{index}")),
                provider_session_id: format!("thread-{index}"),
                source_path: Some(format!("/tmp/thread-{index}.jsonl")),
                source_inode: Some(index as u64 + 1),
                source_device: Some(1),
                source_offset: Some(index as u64 + 10),
                source_mtime: Some(format!("2026-05-08T12:00:0{index}Z")),
                source: "transcript_scan".to_string(),
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
            })
            .collect::<Vec<_>>();
        let readiness = (0..2)
            .map(|index| ReadinessEvidence {
                authority_class: "operation_proof".to_string(),
                provider: "antigravity".to_string(),
                session_id: format!("session-{index}"),
                operation: "send".to_string(),
                hook_installed: true,
                recent_hook_observed: true,
                claim_observed: true,
                response_observed: false,
                continuation_observed: false,
                hook_event: None,
                hook_observed_at: None,
                claim_message_id: Some(format!("claim-{index}")),
                claimed_at: None,
                response_event: None,
                response_at: None,
                response_status: None,
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
                valid_until: format!("2026-05-08T12:01:0{index}Z"),
                source: "readiness_scan".to_string(),
                raw_locator: None,
                reason_codes: Vec::new(),
            })
            .collect::<Vec<_>>();
        let continuation = (0..2)
            .map(|index| ContinuationEvidence {
                authority_class: "retained_launch_contract".to_string(),
                provider: "codex".to_string(),
                session_id: format!("session-{index}"),
                provider_session_id: Some(format!("thread-{index}")),
                cwd: Some("/repo".to_string()),
                contract_state: "valid".to_string(),
                unavailable_reason: None,
                observed_at: format!("2026-05-08T12:00:0{index}Z"),
                valid_until: format!("2026-05-08T12:20:0{index}Z"),
                source: "resume_scan".to_string(),
                raw_locator: format!("codex/session-{index}"),
            })
            .collect::<Vec<_>>();
        let identities = vec![
            evidence_identity(
                "run",
                1,
                "run:run-1".to_string(),
                "run_scan",
                Some("run-1".to_string()),
                None,
                &run[1],
            ),
            evidence_identity(
                "process",
                1,
                "process:process-1".to_string(),
                "process_scan",
                Some("process-1".to_string()),
                None,
                &process[1],
            ),
            evidence_identity(
                "activity",
                1,
                "run:run-1".to_string(),
                "phase_ledger",
                Some("run-1".to_string()),
                None,
                &activity[1],
            ),
            evidence_identity(
                "control",
                1,
                "connection:connection-1:generation-1".to_string(),
                "control_scan",
                Some("generation-1".to_string()),
                None,
                &control[1],
            ),
            evidence_identity(
                "transcript",
                1,
                "thread:thread-1".to_string(),
                "transcript_scan",
                Some("transcript-1".to_string()),
                None,
                &transcript[1],
            ),
            evidence_identity(
                "readiness",
                1,
                "readiness:session-1:send".to_string(),
                "readiness_scan",
                Some("readiness-1".to_string()),
                None,
                &readiness[1],
            ),
            evidence_identity(
                "continuation",
                1,
                "resume:session-1".to_string(),
                "resume_scan",
                Some("continuation-1".to_string()),
                None,
                &continuation[1],
            ),
        ];
        MachineEvidence {
            schema_version: 3,
            observed_at: "2026-05-08T12:00:00Z".to_string(),
            candidate_identities: Arc::from(identities.clone()),
            identities,
            run,
            process,
            activity,
            control,
            transcript,
            process_snapshot_scopes: vec![ProcessSnapshotScope {
                scope: "managed_state_files".to_string(),
                complete: true,
                captured_at: "2026-05-08T12:00:00Z".to_string(),
                machine_boot_id: Some("boot".to_string()),
                source: "managed_provider_scan".to_string(),
                failure_reason: None,
            }],
            readiness,
            continuation,
        }
    }

    fn canonical_evidence_hash<T: Serialize>(fact: &T) -> String {
        let value = serde_json::to_value(fact).unwrap();
        let bytes = serde_json::to_vec(&canonical_evidence_value(value).unwrap()).unwrap();
        format!("{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn compacted_evidence_keeps_only_referenced_rows_and_preserves_hashes() {
        let mut evidence = compactable_machine_evidence();
        let original = evidence.clone();
        let mut expected_identities = original.identities.clone();
        for identity in &mut expected_identities {
            identity.fact_index = 0;
        }

        compact_machine_evidence_for_send(&mut evidence).unwrap();

        assert_eq!(evidence.schema_version, original.schema_version);
        assert_eq!(evidence.observed_at, original.observed_at);
        assert_eq!(
            evidence.process_snapshot_scopes,
            original.process_snapshot_scopes
        );
        assert_eq!(evidence.identities, expected_identities);
        assert_eq!(evidence.run, vec![original.run[1].clone()]);
        assert_eq!(evidence.process, vec![original.process[1].clone()]);
        assert_eq!(evidence.activity, vec![original.activity[1].clone()]);
        assert_eq!(evidence.control, vec![original.control[1].clone()]);
        assert_eq!(evidence.transcript, vec![original.transcript[1].clone()]);
        assert_eq!(evidence.readiness, vec![original.readiness[1].clone()]);
        assert_eq!(
            evidence.continuation,
            vec![original.continuation[1].clone()]
        );
        for identity in &evidence.identities {
            let row_hash = match identity.fact_family.as_str() {
                "run" => canonical_evidence_hash(&evidence.run[identity.fact_index]),
                "process" => canonical_evidence_hash(&evidence.process[identity.fact_index]),
                "activity" => canonical_evidence_hash(&evidence.activity[identity.fact_index]),
                "control" => canonical_evidence_hash(&evidence.control[identity.fact_index]),
                "transcript" => canonical_evidence_hash(&evidence.transcript[identity.fact_index]),
                "readiness" => canonical_evidence_hash(&evidence.readiness[identity.fact_index]),
                "continuation" => {
                    canonical_evidence_hash(&evidence.continuation[identity.fact_index])
                }
                family => panic!("unexpected evidence family {family}"),
            };
            assert_eq!(identity.evidence_hash, row_hash);
        }
        assert!(serde_json::to_value(&evidence)
            .unwrap()
            .get("candidate_identities")
            .is_none());
    }

    fn test_evidence_identity(index: usize, hash: &str) -> EvidenceIdentity {
        EvidenceIdentity {
            fact_family: "continuation".to_string(),
            fact_index: index,
            subject_key: format!("resume:session-{index:04}"),
            source: "resume_scan".to_string(),
            source_epoch: Some(format!("epoch-{index:04}")),
            source_seq: None,
            sequenced: false,
            dedupe_key: format!("dedupe-{index:04}"),
            evidence_hash: hash.to_string(),
        }
    }

    fn applied_evidence_ack() -> std::result::Result<HeartbeatPostAck, String> {
        Ok(HeartbeatPostAck {
            evidence_ack: Some("applied".to_string()),
            evidence_refused: None,
        })
    }

    #[test]
    fn changed_evidence_is_selected_before_unchanged_rows() {
        let mut candidates = (0..300)
            .map(|index| test_evidence_identity(index, &format!("hash-{index:04}")))
            .collect::<Vec<_>>();
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, &candidates);
        candidates[299].evidence_hash = "changed-hash".to_string();

        let selected = changed_first_evidence_identities(&candidates, &acknowledged.hashes, 0);

        assert_eq!(selected.len(), MAX_REDUCER_EVIDENCE_FACTS);
        assert_eq!(selected[0].subject_key, candidates[299].subject_key);
        assert_eq!(
            selected,
            changed_first_evidence_identities(&candidates, &acknowledged.hashes, 0)
        );
    }

    #[test]
    fn partial_evidence_is_answered_and_names_what_was_refused() {
        let identity = test_evidence_identity(0, "current");
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let header = r#"{"refused":3,"groups":[{"family":"run","provider":"antigravity","source":"antigravity_hook_state","reason":"machine evidence run source is not the provider execution-owner authority","count":2},{"family":"control","provider":null,"source":null,"reason":"x","count":1}]}"#;
        let partial = Ok(HeartbeatPostAck {
            evidence_ack: Some("partial".to_string()),
            evidence_refused: Some(header.to_string()),
        });
        acknowledged.record_send_result(&partial, std::slice::from_ref(&identity));
        assert!(!acknowledged.identity_changed(&identity));

        let mut status = HeartbeatTransportStatus::default();
        assert!(status.record_evidence_ack(Some("partial"), Some(header)));
        assert_eq!(status.evidence_state, "partial");
        assert!(status.evidence_refused());
        assert_eq!(
            status.evidence_refusal_summary.as_deref(),
            Some("2 run facts refused (antigravity, source antigravity_hook_state): machine evidence run source is not the provider execution-owner authority; 1 more refused")
        );

        status.record_evidence_ack(Some("applied"), None);
        assert!(!status.evidence_refused());
        assert_eq!(status.evidence_refusal_summary, None);
        assert_eq!(evidence_refusal_summary("not json"), None);
        assert_eq!(evidence_refusal_summary(&"x".repeat(5000)), None);
    }

    #[test]
    fn unacknowledged_evidence_is_not_marked_as_sent() {
        let identity = test_evidence_identity(0, "current");
        let mut acknowledged = AcknowledgedEvidenceHashes::default();

        let failed = Err("heartbeat timed out".to_string());
        acknowledged.record_send_result(&failed, std::slice::from_ref(&identity));
        assert!(acknowledged.identity_changed(&identity));

        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, std::slice::from_ref(&identity));
        assert!(!acknowledged.identity_changed(&identity));
    }

    #[test]
    fn rejected_or_unconfirmed_evidence_ack_does_not_mark_rows_as_sent() {
        let identity = test_evidence_identity(0, "current");
        let mut acknowledged = AcknowledgedEvidenceHashes::default();

        let rejected = Ok(HeartbeatPostAck {
            evidence_ack: Some("rejected".to_string()),
            evidence_refused: None,
        });
        acknowledged.record_send_result(&rejected, std::slice::from_ref(&identity));
        assert!(acknowledged.identity_changed(&identity));

        let unconfirmed = Ok(HeartbeatPostAck {
            evidence_ack: None,
            evidence_refused: None,
        });
        acknowledged.record_send_result(&unconfirmed, std::slice::from_ref(&identity));
        assert!(acknowledged.identity_changed(&identity));
    }

    #[test]
    fn acknowledged_identity_hashes_are_pruned_when_rows_disappear() {
        let identities = (0..3)
            .map(|index| test_evidence_identity(index, &format!("hash-{index}")))
            .collect::<Vec<_>>();
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, &identities);

        acknowledged.prune_to_current(&identities[..1]);

        assert_eq!(acknowledged.hashes.values().map(Vec::len).sum::<usize>(), 1);
        assert!(!acknowledged.identity_changed(&identities[0]));
        assert!(acknowledged.identity_changed(&identities[1]));
    }

    #[test]
    fn acknowledged_unchanged_rows_still_rotate_to_every_family_row() {
        let identities = (0..600)
            .map(|index| test_evidence_identity(index, &format!("hash-{index:04}")))
            .collect::<Vec<_>>();
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, &identities);
        let mut seen = HashSet::new();

        for rotation in 0..=identities.len().div_ceil(MAX_REDUCER_EVIDENCE_FACTS) {
            let selected =
                changed_first_evidence_identities(&identities, &acknowledged.hashes, rotation);
            assert_eq!(selected.len(), MAX_REDUCER_EVIDENCE_FACTS);
            seen.extend(selected.into_iter().map(|identity| identity.subject_key));
        }

        assert_eq!(seen.len(), identities.len());
    }

    #[test]
    fn rotating_refresh_slice_covers_stable_rows_during_continuous_churn() {
        let stable_count = 300;
        let previous = (0..stable_count * 2)
            .map(|index| test_evidence_identity(index, &format!("hash-{index:04}")))
            .collect::<Vec<_>>();
        let mut current = previous.clone();
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, &previous);
        for identity in current.iter_mut().skip(stable_count) {
            identity.evidence_hash = format!("changed-{}", identity.fact_index);
        }

        let mut seen_stable = HashSet::new();
        let rotations = stable_count.div_ceil(ROTATING_EVIDENCE_REFRESH_BUDGET) + 1;
        for rotation in 0..rotations {
            let selected =
                changed_first_evidence_identities(&current, &acknowledged.hashes, rotation);
            assert_eq!(selected.len(), MAX_REDUCER_EVIDENCE_FACTS);
            assert!(
                selected[..MAX_REDUCER_EVIDENCE_FACTS - ROTATING_EVIDENCE_REFRESH_BUDGET]
                    .iter()
                    .all(|identity| identity.evidence_hash.starts_with("changed-"))
            );
            assert!(
                selected[MAX_REDUCER_EVIDENCE_FACTS - ROTATING_EVIDENCE_REFRESH_BUDGET..]
                    .iter()
                    .all(|identity| identity.evidence_hash.starts_with("hash-"))
            );
            seen_stable.extend(
                selected[MAX_REDUCER_EVIDENCE_FACTS - ROTATING_EVIDENCE_REFRESH_BUDGET..]
                    .iter()
                    .map(|identity| identity.subject_key.clone()),
            );
        }

        assert_eq!(seen_stable.len(), stable_count);
    }

    #[test]
    fn antigravity_readiness_without_proofs_is_stable_across_heartbeats() {
        let now = DateTime::parse_from_rfc3339("2026-05-08T12:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let observation = AntigravityHookObservation {
            state_file: PathBuf::from("/tmp/antigravity-stale.json"),
            schema_version: 1,
            session_id: "antigravity-stale".to_string(),
            connection_id: None,
            lease_generation: None,
            run_id: None,
            provider_pid: None,
            provider_process_group_id: None,
            provider_process_start_time: None,
            provider_alive: false,
            provider_session_id: None,
            cwd: None,
            transcript_path: None,
            state: None,
            updated_at: "2026-05-08T12:00:00Z".to_string(),
            last_hook_event: None,
            last_hook_observed_at: None,
            last_claimed_message_id: None,
            last_claimed_at: None,
            last_claim_event: None,
            last_response_event: None,
            last_response_at: None,
            last_response_status: None,
            last_response_claimed_message_ids: Vec::new(),
            last_continuation_requested: false,
        };

        let first = antigravity_readiness_evidence(&observation, now);
        let second =
            antigravity_readiness_evidence(&observation, now + chrono::Duration::minutes(5));
        assert_eq!(first, second);
        assert_eq!(
            parse_utc(Some(&first.valid_until)),
            parse_utc(Some(&observation.updated_at))
        );

        let first_identity =
            reducer_evidence_identities("cinder", &[], &[], &[], &[], &[], &[first], &[], 0);
        let second_identity =
            reducer_evidence_identities("cinder", &[], &[], &[], &[], &[], &[second], &[], 0);
        assert_eq!(first_identity, second_identity);
        assert_eq!(first_identity.len(), 1);
        assert!(first_identity[0].source_epoch.is_some());
    }

    #[test]
    fn unmanaged_transcript_identity_uses_source_time_not_scan_time() {
        let first_now = DateTime::parse_from_rfc3339("2026-05-08T12:05:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let binding = UnmanagedSessionBinding {
            machine_id: "cinder".to_string(),
            provider: "codex".to_string(),
            provider_session_id: "codex-unmanaged".to_string(),
            source_path: Some("/tmp/codex-unmanaged.jsonl".to_string()),
            source_inode: Some(7),
            source_device: Some(8),
            pid: Some(123),
            process_start_time: Some("2026-05-08T11:00:00Z".to_string()),
            cwd: Some("/tmp".to_string()),
            source_offset: Some(99),
            source_mtime: Some("2026-05-08T12:00:00Z".to_string()),
            observed_at: first_now.to_rfc3339(),
        };
        let mut rescanned = binding.clone();
        rescanned.observed_at = (first_now + chrono::Duration::minutes(5)).to_rfc3339();

        let first = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[binding.clone()],
            &[],
            true,
            true,
            first_now,
            Some(&[]),
            0,
        );
        let second = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[rescanned],
            &[],
            true,
            true,
            first_now + chrono::Duration::minutes(5),
            Some(&[]),
            0,
        );
        assert_eq!(first.transcript, second.transcript);
        let first_identity = first
            .identities
            .iter()
            .find(|identity| identity.fact_family == "transcript")
            .unwrap();
        let second_identity = second
            .identities
            .iter()
            .find(|identity| identity.fact_family == "transcript")
            .unwrap();
        assert_eq!(first_identity, second_identity);
        assert_ne!(
            first_identity.source_epoch.as_deref(),
            Some(stable_component("/tmp/codex-unmanaged.jsonl:8:7").as_str())
        );

        let mut missing_mtime = binding;
        missing_mtime.source_mtime = None;
        let without_stable_position = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[missing_mtime],
            &[],
            true,
            true,
            first_now,
            Some(&[]),
            0,
        );
        assert!(without_stable_position.transcript.is_empty());
    }

    #[test]
    fn schema_v3_omits_authority_facts_for_pre_v3_managed_state() {
        let now = DateTime::parse_from_rfc3339("2026-05-08T12:00:02Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut codex = test_observation("legacy-codex", "ws://127.0.0.1:45681/session");
        codex.run_id = None;
        let phase = PhaseLedgerRow {
            session_id: codex.session_id.clone(),
            provider: "codex".to_string(),
            phase: "running".to_string(),
            tool_name: None,
            source: "codex_bridge".to_string(),
            observed_at: "2026-05-08T12:00:00Z".to_string(),
            valid_until: "2026-05-08T12:10:00Z".to_string(),
            run_id: None,
        };

        let evidence = machine_evidence_from_observations(
            "cinder",
            &[codex],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[phase],
            true,
            true,
            now,
            Some(&[]),
            0,
        );

        assert_eq!(evidence.schema_version, 3);
        assert!(evidence.control.is_empty());
        assert!(evidence.activity.is_empty());
        assert!(!evidence.process.is_empty());
        assert!(!evidence.transcript.is_empty());
    }

    fn dead_claude_channel_observation(
        session_id: &str,
        claude_alive: bool,
        bridge_alive: bool,
    ) -> ClaudeChannelObservation {
        ClaudeChannelObservation {
            session_id: session_id.to_string(),
            run_id: Some("11111111-2222-4333-8444-555555555555".to_string()),
            connection_id: Some("connection".to_string()),
            lease_generation: Some("generation".to_string()),
            provider_session_id: Some("66666666-7777-4888-8999-000000000000".to_string()),
            state_file: PathBuf::from("/tmp/channel.json"),
            cwd: Some("/workspace/longhouse".to_string()),
            claude_pid: Some(4242),
            bridge_pid: Some(4243),
            ready: true,
            started_at: "2026-09-24T14:27:32Z".to_string(),
            updated_at: "2026-09-24T14:27:35Z".to_string(),
            claude_alive,
            bridge_alive,
            claude_foreground_tui: false,
        }
    }

    #[test]
    fn claude_exit_evidence_needs_the_bridge_dead_and_anchors_at_last_update() {
        // The provider pid may be a wrapper's parent, so a live bridge rules the
        // exit fact out even when `claude_pid` reads dead. That gate is what
        // keeps a live session's run from being ended by its own heartbeat.
        let now = DateTime::parse_from_rfc3339("2026-09-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let bridge_alive =
            dead_claude_channel_observation("11111111-1111-4111-8111-111111111111", false, true);
        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[bridge_alive],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert!(evidence.run.is_empty());

        let fully_dead =
            dead_claude_channel_observation("22222222-2222-4222-8222-222222222222", false, false);
        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[fully_dead],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert_eq!(evidence.run.len(), 1);
        let fact = &evidence.run[0];
        assert_eq!(fact.provider, "claude");
        assert_eq!(fact.end_reason, "process_gone");
        assert_eq!(fact.state, "ended");
        // Anchored where the run last showed life, not at the heartbeat that
        // noticed the absence: the host records `ended_at` from this value.
        assert_eq!(fact.observed_at, "2026-09-24T14:27:35Z");
        assert_eq!(fact.pid, 4242);
    }

    #[test]
    fn retained_resume_contract_maps_into_heartbeat_evidence_and_identity() {
        let now = DateTime::parse_from_rfc3339("2026-08-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let continuation = crate::managed_resume_scan::ResumeContractObservation {
            provider: "claude".to_string(),
            session_id: "11111111-1111-4111-8111-111111111111".to_string(),
            provider_session_id: Some("22222222-2222-4222-8222-222222222222".to_string()),
            cwd: Some("/workspace/longhouse".to_string()),
            contract_state: "valid".to_string(),
            unavailable_reason: None,
            source: "managed_resume_contract_scan".to_string(),
            raw_locator: "claude/11111111-1111-4111-8111-111111111111".to_string(),
            observed_at: now.to_rfc3339(),
            valid_until: (now + chrono::Duration::minutes(20)).to_rfc3339(),
        };
        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now,
            Some(std::slice::from_ref(&continuation)),
            0,
        );
        assert_eq!(evidence.continuation.len(), 1);
        assert_eq!(
            evidence.continuation[0].authority_class,
            "retained_launch_contract"
        );
        assert!(evidence.identities.iter().any(|identity| {
            identity.fact_family == "continuation"
                && identity.subject_key == "resume:11111111-1111-4111-8111-111111111111"
        }));
    }

    #[test]
    fn antigravity_helm_phase_takes_the_run_from_its_hook_state() {
        let now = DateTime::parse_from_rfc3339("2026-11-12T00:29:10Z")
            .unwrap()
            .with_timezone(&Utc);
        let hook = |session_id: &str, run_id: Option<&str>| AntigravityHookObservation {
            state_file: PathBuf::from(format!("/tmp/{session_id}.json")),
            schema_version: 2,
            session_id: session_id.to_string(),
            connection_id: run_id.map(|_| "connection".to_string()),
            lease_generation: None,
            run_id: run_id.map(str::to_string),
            provider_pid: None,
            provider_process_group_id: None,
            provider_process_start_time: None,
            provider_alive: false,
            provider_session_id: Some(format!("{session_id}-provider")),
            cwd: None,
            transcript_path: None,
            state: Some("running".to_string()),
            updated_at: "2026-11-12T00:29:07Z".to_string(),
            last_hook_event: Some("PreInvocation".to_string()),
            last_hook_observed_at: Some("2026-11-12T00:29:07Z".to_string()),
            last_claimed_message_id: None,
            last_claimed_at: None,
            last_claim_event: None,
            last_response_event: None,
            last_response_at: None,
            last_response_status: None,
            last_response_claimed_message_ids: Vec::new(),
            last_continuation_requested: false,
        };
        // What the hook writes on cinder: a phase with no run.
        let phase = |session_id: &str| PhaseLedgerRow {
            session_id: session_id.to_string(),
            provider: "antigravity".to_string(),
            phase: "thinking".to_string(),
            tool_name: None,
            source: "antigravity_hook".to_string(),
            observed_at: "2026-11-12T00:29:07Z".to_string(),
            valid_until: "2026-11-12T00:39:07Z".to_string(),
            run_id: None,
        };

        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[hook("helm", Some("run-helm")), hook("shadow", None)],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[phase("helm"), phase("shadow")],
            true,
            true,
            now,
            Some(&[]),
            0,
        );

        // Helm carries its launch run; a Shadow session has none to borrow.
        assert_eq!(evidence.activity.len(), 1);
        assert_eq!(evidence.activity[0].session_id, "helm");
        assert_eq!(evidence.activity[0].run_id.as_deref(), Some("run-helm"));
        assert_eq!(evidence.activity[0].kind, "thinking");
    }

    #[test]
    fn trailing_phase_is_not_restamped_onto_a_later_run() {
        // A session that resumes opens a second run while the previous run's
        // phase can still be inside its freshness window. The row carries the
        // run it was observed in, so it cannot inherit the newer run from a live
        // observation — which the Runtime Host would accept, because the newer
        // run is the durable latest.
        let now = DateTime::parse_from_rfc3339("2026-08-01T13:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let phase = PhaseLedgerRow {
            session_id: "cursor-session".to_string(),
            provider: "cursor".to_string(),
            phase: "idle".to_string(),
            tool_name: None,
            source: "cursor_hook".to_string(),
            observed_at: "2026-08-01T13:11:51Z".to_string(),
            valid_until: "2026-08-01T13:21:51Z".to_string(),
            run_id: Some("run-a".to_string()),
        };
        let live = test_cursor_observation("cursor-session");

        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[live],
            &[],
            &[],
            std::slice::from_ref(&phase),
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert_eq!(evidence.activity.len(), 1);
        assert_eq!(
            evidence.activity[0].run_id.as_deref(),
            Some("run-a"),
            "a phase observed during run A must not be attributed to run B"
        );
    }

    #[test]
    fn closing_phase_ships_after_the_provider_observation_disappears() {
        // Cursor Helm deletes its per-session state file on exit, so the final
        // `idle` arrives in the ledger with no live observation left to name a
        // run. The row names its own run, which is what lets a finished turn
        // ship as quiescent instead of staying frozen on the previous
        // `thinking`.
        let now = DateTime::parse_from_rfc3339("2026-08-01T13:11:53Z")
            .unwrap()
            .with_timezone(&Utc);
        let phase = |run_id: Option<&str>| PhaseLedgerRow {
            session_id: "cursor-session".to_string(),
            provider: "cursor".to_string(),
            phase: "idle".to_string(),
            tool_name: None,
            source: "cursor_hook".to_string(),
            observed_at: "2026-08-01T13:11:51Z".to_string(),
            valid_until: "2026-08-01T13:21:51Z".to_string(),
            run_id: run_id.map(str::to_string),
        };

        let stranded = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            std::slice::from_ref(&phase(None)),
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert!(
            stranded.activity.is_empty(),
            "a phase row with no run of its own has nothing to attach to"
        );

        let evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            std::slice::from_ref(&phase(Some("run-cursor-session"))),
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        assert_eq!(evidence.activity.len(), 1);
        assert_eq!(evidence.activity[0].kind, "idle");
        assert_eq!(evidence.activity[0].provider, "cursor");
        assert_eq!(
            evidence.activity[0].run_id.as_deref(),
            Some("run-cursor-session")
        );
    }

    /// Minimal payload for digest assertions: only `sessions` and
    /// `machine_evidence` feed `session_snapshot_digest`, so everything else
    /// is inert here.
    fn digest_test_payload() -> HeartbeatPayload {
        HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 1,
            resource_usage: None,
            last_ship_at: None,
            last_ship_attempt_at: None,
            last_ship_result: None,
            last_ship_latency_ms: None,
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h: 0,
            ship_attempts_1h: 0,
            ship_successes_1h: 0,
            ship_rate_limited_1h: 0,
            ship_server_errors_1h: 0,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 0,
            ship_latency_p50_ms_1h: None,
            ship_latency_p95_ms_1h: None,
            ship_attempts_10m: 0,
            ship_successes_10m: 0,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 0,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: None,
            disk_free_bytes: 0,
            is_offline: false,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        }
    }

    #[test]
    fn snapshot_digest_tracks_the_turn_boundary() {
        // `ResolvedLocalSession::phase` is always None in production, so the
        // digest only sees activity through machine_evidence. A digest blind to
        // this is a digest that never ships a thinking -> idle transition.
        let now = DateTime::parse_from_rfc3339("2026-08-01T13:11:53Z")
            .unwrap()
            .with_timezone(&Utc);
        let phase_at = |kind: &str, observed_at: &str| ActivityEvidence {
            authority_class: "provider_runtime".to_string(),
            provider: "cursor".to_string(),
            session_id: "cursor-session".to_string(),
            run_id: Some("run-cursor-session".to_string()),
            kind: kind.to_string(),
            raw_kind: kind.to_string(),
            tool_name: None,
            detail: None,
            source: "cursor_hook".to_string(),
            observed_at: observed_at.to_string(),
            valid_until: "2026-08-01T13:21:51Z".to_string(),
            raw_locator: None,
            reason_codes: Vec::new(),
        };
        let with_activity = |activity: Vec<ActivityEvidence>| {
            let mut evidence = machine_evidence_from_observations(
                "cinder",
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                &[],
                true,
                true,
                now,
                Some(&[]),
                0,
            );
            evidence.activity = activity;
            let mut payload = digest_test_payload();
            payload.machine_evidence = Some(evidence);
            payload
        };

        let thinking = session_snapshot_digest(&with_activity(vec![phase_at(
            "thinking",
            "2026-08-01T13:10:57Z",
        )]));
        let idle = session_snapshot_digest(&with_activity(vec![phase_at(
            "idle",
            "2026-08-01T13:11:01Z",
        )]));
        assert_ne!(
            thinking, idle,
            "a turn boundary must change the digest or it never triggers a ship"
        );
        assert_eq!(
            thinking,
            session_snapshot_digest(&with_activity(vec![phase_at(
                "thinking",
                "2026-08-01T13:10:57Z"
            )])),
            "digest must stay stable for an unchanged observation"
        );
    }

    #[test]
    fn snapshot_digest_tracks_control_rotation_not_freshness() {
        let now = parse_utc(Some("2026-05-05T12:00:02Z")).unwrap();
        let mut payload = digest_test_payload();
        let mut evidence = machine_evidence_from_observations(
            "cinder",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[test_pi_observation("ready", true, true, true)],
            &[],
            &[],
            true,
            true,
            now,
            Some(&[]),
            0,
        );
        evidence.activity.clear();
        payload.machine_evidence = Some(evidence);
        let before = session_snapshot_digest(&payload);
        payload.machine_evidence.as_mut().unwrap().control[0].observed_at =
            "2026-05-05T12:00:03Z".to_string();
        assert_eq!(before, session_snapshot_digest(&payload));
        let control = &mut payload.machine_evidence.as_mut().unwrap().control[0];
        control.connection_id = Some("renewed-connection".to_string());
        control.lease_generation = Some("renewed-generation".to_string());
        assert_ne!(
            before,
            session_snapshot_digest(&payload),
            "control rotation must trigger a heartbeat without a new model turn"
        );
    }

    #[test]
    fn canonical_evidence_hash_matches_server_golden_vector() {
        let vector: serde_json::Value =
            serde_json::from_str(include_str!("../../schemas/machine-evidence-hash-v1.json"))
                .unwrap();
        let value = vector.get("value").unwrap().clone();
        let canonical = serde_json::to_string(&canonical_evidence_value(value).unwrap()).unwrap();
        let digest = format!("{:x}", Sha256::digest(canonical.as_bytes()));

        assert_eq!(canonical, vector["canonical_json"].as_str().unwrap());
        assert_eq!(digest, vector["sha256"].as_str().unwrap());
        assert!(canonical_evidence_value(serde_json::json!({"float": 1.5})).is_err());
        for raw in ["-9223372036854775808", "18446744073709551615"] {
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(canonical_evidence_value(value).is_ok());
        }
        for raw in ["-9223372036854775809", "18446744073709551616"] {
            let value: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(canonical_evidence_value(value).is_err());
        }
        for timestamp in [
            "2026-99-99T99:99:99Z",
            "2016-12-31T23:59:60Z",
            "2026-05-08t12:00:00z",
            "2026-05-08 12:00:00Z",
            "0000-01-01T00:00:00Z",
            "0001-01-01T00:00:00+00:01",
            "9999-12-31T23:59:59-00:01",
        ] {
            let value = serde_json::json!({"observed_at": timestamp});
            assert_eq!(canonical_evidence_value(value.clone()).unwrap(), value);
        }
    }

    #[test]
    fn test_write_status_file_embeds_fresh_phase_ledger() {
        use crate::state::session_phase::{SessionPhaseSignal, SessionPhaseStore};
        use chrono::Utc;

        let dir = tempfile::tempdir().unwrap();
        let db = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(db.path())).unwrap();

        // Seed one fresh ledger row.
        SessionPhaseStore::new(&conn)
            .record(&SessionPhaseSignal {
                session_id: "sess-live".to_string(),
                provider: "claude".to_string(),
                phase: "running".to_string(),
                tool_name: Some("Bash".to_string()),
                source: "claude_hook".to_string(),
                observed_at: Utc::now(),
                run_id: Some("run-live".to_string()),
            })
            .unwrap();

        let payload = HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 42,
            resource_usage: None,
            last_ship_at: None,
            last_ship_attempt_at: None,
            last_ship_result: None,
            last_ship_latency_ms: None,
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h: 0,
            ship_attempts_1h: 0,
            ship_successes_1h: 0,
            ship_rate_limited_1h: 0,
            ship_server_errors_1h: 0,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 0,
            ship_latency_p50_ms_1h: None,
            ship_latency_p95_ms_1h: None,
            ship_attempts_10m: 0,
            ship_successes_10m: 0,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 0,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: None,
            disk_free_bytes: 0,
            is_offline: false,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        };

        let phase_ledger = SessionPhaseStore::new(&conn)
            .fresh_rows(Utc::now())
            .expect("fresh_rows should succeed on a live DB");

        let status_path = dir.path().join("agent").join("engine-status.json");
        let mut writer = StatusFileWriter::new(status_path.clone());
        let mut projection =
            build_status_file_projection(payload, phase_ledger, PhaseLedgerStatus::Ok);
        let mut progress_observation = ShippingProgressObservation::new(Instant::now());
        write_status_file(
            &mut projection,
            None,
            &ProjectionReconciliation::idle(),
            &mut progress_observation,
            false,
            &mut writer,
        );

        let json = std::fs::read_to_string(status_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["phase_ledger"][0]["session_id"], "sess-live");
        assert_eq!(parsed["phase_ledger"][0]["phase"], "running");
        assert_eq!(parsed["phase_ledger"][0]["tool_name"], "Bash");
        assert_eq!(parsed["phase_ledger"][0]["source"], "claude_hook");
        assert_eq!(parsed["phase_ledger_status"], "ok");
    }

    #[test]
    fn test_write_status_file_records_ledger_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let payload = bare_status_payload();

        let status_path = dir.path().join("agent").join("engine-status.json");
        let mut writer = StatusFileWriter::new(status_path.clone());
        let mut projection = build_status_file_projection(
            payload,
            Vec::new(),
            PhaseLedgerStatus::ReadFailed("db locked".to_string()),
        );
        let mut progress_observation = ShippingProgressObservation::new(Instant::now());
        write_status_file(
            &mut projection,
            None,
            &ProjectionReconciliation::idle(),
            &mut progress_observation,
            false,
            &mut writer,
        );

        let json = std::fs::read_to_string(status_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["phase_ledger"], serde_json::json!([]));
        assert_eq!(parsed["phase_ledger_status"], "read_failed: db locked");
    }

    fn bare_status_payload() -> HeartbeatPayload {
        HeartbeatPayload {
            version: "0.1.0".to_string(),
            daemon_pid: 42,
            resource_usage: None,
            last_ship_at: None,
            last_ship_attempt_at: None,
            last_ship_result: None,
            last_ship_latency_ms: None,
            last_ship_http_status: None,
            last_ship_error_kind: None,
            last_ship_error_message: None,
            shipping_progress: ShippingProgress::default(),
            archive_backlog: ArchiveBacklogSnapshot::default(),
            storage_v2_outbox: StorageV2OutboxSnapshot::default(),
            runtime_event_outbox: RuntimeEventOutboxSnapshot::default(),
            parse_error_count_1h: 0,
            ship_attempts_1h: 0,
            ship_successes_1h: 0,
            ship_rate_limited_1h: 0,
            ship_server_errors_1h: 0,
            ship_payload_rejections_1h: 0,
            ship_payload_too_large_1h: 0,
            ship_retryable_client_errors_1h: 0,
            ship_connect_errors_1h: 0,
            ship_latency_p50_ms_1h: None,
            ship_latency_p95_ms_1h: None,
            ship_attempts_10m: 0,
            ship_successes_10m: 0,
            ship_rate_limited_10m: 0,
            ship_server_errors_10m: 0,
            ship_retryable_client_errors_10m: 0,
            ship_connect_errors_10m: 0,
            ship_lanes: ShipLaneSummarySet::default(),
            events_per_sec_ewma_10s: None,
            bytes_per_sec_ewma_10s: None,
            local_database_bytes: None,
            disk_free_bytes: 0,
            is_offline: false,
            managed_sessions: Vec::new(),
            unmanaged_session_bindings: Vec::new(),
            machine_evidence: None,
            sessions: Vec::new(),
            sessions_digest: None,
            sessions_sequence: None,
            adaptive_backlog_limiter: None,
            ship_scheduler: None,
            history_import: Default::default(),
            update: None,
        }
    }

    #[test]
    fn status_file_carries_only_live_control_evidence_and_heartbeat_keeps_all() {
        let control = |session_id: &str, state: &str| ControlEvidence {
            authority_class: "provider_control".to_string(),
            provider: "claude".to_string(),
            session_id: session_id.to_string(),
            run_id: None,
            provider_session_id: None,
            connection_id: Some(format!("conn-{session_id}")),
            lease_generation: None,
            ownership: "managed".to_string(),
            state: state.to_string(),
            terminal_attached: None,
            bridge_status: None,
            thread_subscription_status: None,
            lease_ttl_ms: 900_000,
            granted_operations: vec!["send_input".to_string()],
            source: "claude_channel_scan".to_string(),
            observed_at: "2026-10-11T00:00:00Z".to_string(),
        };
        let mut payload = bare_status_payload();
        payload.managed_sessions.push(ManagedSessionLease {
            session_id: "managed".to_string(),
            provider: "claude".to_string(),
            machine_id: "cinder".to_string(),
            sequence: 1,
            state: "detached".to_string(),
            phase: None,
            tool_name: None,
            bridge_status: None,
            thread_subscription_status: None,
            observed_at: "2026-10-11T00:00:00Z".to_string(),
            lease_ttl_ms: 900_000,
        });
        payload.machine_evidence = Some(MachineEvidence {
            schema_version: 3,
            observed_at: "2026-10-11T00:00:00Z".to_string(),
            identities: Vec::new(),
            candidate_identities: Arc::from(Vec::new()),
            run: Vec::new(),
            process: Vec::new(),
            activity: Vec::new(),
            control: vec![
                control("managed", "detached"),
                control("attached-unleased", "attached"),
                control("history", "detached"),
            ],
            transcript: Vec::new(),
            process_snapshot_scopes: Vec::new(),
            readiness: Vec::new(),
            continuation: Vec::new(),
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("engine-status.json");
        let mut writer = StatusFileWriter::new(path.clone());
        let mut projection =
            build_status_file_projection(payload, Vec::new(), PhaseLedgerStatus::Ok);
        write_status_file(
            &mut projection,
            None,
            &ProjectionReconciliation::idle(),
            &mut ShippingProgressObservation::new(Instant::now()),
            false,
            &mut writer,
        );

        let parsed: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let evidence = parsed["machine_evidence"].as_object().unwrap();
        let mut keys: Vec<&str> = evidence.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["control", "observed_at", "schema_version"]);
        let sessions: Vec<&str> = evidence["control"]
            .as_array()
            .unwrap()
            .iter()
            .map(|fact| fact["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(sessions, ["managed", "attached-unleased"]);
        // The heartbeat payload still holds the whole envelope.
        assert_eq!(
            projection
                .payload
                .machine_evidence
                .as_ref()
                .unwrap()
                .control
                .len(),
            3
        );
    }

    #[test]
    fn dead_control_evidence_hashes_once_while_live_control_renews_every_beat() {
        let now1 = DateTime::parse_from_rfc3339("2026-10-22T05:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now2 = now1 + chrono::Duration::seconds(60);
        let live_claude = ClaudeChannelObservation {
            session_id: "zzzzzzzz-zzzz-4zzz-8zzz-zzzzzzzzzzzz".to_string(),
            run_id: Some("11111111-1111-4111-8111-111111111111".to_string()),
            connection_id: Some("conn-live".to_string()),
            lease_generation: Some("gen-live".to_string()),
            provider_session_id: Some("prov-live".to_string()),
            state_file: PathBuf::from("/tmp/live.json"),
            cwd: Some("/repo".to_string()),
            claude_pid: Some(1001),
            bridge_pid: Some(1002),
            ready: true,
            started_at: "2026-10-22T04:50:00Z".to_string(),
            updated_at: "2026-10-22T04:50:00Z".to_string(),
            claude_alive: true,
            bridge_alive: true,
            claude_foreground_tui: true,
        };
        let dead_claude =
            dead_claude_channel_observation("00000000-0000-4000-8000-000000000000", false, false);
        let observations = [dead_claude, live_claude];
        let first = machine_evidence_from_observations(
            "cinder-sol-test",
            &[],
            &[],
            &observations,
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now1,
            Some(&[]),
            0,
        );
        let second = machine_evidence_from_observations(
            "cinder-sol-test",
            &[],
            &[],
            &observations,
            &[],
            &[],
            &[],
            &[],
            &[],
            true,
            true,
            now2,
            Some(&[]),
            1,
        );
        // Live control sorts first even when its session UUID is lexicographically last.
        assert_eq!(first.control[0].state, "attached");
        assert_eq!(first.control[1].state, "detached");
        // Dead control keeps its first-observed detached timestamp so its hash
        // does not churn across subsequent scans, while live control renews.
        assert_eq!(first.control[1].observed_at, second.control[1].observed_at);
        assert_ne!(first.control[0].observed_at, second.control[0].observed_at);
    }

    #[test]
    fn quiet_tick_heartbeat_idempotency_across_all_providers_never_starves_live_control() {
        let now1 = DateTime::parse_from_rfc3339("2026-10-22T06:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now2 = now1 + chrono::Duration::seconds(60);
        let mut codex = Vec::new();
        let mut claude = Vec::new();
        let mut opencode = Vec::new();
        let mut cursor = Vec::new();
        let mut pi = Vec::new();
        let mut omp = Vec::new();

        for i in 0..51 {
            let live = i == 50;
            let suffix = format!("{i:04}");
            let mut c = test_observation(
                &format!("codex-{suffix}"),
                &format!("ws://127.0.0.1:45000/{suffix}"),
            );
            c.bridge_pid = 10_000 + i;
            c.app_server_pid = Some(20_000 + i);
            c.thread_id = Some(format!("thread-codex-{suffix}"));
            c.bridge_alive = live;
            c.app_server_alive = live;
            c.has_tui_attachment = live;
            c.updated_at = "2026-10-22T05:00:00Z".to_string();
            codex.push(c);

            let mut cl = dead_claude_channel_observation(&format!("claude-{suffix}"), live, live);
            cl.claude_pid = Some(30_000 + i);
            cl.bridge_pid = Some(40_000 + i);
            cl.provider_session_id = Some(format!("prov-claude-{suffix}"));
            cl.run_id = Some(format!("run-claude-{suffix}"));
            cl.connection_id = Some(format!("conn-claude-{suffix}"));
            cl.lease_generation = Some(format!("gen-claude-{suffix}"));
            cl.ready = live;
            claude.push(cl);

            let mut oc = test_opencode_observation(&format!("opencode-{suffix}"), "attached_tui");
            oc.pid = Some(50_000 + i);
            oc.server_alive = live;
            oc.health_ready = live;
            oc.has_tui_attachment = live;
            oc.updated_at = "2026-10-22T05:00:00Z".to_string();
            opencode.push(oc);

            let mut cu = test_cursor_observation(&format!("cursor-{suffix}"));
            cu.launcher_pid = Some(60_000 + i);
            cu.cursor_pid = Some(70_000 + i);
            cu.live = live;
            cu.launcher_alive = live;
            cu.updated_at = "2026-10-22T05:00:00Z".to_string();
            cursor.push(cu);

            pi.push(PiHelmObservation {
                session_id: format!("pi-{suffix}"),
                provider_session_id: Some(format!("prov-pi-{suffix}")),
                run_id: Some(format!("run-pi-{suffix}")),
                connection_id: Some(format!("conn-pi-{suffix}")),
                lease_generation: Some(format!("gen-pi-{suffix}")),
                state_file: PathBuf::from(format!("/tmp/pi-{suffix}.json")),
                session_file: None,
                socket_path: None,
                cwd: Some("/repo".to_string()),
                launcher_pid: Some(5000 + i),
                launcher_process_start_time: Some("start".to_string()),
                provider_pid: Some(6000 + i),
                provider_process_start_time: Some("start".to_string()),
                started_at: "2026-10-22T05:00:00Z".to_string(),
                updated_at: "2026-10-22T05:00:00Z".to_string(),
                phase: None,
                tool_name: None,
                status: if live { "ready" } else { "stopped" }.to_string(),
                launcher_alive: live,
                provider_alive: live,
                live,
            });

            omp.push(OmpHelmObservation {
                session_id: format!("omp-{suffix}"),
                native_session_id: Some(format!("prov-omp-{suffix}")),
                run_id: Some(format!("run-omp-{suffix}")),
                connection_id: Some(format!("conn-omp-{suffix}")),
                lease_generation: Some(format!("gen-omp-{suffix}")),
                state_file: PathBuf::from(format!("/tmp/omp-{suffix}.json")),
                session_file: None,
                socket_path: None,
                cwd: Some("/repo".to_string()),
                launcher_pid: Some(7000 + i),
                launcher_process_start_time: Some("start".to_string()),
                provider_pid: Some(8000 + i),
                provider_process_start_time: Some("start".to_string()),
                started_at: "2026-10-22T05:00:00Z".to_string(),
                updated_at: "2026-10-22T05:00:00Z".to_string(),
                phase: None,
                tool_name: None,
                status: if live { "ready" } else { "stopped" }.to_string(),
                launcher_alive: live,
                provider_alive: live,
                live,
                control_ready: live,
            });
        }

        let tick1 = machine_evidence_from_observations_with_omp(
            "cinder-budget-test",
            &codex,
            &[],
            &claude,
            &opencode,
            &cursor,
            &pi,
            &omp,
            &[],
            &[],
            true,
            true,
            now1,
            Some(&[]),
            0,
        );
        let mut acknowledged = AcknowledgedEvidenceHashes::default();
        let applied = applied_evidence_ack();
        acknowledged.record_send_result(&applied, &tick1.candidate_identities);

        let tick2 = machine_evidence_from_observations_with_omp(
            "cinder-budget-test",
            &codex,
            &[],
            &claude,
            &opencode,
            &cursor,
            &pi,
            &omp,
            &[],
            &[],
            true,
            true,
            now2,
            Some(&[]),
            1,
        );

        // Only the 6 live control facts (1 per provider) may change hash on a quiet tick;
        // all 300 dead control facts and all 300 dead run facts must have 0 hash churn.
        let changed_on_tick2: Vec<&EvidenceIdentity> = tick2
            .candidate_identities
            .iter()
            .filter(|id| acknowledged.identity_changed(id))
            .collect();
        assert_eq!(changed_on_tick2.len(), 6);
        assert!(changed_on_tick2
            .iter()
            .all(|id| id.fact_family == "control"));

        let selected =
            changed_first_evidence_identities(&tick2.candidate_identities, &acknowledged.hashes, 1);
        for changed in &changed_on_tick2 {
            assert!(
                selected
                    .iter()
                    .any(|s| s.subject_key == changed.subject_key),
                "live control fact {} was starved from the 256-fact window",
                changed.subject_key
            );
        }
    }
}
