//! Deterministic Simulation Testing (DST) for the storage-v2 shipper, durable
//! pending-envelope outbox, payload store, epoch rotation, retry/backoff, and
//! runtime-event outbox drain.
//!
//! Runs hours of virtual time in milliseconds across deterministic `u64` seeds
//! with zero wall-clock sleeps, exercising real production SQLite state
//! transitions (`source_epoch`, `pending_source_envelope`, `payload_store`,
//! `prepare_next_envelope_with_limit`, `ship_prepared_with_transport`,
//! `parse_storage_v2_backpressure`, `storage_v2_backpressure_retry_delay`,
//! `local_retry_delay`, and `outbox::enqueue_runtime_event`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use uuid::Uuid;

use super::prepare::prepare_next_envelope_with_limit;
use super::ship::ship_prepared_with_transport;
use super::{decode_zstd, hex_hash, opaque_source_id, stable_source_path};
use crate::daemon::{
    local_retry_delay, storage_v2_backpressure_retry_delay, LIVE_LOCAL_RETRY_DELAY,
    LOCAL_RETRY_DELAY_SECS,
};
use crate::outbox;
use crate::scheduler::WorkPriority;
use crate::shipping::client::{
    parse_storage_v2_backpressure, JsonPostError, StorageV2Backpressure, StorageV2Conflict,
};
use crate::state::db::open_db;
use crate::state::payload_store;
use crate::state::pending_source_envelope;
use crate::state::source_epoch::{self, SourceLane};
use crate::storage_v2_wire::{
    StorageV2BodyEncoding, StorageV2Capabilities, StorageV2Envelope, StorageV2Receipt,
};

// ---------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64 + Xoshiro256++)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DetRng {
    state: [u64; 4],
}

impl DetRng {
    fn new(seed: u64) -> Self {
        let mut x = seed;
        let mut next_sm64 = || {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        Self {
            state: [next_sm64(), next_sm64(), next_sm64(), next_sm64()],
        }
    }

    fn next_u64(&mut self) -> u64 {
        let result = self.state[0]
            .wrapping_add(self.state[3])
            .rotate_left(23)
            .wrapping_add(self.state[0]);
        let t = self.state[1] << 17;
        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];
        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);
        result
    }

    fn gen_range_u64(&mut self, low: u64, high_inclusive: u64) -> u64 {
        debug_assert!(low <= high_inclusive);
        let span = high_inclusive - low + 1;
        low + (self.next_u64() % span)
    }

    fn gen_range_usize(&mut self, low: usize, high_inclusive: usize) -> usize {
        self.gen_range_u64(low as u64, high_inclusive as u64) as usize
    }

    fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        (self.next_u64() % denominator) < numerator
    }
}

// ---------------------------------------------------------------------------
// Deterministic Virtual Clock + Event Priority Queue
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct SimClock {
    now_ms: u64,
    next_seq: u64,
    queue: BTreeMap<(u64, u64), SimEvent>,
}

impl SimClock {
    fn new() -> Self {
        Self {
            now_ms: 0,
            next_seq: 0,
            queue: BTreeMap::new(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.now_ms
    }

    fn schedule_at(&mut self, at_ms: u64, event: SimEvent) {
        let target = at_ms.max(self.now_ms);
        let seq = self.next_seq;
        self.next_seq += 1;
        self.queue.insert((target, seq), event);
    }

    fn schedule_after(&mut self, delay_ms: u64, event: SimEvent) {
        self.schedule_at(self.now_ms.saturating_add(delay_ms), event);
    }

    fn pop_next(&mut self) -> Option<SimEvent> {
        let (&(at_ms, _), _) = self.queue.first_key_value()?;
        let ((_, _), event) = self.queue.pop_first()?;
        debug_assert!(at_ms >= self.now_ms);
        self.now_ms = at_ms;
        Some(event)
    }
}

#[derive(Clone, Debug)]
enum SimEvent {
    /// Attempt shipping the next envelope for `source_idx`.
    ShipSource { source_idx: usize },
    /// Append fresh JSONL records to `source_idx`.
    GrowSource { source_idx: usize, lines: usize },
    /// Truncate or atomically replace `source_idx` to force an epoch rotation.
    RotateSource { source_idx: usize, replace: bool },
    /// Deliver a delayed or duplicate HTTP 200 receipt out of order.
    DelayedAck {
        source_idx: usize,
        source_epoch: Uuid,
        envelope_id: String,
        range_start: u64,
        range_end: u64,
    },
    /// Simulate an abrupt engine crash and restart (drop DB, optionally plant
    /// orphan payload files, reopen DB, run payload reconciliation & recovery).
    CrashRestart { plant_orphan: bool },
    /// Enqueue and drain the file-based runtime-event outbox lane.
    DrainRuntimeOutbox,
    /// Heal all network faults and schedule a full convergence sweep.
    HealNetwork,
}

// ---------------------------------------------------------------------------
// Simulated Authoritative Runtime Host + Faulty Transport Seam
// ---------------------------------------------------------------------------

trait ShipTransport {
    fn send_envelope(
        &mut self,
        lane: &str,
        wire_body: &[u8],
        encoding: StorageV2BodyEncoding,
        now_ms: u64,
    ) -> Result<StorageV2Receipt>;
}

#[derive(Clone, Debug)]
struct HostEpochState {
    provider: String,
    opaque_source_id: String,
    predecessor_epoch: Option<Uuid>,
    accepted_through: u64,
    ranges: Vec<(u64, u64)>,
    raw_bytes: Vec<u8>,
    envelopes: BTreeMap<String, StorageV2Receipt>,
    closed: bool,
}

#[derive(Default, Debug)]
struct SimRuntimeHost {
    epochs: BTreeMap<Uuid, HostEpochState>,
    commit_seq: u64,
    duplicate_replays: u64,
}

impl SimRuntimeHost {
    fn ingest(&mut self, envelope: &StorageV2Envelope) -> Result<StorageV2Receipt> {
        let epoch_id = Uuid::parse_str(&envelope.source_epoch)?;
        let predecessor = envelope
            .predecessor_source_epoch
            .as_deref()
            .map(Uuid::parse_str)
            .transpose()?;

        if let Some(existing) = self.epochs.get(&epoch_id) {
            if let Some(cached) = existing.envelopes.get(&envelope.expected_envelope_id) {
                self.duplicate_replays += 1;
                return Ok(cached.clone());
            }
            if existing.closed {
                return Err(StorageV2Conflict {
                    code: "source_epoch_conflict".to_string(),
                    message: "epoch is already closed".to_string(),
                    details: serde_json::json!({ "reason": "epoch_closed" }),
                    response_body: r#"{"detail":{"code":"source_epoch_conflict"}}"#.to_string(),
                }
                .into());
            }
            if envelope.range_start != existing.accepted_through {
                return Err(StorageV2Conflict {
                    code: "source_epoch_conflict".to_string(),
                    message: format!(
                        "range_start {} != accepted_through {}",
                        envelope.range_start, existing.accepted_through
                    ),
                    details: serde_json::json!({
                        "reason": "range_gap",
                        "accepted_through": existing.accepted_through,
                        "range_start": envelope.range_start,
                    }),
                    response_body: r#"{"detail":{"code":"source_epoch_conflict"}}"#.to_string(),
                }
                .into());
            }
        } else {
            if envelope.range_start != 0 {
                return Err(StorageV2Conflict {
                    code: "source_epoch_conflict".to_string(),
                    message: format!(
                        "new epoch {} must start at byte 0, got {}",
                        epoch_id, envelope.range_start
                    ),
                    details: serde_json::json!({ "reason": "nonzero_initial_range" }),
                    response_body: r#"{"detail":{"code":"source_epoch_conflict"}}"#.to_string(),
                }
                .into());
            }
            if let Some(pred) = predecessor {
                if let Some(pred_state) = self.epochs.get_mut(&pred) {
                    pred_state.closed = true;
                }
            }
            self.epochs.insert(
                epoch_id,
                HostEpochState {
                    provider: envelope.provider.clone(),
                    opaque_source_id: envelope.opaque_source_id.clone(),
                    predecessor_epoch: predecessor,
                    accepted_through: 0,
                    ranges: Vec::new(),
                    raw_bytes: Vec::new(),
                    envelopes: BTreeMap::new(),
                    closed: false,
                },
            );
        }

        let mut chunk = Vec::new();
        for record in &envelope.records {
            chunk.extend_from_slice(&record.bytes()?);
        }
        anyhow::ensure!(
            envelope.range_start + chunk.len() as u64 == envelope.range_end,
            "envelope record bytes ({}) do not match range {}..{}",
            chunk.len(),
            envelope.range_start,
            envelope.range_end
        );

        self.commit_seq += 1;
        let receipt = StorageV2Receipt {
            v: 2,
            envelope_id: envelope.expected_envelope_id.clone(),
            object_hash: hex_hash(Sha256::digest(&chunk).into()),
            commit_seq: self.commit_seq.to_string(),
            raw_state: "durable".to_string(),
            render_state: "ready".to_string(),
            media_state: "complete".to_string(),
            missing_media_hashes: Vec::new(),
        };

        let entry = self
            .epochs
            .get_mut(&epoch_id)
            .ok_or_else(|| anyhow!("epoch disappeared after insert"))?;
        entry.accepted_through = envelope.range_end;
        entry
            .ranges
            .push((envelope.range_start, envelope.range_end));
        entry.raw_bytes.extend_from_slice(&chunk);
        entry
            .envelopes
            .insert(envelope.expected_envelope_id.clone(), receipt.clone());
        Ok(receipt)
    }
}

#[derive(Clone, Copy, Debug)]
struct FaultWindow {
    start_ms: u64,
    end_ms: u64,
    kind: FaultWindowKind,
}

#[derive(Clone, Copy, Debug)]
enum FaultWindowKind {
    RateLimitStorm429,
    NetworkPartition,
    Transient5xxStorm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SimFaultBug {
    None,
    /// Simulated bug: deletes the pending envelope on HTTP 429 instead of
    /// retaining it for exact retry.
    DropPendingOn429,
    /// Simulated bug: advances durable cursor on an unacknowledged transport
    /// failure without a host receipt.
    AdvanceCursorPastUnacked,
}

#[derive(Clone, Debug)]
struct ScheduledDelayedAck {
    deliver_at_ms: u64,
    source_epoch: Uuid,
    envelope_id: String,
    range_start: u64,
    range_end: u64,
}

struct FaultySimTransport {
    host: SimRuntimeHost,
    rng: DetRng,
    windows: Vec<FaultWindow>,
    healed: bool,
    pending_delayed_acks: Vec<ScheduledDelayedAck>,
    stats: TransportFaultStats,
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
struct TransportFaultStats {
    attempts: u64,
    http_429: u64,
    http_5xx: u64,
    partitions: u64,
    timeout_after_commit: u64,
    duplicate_acks_scheduled: u64,
    accepted: u64,
}

impl FaultySimTransport {
    fn new(rng: DetRng, windows: Vec<FaultWindow>) -> Self {
        Self {
            host: SimRuntimeHost::default(),
            rng,
            windows,
            healed: false,
            pending_delayed_acks: Vec::new(),
            stats: TransportFaultStats::default(),
        }
    }

    fn active_window(&self, now_ms: u64) -> Option<FaultWindowKind> {
        if self.healed {
            return None;
        }
        self.windows
            .iter()
            .find(|w| now_ms >= w.start_ms && now_ms < w.end_ms)
            .map(|w| w.kind)
    }

    fn make_429(&mut self, lane: &str) -> anyhow::Error {
        self.stats.http_429 += 1;
        let retry_after_secs = self.rng.gen_range_u64(3, 90);
        let mut headers = HeaderMap::new();
        headers.insert(
            "Retry-After",
            HeaderValue::from_str(&retry_after_secs.to_string()).unwrap(),
        );
        let bp = parse_storage_v2_backpressure(429, &headers, "too many requests", lane)
            .expect("429 must parse as StorageV2Backpressure");
        bp.into()
    }

    fn make_5xx(&mut self, lane: &str) -> anyhow::Error {
        self.stats.http_5xx += 1;
        if self.rng.chance(1, 2) {
            let retry_after_secs = self.rng.gen_range_u64(2, 30);
            let mut headers = HeaderMap::new();
            headers.insert(
                "Retry-After",
                HeaderValue::from_str(&retry_after_secs.to_string()).unwrap(),
            );
            headers.insert(
                "X-Longhouse-Storage-Backpressure",
                HeaderValue::from_static("storage_lane_busy"),
            );
            let body = if self.rng.chance(1, 2) {
                r#"{"detail":{"code":"catalog_unavailable","message":"busy"}}"#
            } else {
                r#"{"code":"runtime_restarting"}"#
            };
            let bp = parse_storage_v2_backpressure(503, &headers, body, lane)
                .expect("503 backpressure must parse as StorageV2Backpressure");
            bp.into()
        } else {
            anyhow!("HTTP 502 Bad Gateway (simulated upstream transient error)")
        }
    }

    fn send_runtime_outbox_batch(&mut self, now_ms: u64) -> std::result::Result<(), JsonPostError> {
        if self.healed {
            return Ok(());
        }
        match self.active_window(now_ms) {
            Some(FaultWindowKind::NetworkPartition) => {
                Err(JsonPostError::Transport("connection reset".to_string()))
            }
            Some(FaultWindowKind::RateLimitStorm429) => Err(JsonPostError::Http {
                status: 429,
                body: "rate limited".to_string(),
                retry_after: Some(Duration::from_secs(self.rng.gen_range_u64(2, 15))),
            }),
            Some(FaultWindowKind::Transient5xxStorm) => Err(JsonPostError::Http {
                status: 503,
                body: "service unavailable".to_string(),
                retry_after: Some(Duration::from_secs(self.rng.gen_range_u64(1, 10))),
            }),
            None => {
                if self.rng.chance(1, 4) {
                    Err(JsonPostError::Transport("simulated timeout".to_string()))
                } else {
                    Ok(())
                }
            }
        }
    }
}

impl ShipTransport for FaultySimTransport {
    fn send_envelope(
        &mut self,
        lane: &str,
        wire_body: &[u8],
        encoding: StorageV2BodyEncoding,
        now_ms: u64,
    ) -> Result<StorageV2Receipt> {
        self.stats.attempts += 1;

        // Always validate the real wire framing produced by `wire_body_for_provider`.
        let raw_json = match encoding {
            StorageV2BodyEncoding::Zstd => decode_zstd(wire_body, "dst wire body")?,
            StorageV2BodyEncoding::Identity => wire_body.to_vec(),
        };
        let envelope: StorageV2Envelope = serde_json::from_slice(&raw_json)?;

        if !self.healed {
            match self.active_window(now_ms) {
                Some(FaultWindowKind::RateLimitStorm429) => {
                    if self.rng.chance(9, 10) {
                        return Err(self.make_429(lane));
                    }
                }
                Some(FaultWindowKind::NetworkPartition) => {
                    self.stats.partitions += 1;
                    return Err(anyhow!("connection reset by peer (network partition)"));
                }
                Some(FaultWindowKind::Transient5xxStorm) => {
                    if self.rng.chance(4, 5) {
                        return Err(self.make_5xx(lane));
                    }
                }
                None => {
                    // Ambient sporadic faults outside major storms.
                    let roll = self.rng.gen_range_u64(0, 99);
                    if roll < 15 {
                        return Err(self.make_429(lane));
                    } else if roll < 25 {
                        return Err(self.make_5xx(lane));
                    } else if roll < 32 {
                        self.stats.partitions += 1;
                        return Err(anyhow!("request timed out before reaching host"));
                    }
                }
            }
        }

        let receipt = self.host.ingest(&envelope)?;
        let epoch_id = Uuid::parse_str(&envelope.source_epoch)?;

        if !self.healed {
            // Timeout-after-commit: the server durably committed the envelope,
            // but the response is lost on the wire (and may also arrive late as
            // an out-of-order/duplicate ack!).
            if self.rng.chance(1, 5) {
                self.stats.timeout_after_commit += 1;
                if self.rng.chance(3, 4) {
                    let delay = self.rng.gen_range_u64(1_000, 90_000);
                    self.stats.duplicate_acks_scheduled += 1;
                    self.pending_delayed_acks.push(ScheduledDelayedAck {
                        deliver_at_ms: now_ms.saturating_add(delay),
                        source_epoch: epoch_id,
                        envelope_id: receipt.envelope_id.clone(),
                        range_start: envelope.range_start,
                        range_end: envelope.range_end,
                    });
                }
                return Err(anyhow!(
                    "response timed out after host commit (ambiguous at-least-once failure)"
                ));
            }
            // Occasional duplicate delayed ack even after a normal 200 OK.
            if self.rng.chance(1, 4) {
                let delay = self.rng.gen_range_u64(500, 60_000);
                self.stats.duplicate_acks_scheduled += 1;
                self.pending_delayed_acks.push(ScheduledDelayedAck {
                    deliver_at_ms: now_ms.saturating_add(delay),
                    source_epoch: epoch_id,
                    envelope_id: receipt.envelope_id.clone(),
                    range_start: envelope.range_start,
                    range_end: envelope.range_end,
                });
            }
        }

        self.stats.accepted += 1;
        Ok(receipt)
    }
}

// ---------------------------------------------------------------------------
// Simulation Runner & Deterministic Trace / Snapshot Model
// ---------------------------------------------------------------------------

struct SimSource {
    provider: &'static str,
    path: PathBuf,
    opaque_id: String,
    session_id: String,
    priority: WorkPriority,
    lane: &'static str,
    next_line_seq: usize,
    consecutive_failures: u32,
    next_allowed_ship_ms: u64,
    rotations_done: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedEpochRecord {
    epoch_ordinal: usize,
    predecessor_ordinal: Option<usize>,
    start_reason: String,
    durable_position: u64,
    ended: bool,
    has_pending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedHostEpochRecord {
    epoch_ordinal: usize,
    predecessor_ordinal: Option<usize>,
    accepted_through: u64,
    ranges: Vec<(u64, u64)>,
    raw_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SimReport {
    seed: u64,
    virtual_elapsed_ms: u64,
    trace: Vec<String>,
    db_state: Vec<Vec<NormalizedEpochRecord>>,
    host_state: Vec<Vec<NormalizedHostEpochRecord>>,
    fault_stats: TransportFaultStats,
    crash_restarts: u64,
    orphans_reaped: usize,
    duplicate_acks_delivered: u64,
    runtime_outbox_sent: u64,
    runtime_outbox_retries: u64,
}

fn capabilities_for_seed(seed: u64) -> StorageV2Capabilities {
    // Alternate zstd vs identity wire encoding across seeds to exercise both paths.
    let content_encodings = if seed.is_multiple_of(2) {
        vec!["zstd".to_string()]
    } else {
        Vec::new()
    };
    StorageV2Capabilities {
        protocol_version: 2,
        cutover: true,
        tenant_id: "tenant-dst".to_string(),
        machine_id: "sim-machine".to_string(),
        ingest_path: "/api/agents/storage/v2/envelopes".to_string(),
        max_wire_body_bytes: 12 * 1024 * 1024,
        max_raw_record_bytes: 4 * 1024 * 1024,
        max_records: 10_000,
        media_claim_path: "/api/agents/storage/v2/media/claims".to_string(),
        media_upload_path_template: "/api/agents/storage/v2/media/{sha256}".to_string(),
        max_media_bytes: 32 * 1024 * 1024,
        max_media_claims: 512,
        range_kinds: vec!["byte_offset".to_string(), "record_ordinal".to_string()],
        lanes: vec!["live".to_string(), "repair".to_string()],
        lane_header: "X-Longhouse-Storage-Lane".to_string(),
        envelope_content_encodings: content_encodings,
        envelope_record_encodings: vec!["utf8".to_string(), "base64".to_string()],
        source_resume_path: None,
        host_render: false,
        render_item_facts: false,
    }
}

fn make_transcript_line(
    provider: &str,
    source_idx: usize,
    seq: usize,
    payload_len: usize,
) -> Vec<u8> {
    let filler = "x".repeat(payload_len);
    let ts = format!(
        "2026-10-01T{:02}:{:02}:{:02}Z",
        (seq / 3600) % 24,
        (seq / 60) % 60,
        seq % 60
    );
    if provider == "codex" {
        format!(
            "{{\"type\":\"response_item\",\"timestamp\":\"{ts}\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"s{source_idx}-msg-{seq} {filler}\"}}]}}}}\n"
        )
        .into_bytes()
    } else {
        format!(
            "{{\"type\":\"user\",\"uuid\":\"s{source_idx}-u{seq}\",\"timestamp\":\"{ts}\",\"message\":{{\"content\":\"s{source_idx}-msg-{seq} {filler}\"}}}}\n"
        )
        .into_bytes()
    }
}

fn count_files_recursively(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total += count_files_recursively(&path);
        } else {
            total += 1;
        }
    }
    total
}

struct EpochOrdinalMap {
    map: BTreeMap<Uuid, usize>,
}

impl EpochOrdinalMap {
    fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    fn ordinal(&mut self, epoch: Uuid) -> usize {
        let next = self.map.len();
        *self.map.entry(epoch).or_insert(next)
    }

    fn get(&self, epoch: Uuid) -> Option<usize> {
        self.map.get(&epoch).copied()
    }
}

fn compute_retry_delay_ms(
    priority: WorkPriority,
    consecutive_failures: u32,
    error: &anyhow::Error,
    rng: &mut DetRng,
) -> u64 {
    let backpressure = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<StorageV2Backpressure>());
    let base = match backpressure {
        Some(bp) => {
            storage_v2_backpressure_retry_delay(priority, bp.retry_after, bp.restart_code.is_some())
        }
        None => {
            // Production base delay scaled by bounded exponential backoff (up to 120s
            // during prolonged network partitions).
            let exp = 1u32 << consecutive_failures.min(8);
            local_retry_delay(priority)
                .saturating_mul(exp)
                .min(Duration::from_secs(120))
        }
    };
    // Deterministic jitter in [0%, +25%] so storms spread cleanly while staying 100% repeatable.
    let base_ms = base.as_millis().min(u128::from(u64::MAX)) as u64;
    let jitter_cap = (base_ms / 4).max(50);
    let jitter_ms = rng.gen_range_u64(0, jitter_cap);
    base_ms.saturating_add(jitter_ms)
}

fn run_simulation(seed: u64, bug: SimFaultBug) -> Result<SimReport> {
    let mut rng = DetRng::new(seed);
    let transport_rng = DetRng::new(seed ^ 0xa5a5_5a5a_f00d_cafe);
    let mut clock = SimClock::new();

    let tempdir = TempDir::new()?;
    let db_path = tempdir.path().join("shipper.db");
    let runtime_outbox_dir = tempdir.path().join("runtime-outbox");
    let mut conn = open_db(Some(&db_path))?;
    let capabilities = capabilities_for_seed(seed);

    // Small batch ceiling forces multi-envelope shipping across every source.
    let max_batch_bytes = rng.gen_range_usize(1_200, 2_800);

    // Build 3 distinct sources (Claude live, Codex live, Claude repair/backlog).
    let source_specs: [(&str, WorkPriority, &str, &str); 3] = [
        (
            "claude",
            WorkPriority::Live,
            "live",
            "018f0c3a-7b2d-7f10-8a11-000000000001",
        ),
        (
            "codex",
            WorkPriority::Live,
            "live",
            "018f0c3a-7b2d-7f10-8a11-000000000002",
        ),
        (
            "claude",
            WorkPriority::Scan,
            "repair",
            "018f0c3a-7b2d-7f10-8a11-000000000003",
        ),
    ];

    let mut sources = Vec::with_capacity(source_specs.len());
    for (idx, (provider, priority, lane, session_id)) in source_specs.iter().enumerate() {
        let path = tempdir.path().join(format!("{session_id}.jsonl"));
        let mut initial_bytes = Vec::new();
        let initial_lines = rng.gen_range_usize(4, 10);
        for line_i in 0..initial_lines {
            let pad = rng.gen_range_usize(120, 260);
            initial_bytes.extend_from_slice(&make_transcript_line(provider, idx, line_i, pad));
        }
        std::fs::write(&path, &initial_bytes)?;
        let canonical = stable_source_path(&path);
        let opaque_id = opaque_source_id(&canonical.to_string_lossy());
        sources.push(SimSource {
            provider,
            path,
            opaque_id,
            session_id: (*session_id).to_string(),
            priority: *priority,
            lane,
            next_line_seq: initial_lines,
            consecutive_failures: 0,
            next_allowed_ship_ms: 0,
            rotations_done: 0,
        });
        clock.schedule_at(
            rng.gen_range_u64(0, 1_000),
            SimEvent::ShipSource { source_idx: idx },
        );
    }

    // Schedule multi-hour virtual fault windows (total chaos horizon: 3..=6 virtual hours).
    let chaos_horizon_ms = rng.gen_range_u64(3 * 3_600_000, 6 * 3_600_000);
    let storm1_start = rng.gen_range_u64(60_000, 600_000);
    let storm1_len = rng.gen_range_u64(15 * 60_000, 45 * 60_000);
    let part_start = storm1_start + storm1_len + rng.gen_range_u64(120_000, 900_000);
    let part_len = rng.gen_range_u64(20 * 60_000, 90 * 60_000);
    let storm2_start = part_start + part_len + rng.gen_range_u64(120_000, 600_000);
    let storm2_len = rng.gen_range_u64(10 * 60_000, 40 * 60_000);

    let windows = vec![
        FaultWindow {
            start_ms: storm1_start,
            end_ms: storm1_start + storm1_len,
            kind: FaultWindowKind::RateLimitStorm429,
        },
        FaultWindow {
            start_ms: part_start,
            end_ms: part_start + part_len,
            kind: FaultWindowKind::NetworkPartition,
        },
        FaultWindow {
            start_ms: storm2_start,
            end_ms: storm2_start + storm2_len,
            kind: FaultWindowKind::Transient5xxStorm,
        },
    ];
    let mut transport = FaultySimTransport::new(transport_rng, windows);

    // Schedule source growths, epoch rotations (truncation + replacement),
    // crash-restarts, and runtime-event outbox drains across the chaos horizon.
    let growth_events = rng.gen_range_usize(12, 24);
    for _ in 0..growth_events {
        let at_ms = rng.gen_range_u64(5_000, chaos_horizon_ms - 60_000);
        let source_idx = rng.gen_range_usize(0, sources.len() - 1);
        let lines = rng.gen_range_usize(2, 8);
        clock.schedule_at(at_ms, SimEvent::GrowSource { source_idx, lines });
    }

    let rotation_events = rng.gen_range_usize(3, 6);
    for r in 0..rotation_events {
        let at_ms = rng.gen_range_u64(120_000, chaos_horizon_ms - 120_000);
        let source_idx = r % sources.len();
        let replace = rng.chance(1, 2);
        clock.schedule_at(
            at_ms,
            SimEvent::RotateSource {
                source_idx,
                replace,
            },
        );
    }

    let crash_events = rng.gen_range_usize(3, 6);
    for _ in 0..crash_events {
        let at_ms = rng.gen_range_u64(30_000, chaos_horizon_ms - 30_000);
        let plant_orphan = rng.chance(2, 3);
        clock.schedule_at(at_ms, SimEvent::CrashRestart { plant_orphan });
    }

    // Seed real runtime-event outbox files and schedule periodic drains.
    let runtime_events_total = rng.gen_range_usize(6, 14);
    let mut runtime_outbox_pending: Vec<PathBuf> = Vec::new();
    let mut runtime_outbox_failures: u32 = 0;
    let mut runtime_outbox_sent: u64 = 0;
    let mut runtime_outbox_retries: u64 = 0;
    for i in 0..runtime_events_total {
        let event = serde_json::json!({
            "kind": "phase_signal",
            "session_id": sources[i % sources.len()].session_id,
            "provider": sources[i % sources.len()].provider,
            "phase": "thinking",
            "seq": i,
        });
        assert!(outbox::enqueue_runtime_event_for_handoff(
            &runtime_outbox_dir,
            &event
        )?);
    }
    for entry in std::fs::read_dir(&runtime_outbox_dir)?.flatten() {
        if entry.path().extension().and_then(|s| s.to_str()) == Some("json") {
            runtime_outbox_pending.push(entry.path());
        }
    }
    runtime_outbox_pending.sort();
    clock.schedule_at(10_000, SimEvent::DrainRuntimeOutbox);

    // Schedule network healing at the end of the chaos horizon.
    clock.schedule_at(chaos_horizon_ms, SimEvent::HealNetwork);

    let mut epochs = EpochOrdinalMap::new();
    let mut trace = Vec::new();
    let mut crash_restarts: u64 = 0;
    let mut orphans_reaped: usize = 0;
    let mut duplicate_acks_delivered: u64 = 0;

    let max_events = 25_000usize;
    let mut processed = 0usize;

    while let Some(event) = clock.pop_next() {
        processed += 1;
        anyhow::ensure!(
            processed <= max_events,
            "seed {seed}: simulation exceeded {max_events} events without converging"
        );
        let now_ms = clock.now_ms();

        match event {
            SimEvent::GrowSource { source_idx, lines } => {
                let src = &mut sources[source_idx];
                let mut file = OpenOptions::new().append(true).open(&src.path)?;
                let mut added = 0usize;
                for _ in 0..lines {
                    let pad = rng.gen_range_usize(100, 280);
                    let line =
                        make_transcript_line(src.provider, source_idx, src.next_line_seq, pad);
                    src.next_line_seq += 1;
                    file.write_all(&line)?;
                    added += line.len();
                }
                file.flush()?;
                trace.push(format!(
                    "t={now_ms} grow s={source_idx} lines={lines} bytes={added}"
                ));
                let wake_at = now_ms.max(src.next_allowed_ship_ms);
                clock.schedule_at(wake_at, SimEvent::ShipSource { source_idx });
            }

            SimEvent::RotateSource {
                source_idx,
                replace,
            } => {
                let src = &mut sources[source_idx];
                let current_len = std::fs::metadata(&src.path)?.len();
                let mut new_bytes = Vec::new();
                let line_count = if replace {
                    rng.gen_range_usize(3, 7)
                } else {
                    1
                };
                for _ in 0..line_count {
                    // For truncation, guarantee strictly shorter file length so
                    // `source_epoch::observe_file` deterministically rotates.
                    let pad = if replace {
                        rng.gen_range_usize(120, 220)
                    } else {
                        16
                    };
                    let line =
                        make_transcript_line(src.provider, source_idx, src.next_line_seq, pad);
                    src.next_line_seq += 1;
                    new_bytes.extend_from_slice(&line);
                }

                let actually_replaced = if replace || new_bytes.len() as u64 >= current_len {
                    // Write to a sibling temp file while the old file exists so
                    // the OS assigns a strictly distinct inode before rename.
                    let tmp = src.path.with_extension("jsonl.rotate");
                    std::fs::write(&tmp, &new_bytes)?;
                    std::fs::rename(&tmp, &src.path)?;
                    true
                } else {
                    std::fs::write(&src.path, &new_bytes)?;
                    false
                };
                src.rotations_done += 1;
                trace.push(format!(
                    "t={now_ms} rotate s={source_idx} mode={} len={}",
                    if actually_replaced {
                        "replace"
                    } else {
                        "truncate"
                    },
                    new_bytes.len()
                ));
                let wake_at = now_ms.max(src.next_allowed_ship_ms);
                clock.schedule_at(wake_at, SimEvent::ShipSource { source_idx });
            }

            SimEvent::ShipSource { source_idx } => {
                if now_ms < sources[source_idx].next_allowed_ship_ms {
                    continue;
                }
                let prepared = prepare_next_envelope_with_limit(
                    &mut conn,
                    &capabilities,
                    &sources[source_idx].path,
                    sources[source_idx].provider,
                    Some(&sources[source_idx].session_id),
                    max_batch_bytes,
                )?;
                let Some(prepared) = prepared else {
                    sources[source_idx].consecutive_failures = 0;
                    continue;
                };

                let epoch_ord = epochs.ordinal(prepared.source_epoch);
                let lane = sources[source_idx].lane;
                let encoding = capabilities.envelope_body_encoding();
                let ship_result = ship_prepared_with_transport(
                    &mut conn,
                    &capabilities,
                    &prepared,
                    lane,
                    |send_lane, _pending, wire_body| {
                        transport.send_envelope(send_lane, wire_body, encoding, now_ms)
                    },
                );

                // Schedule any delayed/duplicate acks produced by the transport.
                for delayed in transport.pending_delayed_acks.drain(..) {
                    clock.schedule_at(
                        delayed.deliver_at_ms,
                        SimEvent::DelayedAck {
                            source_idx,
                            source_epoch: delayed.source_epoch,
                            envelope_id: delayed.envelope_id,
                            range_start: delayed.range_start,
                            range_end: delayed.range_end,
                        },
                    );
                }

                match ship_result {
                    Ok(outcome) => {
                        sources[source_idx].consecutive_failures = 0;
                        trace.push(format!(
                            "t={now_ms} ack s={source_idx} e={epoch_ord} range={}..{} more={}",
                            prepared.range_start, prepared.range_end, outcome.has_more
                        ));
                        // Always re-probe once so post-retry or post-rotation
                        // bytes are picked up immediately without stalling.
                        clock.schedule_after(
                            if outcome.has_more { 50 } else { 100 },
                            SimEvent::ShipSource { source_idx },
                        );
                    }
                    Err(error) => {
                        // A storage-v2 conflict (range gap / closed epoch) means
                        // cursor/contiguity invariants were violated; fail fast.
                        if error
                            .chain()
                            .any(|c| c.downcast_ref::<StorageV2Conflict>().is_some())
                        {
                            return Err(error);
                        }
                        let is_429 = error
                            .chain()
                            .find_map(|c| c.downcast_ref::<StorageV2Backpressure>())
                            .is_some_and(|bp| bp.reason == "rate_limited");

                        // Negative-control fault injection modes.
                        if bug == SimFaultBug::DropPendingOn429 && is_429 {
                            // Buggy shipper deletes pending envelope AND skips cursor past it.
                            pending_source_envelope::acknowledge_and_delete(
                                &mut conn,
                                prepared.source_epoch,
                                &prepared.envelope.expected_envelope_id,
                                prepared.range_start,
                                prepared.range_end,
                            )?;
                            sources[source_idx].consecutive_failures = 0;
                            clock.schedule_after(50, SimEvent::ShipSource { source_idx });
                            continue;
                        }
                        if bug == SimFaultBug::AdvanceCursorPastUnacked {
                            // Buggy shipper advances the durable cursor without a receipt.
                            conn.execute(
                                "UPDATE source_epoch_lane_state SET last_position = ?1 WHERE source_epoch = ?2 AND lane = 'durable'",
                                rusqlite::params![
                                    i64::try_from(prepared.range_end)?,
                                    prepared.source_epoch.to_string(),
                                ],
                            )?;
                            conn.execute(
                                "DELETE FROM pending_source_envelope WHERE source_epoch = ?1",
                                [prepared.source_epoch.to_string()],
                            )?;
                            sources[source_idx].consecutive_failures = 0;
                            clock.schedule_after(50, SimEvent::ShipSource { source_idx });
                            continue;
                        }

                        sources[source_idx].consecutive_failures =
                            sources[source_idx].consecutive_failures.saturating_add(1);
                        let delay_ms = compute_retry_delay_ms(
                            sources[source_idx].priority,
                            sources[source_idx].consecutive_failures,
                            &error,
                            &mut rng,
                        );
                        sources[source_idx].next_allowed_ship_ms = now_ms.saturating_add(delay_ms);
                        let kind = if is_429 {
                            "429"
                        } else if error
                            .chain()
                            .any(|c| c.downcast_ref::<StorageV2Backpressure>().is_some())
                        {
                            "503_bp"
                        } else {
                            "err"
                        };
                        trace.push(format!(
                            "t={now_ms} retry s={source_idx} e={epoch_ord} range={}..{} kind={kind} delay_ms={delay_ms}",
                            prepared.range_start, prepared.range_end
                        ));
                        clock.schedule_at(
                            sources[source_idx].next_allowed_ship_ms,
                            SimEvent::ShipSource { source_idx },
                        );
                    }
                }
            }

            SimEvent::DelayedAck {
                source_idx,
                source_epoch,
                envelope_id,
                range_start,
                range_end,
            } => {
                duplicate_acks_delivered += 1;
                let epoch_ord = epochs.ordinal(source_epoch);
                let outcome = pending_source_envelope::acknowledge_and_delete(
                    &mut conn,
                    source_epoch,
                    &envelope_id,
                    range_start,
                    range_end,
                );
                let tag = match outcome {
                    Ok(()) => {
                        // A delayed ack may have retired a pending row; schedule
                        // next ship so remaining bytes continue promptly.
                        let wake = now_ms.max(sources[source_idx].next_allowed_ship_ms);
                        clock.schedule_at(wake, SimEvent::ShipSource { source_idx });
                        "idempotent_ok"
                    }
                    Err(_) => "stale_ignored",
                };
                trace.push(format!(
                    "t={now_ms} delayed_ack s={source_idx} e={epoch_ord} range={range_start}..{range_end} result={tag}"
                ));
            }

            SimEvent::CrashRestart { plant_orphan } => {
                crash_restarts += 1;
                // Abruptly drop SQLite connection (simulating process crash).
                drop(conn);

                if plant_orphan {
                    let root = payload_store::root_for_db(&db_path);
                    let orphan_bytes = format!("orphan-seed-{seed}-crash-{crash_restarts}");
                    payload_store::seal(&root, orphan_bytes.as_bytes())?;
                }

                // Reopen SQLite DB and run the real daemon startup recovery sequence.
                conn = open_db(Some(&db_path))?;
                let sweep = pending_source_envelope::reconcile_frozen_payloads(&conn)?;
                anyhow::ensure!(
                    sweep.missing_blocked == 0 && sweep.missing_cleared == 0,
                    "seed {seed}: restart found missing payloads (blocked={}, cleared={})",
                    sweep.missing_blocked,
                    sweep.missing_cleared
                );
                orphans_reaped += sweep.orphans_removed;
                let _ = pending_source_envelope::wake_blocked_for_new_engine(&conn)?;
                let retry_paths = pending_source_envelope::retry_paths(&conn)?;

                // Reset transient in-memory backoff on fresh process start and
                // wake every pending retry path plus active sources.
                for src in &mut sources {
                    src.consecutive_failures = 0;
                    src.next_allowed_ship_ms = now_ms;
                }
                for (idx, src) in sources.iter().enumerate() {
                    let canonical_text = stable_source_path(&src.path);
                    let canonical_text = canonical_text.to_string_lossy();
                    let has_retry = retry_paths
                        .iter()
                        .any(|rp| rp.source_path == canonical_text)
                        || pending_source_envelope::load_for_source(
                            &conn,
                            src.provider,
                            &src.opaque_id,
                        )?
                        .is_some();
                    let delay = if has_retry { 100 } else { 250 };
                    clock.schedule_after(delay, SimEvent::ShipSource { source_idx: idx });
                }
                trace.push(format!(
                    "t={now_ms} restart count={crash_restarts} orphans_reaped={} retry_paths={}",
                    sweep.orphans_removed,
                    retry_paths.len()
                ));
            }

            SimEvent::DrainRuntimeOutbox => {
                if runtime_outbox_pending.is_empty() {
                    continue;
                }
                match transport.send_runtime_outbox_batch(now_ms) {
                    Ok(()) => {
                        let delivered = runtime_outbox_pending.len() as u64;
                        for path in runtime_outbox_pending.drain(..) {
                            let _ = std::fs::remove_file(path);
                        }
                        runtime_outbox_sent += delivered;
                        runtime_outbox_failures = 0;
                        trace.push(format!("t={now_ms} runtime_outbox sent={delivered}"));
                    }
                    Err(err) => {
                        // Production classification: 429/5xx/transport are NEVER permanent.
                        anyhow::ensure!(
                            err.permanent_status_code().is_none(),
                            "transient runtime outbox error misclassified as permanent: {err}"
                        );
                        runtime_outbox_failures = runtime_outbox_failures.saturating_add(1);
                        runtime_outbox_retries += 1;
                        let backoff_mult = 1u32 << runtime_outbox_failures.min(4);
                        let base = LIVE_LOCAL_RETRY_DELAY
                            .saturating_mul(backoff_mult)
                            .min(Duration::from_secs(LOCAL_RETRY_DELAY_SECS));
                        let delay = err.retry_after().map_or(base, |ra| ra.max(base));
                        let delay_ms = delay.as_millis() as u64;
                        trace.push(format!(
                            "t={now_ms} runtime_outbox retry failures={runtime_outbox_failures} delay_ms={delay_ms}"
                        ));
                        clock.schedule_after(delay_ms, SimEvent::DrainRuntimeOutbox);
                    }
                }
            }

            SimEvent::HealNetwork => {
                transport.healed = true;
                trace.push(format!("t={now_ms} heal_network"));
                for (idx, src) in sources.iter_mut().enumerate() {
                    src.consecutive_failures = 0;
                    src.next_allowed_ship_ms = now_ms;
                    clock.schedule_at(now_ms, SimEvent::ShipSource { source_idx: idx });
                }
                if !runtime_outbox_pending.is_empty() {
                    clock.schedule_at(now_ms, SimEvent::DrainRuntimeOutbox);
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Post-convergence invariant verification
    // -----------------------------------------------------------------------

    // 1. Virtual-time coverage check: hours of simulated time executed.
    anyhow::ensure!(
        clock.now_ms() >= 3 * 3_600_000,
        "seed {seed}: virtual clock only reached {} ms",
        clock.now_ms()
    );

    // 2. Runtime outbox fully drained with zero files left on disk.
    anyhow::ensure!(
        runtime_outbox_pending.is_empty() && count_files_recursively(&runtime_outbox_dir) == 0,
        "seed {seed}: runtime outbox did not converge cleanly"
    );

    // 3. Durable pending outbox must be completely empty after healing.
    let remaining_pending = pending_source_envelope::count(&conn)?;
    anyhow::ensure!(
        remaining_pending == 0,
        "seed {seed}: {remaining_pending} pending envelopes remain after heal"
    );

    // 4. Clean storage hygiene: zero leaked orphan payload blobs on disk.
    let final_sweep = pending_source_envelope::reconcile_frozen_payloads(&conn)?;
    anyhow::ensure!(
        final_sweep.missing_blocked == 0 && final_sweep.missing_cleared == 0,
        "seed {seed}: missing payloads at final sweep (blocked={}, cleared={})",
        final_sweep.missing_blocked,
        final_sweep.missing_cleared
    );
    let payload_root = payload_store::root_for_db(&db_path);
    let remaining_payload_files = count_files_recursively(&payload_root);
    anyhow::ensure!(
        remaining_payload_files == 0,
        "seed {seed}: {remaining_payload_files} leaked payload files remain under {}",
        payload_root.display()
    );

    // 5. Durability, ordering, contiguity, and byte-for-byte fidelity across
    //    every source and every epoch.
    let mut db_state = Vec::with_capacity(sources.len());
    let mut host_state = Vec::with_capacity(sources.len());

    for (idx, src) in sources.iter().enumerate() {
        let active_epoch = source_epoch::active_source_epoch(&conn, src.provider, &src.opaque_id)?
            .ok_or_else(|| anyhow!("seed {seed}: source {idx} has no active epoch"))?;
        let active_cursor = source_epoch::lane_position(&conn, active_epoch, SourceLane::Durable)?;
        let disk_bytes = std::fs::read(&src.path)?;

        anyhow::ensure!(
            active_cursor == disk_bytes.len() as u64,
            "seed {seed}: source {idx} durable cursor {} != disk length {}",
            active_cursor,
            disk_bytes.len()
        );

        let host_active = transport.host.epochs.get(&active_epoch).ok_or_else(|| {
            anyhow!(
                "seed {seed}: source {idx} active epoch {active_epoch} missing on host (cursor={active_cursor}, disk={})",
                disk_bytes.len()
            )
        })?;
        anyhow::ensure!(
            host_active.accepted_through == disk_bytes.len() as u64,
            "seed {seed}: source {idx} host accepted_through {} != disk length {}",
            host_active.accepted_through,
            disk_bytes.len()
        );
        anyhow::ensure!(
            host_active.raw_bytes == disk_bytes,
            "seed {seed}: source {idx} host bytes ({} B) != disk bytes ({} B)",
            host_active.raw_bytes.len(),
            disk_bytes.len()
        );

        // Verify contiguity (zero gaps, zero overlaps) on EVERY epoch of this source.
        let mut stmt = conn.prepare(
            "SELECT r.source_epoch, r.predecessor_epoch, r.start_reason,
                    COALESCE(l.last_position, 0), r.ended_at IS NOT NULL,
                    EXISTS(SELECT 1 FROM pending_source_envelope p WHERE p.source_epoch = r.source_epoch)
             FROM source_epoch_registry r
             LEFT JOIN source_epoch_lane_state l
               ON l.source_epoch = r.source_epoch AND l.lane = 'durable'
             WHERE r.provider = ?1 AND r.opaque_source_id = ?2
             ORDER BY r.rowid ASC",
        )?;
        let rows = stmt
            .query_map(rusqlite::params![src.provider, src.opaque_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, bool>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        let mut source_db_epochs = Vec::new();
        let mut source_host_epochs = Vec::new();
        let mut seen_host_epochs = BTreeSet::new();

        for (epoch_str, pred_str, reason, pos, ended, has_pending) in rows {
            let epoch_uuid = Uuid::parse_str(&epoch_str)?;
            let epoch_ord = epochs.ordinal(epoch_uuid);
            let pred_ord = pred_str
                .as_deref()
                .map(|s| Uuid::parse_str(s).map(|u| epochs.ordinal(u)))
                .transpose()?;
            let pos = u64::try_from(pos)?;

            source_db_epochs.push(NormalizedEpochRecord {
                epoch_ordinal: epoch_ord,
                predecessor_ordinal: pred_ord,
                start_reason: reason,
                durable_position: pos,
                ended,
                has_pending,
            });

            if let Some(host_epoch) = transport.host.epochs.get(&epoch_uuid) {
                seen_host_epochs.insert(epoch_uuid);
                // Every accepted range must form an exact contiguous chain from 0.
                let mut expected_start = 0u64;
                for &(start, end) in &host_epoch.ranges {
                    anyhow::ensure!(
                        start == expected_start && end > start,
                        "seed {seed}: source {idx} epoch {epoch_ord} non-contiguous range {start}..{end} (expected start {expected_start})"
                    );
                    expected_start = end;
                }
                anyhow::ensure!(
                    expected_start == host_epoch.accepted_through,
                    "seed {seed}: source {idx} epoch {epoch_ord} range sum {expected_start} != accepted_through {}",
                    host_epoch.accepted_through
                );
                // Local cursor must never exceed what the host durably committed.
                anyhow::ensure!(
                    pos <= host_epoch.accepted_through,
                    "seed {seed}: source {idx} epoch {epoch_ord} cursor {pos} advanced past host accepted_through {}",
                    host_epoch.accepted_through
                );
                source_host_epochs.push(NormalizedHostEpochRecord {
                    epoch_ordinal: epoch_ord,
                    predecessor_ordinal: host_epoch.predecessor_epoch.and_then(|u| epochs.get(u)),
                    accepted_through: host_epoch.accepted_through,
                    ranges: host_epoch.ranges.clone(),
                    raw_sha256: hex_hash(Sha256::digest(&host_epoch.raw_bytes).into()),
                });
            } else {
                // An epoch absent from host must have durable cursor 0 (never falsely acked).
                anyhow::ensure!(
                    pos == 0,
                    "seed {seed}: source {idx} epoch {epoch_ord} has durable cursor {pos} but host never received it"
                );
            }
        }

        // Verify host has no phantom epochs for this source outside SQLite registry.
        for (&host_epoch_uuid, host_epoch) in &transport.host.epochs {
            if host_epoch.provider == src.provider && host_epoch.opaque_source_id == src.opaque_id {
                anyhow::ensure!(
                    seen_host_epochs.contains(&host_epoch_uuid),
                    "seed {seed}: host holds untracked epoch {host_epoch_uuid} for source {idx}"
                );
            }
        }

        db_state.push(source_db_epochs);
        host_state.push(source_host_epochs);
    }

    Ok(SimReport {
        seed,
        virtual_elapsed_ms: clock.now_ms(),
        trace,
        db_state,
        host_state,
        fault_stats: transport.stats,
        crash_restarts,
        orphans_reaped,
        duplicate_acks_delivered,
        runtime_outbox_sent,
        runtime_outbox_retries,
    })
}

// ---------------------------------------------------------------------------
// Seeded Deterministic Simulation Test Suite
// ---------------------------------------------------------------------------

#[test]
fn shipper_dst_64_seeds_converge_under_storms_partitions_rotations_and_crashes() {
    let wall_started = Instant::now();
    let mut total_virtual_ms: u64 = 0;
    let mut total_429s: u64 = 0;
    let mut total_5xx: u64 = 0;
    let mut total_partitions: u64 = 0;
    let mut total_timeouts_after_commit: u64 = 0;
    let mut total_dup_acks: u64 = 0;
    let mut total_restarts: u64 = 0;
    let mut total_orphans_reaped: usize = 0;
    let mut total_runtime_outbox_sent: u64 = 0;

    for seed in 1..=64u64 {
        let report = run_simulation(seed, SimFaultBug::None)
            .unwrap_or_else(|err| panic!("DST invariant failed for seed {seed}: {err:#}"));
        total_virtual_ms += report.virtual_elapsed_ms;
        total_429s += report.fault_stats.http_429;
        total_5xx += report.fault_stats.http_5xx;
        total_partitions += report.fault_stats.partitions;
        total_timeouts_after_commit += report.fault_stats.timeout_after_commit;
        total_dup_acks += report.duplicate_acks_delivered;
        total_restarts += report.crash_restarts;
        total_orphans_reaped += report.orphans_reaped;
        total_runtime_outbox_sent += report.runtime_outbox_sent;
    }

    let wall_ms = wall_started.elapsed().as_millis();
    let virtual_hours = total_virtual_ms as f64 / 3_600_000.0;

    // Prove every fault class actually fired across the 64-seed campaign.
    assert!(
        virtual_hours >= 200.0,
        "expected >= 200 simulated hours across 64 seeds, got {virtual_hours:.1}h"
    );
    assert!(
        total_429s > 100,
        "expected heavy 429 storm coverage, got {total_429s}"
    );
    assert!(
        total_5xx > 50,
        "expected 5xx storm coverage, got {total_5xx}"
    );
    assert!(
        total_partitions > 50,
        "expected network partition coverage, got {total_partitions}"
    );
    assert!(
        total_timeouts_after_commit > 20,
        "expected timeout-after-commit coverage, got {total_timeouts_after_commit}"
    );
    assert!(
        total_dup_acks > 20,
        "expected duplicate/out-of-order ack coverage, got {total_dup_acks}"
    );
    assert!(
        total_restarts >= 192,
        "expected crash-restart coverage, got {total_restarts}"
    );
    assert!(
        total_orphans_reaped > 50,
        "expected orphan payload reaping coverage, got {total_orphans_reaped}"
    );
    assert!(
        total_runtime_outbox_sent >= 384,
        "expected runtime-event outbox drain coverage, got {total_runtime_outbox_sent}"
    );
    // Virtual-time execution guarantee: 200+ simulated hours must run in seconds,
    // not real time (zero sleeps).
    assert!(
        wall_ms < 60_000,
        "64-seed DST took {wall_ms}ms wall time (expected fast virtual-time execution)"
    );
    eprintln!(
        "shipper_dst: 64 seeds OK | virtual={virtual_hours:.1}h in {wall_ms}ms wall | \
         429={total_429s} 5xx={total_5xx} part={total_partitions} \
         ambiguous_commit={total_timeouts_after_commit} dup_acks={total_dup_acks} \
         restarts={total_restarts} orphans_reaped={total_orphans_reaped} \
         runtime_outbox_sent={total_runtime_outbox_sent}"
    );
}

#[test]
fn shipper_dst_is_100_percent_seed_deterministic() {
    for seed in [7u64, 42, 1337, 9001] {
        let run_a = run_simulation(seed, SimFaultBug::None).expect("first run");
        let run_b = run_simulation(seed, SimFaultBug::None).expect("second run");

        assert_eq!(
            run_a.virtual_elapsed_ms, run_b.virtual_elapsed_ms,
            "seed {seed}: virtual clock diverged"
        );
        assert_eq!(
            run_a.trace, run_b.trace,
            "seed {seed}: simulation event log must be byte-identical across runs"
        );
        assert_eq!(
            run_a.db_state, run_b.db_state,
            "seed {seed}: final DB state must be identical across runs"
        );
        assert_eq!(
            run_a.host_state, run_b.host_state,
            "seed {seed}: final host state must be identical across runs"
        );
        assert_eq!(
            run_a.fault_stats, run_b.fault_stats,
            "seed {seed}: fault counts must be identical across runs"
        );
    }
}

#[test]
fn shipper_dst_negative_control_catches_dropped_envelope_on_429() {
    let mut caught = 0usize;
    for seed in 1..=8u64 {
        if let Err(err) = run_simulation(seed, SimFaultBug::DropPendingOn429) {
            let msg = format!("{err:#}");
            assert!(
                msg.contains("conflict")
                    || msg.contains("range_start")
                    || msg.contains("accepted_through")
                    || msg.contains("host bytes")
                    || msg.contains("missing on host")
                    || msg.contains("durable cursor"),
                "unexpected failure shape for DropPendingOn429 on seed {seed}: {msg}"
            );
            caught += 1;
        }
    }
    assert!(
        caught >= 6,
        "negative control must reliably catch DropPendingOn429 (caught {caught}/8)"
    );
}

#[test]
fn shipper_dst_negative_control_catches_cursor_advance_past_unacked_range() {
    let mut caught = 0usize;
    for seed in 1..=8u64 {
        if let Err(err) = run_simulation(seed, SimFaultBug::AdvanceCursorPastUnacked) {
            let msg = format!("{err:#}");
            assert!(
                msg.contains("conflict")
                    || msg.contains("range_start")
                    || msg.contains("accepted_through")
                    || msg.contains("host bytes")
                    || msg.contains("missing on host")
                    || msg.contains("durable cursor"),
                "unexpected failure shape for AdvanceCursorPastUnacked on seed {seed}: {msg}"
            );
            caught += 1;
        }
    }
    assert!(
        caught >= 6,
        "negative control must reliably catch AdvanceCursorPastUnacked (caught {caught}/8)"
    );
}
