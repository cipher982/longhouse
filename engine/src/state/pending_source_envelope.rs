//! Durable storage-v2 write intent.
//!
//! The provider source is mutable. Once an envelope is prepared, this row is
//! the retry authority until the Runtime Host returns its exact receipt.
//!
//! Why the intent is frozen (an incident, July 2026). The agent used to keep
//! only a cursor and rebuild each envelope from the current provider file on
//! every attempt. The agent posted `[0, A)`, the host committed it, the
//! response was lost and the cursor stayed 0; the provider then appended to
//! `B > A`; the agent rebuilt `[0, B)`, a new identity overlapping the old one,
//! and the host correctly answered `source_epoch_conflict` on every retry,
//! forever. A Codex epoch accepted `[0, 264055)` while the cursor stayed 0 and
//! every retry posted `[0, 1183514)`. No network retry heals that: a
//! distributed write intent must be immutable before it crosses the network.
//!
//! Non-loss: every provider raw record inside the capture boundary is, at every
//! instant, in at least one of the provider source at or beyond the cursor, this
//! outbox (prepared, unacknowledged), or the Runtime Host proven by a validated
//! receipt. Rules that keep it true:
//!
//! - Freeze before send: the exact zstd request body is committed before the
//!   first attempt, and retries resend those bytes without rereading the
//!   source. The whole body is frozen, not range metadata, because the source
//!   may change or vanish; the body is the compatibility boundary.
//! - One pending intent per source epoch: the table's primary key. That also
//!   serializes a daemon and a manual `ship` sharing one state database, so no
//!   shipping lease is needed. Provider growth after preparation goes in the
//!   next intent only.
//! - Acknowledge only on a validated receipt for that envelope identity and
//!   only if the cursor still equals `range_start`; the cursor advance and the
//!   row delete are one transaction (`acknowledge_and_delete`).
//! - Never advance the cursor to the host's `accepted_through`. Reconcile only
//!   across contiguous hosted ranges whose identities recompute from exact
//!   local or persisted bytes (`reconcile_proven_prefix`, compare-and-swap on
//!   the old cursor); anything unproven (a gap, missing local bytes, one
//!   changed byte) quarantines the source with its evidence. For the incident
//!   epoch that meant advancing to exactly 264055. Skipping unproven bytes to
//!   turn health green is not allowed.
//! - `source_epoch_conflict` is a coherence problem, not a transport error: one
//!   bounded reconciliation, then `quarantine`, and a quarantined source holds
//!   no live scheduler slot. A pending row is never evicted before
//!   acknowledgement except by an explicit, evidence-preserving operator action.
//! - Raw durability is independent of rendering: parser, title and media
//!   changes cannot alter a frozen identity, and render success never gates
//!   acknowledgement. The live preview path is separate and may be lossy.
//!
//! No external queue (Kafka, Redis) and no mirroring of the provider's own
//! filesystem or SQLite layout: the provider log plus this table is the queue.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::path::Path;
use uuid::Uuid;

// Keep a small text update in the same WAL commit as its retry cursor.
// Bound both one row and the entire working set to avoid turning the
// shipper database back into a large payload store during an outage.
const MAX_INLINE_ENVELOPE_BYTES: u64 = 2048;
const MAX_INLINE_OUTBOX_BYTES: u64 = 256 * 1024;

// Media bytes ride this outbox on purpose and count against the same cap as
// request bodies. Spooling only hashes would save transient space but lose
// retry-from-retained-bytes once the transcript changed or went away. Revisit
// only if this budget is the observed constraint.
const MAX_PENDING_OUTBOX_BYTES: u64 = 1024 * 1024 * 1024;

/// Identify a superseded request body without storing it.
///
/// These rows are an audit trail: they record that one exact body replaced
/// another, and why. Nothing in production ever reads the bodies back — the
/// only `SELECT`s are in tests — but each row stored both in full, at roughly
/// 2.4MB a row. 539 rows had accumulated to 1.29GB, second only to the Cursor
/// store in a 9.7GB local database.
///
/// A digest keeps the property the audit trail actually needs: you can still
/// prove which body was replaced by which. It does not let you reconstruct
/// them, which nothing asks to do.
pub(crate) fn body_digest(body: &[u8]) -> String {
    crate::state::payload_store::hash_bytes(body)
}

fn pending_outbox_has_capacity(current_bytes: u64, candidate_bytes: u64, byte_limit: u64) -> bool {
    current_bytes.saturating_add(candidate_bytes) <= byte_limit
}

fn retained_envelope_bytes(conn: &Connection) -> Result<u64> {
    let bytes: i64 = conn.query_row(
        "SELECT COALESCE(SUM(COALESCE(request_body_len, length(request_body_zstd))
                                 + COALESCE(media_objects_len, length(media_objects_zstd))), 0)
         FROM pending_source_envelope",
        [],
        |row| row.get(0),
    )?;
    u64::try_from(bytes).context("pending outbox size is negative")
}

// A large file-backed upload must not push unrelated tiny tails onto disk.
// Usually even the entire queue fits, so only scan again during a backlog.
fn inline_capacity(conn: &Connection, total: u64, incoming: u64) -> Result<bool> {
    if pending_outbox_has_capacity(total, incoming, MAX_INLINE_OUTBOX_BYTES) {
        return Ok(true);
    }
    let inline: u64 = conn.query_row(
        "SELECT COALESCE(SUM(length(request_body_zstd) + length(media_objects_zstd)), 0)
         FROM pending_source_envelope",
        [],
        |row| row.get(0),
    )?;
    Ok(pending_outbox_has_capacity(
        inline,
        incoming,
        MAX_INLINE_OUTBOX_BYTES,
    ))
}

/// Serialize timestamps used in SQLite ordering with a fixed-width fraction.
///
/// `DateTime::to_rfc3339()` uses variable precision, so a whole-second value
/// ending in `Z` sorts after a fractional value from the same second. The due
/// query compares these values as TEXT; fixed nanoseconds preserve time order.
fn sortable_wake_at(value: &DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StorageV2OutboxSnapshot {
    pub pending_count: u64,
    pub pending_bytes: u64,
    pub oldest_pending_at: Option<String>,
    pub blocked_source_count: u64,
    /// Blocked sources a re-examination can plausibly clear on its own.
    ///
    /// These two fields have been read by three consumers — Rust `device.rs`,
    /// Python `local_health/`, and Python `agent_heartbeat_health.py` — and
    /// emitted by nobody, so every block presented identically as permanent red
    /// and `device.rs` took its "requires repair" fallback for all of them.
    /// A count that only a consumer knows about is not a signal.
    ///
    /// The split is by `block_kind`, which is the only evidence available here
    /// about whether local recovery has anything to try. It deliberately does
    /// not promise success: `reconciling` means a recovery path exists and is
    /// scheduled, not that it will work.
    pub reconciling_blocked_source_count: u64,
    /// Blocked sources with no local recovery path, which is what should
    /// actually reach a user as "needs you".
    pub unresolved_blocked_source_count: u64,
    /// Blocked sources whose local transcript file no longer exists.
    ///
    /// The only subset where the retained envelope is the last copy. Everything
    /// else that is blocked is a stuck upload over intact local evidence, which
    /// needs a person eventually but is not an emergency. Health uses this to
    /// separate "act now" from "act sometime" instead of painting both red.
    pub blocked_evidence_at_risk_count: u64,
    pub blocked_bytes: u64,
    pub oldest_blocked_at: Option<String>,
    pub latest_block_kind: Option<String>,
    pub latest_block_detail: Option<String>,
    /// Source records too large to ship that went out as a stand-in notice
    /// instead (`state::skipped_source_record`). Not a fault that blocks
    /// shipping, but bytes the host does not hold, so it is never silent.
    pub skipped_record_count: u64,
    pub skipped_record_bytes: u64,
    pub latest_skipped_record_at: Option<String>,
    pub latest_skipped_record_path: Option<String>,
    /// Sessions a Runtime Host reported deleted, whose later bytes this
    /// machine passes over until the host takes them again
    /// (`state::deleted_session`).
    pub suppressed_session_count: u64,
    /// Transcript lines that were not UTF-8: shipped raw, shown on the
    /// timeline as a notice instead of their content.
    pub unreadable_line_count: u64,
    pub byte_limit: u64,
    pub error: Option<String>,
}

/// Why a source is blocked.
///
/// The column stays TEXT because one of these values does not originate here:
/// `storage_v2_shipper` blocks with the Runtime Host's own `conflict.code`, so
/// a host newer than this engine can introduce a kind this binary has never
/// seen. A closed enum would be a lie about who owns the vocabulary.
///
/// [`Unrecognized`] makes that explicit rather than hiding it in a string
/// comparison, and — because every dispatch is an exhaustive `match` — forces
/// each call site to state what it does about a code it does not understand.
/// Adding a variant becomes a compile error at every decision point, which is
/// the question `no_absorbing_states` asks at test time, asked earlier and
/// unavoidably.
///
/// [`Unrecognized`]: BlockKind::Unrecognized
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockKind {
    /// A range disagreement `resync_behind_host` can settle against host truth.
    SourceEpochConflict,
    /// The Runtime Host has no epoch for this source at all. No local action
    /// can fix it; re-registering needs remote authority.
    SourceEpochConflictUnresolved,
    /// The envelope names a tenant or machine that is not the current one.
    StorageTargetChanged,
    /// The host refused the envelope as structurally invalid. The stored body
    /// is what gets retried, so no retry can change the verdict.
    EnvelopeRejected,
    /// The host refused the envelope because it speaks an older protocol or
    /// schema than this engine. The envelope is fine; the server will accept it
    /// once it updates, so this retries on a short interval and wakes the
    /// moment the host's build changes.
    ServerOlderThanEngine,
    /// The frozen payload this row names is not on disk. Nothing can be sent
    /// until the intent is re-prepared from the source, so the row is held
    /// visibly instead of shipping an empty envelope or vanishing.
    PayloadMissing,
    /// A code from a Runtime Host this engine does not know about.
    Unrecognized(String),
}

impl BlockKind {
    pub fn parse(value: &str) -> Self {
        match value {
            "source_epoch_conflict" => Self::SourceEpochConflict,
            "source_epoch_conflict_unresolved" => Self::SourceEpochConflictUnresolved,
            "storage_target_changed" => Self::StorageTargetChanged,
            "envelope_rejected" => Self::EnvelopeRejected,
            SERVER_OLDER_KIND => Self::ServerOlderThanEngine,
            "payload_missing" => Self::PayloadMissing,
            other => Self::Unrecognized(other.to_string()),
        }
    }
    #[allow(dead_code)]
    pub fn as_str(&self) -> &str {
        match self {
            Self::SourceEpochConflict => "source_epoch_conflict",
            Self::SourceEpochConflictUnresolved => "source_epoch_conflict_unresolved",
            Self::PayloadMissing => "payload_missing",
            Self::StorageTargetChanged => "storage_target_changed",
            Self::EnvelopeRejected => "envelope_rejected",
            Self::ServerOlderThanEngine => SERVER_OLDER_KIND,
            Self::Unrecognized(value) => value,
        }
    }
}

/// Whether a recorded block has a local recovery path that will be retried.
///
/// Exhaustive on purpose: a new variant must not compile until someone decides
/// whether local recovery exists for it.
pub fn block_kind_is_reconciling(block_kind: Option<&str>) -> bool {
    let Some(kind) = block_kind.map(BlockKind::parse) else {
        // No kind recorded at all. Nothing to dispatch on, so nobody is
        // working on it.
        return false;
    };
    match kind {
        // `resync_behind_host` settles these against the host manifest.
        BlockKind::SourceEpochConflict => true,
        // Needs the Runtime Host to re-register an epoch; honestly "needs you".
        BlockKind::SourceEpochConflictUnresolved => false,
        // The machine or tenant changed underneath this envelope. Recovering
        // would mean re-deriving identity, which nothing does today.
        BlockKind::StorageTargetChanged => false,
        // Nothing local can rewrite a stored body the host already refused.
        // Clearing it is a person's decision, via `longhouse shipping discard`.
        BlockKind::EnvelopeRejected => false,
        // Retried every few minutes and on every host build change, until the
        // server catches up.
        BlockKind::ServerOlderThanEngine => true,
        // The frozen bytes are gone but the source can produce them again, so a
        // pass could re-prepare this row — deliberately not wired yet, because
        // re-preparing deletes intent and needs its own proof.
        BlockKind::PayloadMissing => false,
        // Fail closed. A code this engine does not recognise may well be
        // recoverable by a newer engine, but reporting "healing" for something
        // no code here can act on is exactly the false green the health
        // contract forbids.
        BlockKind::Unrecognized(_) => false,
    }
}

/// Block kind for an upload refused because the server is older than this engine.
pub const SERVER_OLDER_KIND: &str = "server_older_than_engine";

/// The longest a server-older block waits between looks. The server may update
/// at any minute, and one look is a single POST.
const SERVER_OLDER_MAX_WAIT_MINUTES: i64 = 5;

/// Plain words for a person looking at a machine whose uploads are refused.
pub const SERVER_OLDER_MESSAGE: &str =
    "The server is older than this engine and rejected uploads; waiting for the server to update.";

/// The refusal wording cannot say which side is older, so the stored detail
/// also names the other fix.
pub const SERVER_OLDER_HINT: &str = "If the server is already up to date, update this machine instead: curl -fsSL https://get.longhouse.ai/install.sh | bash";

/// Whether a host refusal means "I am older than you" rather than "this
/// envelope is bad". Matches the protocol or schema version wording the host
/// uses; a plain structural 422 stays an `envelope_rejected`.
pub fn refusal_is_server_older(code: &str, message: &str) -> bool {
    let code = code.to_ascii_lowercase();
    let message = message.to_ascii_lowercase();
    code.contains("protocol")
        || code.contains("version")
        || message.contains("do not match protocol")
        || message.contains("unsupported protocol")
        || message.contains("unsupported version")
        || message.contains("unsupported schema")
        || message.contains("protocol version")
        || message.contains("schema version")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSourceEnvelope {
    pub source_epoch: Uuid,
    pub source_path: String,
    pub range_start: u64,
    pub range_end: u64,
    pub envelope_id: String,
    pub request_body_zstd: Vec<u8>,
    pub media_objects_zstd: Vec<u8>,
    /// Where the media payload is sealed, when it is file-backed. `None` means
    /// the bytes in `media_objects_zstd` are the stored copy. New inline
    /// rows also carry a digest, just like file-backed rows.
    pub media_objects_path: Option<String>,
    pub media_objects_sha256: Option<String>,
    /// Same, for the frozen request body.
    pub request_body_path: Option<String>,
    pub request_body_sha256: Option<String>,
    pub raw_bytes: u64,
    pub event_count: usize,
    pub has_reply_evidence: bool,
    pub has_more: bool,
    pub created_at: String,
    pub attempt_count: u64,
    pub last_attempt_at: Option<String>,
    pub blocked_at: Option<String>,
    pub block_kind: Option<String>,
    pub block_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSourceRetryPath {
    pub provider: String,
    pub source_path: String,
    pub raw_bytes: u64,
}

impl PendingSourceEnvelope {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source_epoch: Uuid,
        source_path: String,
        range_start: u64,
        range_end: u64,
        envelope_id: String,
        request_body_zstd: Vec<u8>,
        media_objects_zstd: Vec<u8>,
        raw_bytes: u64,
        event_count: usize,
        has_reply_evidence: bool,
        has_more: bool,
    ) -> Self {
        Self {
            source_epoch,
            source_path,
            range_start,
            range_end,
            envelope_id,
            request_body_zstd,
            media_objects_zstd,
            media_objects_path: None,
            media_objects_sha256: None,
            request_body_path: None,
            request_body_sha256: None,
            raw_bytes,
            event_count,
            has_reply_evidence,
            has_more,
            created_at: Utc::now().to_rfc3339(),
            attempt_count: 0,
            last_attempt_at: None,
            blocked_at: None,
            block_kind: None,
            block_detail: None,
        }
    }
}

pub fn load_for_path(
    conn: &Connection,
    source_path: &str,
) -> Result<Option<PendingSourceEnvelope>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let loaded = tx
        .query_row(
            "SELECT source_epoch, source_path, range_start, range_end, envelope_id,
                    request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                    has_reply_evidence, has_more, created_at, attempt_count,
                    last_attempt_at, blocked_at, block_kind, block_detail,
                    media_objects_path, media_objects_sha256,
                    request_body_path, request_body_sha256
             FROM pending_source_envelope
             WHERE source_path = ?1
             ORDER BY (blocked_at IS NOT NULL), created_at, source_epoch
             LIMIT 1",
            [source_path],
            row_to_pending,
        )
        .optional()
        .context("loading pending storage-v2 envelope by source path")?;
    let root = if loaded.is_some() {
        Some(crate::state::payload_store::root_for_connection(&tx)?)
    } else {
        None
    };
    tx.finish()?;
    loaded
        .map(|envelope| hydrate_media_from(root.as_ref().expect("root loaded with row"), envelope))
        .transpose()
}

/// Whether an envelope is waiting for this epoch, blocked or not, without
/// loading it. A plain read: it takes no write lock and hydrates nothing.
pub fn exists_for_epoch(conn: &Connection, source_epoch: Uuid) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_source_envelope WHERE source_epoch = ?1)",
        [source_epoch.to_string()],
        |row| row.get(0),
    )
    .context("checking for a pending storage-v2 envelope by source epoch")
}

/// Whether any envelope is waiting for a source of this provider, blocked or
/// not. A plain read, like `exists_for_epoch`.
pub fn exists_for_provider(conn: &Connection, provider: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM pending_source_envelope AS pending
             JOIN source_epoch_registry AS epoch ON epoch.source_epoch = pending.source_epoch
             WHERE epoch.provider = ?1)",
        [provider],
        |row| row.get(0),
    )
    .context("checking for a pending storage-v2 envelope by provider")
}

pub fn load_for_source(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<PendingSourceEnvelope>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let loaded = tx
        .query_row(
            "SELECT pending.source_epoch, pending.source_path, pending.range_start,
                    pending.range_end, pending.envelope_id,
                    pending.request_body_zstd, pending.media_objects_zstd,
                    pending.raw_bytes, pending.event_count,
                    pending.has_reply_evidence, pending.has_more,
                    pending.created_at, pending.attempt_count,
                    pending.last_attempt_at, pending.blocked_at,
                    pending.block_kind, pending.block_detail,
                    pending.media_objects_path, pending.media_objects_sha256,
                    pending.request_body_path, pending.request_body_sha256
             FROM pending_source_envelope AS pending
             JOIN source_epoch_registry AS epoch
               ON epoch.source_epoch = pending.source_epoch
             WHERE epoch.provider = ?1 AND epoch.opaque_source_id = ?2
             ORDER BY pending.created_at, pending.source_epoch
             LIMIT 1",
            params![provider, opaque_source_id],
            row_to_pending,
        )
        .optional()
        .context("loading pending storage-v2 envelope by source identity")?;
    let root = if loaded.is_some() {
        Some(crate::state::payload_store::root_for_connection(&tx)?)
    } else {
        None
    };
    tx.finish()?;
    loaded
        .map(|envelope| hydrate_media_from(root.as_ref().expect("root loaded with row"), envelope))
        .transpose()
}

pub fn load_for_epoch(
    conn: &Connection,
    source_epoch: Uuid,
) -> Result<Option<PendingSourceEnvelope>> {
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let loaded = tx
        .query_row(
            "SELECT source_epoch, source_path, range_start, range_end, envelope_id,
                    request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                    has_reply_evidence, has_more, created_at, attempt_count,
                    last_attempt_at, blocked_at, block_kind, block_detail,
                    media_objects_path, media_objects_sha256,
                    request_body_path, request_body_sha256
             FROM pending_source_envelope
             WHERE source_epoch = ?1",
            [source_epoch.to_string()],
            row_to_pending,
        )
        .optional()
        .context("loading pending storage-v2 envelope by source epoch")?;
    let root = if loaded.is_some() {
        Some(crate::state::payload_store::root_for_connection(&tx)?)
    } else {
        None
    };
    tx.finish()?;
    loaded
        .map(|envelope| hydrate_media_from(root.as_ref().expect("root loaded with row"), envelope))
        .transpose()
}

/// List exact-retry work that must be rescheduled after a process restart.
///
/// The request body itself remains authoritative in `pending_source_envelope`;
/// this projection contains only enough information to wake the bounded path
/// scheduler. Multiple epochs for one path collapse into one scheduler job.
pub fn retry_paths(conn: &Connection) -> Result<Vec<PendingSourceRetryPath>> {
    let mut statement = conn.prepare(
        // Selection is by time due, and by nothing else.
        //
        // Blocked rows used to be filtered out here, so a quarantined source
        // was skipped by restart recovery as well as by the live path and
        // nothing in the process ever looked at it again. Removing that filter
        // fixed the absorbing state; selecting on `wake_at` is what keeps the
        // fix from becoming an unbounded re-examination loop.
        //
        // The shape is the point: classification lives in `blocked_at` and
        // `block_kind`, which this query does not mention. A predicate can
        // postpone a row by moving `wake_at`; it cannot remove one from
        // consideration, because there is nothing here to filter on.
        "SELECT epoch.provider, pending.source_path,
                SUM(pending.raw_bytes), MIN(pending.created_at)
         FROM pending_source_envelope AS pending
         JOIN source_epoch_registry AS epoch
           ON epoch.source_epoch = pending.source_epoch
         WHERE pending.wake_at <= ?1
         GROUP BY epoch.provider, pending.source_path
         ORDER BY MIN(pending.created_at), epoch.provider, pending.source_path",
    )?;
    let rows = statement.query_map([sortable_wake_at(&Utc::now())], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    rows.map(|row| {
        let (provider, source_path, raw_bytes) = row?;
        Ok(PendingSourceRetryPath {
            provider,
            source_path,
            raw_bytes: u64::try_from(raw_bytes).context("pending retry bytes are negative")?,
        })
    })
    .collect()
}

#[cfg(test)]
pub fn persist_or_load(
    conn: &mut Connection,
    candidate: &PendingSourceEnvelope,
) -> Result<PendingSourceEnvelope> {
    persist_or_load_with_limit(conn, candidate, MAX_PENDING_OUTBOX_BYTES)
}

#[cfg(test)]
fn persist_or_load_with_limit(
    conn: &mut Connection,
    candidate: &PendingSourceEnvelope,
    byte_limit: u64,
) -> Result<PendingSourceEnvelope> {
    persist(conn, candidate, byte_limit, false, |_| Ok(()))
}

#[cfg(test)]
pub(crate) fn persist_text_tail(
    conn: &mut Connection,
    candidate: &PendingSourceEnvelope,
) -> Result<PendingSourceEnvelope> {
    persist_with_checkpoint(conn, candidate, true, |_| Ok(()))
}

/// Store the first intent and its source checkpoint in one commit. Only the
/// winning writer may publish the anchor and clock for this range.
pub(crate) fn persist_with_checkpoint(
    conn: &mut Connection,
    candidate: &PendingSourceEnvelope,
    text_tail: bool,
    checkpoint: impl FnOnce(&Connection) -> Result<()>,
) -> Result<PendingSourceEnvelope> {
    let inline = text_tail && candidate_payload_bytes(candidate)? <= MAX_INLINE_ENVELOPE_BYTES;
    persist(
        conn,
        candidate,
        MAX_PENDING_OUTBOX_BYTES,
        inline,
        checkpoint,
    )
}

fn persist(
    conn: &mut Connection,
    candidate: &PendingSourceEnvelope,
    byte_limit: u64,
    inline: bool,
    checkpoint: impl FnOnce(&Connection) -> Result<()>,
) -> Result<PendingSourceEnvelope> {
    let started = std::time::Instant::now();
    // Write and fsync both payload files before taking SQLite's writer lock.
    // Sealing used to happen inside the IMMEDIATE transaction below, so every
    // prepared envelope held the one writer lock across two file writes, two
    // fsyncs and two hash-verified reads. During a first import (thousands of
    // sources, dozens of path jobs, a saturated disk) the writers queued behind
    // each other's fsyncs past the 5 s busy timeout and failed with "database
    // is locked". The plain reads here only decide whether sealing is worth
    // doing; the transaction re-checks everything under the lock.
    let root = crate::state::payload_store::root_for_connection(conn)?;
    let presealed = if !inline
        && !exists_for_epoch(conn, candidate.source_epoch)?
        && pending_outbox_has_capacity(
            retained_envelope_bytes(conn)?,
            candidate_payload_bytes(candidate)?,
            byte_limit,
        ) {
        Some((
            preseal(&root, &candidate.request_body_zstd)?,
            preseal(&root, &candidate.media_objects_zstd)?,
        ))
    } else {
        None
    };

    let waiting = std::time::Instant::now();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let acquired = std::time::Instant::now();
    let existing = tx
        .query_row(
            "SELECT source_epoch, source_path, range_start, range_end, envelope_id,
                    request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                    has_reply_evidence, has_more, created_at, attempt_count,
                    last_attempt_at, blocked_at, block_kind, block_detail,
                    media_objects_path, media_objects_sha256,
                    request_body_path, request_body_sha256
             FROM pending_source_envelope
             WHERE source_epoch = ?1",
            [candidate.source_epoch.to_string()],
            row_to_pending,
        )
        .optional()?;
    if let Some(existing) = existing {
        tx.commit()?;
        // The row is pending and references its payloads, so neither the
        // acknowledgement reclaim nor the sweep can remove them: hydrate
        // without the writer lock.
        return hydrate_media_from(&root, existing);
    }
    // Blocked rows retain the same compressed evidence as active rows. Exempting
    // them made the cap disappear precisely when repeated host refusals caused
    // the durable outbox to grow.
    let current_bytes = retained_envelope_bytes(&tx)?;
    let candidate_bytes = candidate_payload_bytes(candidate)?;
    if !pending_outbox_has_capacity(current_bytes, candidate_bytes, byte_limit) {
        bail!("storage-v2 pending outbox byte limit exceeded ({byte_limit} bytes)");
    }
    if inline && !inline_capacity(&tx, current_bytes, candidate_bytes)? {
        // Release the writer before sealing any files. The file path checks
        // for an existing row again, including a concurrent winner.
        tx.rollback()?;
        return persist(conn, candidate, byte_limit, false, checkpoint);
    }
    let (request_presealed, media_presealed) = presealed.unwrap_or_default();
    let columns = |bytes: &[u8], sealed| {
        if inline {
            Ok((
                bytes.to_vec(),
                None,
                Some(body_digest(bytes)),
                bytes.len() as i64,
            ))
        } else {
            keep_sealed_for_row(&root, bytes, sealed)
        }
    };
    let (request_blob, request_path, request_sha256, request_len) =
        columns(&candidate.request_body_zstd, request_presealed)?;
    let (media_blob, media_path, media_sha256, media_len) =
        columns(&candidate.media_objects_zstd, media_presealed)?;
    let inserted = tx.execute(
        "INSERT INTO pending_source_envelope (
            source_epoch, source_path, range_start, range_end, envelope_id,
            request_body_zstd, media_objects_zstd, raw_bytes, event_count,
            has_reply_evidence, has_more, created_at, attempt_count,
            last_attempt_at, media_objects_path, media_objects_sha256, media_objects_len,
            request_body_path, request_body_sha256, request_body_len
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, NULL,
                   ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT(source_epoch) DO NOTHING",
        params![
            candidate.source_epoch.to_string(),
            candidate.source_path,
            to_sql_u64(candidate.range_start)?,
            to_sql_u64(candidate.range_end)?,
            candidate.envelope_id,
            request_blob,
            media_blob,
            to_sql_u64(candidate.raw_bytes)?,
            i64::try_from(candidate.event_count).context("event count exceeds SQLite INTEGER")?,
            candidate.has_reply_evidence,
            candidate.has_more,
            candidate.created_at,
            media_path,
            media_sha256,
            media_len,
            request_path,
            request_sha256,
            request_len,
        ],
    )?;
    if inserted == 1 {
        checkpoint(&tx)?;
    }
    let persisted = tx
        .query_row(
            "SELECT source_epoch, source_path, range_start, range_end, envelope_id,
                    request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                    has_reply_evidence, has_more, created_at, attempt_count,
                    last_attempt_at, blocked_at, block_kind, block_detail,
                    media_objects_path, media_objects_sha256,
                    request_body_path, request_body_sha256
             FROM pending_source_envelope
             WHERE source_epoch = ?1",
            [candidate.source_epoch.to_string()],
            row_to_pending,
        )
        .context("reloading persisted storage-v2 envelope")?;
    tx.commit()?;
    let committed = std::time::Instant::now();
    let result = hydrate_media_from(&root, persisted);
    let done = std::time::Instant::now();
    if done.duration_since(started).as_millis() >= 250 {
        tracing::info!(
            inline,
            candidate_bytes,
            preseal_ms = waiting.duration_since(started).as_millis() as u64,
            writer_wait_ms = acquired.duration_since(waiting).as_millis() as u64,
            transaction_ms = committed.duration_since(acquired).as_millis() as u64,
            verify_ms = done.duration_since(committed).as_millis() as u64,
            "Slow transcript outbox write"
        );
    }
    result
}

fn candidate_payload_bytes(candidate: &PendingSourceEnvelope) -> Result<u64> {
    u64::try_from(candidate.request_body_zstd.len() + candidate.media_objects_zstd.len())
        .context("pending envelope size exceeds u64")
}

/// Seal a payload before the writer lock is taken. Empty bytes have nothing to
/// freeze (see [`seal_for_row`]).
fn preseal(
    root: &Path,
    bytes: &[u8],
) -> Result<Option<crate::state::payload_store::SealedPayload>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    crate::state::payload_store::seal(root, bytes).map(Some)
}

/// Under the writer lock, the row columns for a payload sealed by [`preseal`].
///
/// A file sealed before the lock can be gone by now: payloads are
/// content-addressed, so another row's acknowledgement reclaim may have removed
/// the same bytes in between. Both deleters (that reclaim and the startup sweep)
/// run under the writer lock, so a file present now stays present until this
/// transaction commits the row that references it. A missing one, or one never
/// presealed, is sealed here under the lock.
fn keep_sealed_for_row(
    root: &Path,
    bytes: &[u8],
    presealed: Option<crate::state::payload_store::SealedPayload>,
) -> Result<(Vec<u8>, Option<String>, Option<String>, i64)> {
    if bytes.is_empty() {
        return Ok((Vec::new(), None, None, 0));
    }
    let sealed = match presealed {
        Some(sealed) if crate::state::payload_store::exists(root, &sealed.relative_path) => sealed,
        _ => crate::state::payload_store::seal(root, bytes)?,
    };
    Ok((
        Vec::new(),
        Some(sealed.relative_path),
        Some(sealed.sha256),
        i64::try_from(sealed.len).context("frozen payload exceeds SQLite INTEGER")?,
    ))
}

pub fn mark_attempt(conn: &Connection, source_epoch: Uuid) -> Result<()> {
    let changed = conn.execute(
        "UPDATE pending_source_envelope
         SET attempt_count = attempt_count + 1, last_attempt_at = ?1
         WHERE source_epoch = ?2 AND blocked_at IS NULL",
        params![Utc::now().to_rfc3339(), source_epoch.to_string()],
    )?;
    if changed != 1 {
        bail!("pending storage-v2 envelope disappeared before send");
    }
    Ok(())
}

/// How long to wait before re-examining a blocked source, by how long it has
/// already been blocked.
///
/// Blocking no longer removes a row from consideration, which is what fixed the
/// absorbing state — and immediately created the opposite risk, since every
/// blocked row would otherwise be re-examined on every watcher tick and every
/// restart, each costing a Runtime Host manifest fetch.
///
/// Keyed on age rather than attempt count because `mark_attempt` only
/// increments while `blocked_at IS NULL`. Once a row is quarantined its attempt
/// count is frozen, so the old curve recomputed the *same* delay on every
/// deferral and never widened. Two envelopes in the 2026-08-04 incident sat at
/// `attempt_count = 2` and were therefore re-examined every 15 minutes for
/// three days — several hundred manifest fetches that could not have succeeded.
///
/// Age also self-corrects: a row already blocked for days moves straight to the
/// widest interval instead of having to earn its way there.
///
/// The curve is deliberately coarse. Nothing here is time-critical, and the
/// cheapest re-examination is the one that does not happen.
fn reexamine_backoff(blocked_for: chrono::Duration) -> chrono::Duration {
    if blocked_for < chrono::Duration::minutes(5) {
        chrono::Duration::minutes(1)
    } else if blocked_for < chrono::Duration::hours(1) {
        chrono::Duration::minutes(15)
    } else if blocked_for < chrono::Duration::days(1) {
        chrono::Duration::hours(1)
    } else {
        chrono::Duration::hours(6)
    }
}

/// Shortest interval worth spending on a block of this kind.
///
/// A block with no local recovery path cannot clear by being looked at — that
/// is what `block_kind_is_reconciling` returning false means. `retry_paths`
/// deliberately refuses to filter such rows out, because filtering is what
/// created the original absorbing state, so the only honest lever is to look
/// far less often.
///
/// Deliberately a floor rather than a replacement curve: a reconciling block
/// still follows the age curve exactly, and an unresolved one still gets
/// re-examined, just at a cost that does not matter.
fn reexamine_interval(blocked_for: chrono::Duration, block_kind: Option<&str>) -> chrono::Duration {
    let interval = reexamine_backoff(blocked_for).max(reexamine_floor(block_kind));
    if block_kind == Some(SERVER_OLDER_KIND) {
        // Never the age curve's hours: the fix is a server deploy away.
        interval.min(chrono::Duration::minutes(SERVER_OLDER_MAX_WAIT_MINUTES))
    } else {
        interval
    }
}

fn reexamine_floor(block_kind: Option<&str>) -> chrono::Duration {
    if block_kind_is_reconciling(block_kind) {
        chrono::Duration::zero()
    } else {
        chrono::Duration::hours(6)
    }
}

pub fn quarantine(conn: &Connection, source_epoch: Uuid, kind: &str, detail: &str) -> Result<bool> {
    let now = Utc::now();
    // A row being blocked right now has age zero, so it earns the shortest
    // interval — unless its kind has no local recovery path at all, in which
    // case the first re-examination is already pointless and the floor applies
    // immediately rather than one cycle later.
    let wake_at = now + reexamine_interval(chrono::Duration::zero(), Some(kind));
    let changed = conn.execute(
        "UPDATE pending_source_envelope
         SET blocked_at = ?1, block_kind = ?2, block_detail = ?3, wake_at = ?5
         WHERE source_epoch = ?4 AND blocked_at IS NULL",
        params![
            now.to_rfc3339(),
            kind,
            detail,
            source_epoch.to_string(),
            sortable_wake_at(&wake_at)
        ],
    )?;
    if changed > 1 {
        bail!("quarantining one source changed multiple pending envelopes");
    }
    Ok(changed == 1)
}

/// Push a blocked source's next examination out after one that found nothing.
///
/// A re-examination that changes nothing still costs a manifest fetch, so the
/// row must move further out rather than coming straight back. Without this the
/// backoff set at quarantine time only ever applies once.
pub fn defer_reexamination(conn: &Connection, source_epoch: Uuid) -> Result<()> {
    let now = Utc::now();
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT blocked_at, block_kind FROM pending_source_envelope WHERE source_epoch = ?1",
            [source_epoch.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (blocked_at, block_kind) = row.unwrap_or((None, None));
    // An unparseable or absent `blocked_at` means we cannot prove the row is
    // old, so it gets the shortest interval rather than the longest.
    let blocked_for = blocked_at
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(&value).ok())
        .map(|value| now.signed_duration_since(value.with_timezone(&Utc)))
        .unwrap_or_else(chrono::Duration::zero);
    let interval = reexamine_interval(blocked_for, block_kind.as_deref());
    let wake_at = now + interval;
    conn.execute(
        "UPDATE pending_source_envelope SET wake_at = ?2 WHERE source_epoch = ?1",
        params![source_epoch.to_string(), sortable_wake_at(&wake_at)],
    )?;
    Ok(())
}

/// Make every blocked row due now, once, when an engine starts.
///
/// A block is a verdict by whichever engine wrote it, and its wake time is
/// backoff earned under that verdict. The engine that starts next may know how
/// to resolve what the last one could not; on 2026-09-28 thirty sources sat
/// blocked behind a recovery the running build did not have, and installing the
/// fix would still have left each of them waiting out a six-hour floor. A
/// restart is the only moment a new verdict can appear, so it is the moment the
/// clock resets. Rows that remain unresolved go straight back to their backoff.
pub fn wake_blocked_for_new_engine(conn: &Connection) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE blocked_at IS NOT NULL AND wake_at > ?1",
        [sortable_wake_at(&Utc::now())],
    )?;
    Ok(changed)
}

/// Change the kind and detail of an existing block (the host's verdict changed).
pub fn relabel_block(
    conn: &Connection,
    source_epoch: Uuid,
    kind: &str,
    detail: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE pending_source_envelope SET block_kind = ?2, block_detail = ?3
         WHERE source_epoch = ?1 AND blocked_at IS NOT NULL",
        params![source_epoch.to_string(), kind, detail],
    )?;
    Ok(())
}

/// Bounded backoff for an unblocked pending envelope that keeps failing on the wire
/// (e.g. an unhandled HTTP 5xx server bug or prolonged outage).
///
/// The first retry stays fast (5s) for brief hiccups, then steps up to a 5-minute
/// ceiling so a wedged envelope does not hammer the Runtime Host thousands of times
/// an hour while still healing quickly after a deploy (`wake_deferred_unblocked`
/// wakes these rows immediately when the host's serving generation changes).
pub fn transient_retry_backoff(attempt_count: u64) -> chrono::Duration {
    match attempt_count {
        0 | 1 => chrono::Duration::seconds(5),
        2 => chrono::Duration::seconds(15),
        3 => chrono::Duration::seconds(30),
        4 => chrono::Duration::seconds(60),
        _ => chrono::Duration::seconds(300),
    }
}

/// Postpone the next retry of an unblocked pending envelope by `delay`.
pub fn defer_transient_retry(
    conn: &Connection,
    source_epoch: Uuid,
    delay: chrono::Duration,
) -> Result<()> {
    let wake_at = Utc::now() + delay;
    conn.execute(
        "UPDATE pending_source_envelope
         SET wake_at = ?2
         WHERE source_epoch = ?1 AND blocked_at IS NULL",
        params![source_epoch.to_string(), sortable_wake_at(&wake_at)],
    )?;
    Ok(())
}

/// Remaining wait until the soonest deferred unblocked envelope for `source_path` is due.
pub fn next_unblocked_wake_delay_for_path(
    conn: &Connection,
    source_path: &Path,
) -> Result<Option<std::time::Duration>> {
    let path_str = source_path.to_string_lossy();
    let wake_at: Option<String> = conn
        .query_row(
            "SELECT MIN(wake_at)
             FROM pending_source_envelope
             WHERE source_path = ?1 AND blocked_at IS NULL",
            [path_str.as_ref()],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    Ok(remaining_delay(wake_at))
}

/// Check the exact envelope. A provider database can hold several sessions
/// with independent retry times at the same path.
pub fn retry_delay_for_epoch(
    conn: &Connection,
    source_epoch: Uuid,
) -> Result<Option<std::time::Duration>> {
    let wake_at = conn
        .prepare_cached(
            "SELECT wake_at FROM pending_source_envelope
         WHERE source_epoch = ?1 AND blocked_at IS NULL AND wake_at > ?2",
        )?
        .query_row(
            params![source_epoch.to_string(), sortable_wake_at(&Utc::now())],
            |row| row.get(0),
        )
        .optional()?;
    Ok(remaining_delay(wake_at))
}

fn remaining_delay(wake_at: Option<String>) -> Option<std::time::Duration> {
    let parsed = chrono::DateTime::parse_from_rfc3339(&wake_at?).ok()?;
    parsed.signed_duration_since(Utc::now()).to_std().ok()
}

/// Make every deferred unblocked row due now. Called when the Runtime Host's build
/// changes (new serving generation after a deploy), so backed-off 5xx rows heal
/// immediately instead of waiting out their backoff window.
pub fn wake_deferred_unblocked(conn: &Connection) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE blocked_at IS NULL AND wake_at > ?1",
        [sortable_wake_at(&Utc::now())],
    )?;
    Ok(changed)
}

/// Make every server-older block due now. Called when the Runtime Host's build
/// changes (a new epoch after a deploy), the one event that can clear them.
pub fn wake_server_older_blocks(conn: &Connection) -> Result<usize> {
    let changed = conn.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE blocked_at IS NOT NULL AND block_kind = ?1 AND wake_at > ?2",
        params![SERVER_OLDER_KIND, sortable_wake_at(&Utc::now())],
    )?;
    Ok(changed)
}

/// Whether a blocked row is still inside the backoff its last verdict earned.
///
/// `wake_at` was only ever read by `retry_paths`, the restart-and-timer
/// scheduler, so the backoff bound one caller and nothing else. Every other
/// route to the shipper (the one-second bound-source reconciler, watcher
/// events, wakes, hook-driven ships) reached a blocked row and re-asked the
/// host. On 2026-09-28 thirty blocked Codex sources were re-examined that way
/// at ~7 requests a second for hours, each one a manifest 404 and a 409 that
/// could not change. The gate belongs where the network attempt is made.
///
/// Ordinary transport failures use the separate retry delay for the epoch.
pub fn reexamination_is_deferred(conn: &Connection, source_epoch: Uuid) -> Result<bool> {
    conn.query_row(
        "SELECT blocked_at IS NOT NULL AND wake_at > ?2
         FROM pending_source_envelope WHERE source_epoch = ?1",
        params![source_epoch.to_string(), sortable_wake_at(&Utc::now())],
        |row| row.get(0),
    )
    .optional()
    .map(|deferred| deferred.unwrap_or(false))
    .context("checking storage-v2 blocked source backoff")
}

/// Match the oldest intent selected by `load_for_source`. Both transient
/// failures and quarantines are eligible again once their deadline passes.
pub fn source_retry_is_deferred(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<bool> {
    conn.prepare_cached(
        "SELECT pending.wake_at > ?3
         FROM pending_source_envelope AS pending
         JOIN source_epoch_registry AS epoch
           ON epoch.source_epoch = pending.source_epoch
         WHERE epoch.provider = ?1 AND epoch.opaque_source_id = ?2
         ORDER BY pending.created_at, pending.source_epoch
         LIMIT 1",
    )?
    .query_row(
        params![provider, opaque_source_id, sortable_wake_at(&Utc::now())],
        |row| row.get(0),
    )
    .optional()
    .map(|deferred| deferred.unwrap_or(false))
    .context("checking storage-v2 source backoff")
}

pub fn snapshot(conn: &Connection) -> Result<StorageV2OutboxSnapshot> {
    let (
        pending_count,
        pending_bytes,
        oldest_pending_at,
        blocked_source_count,
        blocked_bytes,
        oldest_blocked_at,
    ): (i64, i64, Option<String>, i64, i64, Option<String>) = conn.query_row(
        "SELECT
            COALESCE(SUM(CASE WHEN blocked_at IS NULL THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN blocked_at IS NULL
                THEN COALESCE(request_body_len, length(request_body_zstd))
                     + COALESCE(media_objects_len, length(media_objects_zstd)) ELSE 0 END), 0),
            MIN(CASE WHEN blocked_at IS NULL THEN created_at END),
            COALESCE(SUM(CASE WHEN blocked_at IS NOT NULL THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN blocked_at IS NOT NULL
                THEN COALESCE(request_body_len, length(request_body_zstd))
                     + COALESCE(media_objects_len, length(media_objects_zstd)) ELSE 0 END), 0),
            MIN(blocked_at)
         FROM pending_source_envelope",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    // Split the blocked total by whether local recovery has anything to try.
    // Counted in Rust rather than SQL so the classification lives in exactly one
    // place — `block_kind_is_reconciling` — instead of being duplicated as a
    // CASE expression that can drift from it.
    let mut reconciling_blocked_source_count: u64 = 0;
    let mut unresolved_blocked_source_count: u64 = 0;
    let mut blocked_evidence_at_risk_count: u64 = 0;
    {
        let mut statement = conn.prepare(
            "SELECT block_kind, source_path FROM pending_source_envelope
             WHERE blocked_at IS NOT NULL",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (kind, source_path) in rows {
            if block_kind_is_reconciling(kind.as_deref()) {
                reconciling_blocked_source_count += 1;
            } else {
                unresolved_blocked_source_count += 1;
            }
            // Whether anything is actually at stake. A blocked envelope whose
            // transcript is still on disk is a stuck upload: annoying, needs a
            // human eventually, loses nothing. One whose source file is gone is
            // the only remaining copy. Presenting both as the same red is why
            // 84KB of Aug-3 transcript rendered as a broken machine for three
            // days — and why a red that means something would have been ignored.
            if !std::path::Path::new(&source_path).exists() {
                blocked_evidence_at_risk_count += 1;
            }
        }
    }
    let latest_block = conn
        .query_row(
            "SELECT block_kind, block_detail
             FROM pending_source_envelope
             WHERE blocked_at IS NOT NULL
             ORDER BY blocked_at DESC, source_epoch
             LIMIT 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?;
    let skipped = crate::state::skipped_source_record::summary(conn)?;
    Ok(StorageV2OutboxSnapshot {
        pending_count: u64::try_from(pending_count).context("pending outbox count is negative")?,
        pending_bytes: u64::try_from(pending_bytes).context("pending outbox bytes are negative")?,
        oldest_pending_at,
        blocked_source_count: u64::try_from(blocked_source_count)
            .context("blocked source count is negative")?,
        reconciling_blocked_source_count,
        unresolved_blocked_source_count,
        blocked_evidence_at_risk_count,
        blocked_bytes: u64::try_from(blocked_bytes).context("blocked source bytes are negative")?,
        oldest_blocked_at,
        latest_block_kind: latest_block.as_ref().and_then(|value| value.0.clone()),
        latest_block_detail: latest_block.and_then(|value| value.1),
        skipped_record_count: skipped.count,
        skipped_record_bytes: skipped.bytes,
        latest_skipped_record_at: skipped.latest_at,
        latest_skipped_record_path: skipped.latest_path,
        suppressed_session_count: crate::state::deleted_session::count(conn)?,
        unreadable_line_count: crate::state::skipped_source_record::unreadable_line_count(conn)?,
        byte_limit: MAX_PENDING_OUTBOX_BYTES,
        error: None,
    })
}

/// Remove an intent that was prepared for a product gate but never sent.
/// Once an attempt starts, exact retry remains authoritative and cannot be
/// discarded by a later caller.
pub fn discard_unattempted(
    conn: &Connection,
    source_epoch: Uuid,
    envelope_id: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM pending_source_envelope
         WHERE source_epoch = ?1 AND envelope_id = ?2 AND attempt_count = 0",
        params![source_epoch.to_string(), envelope_id],
    )? == 1)
}

/// Drop a frozen envelope whose range no longer describes the work to do.
///
/// After the durable cursor is resynced to the Runtime Host's watermark, the
/// pending body describes a range starting *after* a gap the host never
/// received, so it can never be accepted as-is. Deleting it lets the next
/// prepare rebuild from the corrected cursor and send the missing bytes
/// contiguously.
///
/// Unlike [`discard_unattempted`] this deliberately applies to attempted and
/// blocked rows — those are exactly the ones a resync exists to rescue — so it
/// keys on the exact envelope identity instead of an attempt count, and returns
/// false rather than deleting anything if that identity has moved on.
pub fn discard_after_cursor_resync(
    conn: &Connection,
    source_epoch: Uuid,
    envelope_id: &str,
) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM pending_source_envelope
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), envelope_id],
    )? == 1)
}

/// Replace only the serialized request representation after the Runtime Host
/// proves that the raw envelope identity is valid but its render generation
/// must join an already-registered parser revision. Raw source bytes, range,
/// envelope identity, media, and the durable cursor remain unchanged.
pub fn replace_request_body_after_render_conflict(
    conn: &Connection,
    source_epoch: Uuid,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
) -> Result<()> {
    // Seal and publish the replacement under one writer lock. Otherwise a
    // startup sweep could snapshot the old row before this update commits and
    // reclaim the newly sealed file as an orphan.
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "",
        &[],
    )?;
    if changed != 1 {
        bail!("render-generation recovery no longer matches the pending envelope");
    }
    tx.commit()?;
    Ok(())
}

/// Replace a rejected request only after local lineage proof establishes that
/// its requested epoch never opened remotely and every skipped predecessor is
/// empty. The old and new exact bodies remain durable for audit/restart proof.
pub fn replace_request_body_after_lineage_repair(
    conn: &mut Connection,
    source_epoch: Uuid,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
    reason: &str,
    proof_json: &str,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "AND blocked_at IS NOT NULL
           AND block_kind = 'source_epoch_conflict_unresolved'
           AND block_detail LIKE '%source_epoch_not_found%'",
        &[],
    )?;
    if changed != 1 {
        bail!("lineage recovery no longer matches the blocked pending envelope");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            reason,
            proof_json,
            Utc::now().to_rfc3339(),
            body_digest(expected_request_body_zstd),
            body_digest(replacement_request_body_zstd),
            expected_request_body_zstd.len() as i64,
            replacement_request_body_zstd.len() as i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Restore the predecessor field of an already-admitted epoch from host proof.
///
/// A local database salvage can retain the durable watermark and frozen next
/// envelope while losing the predecessor link. The host has already fixed that
/// identity, so only an exact manifest match may repair the local registry and
/// serialized retry body.
#[allow(clippy::too_many_arguments)]
pub fn align_admitted_epoch_predecessor(
    conn: &mut Connection,
    source_epoch: Uuid,
    host_predecessor: Uuid,
    host_predecessor_parent: Option<Uuid>,
    host_accepted_through: u64,
    predecessor_accepted_through: u64,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
    proof_json: &str,
) -> Result<()> {
    if source_epoch == host_predecessor || host_accepted_through == 0 {
        bail!("host-admitted predecessor proof is invalid");
    }
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let local: (
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = tx
        .query_row(
            "SELECT provider, opaque_source_id, file_incarnation, max_observed_len,
                    source_revision, bound_session_id, predecessor_epoch, start_reason
             FROM source_epoch_registry
             WHERE source_epoch = ?1 AND ended_at IS NULL",
            [source_epoch.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .context("host-admitted recovery requires an active local epoch")?;
    if local.6.is_some() || local.7 != "initial" {
        bail!("host-admitted recovery requires a salvaged initial epoch");
    }
    let local_position: i64 = tx.query_row(
        "SELECT last_position FROM source_epoch_lane_state
         WHERE source_epoch = ?1 AND lane = 'durable'",
        [source_epoch.to_string()],
        |row| row.get(0),
    )?;
    if local_position != to_sql_u64(host_accepted_through)? {
        bail!("host-admitted watermark no longer matches local durable state");
    }

    let predecessor_position = to_sql_u64(predecessor_accepted_through)?;
    let predecessor_parent = host_predecessor_parent.map(|value| value.to_string());
    let existing: Option<(String, String, Option<String>, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT registry.provider, registry.opaque_source_id,
                    registry.predecessor_epoch, registry.ended_at, lane.last_position
             FROM source_epoch_registry AS registry
             LEFT JOIN source_epoch_lane_state AS lane
               ON lane.source_epoch = registry.source_epoch AND lane.lane = 'durable'
             WHERE registry.source_epoch = ?1",
            [host_predecessor.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    match existing {
        Some((provider, opaque_source_id, parent, ended_at, position)) => {
            if provider != local.0
                || opaque_source_id != local.1
                || parent != predecessor_parent
                || ended_at.is_none()
                || position != Some(predecessor_position)
            {
                bail!("existing predecessor marker disagrees with host proof");
            }
        }
        None => {
            tx.execute(
                "INSERT INTO source_epoch_registry (
                     source_epoch, provider, opaque_source_id, file_incarnation,
                     predecessor_epoch, start_reason, max_observed_len, source_revision,
                     bound_session_id, created_at, updated_at, ended_at, end_reason
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'host_authority_reconciled', ?6, ?7,
                           ?8, ?9, ?9, ?9, 'host_authority_reconciled')",
                params![
                    host_predecessor.to_string(),
                    local.0,
                    local.1,
                    local.2,
                    predecessor_parent,
                    local.3,
                    local.4,
                    local.5,
                    now,
                ],
            )?;
            tx.execute(
                "INSERT INTO source_epoch_lane_state (
                     source_epoch, lane, last_position, updated_at
                 ) VALUES (?1, 'durable', ?2, ?3)",
                params![host_predecessor.to_string(), predecessor_position, now],
            )?;
        }
    }
    let registry_changed = tx.execute(
        "UPDATE source_epoch_registry
         SET predecessor_epoch = ?1,
             start_reason = 'host_authority_reconciled',
             updated_at = ?2
         WHERE source_epoch = ?3 AND predecessor_epoch IS NULL
           AND start_reason = 'initial' AND ended_at IS NULL",
        params![host_predecessor.to_string(), now, source_epoch.to_string()],
    )?;
    if registry_changed != 1 {
        bail!("local epoch changed during host-admitted predecessor recovery");
    }
    let pending_changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "AND range_start = ?9
           AND blocked_at IS NOT NULL AND block_kind = 'source_epoch_conflict'",
        &[&to_sql_u64(host_accepted_through)?],
    )?;
    // The wake time is the caller's separate concern, not part of the CAS.
    tx.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), envelope_id],
    )?;
    if pending_changed != 1 {
        bail!("blocked envelope changed during host-admitted predecessor recovery");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            "Runtime Host restored the predecessor of an already-admitted salvaged epoch",
            proof_json,
            now,
            body_digest(expected_request_body_zstd),
            body_digest(replacement_request_body_zstd),
            expected_request_body_zstd.len() as i64,
            replacement_request_body_zstd.len() as i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Remove a cross-provider path binding and rebuild its unadmitted request
/// with the transcript's own provider identity.
#[allow(clippy::too_many_arguments)]
pub fn repair_cross_provider_session_binding(
    conn: &mut Connection,
    source_epoch: Uuid,
    source_path: &str,
    requested_provider: &str,
    stale_provider: &str,
    stale_session_id: &str,
    provider_session_id: &str,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
    proof_json: &str,
) -> Result<()> {
    if requested_provider.eq_ignore_ascii_case(stale_provider) {
        bail!("cross-provider binding repair requires different providers");
    }
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let binding_changed = tx.execute(
        "DELETE FROM session_binding
         WHERE path = ?1 AND session_id = ?2 AND lower(provider) = lower(?3)",
        params![source_path, stale_session_id, stale_provider],
    )?;
    if binding_changed != 1 {
        bail!("cross-provider binding no longer matches recovery proof");
    }
    let registry_changed = tx.execute(
        "UPDATE source_epoch_registry
         SET bound_session_id = NULL,
             provider_session_id = ?1,
             updated_at = ?2
         WHERE source_epoch = ?3 AND provider = ?4
           AND bound_session_id = ?5 AND ended_at IS NULL",
        params![
            provider_session_id,
            now,
            source_epoch.to_string(),
            requested_provider,
            stale_session_id,
        ],
    )?;
    if registry_changed != 1 {
        bail!("source epoch no longer matches cross-provider binding recovery");
    }
    let pending_changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "AND range_start = 0
           AND blocked_at IS NOT NULL
           AND block_kind = 'source_epoch_conflict_unresolved'",
        &[],
    )?;
    tx.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), envelope_id],
    )?;
    if pending_changed != 1 {
        bail!("pending request changed during cross-provider binding recovery");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            "Removed a cross-provider transcript binding before first host admission",
            proof_json,
            now,
            body_digest(expected_request_body_zstd),
            body_digest(replacement_request_body_zstd),
            expected_request_body_zstd.len() as i64,
            replacement_request_body_zstd.len() as i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Attach a host-proven open epoch as the predecessor of a locally unshipped
/// epoch after local cursor state was lost or salvaged incompletely.
///
/// The host epoch is recorded as an ended local authority marker: it is never
/// prepared locally, but its durable watermark makes it the wire predecessor
/// for the retained successor.  The successor keeps its exact envelope id and
/// source bytes; only the predecessor field changes.
pub fn attach_host_authority_predecessor(
    conn: &mut Connection,
    source_epoch: Uuid,
    host_predecessor: Uuid,
    host_accepted_through: u64,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
    proof_json: &str,
) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let local: (
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    ) = tx
        .query_row(
            "SELECT provider, opaque_source_id, file_incarnation, max_observed_len,
                    source_revision, bound_session_id, predecessor_epoch, start_reason
             FROM source_epoch_registry
             WHERE source_epoch = ?1 AND ended_at IS NULL",
            [source_epoch.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .context("host-authority recovery requires an active local epoch")?;
    let local_position: i64 = tx.query_row(
        "SELECT last_position FROM source_epoch_lane_state
         WHERE source_epoch = ?1 AND lane = 'durable'",
        [source_epoch.to_string()],
        |row| row.get(0),
    )?;
    if local_position != 0 {
        bail!("host-authority recovery requires an unacknowledged local epoch");
    }
    let host_position = to_sql_u64(host_accepted_through)?;
    if host_position <= 0 {
        bail!("host-authority predecessor must have a positive durable watermark");
    }
    let previous_predecessor = local.6.clone();
    if let Some(previous) = previous_predecessor.as_deref() {
        if previous != host_predecessor.to_string() {
            let stale_local: Option<(String, String, Option<String>, Option<i64>, i64, i64)> = tx
                .query_row(
                    "SELECT registry.provider, registry.opaque_source_id, registry.ended_at,
                            lane.last_position,
                            EXISTS(SELECT 1 FROM pending_source_envelope AS pending
                                   WHERE pending.source_epoch = registry.source_epoch),
                            EXISTS(SELECT 1 FROM cursor_store_raw_record AS raw
                                   WHERE raw.source_epoch = registry.source_epoch)
                     FROM source_epoch_registry AS registry
                     LEFT JOIN source_epoch_lane_state AS lane
                       ON lane.source_epoch = registry.source_epoch AND lane.lane = 'durable'
                     WHERE registry.source_epoch = ?1",
                    [previous],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((provider, opaque_source_id, ended_at, position, has_pending, has_raw)) =
                stale_local
            else {
                bail!("local predecessor is unavailable for host-authority replacement");
            };
            // A predecessor that claims progress is safe to step over only when
            // the host holds at least that much under the epoch it has open.
            // A salvaged registry mints epochs whose cursor was adopted from
            // the file rather than shipped, so the claim is real but the host
            // has never heard the epoch's name; the frozen successor re-sends
            // its own range, so nothing the claim covered is lost. A claim the
            // host does not corroborate stays blocked.
            if provider != local.0
                || opaque_source_id != local.1
                || ended_at.is_none()
                || !position.is_some_and(|position| (0..=host_position).contains(&position))
                || has_pending != 0
                || has_raw != 0
            {
                bail!("local predecessor is not an ended epoch whose progress the host holds");
            }
        }
    } else if local.7 != "initial" {
        bail!("new host-authority predecessor requires an initial local epoch");
    }

    let host_local: Option<(String, String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT registry.provider, registry.opaque_source_id, registry.ended_at,
                    lane.last_position
             FROM source_epoch_registry AS registry
             LEFT JOIN source_epoch_lane_state AS lane
               ON lane.source_epoch = registry.source_epoch AND lane.lane = 'durable'
             WHERE registry.source_epoch = ?1",
            [host_predecessor.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    match host_local {
        Some((provider, opaque_source_id, ended_at, position)) => {
            if provider != local.0
                || opaque_source_id != local.1
                || ended_at.is_none()
                || position.is_some_and(|position| position != 0 && position != host_position)
            {
                bail!("existing host-authority predecessor does not match local source lineage");
            }
            tx.execute(
                "UPDATE source_epoch_registry
                 SET start_reason = 'host_authority_reconciled', updated_at = ?1
                 WHERE source_epoch = ?2",
                params![now, host_predecessor.to_string()],
            )?;
        }
        None => {
            tx.execute(
                "INSERT INTO source_epoch_registry (
                     source_epoch, provider, opaque_source_id, file_incarnation,
                     predecessor_epoch, start_reason, max_observed_len, source_revision,
                     bound_session_id, created_at, updated_at, ended_at, end_reason
                 ) VALUES (?1, ?2, ?3, ?4, NULL, 'host_authority_reconciled', ?5, ?6,
                           ?7, ?8, ?8, ?8, 'host_authority_reconciled')",
                params![
                    host_predecessor.to_string(),
                    local.0,
                    local.1,
                    local.2,
                    local.3,
                    local.4,
                    local.5,
                    now,
                ],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO source_epoch_lane_state (
             source_epoch, lane, last_position, updated_at
         ) VALUES (?1, 'durable', ?2, ?3)
         ON CONFLICT(source_epoch, lane) DO UPDATE SET
             last_position = excluded.last_position,
             updated_at = excluded.updated_at
         WHERE source_epoch_lane_state.last_position = 0",
        params![host_predecessor.to_string(), host_position, now],
    )?;
    if previous_predecessor.as_deref() != Some(host_predecessor.to_string().as_str()) {
        let registry_changed = tx.execute(
            "UPDATE source_epoch_registry
             SET predecessor_epoch = ?1,
                 start_reason = 'host_authority_reconciled',
                 updated_at = ?2
             WHERE source_epoch = ?3 AND predecessor_epoch IS ?4
               AND ended_at IS NULL",
            params![
                host_predecessor.to_string(),
                now,
                source_epoch.to_string(),
                previous_predecessor
            ],
        )?;
        if registry_changed != 1 {
            bail!("local source epoch changed during host-authority recovery");
        }
    }
    let pending_changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "AND blocked_at IS NOT NULL
           AND block_kind = 'source_epoch_conflict_unresolved'",
        &[],
    )?;
    if pending_changed != 1 {
        bail!("blocked envelope changed during host-authority recovery");
    }
    tx.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), envelope_id],
    )?;
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            "Runtime Host proved the open predecessor after local epoch state loss",
            proof_json,
            now,
            body_digest(expected_request_body_zstd),
            body_digest(replacement_request_body_zstd),
            expected_request_body_zstd.len() as i64,
            replacement_request_body_zstd.len() as i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Move a recovered local epoch from a host predecessor that has since closed
/// to the open epoch that replaced it.
///
/// This is the second half of host-authority recovery. A POST can race another
/// retained epoch for the same source identity: by the time this successor is
/// retried, the predecessor proven on the first pass is closed and the host has
/// an open replacement. The retained body is still authoritative; only its
/// predecessor changes.
pub fn retarget_host_authority_predecessor(
    conn: &mut Connection,
    source_epoch: Uuid,
    stale_predecessor: Uuid,
    open_predecessor: Uuid,
    host_accepted_through: u64,
    envelope_id: &str,
    expected_request_body_zstd: &[u8],
    replacement_request_body_zstd: &[u8],
    proof_json: &str,
) -> Result<()> {
    if source_epoch == stale_predecessor
        || source_epoch == open_predecessor
        || stale_predecessor == open_predecessor
    {
        bail!("host-authority predecessor retarget would create an invalid lineage");
    }
    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let local: (
        String,
        String,
        String,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = tx
        .query_row(
            "SELECT provider, opaque_source_id, file_incarnation, max_observed_len,
                    source_revision, bound_session_id, predecessor_epoch
             FROM source_epoch_registry
             WHERE source_epoch = ?1 AND ended_at IS NULL",
            [source_epoch.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .context("host-authority retarget requires an active local epoch")?;
    if local.6.as_deref() != Some(stale_predecessor.to_string().as_str()) {
        bail!("host-authority retarget no longer matches the local predecessor");
    }
    let local_position: i64 = tx.query_row(
        "SELECT last_position FROM source_epoch_lane_state
         WHERE source_epoch = ?1 AND lane = 'durable'",
        [source_epoch.to_string()],
        |row| row.get(0),
    )?;
    if local_position != 0 {
        bail!("host-authority retarget requires an unacknowledged local epoch");
    }
    let stale_identity: (String, String) = tx
        .query_row(
            "SELECT provider, opaque_source_id FROM source_epoch_registry
             WHERE source_epoch = ?1 AND ended_at IS NOT NULL",
            [stale_predecessor.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("host-authority retarget requires the closed local predecessor marker")?;
    if stale_identity.0 != local.0 || stale_identity.1 != local.1 {
        bail!("closed host predecessor does not match the local source identity");
    }
    let host_position = to_sql_u64(host_accepted_through)?;
    if host_position <= 0 {
        bail!("open host predecessor must have a positive durable watermark");
    }
    let open_local: Option<(String, String, Option<String>, Option<i64>)> = tx
        .query_row(
            "SELECT registry.provider, registry.opaque_source_id, registry.ended_at,
                    lane.last_position
             FROM source_epoch_registry AS registry
             LEFT JOIN source_epoch_lane_state AS lane
               ON lane.source_epoch = registry.source_epoch AND lane.lane = 'durable'
             WHERE registry.source_epoch = ?1",
            [open_predecessor.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    match open_local {
        Some((provider, opaque_source_id, ended_at, position)) => {
            if provider != local.0
                || opaque_source_id != local.1
                || ended_at.is_none()
                || position.is_some_and(|position| position != 0 && position != host_position)
            {
                bail!("existing replacement marker does not match host authority");
            }
        }
        None => {
            tx.execute(
                "INSERT INTO source_epoch_registry (
                     source_epoch, provider, opaque_source_id, file_incarnation,
                     predecessor_epoch, start_reason, max_observed_len, source_revision,
                     bound_session_id, created_at, updated_at, ended_at, end_reason
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 'host_authority_reconciled', ?6, ?7,
                           ?8, ?9, ?9, ?9, 'host_authority_reconciled')",
                params![
                    open_predecessor.to_string(),
                    local.0,
                    local.1,
                    local.2,
                    stale_predecessor.to_string(),
                    local.3,
                    local.4,
                    local.5,
                    now,
                ],
            )?;
        }
    }
    tx.execute(
        "INSERT INTO source_epoch_lane_state (
             source_epoch, lane, last_position, updated_at
         ) VALUES (?1, 'durable', ?2, ?3)
         ON CONFLICT(source_epoch, lane) DO UPDATE SET
             last_position = excluded.last_position,
             updated_at = excluded.updated_at
         WHERE source_epoch_lane_state.last_position = 0",
        params![open_predecessor.to_string(), host_position, now],
    )?;
    let registry_changed = tx.execute(
        "UPDATE source_epoch_registry
         SET predecessor_epoch = ?1,
             start_reason = 'host_authority_reconciled',
             updated_at = ?2
         WHERE source_epoch = ?3 AND predecessor_epoch = ?4 AND ended_at IS NULL",
        params![
            open_predecessor.to_string(),
            now,
            source_epoch.to_string(),
            stale_predecessor.to_string(),
        ],
    )?;
    if registry_changed != 1 {
        bail!("local source epoch changed during host-authority retarget");
    }
    let pending_changed = replace_frozen_request_body(
        &tx,
        source_epoch,
        envelope_id,
        expected_request_body_zstd,
        replacement_request_body_zstd,
        "AND blocked_at IS NOT NULL
           AND block_kind = 'source_epoch_conflict_unresolved'",
        &[],
    )?;
    tx.execute(
        "UPDATE pending_source_envelope
         SET wake_at = '1970-01-01T00:00:00.000000000Z'
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), envelope_id],
    )?;
    if pending_changed != 1 {
        bail!("blocked envelope changed during host-authority retarget");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            "Runtime Host proved the recovered predecessor was replaced by a newer open epoch",
            proof_json,
            now,
            body_digest(expected_request_body_zstd),
            body_digest(replacement_request_body_zstd),
            expected_request_body_zstd.len() as i64,
            replacement_request_body_zstd.len() as i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Retire a quarantined request only after the Runtime Host proves that its
/// source epoch was closed in favor of a locally durable replacement epoch.
/// The exact frozen body and host proof remain durable in the supersession
/// audit even though the obsolete retry itself is removed.
pub fn retire_after_host_replacement(
    conn: &mut Connection,
    source_epoch: Uuid,
    envelope_id: &str,
    expected_range_start: u64,
    retired_through: u64,
    expected_request_body_zstd: &[u8],
    reason: &str,
    proof_json: &str,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let advanced = tx.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = 'durable' AND last_position = ?4",
        params![
            to_sql_u64(retired_through)?,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            to_sql_u64(expected_range_start)?,
        ],
    )?;
    if advanced != 1 {
        bail!("host replacement proof no longer matches the source durable cursor");
    }
    let guard = frozen_body_guard_sql("?3", "?4");
    let changed = tx.execute(
        &format!(
            "DELETE FROM pending_source_envelope
             WHERE source_epoch = ?1 AND envelope_id = ?2
               AND {guard}
               AND blocked_at IS NOT NULL
               AND block_kind = 'source_epoch_conflict'"
        ),
        params![
            source_epoch.to_string(),
            envelope_id,
            crate::state::payload_store::hash_bytes(expected_request_body_zstd),
            expected_request_body_zstd,
        ],
    )?;
    if changed != 1 {
        bail!("host replacement proof no longer matches the blocked pending envelope");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            reason,
            proof_json,
            Utc::now().to_rfc3339(),
            body_digest(expected_request_body_zstd),
            body_digest(&[]),
            expected_request_body_zstd.len() as i64,
            0_i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Retire a blocked request whose byte range was proven to contain no
/// canonical events or media. The raw request and proof remain in the
/// supersession audit, while the durable cursor advances past provider
/// startup metadata that Longhouse does not ingest.
pub fn retire_empty_source(
    conn: &mut Connection,
    source_epoch: Uuid,
    envelope_id: &str,
    expected_range_start: u64,
    retired_through: u64,
    expected_request_body_zstd: &[u8],
    reason: &str,
    proof_json: &str,
) -> Result<()> {
    if retired_through <= expected_range_start {
        bail!("empty source retirement must advance the durable cursor");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let advanced = tx.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = 'durable' AND last_position = ?4",
        params![
            to_sql_u64(retired_through)?,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            to_sql_u64(expected_range_start)?,
        ],
    )?;
    if advanced != 1 {
        bail!("empty source retirement proof no longer matches the durable cursor");
    }
    let guard = frozen_body_guard_sql("?3", "?4");
    let changed = tx.execute(
        &format!(
            "DELETE FROM pending_source_envelope
             WHERE source_epoch = ?1 AND envelope_id = ?2
               AND {guard}
               AND blocked_at IS NOT NULL
               AND block_kind = 'source_epoch_conflict_unresolved'"
        ),
        params![
            source_epoch.to_string(),
            envelope_id,
            crate::state::payload_store::hash_bytes(expected_request_body_zstd),
            expected_request_body_zstd,
        ],
    )?;
    if changed != 1 {
        bail!("empty source retirement proof no longer matches the blocked envelope");
    }
    tx.execute(
        "INSERT INTO pending_source_envelope_supersession (
             source_epoch, envelope_id, old_request_body_zstd,
             new_request_body_zstd, reason, proof_json, created_at,
             old_request_body_sha256, new_request_body_sha256,
             old_request_body_len, new_request_body_len
         ) VALUES (?1, ?2, x'', x'', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            source_epoch.to_string(),
            envelope_id,
            reason,
            proof_json,
            Utc::now().to_rfc3339(),
            body_digest(expected_request_body_zstd),
            body_digest(&[]),
            expected_request_body_zstd.len() as i64,
            0_i64,
        ],
    )?;
    tx.commit()?;
    Ok(())
}

/// Advance the durable cursor and forget the exact retry in one transaction.
pub fn acknowledge_and_delete(
    conn: &mut Connection,
    source_epoch: Uuid,
    expected_envelope_id: &str,
    expected_start: u64,
    acknowledged_through: u64,
) -> Result<()> {
    if acknowledged_through < expected_start {
        bail!("source epoch acknowledgement cannot move backward");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending_matches = tx
        .query_row(
            "SELECT envelope_id = ?2 AND range_start = ?3 AND range_end = ?4
             FROM pending_source_envelope
             WHERE source_epoch = ?1",
            params![
                source_epoch.to_string(),
                expected_envelope_id,
                to_sql_u64(expected_start)?,
                to_sql_u64(acknowledged_through)?,
            ],
            |row| row.get::<_, bool>(0),
        )
        .optional()?;
    if pending_matches.is_none() {
        let cursor: Option<i64> = tx
            .query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [source_epoch.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if cursor == Some(to_sql_u64(acknowledged_through)?) {
            tx.commit()?;
            return Ok(());
        }
        bail!("storage-v2 receipt has no matching pending envelope or acknowledged cursor");
    }
    if pending_matches == Some(false) {
        bail!("storage-v2 receipt does not match the durable pending envelope");
    }
    let changed = tx.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = 'durable' AND last_position = ?4",
        params![
            to_sql_u64(acknowledged_through)?,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            to_sql_u64(expected_start)?,
        ],
    )?;
    if changed != 1 {
        bail!("source epoch lane cursor changed before acknowledgement");
    }
    let payloads: Option<(Option<String>, Option<String>)> = tx
        .query_row(
            "SELECT media_objects_path, request_body_path FROM pending_source_envelope
             WHERE source_epoch = ?1 AND envelope_id = ?2",
            params![source_epoch.to_string(), expected_envelope_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let deleted = tx.execute(
        "DELETE FROM pending_source_envelope
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), expected_envelope_id],
    )?;
    if deleted != 1 {
        bail!("pending storage-v2 envelope disappeared during acknowledgement");
    }
    tx.commit()?;
    // The row retirement is durable before touching the filesystem. Reacquire
    // SQLite's writer lock so a concurrent publisher cannot commit a reference
    // between the retirement and this reclamation check.
    if let Some((media_path, request_path)) = payloads {
        let root = crate::state::payload_store::root_for_connection(conn)?;
        let reclaim_tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for relative_path in [media_path, request_path].into_iter().flatten() {
            let still_referenced: bool = reclaim_tx.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM pending_source_envelope
                     WHERE media_objects_path = ?1 OR request_body_path = ?1
                 )",
                [&relative_path],
                |row| row.get(0),
            )?;
            if !still_referenced {
                crate::state::payload_store::remove(&root, &relative_path)?;
            }
        }
        reclaim_tx.commit()?;
    }
    Ok(())
}

/// Replace a conflicting envelope with its unaccepted suffix after every
/// hosted prefix range has been proven from the persisted raw records.
pub fn reconcile_proven_prefix(
    conn: &mut Connection,
    source_epoch: Uuid,
    expected_envelope_id: &str,
    expected_start: u64,
    proven_through: u64,
    replacement: Option<&PendingSourceEnvelope>,
) -> Result<()> {
    if proven_through <= expected_start {
        bail!("source reconciliation must advance the cursor");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let old_end: i64 = tx
        .query_row(
            "SELECT range_end FROM pending_source_envelope
             WHERE source_epoch = ?1 AND envelope_id = ?2
               AND range_start = ?3 AND blocked_at IS NULL",
            params![
                source_epoch.to_string(),
                expected_envelope_id,
                to_sql_u64(expected_start)?,
            ],
            |row| row.get(0),
        )
        .context("reconciliation no longer matches the pending envelope")?;
    let old_end = u64::try_from(old_end).context("pending range end is negative")?;
    if proven_through > old_end {
        bail!("source reconciliation exceeds the pending envelope");
    }
    match replacement {
        Some(replacement)
            if replacement.source_epoch == source_epoch
                && replacement.range_start == proven_through
                && replacement.range_end == old_end => {}
        Some(_) => bail!("reconciled suffix does not exactly cover the pending remainder"),
        None if proven_through == old_end => {}
        None => bail!("reconciliation would discard an unaccepted suffix"),
    }
    let advanced = tx.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = 'durable' AND last_position = ?4",
        params![
            to_sql_u64(proven_through)?,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            to_sql_u64(expected_start)?,
        ],
    )?;
    if advanced != 1 {
        bail!("source epoch lane cursor changed before reconciliation");
    }
    let deleted = tx.execute(
        "DELETE FROM pending_source_envelope
         WHERE source_epoch = ?1 AND envelope_id = ?2",
        params![source_epoch.to_string(), expected_envelope_id],
    )?;
    if deleted != 1 {
        bail!("pending envelope disappeared during reconciliation");
    }
    if let Some(replacement) = replacement {
        let (request_blob, request_path, request_sha256, request_len) =
            seal_for_row(&tx, &replacement.request_body_zstd)?;
        let (media_blob, media_path, media_sha256, media_len) =
            seal_for_row(&tx, &replacement.media_objects_zstd)?;
        tx.execute(
            "INSERT INTO pending_source_envelope (
                source_epoch, source_path, range_start, range_end, envelope_id,
                request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                has_reply_evidence, has_more, created_at, attempt_count,
                last_attempt_at, blocked_at, block_kind, block_detail,
                media_objects_path, media_objects_sha256, media_objects_len,
                request_body_path, request_body_sha256, request_body_len
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                       0, NULL, NULL, NULL, NULL, ?13, ?14, ?15, ?16, ?17, ?18)",
            params![
                replacement.source_epoch.to_string(),
                replacement.source_path,
                to_sql_u64(replacement.range_start)?,
                to_sql_u64(replacement.range_end)?,
                replacement.envelope_id,
                request_blob,
                media_blob,
                to_sql_u64(replacement.raw_bytes)?,
                i64::try_from(replacement.event_count)
                    .context("event count exceeds SQLite INTEGER")?,
                replacement.has_reply_evidence,
                replacement.has_more,
                replacement.created_at,
                media_path,
                media_sha256,
                media_len,
                request_path,
                request_sha256,
                request_len,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
pub fn count(conn: &Connection) -> Result<u64> {
    let value: i64 = conn.query_row("SELECT COUNT(*) FROM pending_source_envelope", [], |row| {
        row.get(0)
    })?;
    u64::try_from(value).context("pending envelope count is negative")
}

/// Seal one payload for a row: bytes to a file, reference into the columns.
///
/// Returns the (empty) blob, the relative path, the content hash and the byte
/// length. An empty payload stays an empty blob with no reference — there is
/// nothing to freeze, and a zero-byte file per row would be worse than none.
fn seal_for_row(
    conn: &Connection,
    bytes: &[u8],
) -> Result<(Vec<u8>, Option<String>, Option<String>, i64)> {
    if bytes.is_empty() {
        return Ok((Vec::new(), None, None, 0));
    }
    let sealed = crate::state::payload_store::seal(
        &crate::state::payload_store::root_for_connection(conn)?,
        bytes,
    )?;
    Ok((
        Vec::new(),
        Some(sealed.relative_path),
        Some(sealed.sha256),
        i64::try_from(sealed.len).context("frozen payload exceeds SQLite INTEGER")?,
    ))
}

/// Replace a frozen request body, guarded by the identity of the body it
/// replaces.
///
/// The guard used to compare body bytes. The sealed hash is the same identity,
/// it costs nothing, and it still holds for a row whose body lives in a file —
/// whose blob column is empty, so a byte comparison would silently never match.
/// `extra_predicate` is the caller's own condition; its parameters must start at
/// `?9` because `?1`..`?8` are the new columns and the guard.
fn replace_frozen_request_body(
    conn: &Connection,
    source_epoch: Uuid,
    envelope_id: &str,
    expected_body: &[u8],
    replacement_body: &[u8],
    extra_predicate: &str,
    extra_params: &[&dyn rusqlite::ToSql],
) -> Result<usize> {
    let expected_sha256 = crate::state::payload_store::hash_bytes(expected_body);
    let (blob, path, sha256, len) = seal_for_row(conn, replacement_body)?;
    let epoch = source_epoch.to_string();
    let sql = format!(
        "UPDATE pending_source_envelope
         SET request_body_zstd = ?1, request_body_path = ?2,
             request_body_sha256 = ?3, request_body_len = ?4,
             blocked_at = NULL, block_kind = NULL, block_detail = NULL
         WHERE source_epoch = ?5 AND envelope_id = ?6
           AND (request_body_sha256 = ?7
                OR (request_body_sha256 IS NULL AND request_body_zstd = ?8))
           {extra_predicate}"
    );
    let mut params: Vec<&dyn rusqlite::ToSql> = vec![
        &blob,
        &path,
        &sha256,
        &len,
        &epoch,
        &envelope_id,
        &expected_sha256,
        &expected_body,
    ];
    params.extend_from_slice(extra_params);
    Ok(conn.execute(&sql, params.as_slice())?)
}

/// The SQL guard that a row still holds the body a caller expects.
///
/// Same rule as the replace guard: the sealed hash is the body's identity, and a
/// file-backed row's blob column is empty, so a byte comparison would silently
/// never match. The two placeholders are supplied by the caller because they
/// differ between an UPDATE and a DELETE.
fn frozen_body_guard_sql(sha_placeholder: &str, bytes_placeholder: &str) -> String {
    format!(
        "(request_body_sha256 = {sha_placeholder} \
         OR (request_body_sha256 IS NULL AND request_body_zstd = {bytes_placeholder}))"
    )
}

/// What one startup reconciliation found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PayloadReconciliation {
    /// Files no row references, removed.
    pub orphans_removed: usize,
    /// Rows whose frozen payload is gone and source file could not be verified
    /// intact on disk, now blocked and visible.
    pub missing_blocked: usize,
    /// Rows whose frozen payload was gone while the original backing file is
    /// still intact on disk through `range_end`, cleared so shipping can
    /// re-prepare from disk without manual intervention.
    pub missing_cleared: usize,
}

fn is_append_only_file_provider(provider: &str) -> bool {
    matches!(
        provider,
        "claude" | "codex" | "antigravity" | "gemini" | "pi" | "omp"
    )
}

fn source_file_intact_for_reprepare(
    provider: Option<&str>,
    source_path: &str,
    range_end: u64,
    stored_incarnation: Option<&str>,
) -> bool {
    // Only append-only file-backed JSONL providers use byte offsets directly
    // against `source_path`. Store-backed providers (Cursor, OpenCode) track
    // logical snapshot positions rather than file byte lengths, so their rows
    // must remain blocked as `payload_missing`.
    if !provider.is_some_and(is_append_only_file_provider) {
        return false;
    }
    let Some(stored_incarnation) = stored_incarnation else {
        return false;
    };
    let path = Path::new(source_path);
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() < range_end {
        return false;
    }
    let current = crate::state::file_identity::identity_from_metadata(&metadata);
    crate::state::file_identity::file_identities_match(Some(stored_incarnation), current.as_deref())
}

/// Reconcile the payload store against the rows that reference it.
///
/// Run at startup, before anything ships. An orphaned file wastes space and is
/// deleted. When a row's frozen payload is missing:
/// - If the row belongs to an append-only file-backed provider and the original
///   source file is still intact on disk through `range_end` with a matching
///   file incarnation, clear the stale pending row so the shipper re-prepares
///   from disk (and resyncs via the host manifest if that range was already
///   accepted before a crash).
/// - Otherwise hold the row blocked as `payload_missing` so evidence-at-risk
///   stays visible until inspected.
pub fn reconcile_frozen_payloads(conn: &Connection) -> Result<PayloadReconciliation> {
    // Publication and reclamation both use SQLite's writer lock. Holding an
    // immediate transaction across the reference snapshot and filesystem sweep
    // prevents a publisher from committing a row after the snapshot but before
    // an otherwise-live payload is classified as an orphan.
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let root = crate::state::payload_store::root_for_connection(&tx)?;
    let rows = {
        let mut statement = tx.prepare(
            "SELECT p.source_epoch, p.envelope_id, p.source_path, p.range_end,
                    p.media_objects_path, p.request_body_path,
                    r.provider, r.file_incarnation
             FROM pending_source_envelope p
             LEFT JOIN source_epoch_registry r ON r.source_epoch = p.source_epoch",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };

    let mut referenced = Vec::new();
    let mut missing_to_block = Vec::new();
    let mut missing_to_clear = Vec::new();
    for (
        source_epoch,
        envelope_id,
        source_path,
        range_end,
        media_path,
        request_path,
        provider,
        file_incarnation,
    ) in rows
    {
        let mut present_paths = Vec::new();
        let mut absent_paths = Vec::new();
        for relative_path in [media_path, request_path].into_iter().flatten() {
            if crate::state::payload_store::exists(&root, &relative_path) {
                present_paths.push(relative_path);
            } else {
                absent_paths.push(relative_path);
            }
        }
        if absent_paths.is_empty() {
            referenced.extend(present_paths);
        } else if source_file_intact_for_reprepare(
            provider.as_deref(),
            &source_path,
            range_end,
            file_incarnation.as_deref(),
        ) {
            // Do not keep surviving sibling payloads referenced; sweep will
            // reclaim them once the row is cleared.
            missing_to_clear.push((source_epoch, envelope_id));
        } else {
            referenced.extend(present_paths);
            for relative_path in absent_paths {
                missing_to_block.push((source_epoch.clone(), envelope_id.clone(), relative_path));
            }
        }
    }

    // Cursor raw records own payloads too, and a live record's file must not be
    // mistaken for an orphan: that would delete the only copy of evidence the
    // host has not receipted yet.
    referenced.extend(crate::state::cursor_store_records::referenced_payloads(
        &tx,
    )?);

    let report = crate::state::payload_store::sweep(&root, &referenced)?;
    let now = Utc::now().to_rfc3339();
    let mut missing_cleared = 0;
    for (source_epoch, envelope_id) in missing_to_clear {
        let removed = tx.execute(
            "DELETE FROM pending_source_envelope
             WHERE source_epoch = ?1 AND envelope_id = ?2",
            params![source_epoch, envelope_id],
        )?;
        missing_cleared += removed;
    }
    let mut missing_blocked = 0;
    for (source_epoch, envelope_id, relative_path) in missing_to_block {
        let changed = tx.execute(
            "UPDATE pending_source_envelope
             SET blocked_at = COALESCE(blocked_at, ?1),
                 block_kind = ?2,
                 block_detail = ?3,
                 wake_at = '1970-01-01T00:00:00.000000000Z'
             WHERE source_epoch = ?4 AND envelope_id = ?5",
            params![
                now,
                BlockKind::PayloadMissing.as_str(),
                format!("frozen payload {relative_path} is missing"),
                source_epoch,
                envelope_id,
            ],
        )?;
        missing_blocked += changed;
    }
    let reconciliation = PayloadReconciliation {
        orphans_removed: report.orphans_removed,
        missing_blocked,
        missing_cleared,
    };
    tx.commit()?;
    Ok(reconciliation)
}

/// Same, with the payload root already resolved: a transaction that is about to
/// be committed can no longer be borrowed for its path.
fn hydrate_media_from(
    root: &Path,
    envelope: PendingSourceEnvelope,
) -> Result<PendingSourceEnvelope> {
    let mut hydrated = envelope;
    for (path, digest, bytes) in [
        (
            &hydrated.media_objects_path,
            &hydrated.media_objects_sha256,
            &mut hydrated.media_objects_zstd,
        ),
        (
            &hydrated.request_body_path,
            &hydrated.request_body_sha256,
            &mut hydrated.request_body_zstd,
        ),
    ] {
        if let Some(expected) = digest {
            if let Some(path) = path {
                *bytes = crate::state::payload_store::read(root, path, expected)?;
            } else {
                anyhow::ensure!(
                    body_digest(bytes) == *expected,
                    "inline frozen payload does not match its recorded hash"
                );
            }
        }
    }
    // The reference is storage, not identity: a loaded envelope must compare
    // equal to the candidate that produced it, and every consumer works from the
    // bytes. Reads of the reference itself (the acknowledgement unlink and the
    // sweep) go to the row, which is where it is authoritative.
    hydrated.media_objects_path = None;
    hydrated.media_objects_sha256 = None;
    hydrated.request_body_path = None;
    hydrated.request_body_sha256 = None;
    Ok(hydrated)
}

fn row_to_pending(row: &rusqlite::Row<'_>) -> rusqlite::Result<PendingSourceEnvelope> {
    let source_epoch: String = row.get(0)?;
    let range_start: i64 = row.get(2)?;
    let range_end: i64 = row.get(3)?;
    let raw_bytes: i64 = row.get(7)?;
    let event_count: i64 = row.get(8)?;
    let attempt_count: i64 = row.get(12)?;
    Ok(PendingSourceEnvelope {
        source_epoch: Uuid::parse_str(&source_epoch).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        source_path: row.get(1)?,
        range_start: from_sql_u64(2, range_start)?,
        range_end: from_sql_u64(3, range_end)?,
        envelope_id: row.get(4)?,
        request_body_zstd: row.get(5)?,
        media_objects_zstd: row.get(6)?,
        media_objects_path: row.get(17)?,
        media_objects_sha256: row.get(18)?,
        request_body_path: row.get(19)?,
        request_body_sha256: row.get(20)?,
        raw_bytes: from_sql_u64(7, raw_bytes)?,
        event_count: usize::try_from(event_count).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                8,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })?,
        has_reply_evidence: row.get(9)?,
        has_more: row.get(10)?,
        created_at: row.get(11)?,
        attempt_count: from_sql_u64(12, attempt_count)?,
        last_attempt_at: row.get(13)?,
        blocked_at: row.get(14)?,
        block_kind: row.get(15)?,
        block_detail: row.get(16)?,
    })
}

fn to_sql_u64(value: u64) -> Result<i64> {
    i64::try_from(value).context("source envelope value exceeds SQLite INTEGER")
}

fn from_sql_u64(index: usize, value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{
        attach_host_authority_predecessor, block_kind_is_reconciling, body_digest,
        defer_reexamination, pending_outbox_has_capacity, persist_or_load,
        persist_or_load_with_limit, quarantine, replace_request_body_after_lineage_repair,
        retained_envelope_bytes, retarget_host_authority_predecessor,
        retire_after_host_replacement, retry_paths, snapshot, sortable_wake_at,
        PendingSourceEnvelope, MAX_PENDING_OUTBOX_BYTES,
    };
    use crate::state::db::open_db;
    use rusqlite::params;
    use uuid::Uuid;

    #[test]
    fn failed_checkpoint_rolls_back_the_range_and_its_anchor() {
        use crate::state::source_epoch::{content_anchor, record_content_anchor, ContentAnchor};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        for inline in [true, false] {
            let epoch = Uuid::new_v4();
            register_epoch(&conn, epoch, "claude");
            let row = candidate(epoch, "/tmp/session.jsonl");
            let error = super::persist_with_checkpoint(&mut conn, &row, inline, |tx| {
                record_content_anchor(
                    tx,
                    epoch,
                    row.range_start,
                    &ContentAnchor::new(row.range_end, b"a"),
                    chrono::Utc::now(),
                )?;
                anyhow::bail!("injected checkpoint failure")
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "injected checkpoint failure");
            assert!(!super::exists_for_epoch(&conn, epoch).unwrap());
            assert!(content_anchor(&conn, epoch, row.range_end)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn pending_outbox_capacity_is_exact_and_overflow_safe() {
        assert!(pending_outbox_has_capacity(
            MAX_PENDING_OUTBOX_BYTES - 1,
            1,
            MAX_PENDING_OUTBOX_BYTES
        ));
        assert!(!pending_outbox_has_capacity(
            MAX_PENDING_OUTBOX_BYTES,
            1,
            MAX_PENDING_OUTBOX_BYTES
        ));
        assert!(!pending_outbox_has_capacity(
            u64::MAX,
            u64::MAX,
            MAX_PENDING_OUTBOX_BYTES
        ));
    }

    #[test]
    fn wake_timestamps_sort_in_time_order_within_the_same_second() {
        let whole = chrono::DateTime::parse_from_rfc3339("2026-08-08T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let fractional = whole + chrono::Duration::milliseconds(500);

        let whole = sortable_wake_at(&whole);
        let fractional = sortable_wake_at(&fractional);
        assert_eq!(whole, "2026-08-08T12:00:00.000000000Z");
        assert_eq!(fractional, "2026-08-08T12:00:00.500000000Z");
        assert!(
            whole < fractional,
            "SQLite TEXT order must match time order"
        );
    }

    #[test]
    fn a_blocked_source_is_postponed_rather_than_removed() {
        // The whole shape of the fix: quarantine sets a future wake_at instead
        // of excluding the row, so it is invisible *now* and due *later*. If a
        // future change filters on blocked_at again, the second assertion here
        // keeps passing while the third starts failing.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        persist_or_load(&mut conn, &candidate(epoch, "/tmp/blocked.jsonl")).unwrap();

        assert_eq!(retry_paths(&conn).unwrap().len(), 1, "due immediately");

        quarantine(&conn, epoch, "source_epoch_conflict", "range gap").unwrap();
        assert!(
            retry_paths(&conn).unwrap().is_empty(),
            "a freshly blocked source is postponed, not due right now"
        );

        // Time passing is the only thing that should bring it back.
        conn.execute(
            "UPDATE pending_source_envelope SET wake_at = '1970-01-01T00:00:00+00:00'",
            [],
        )
        .unwrap();
        assert_eq!(
            retry_paths(&conn).unwrap().len(),
            1,
            "once due, a blocked source is scheduled like any other row; it is \
             re-examined against host truth and stays blocked only if there is \
             genuinely nothing to do"
        );
    }

    #[test]
    fn a_new_engine_re_judges_blocked_rows_without_waiting_out_the_old_backoff() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let blocked = Uuid::new_v4();
        let ready = Uuid::new_v4();
        register_epoch(&conn, blocked, "codex");
        register_epoch(&conn, ready, "codex");
        persist_or_load(&mut conn, &candidate(blocked, "/tmp/blocked.jsonl")).unwrap();
        persist_or_load(&mut conn, &candidate(ready, "/tmp/ready.jsonl")).unwrap();
        quarantine(
            &conn,
            blocked,
            "source_epoch_conflict_unresolved",
            "old verdict",
        )
        .unwrap();
        assert!(
            !retry_paths(&conn)
                .unwrap()
                .iter()
                .any(|p| p.source_path == "/tmp/blocked.jsonl"),
            "the unresolved floor postpones the row for hours"
        );

        assert_eq!(super::wake_blocked_for_new_engine(&conn).unwrap(), 1);

        assert!(
            retry_paths(&conn)
                .unwrap()
                .iter()
                .any(|p| p.source_path == "/tmp/blocked.jsonl"),
            "a restarted engine looks at blocked work now"
        );
        // Looking again and finding nothing to do restores the backoff.
        defer_reexamination(&conn, blocked).unwrap();
        assert!(!retry_paths(&conn)
            .unwrap()
            .iter()
            .any(|p| p.source_path == "/tmp/blocked.jsonl"));
        // Only blocked rows are touched.
        assert_eq!(super::wake_blocked_for_new_engine(&conn).unwrap(), 1);
    }

    #[test]
    fn transient_retry_backoff_defers_unblocked_rows_and_wakes_on_host_change() {
        assert_eq!(
            super::transient_retry_backoff(1),
            chrono::Duration::seconds(5)
        );
        assert_eq!(
            super::transient_retry_backoff(2),
            chrono::Duration::seconds(15)
        );
        assert_eq!(
            super::transient_retry_backoff(3),
            chrono::Duration::seconds(30)
        );
        assert_eq!(
            super::transient_retry_backoff(4),
            chrono::Duration::seconds(60)
        );
        assert_eq!(
            super::transient_retry_backoff(5),
            chrono::Duration::seconds(300)
        );
        assert_eq!(
            super::transient_retry_backoff(99),
            chrono::Duration::seconds(300)
        );

        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "antigravity");
        persist_or_load(&mut conn, &candidate(epoch, "/tmp/stalled.jsonl")).unwrap();
        assert_eq!(retry_paths(&conn).unwrap().len(), 1);

        super::defer_transient_retry(&conn, epoch, chrono::Duration::seconds(60)).unwrap();
        assert!(
            retry_paths(&conn).unwrap().is_empty(),
            "deferred unblocked row waits until wake_at"
        );
        let remaining = super::next_unblocked_wake_delay_for_path(
            &conn,
            std::path::Path::new("/tmp/stalled.jsonl"),
        )
        .unwrap()
        .expect("future wake delay");
        assert!(remaining > std::time::Duration::from_secs(30));

        assert_eq!(super::wake_deferred_unblocked(&conn).unwrap(), 1);
        assert_eq!(
            retry_paths(&conn).unwrap().len(),
            1,
            "host serving-generation change wakes deferred unblocked rows immediately"
        );
    }

    #[test]
    fn a_shared_database_can_have_due_and_deferred_envelopes() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let stalled = Uuid::new_v4();
        let due = Uuid::new_v4();
        for epoch in [stalled, due] {
            register_epoch(&conn, epoch, "opencode");
            let mut row = candidate(epoch, "/tmp/shared.db");
            if epoch == due {
                row.envelope_id = "b".repeat(64);
            }
            persist_or_load(&mut conn, &row).unwrap();
        }
        super::defer_transient_retry(&conn, stalled, chrono::Duration::seconds(60)).unwrap();
        assert_eq!(retry_paths(&conn).unwrap().len(), 1);
        assert!(super::retry_delay_for_epoch(&conn, due).unwrap().is_none());
        assert!(super::retry_delay_for_epoch(&conn, stalled)
            .unwrap()
            .is_some());
    }

    #[test]
    fn a_server_older_refusal_retries_within_minutes_not_hours() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let older = Uuid::new_v4();
        let invalid = Uuid::new_v4();
        register_epoch(&conn, older, "codex");
        register_epoch(&conn, invalid, "codex");
        persist_or_load(&mut conn, &candidate(older, "/tmp/older.jsonl")).unwrap();
        persist_or_load(&mut conn, &candidate(invalid, "/tmp/invalid.jsonl")).unwrap();
        quarantine(&conn, older, super::SERVER_OLDER_KIND, "old server").unwrap();
        quarantine(&conn, invalid, "envelope_rejected", "bad").unwrap();
        // Blocked for two days: the age curve alone would say six hours.
        conn.execute(
            "UPDATE pending_source_envelope SET blocked_at = ?1",
            [(chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339()],
        )
        .unwrap();
        defer_reexamination(&conn, older).unwrap();
        defer_reexamination(&conn, invalid).unwrap();
        let wake = |epoch: Uuid| -> String {
            conn.query_row(
                "SELECT wake_at FROM pending_source_envelope WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap()
        };
        let soon = sortable_wake_at(&(chrono::Utc::now() + chrono::Duration::minutes(6)));
        let later = sortable_wake_at(&(chrono::Utc::now() + chrono::Duration::hours(5)));
        assert!(
            wake(older) < soon,
            "server-older waits at most five minutes"
        );
        assert!(
            wake(invalid) > later,
            "a plain rejection keeps the six-hour floor"
        );
        assert!(block_kind_is_reconciling(Some(super::SERVER_OLDER_KIND)));
    }

    #[test]
    fn a_new_host_build_wakes_only_server_older_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let older = Uuid::new_v4();
        let invalid = Uuid::new_v4();
        register_epoch(&conn, older, "codex");
        register_epoch(&conn, invalid, "codex");
        persist_or_load(&mut conn, &candidate(older, "/tmp/older.jsonl")).unwrap();
        persist_or_load(&mut conn, &candidate(invalid, "/tmp/invalid.jsonl")).unwrap();
        quarantine(&conn, older, super::SERVER_OLDER_KIND, "old server").unwrap();
        quarantine(&conn, invalid, "envelope_rejected", "bad").unwrap();
        assert!(retry_paths(&conn).unwrap().is_empty());

        assert_eq!(super::wake_server_older_blocks(&conn).unwrap(), 1);

        let due = retry_paths(&conn).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].source_path, "/tmp/older.jsonl");
    }

    #[test]
    fn a_changed_verdict_relabels_a_server_older_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "codex");
        persist_or_load(&mut conn, &candidate(epoch, "/tmp/older.jsonl")).unwrap();
        quarantine(&conn, epoch, super::SERVER_OLDER_KIND, "old server").unwrap();
        super::relabel_block(&conn, epoch, "envelope_rejected", "really bad").unwrap();
        let (kind, detail): (String, String) = conn
            .query_row(
                "SELECT block_kind, block_detail FROM pending_source_envelope",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (kind.as_str(), detail.as_str()),
            ("envelope_rejected", "really bad")
        );
    }

    #[test]
    fn only_version_wording_makes_a_refusal_server_older() {
        use super::refusal_is_server_older as older;
        assert!(older(
            "invalid_envelope",
            "session fields do not match protocol v2"
        ));
        assert!(older("unsupported_protocol_version", "nope"));
        assert!(older("invalid_envelope", "Unsupported schema version 3"));
        assert!(!older("invalid_envelope", "refused"));
        assert!(!older(
            "invalid_envelope",
            "render object exceeds the size limit"
        ));
    }

    #[test]
    fn host_authority_recovery_completes_an_existing_predecessor_without_a_lane() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let current = Uuid::new_v4();
        let host = Uuid::new_v4();
        register_epoch(&conn, current, "cursor");
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, '2026-07-15T00:00:00Z')",
            [current.to_string()],
        )
        .unwrap();
        persist_or_load(&mut conn, &candidate(current, "/tmp/partial-rebind.db")).unwrap();
        quarantine(
            &conn,
            current,
            "source_epoch_conflict_unresolved",
            "host predecessor omitted from lane state",
        )
        .unwrap();
        conn.execute(
            "UPDATE source_epoch_registry
             SET predecessor_epoch = ?1, start_reason = 'truncation'
             WHERE source_epoch = ?2",
            params![host.to_string(), current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 predecessor_epoch, start_reason, max_observed_len,
                 created_at, updated_at, ended_at, end_reason
             ) SELECT ?1, provider, opaque_source_id, file_incarnation,
                      NULL, 'initial', max_observed_len,
                      created_at, updated_at, updated_at, 'truncation'
               FROM source_epoch_registry WHERE source_epoch = ?2",
            params![host.to_string(), current.to_string()],
        )
        .unwrap();
        let pending = super::load_for_epoch(&conn, current).unwrap().unwrap();

        attach_host_authority_predecessor(
            &mut conn,
            current,
            host,
            137,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement-body",
            r#"{"proof":"host manifest"}"#,
        )
        .unwrap();

        let host_lane: i64 = conn
            .query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [host.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(host_lane, 137);
        let repaired = super::load_for_epoch(&conn, current).unwrap().unwrap();
        assert!(repaired.blocked_at.is_none());
        assert_eq!(repaired.request_body_zstd, b"replacement-body");
    }

    #[test]
    fn host_authority_recovery_skips_an_ended_zero_progress_local_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let current = Uuid::new_v4();
        let stale = Uuid::new_v4();
        let host = Uuid::new_v4();
        register_epoch(&conn, current, "cursor");
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, '2026-08-31T00:00:00Z')",
            [current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 predecessor_epoch, start_reason, max_observed_len,
                 source_revision, bound_session_id, created_at, updated_at,
                 ended_at, end_reason
             ) SELECT ?1, provider, opaque_source_id, file_incarnation,
                      NULL, 'initial', max_observed_len, source_revision,
                      bound_session_id, created_at, updated_at,
                      '2026-08-31T00:00:00Z', 'revision_change'
               FROM source_epoch_registry WHERE source_epoch = ?2",
            params![stale.to_string(), current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, '2026-08-31T00:00:00Z')",
            [stale.to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE source_epoch_registry
             SET predecessor_epoch = ?1, start_reason = 'revision_change'
             WHERE source_epoch = ?2",
            params![stale.to_string(), current.to_string()],
        )
        .unwrap();
        persist_or_load(&mut conn, &candidate(current, "/tmp/revised-store.db")).unwrap();
        quarantine(
            &conn,
            current,
            "source_epoch_conflict_unresolved",
            "host predecessor survived a lost local registry",
        )
        .unwrap();
        let pending = super::load_for_epoch(&conn, current).unwrap().unwrap();

        crate::state::cursor_store_records::append_unseen_cursor_records(
            &mut conn,
            stale,
            &[b"retained".to_vec()],
        )
        .unwrap();
        let error = attach_host_authority_predecessor(
            &mut conn,
            current,
            host,
            78,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement-body",
            r#"{"proof":"host manifest"}"#,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("local predecessor is not an ended epoch whose progress the host holds"));
        conn.execute(
            "DELETE FROM cursor_store_raw_record WHERE source_epoch = ?1",
            [stale.to_string()],
        )
        .unwrap();

        attach_host_authority_predecessor(
            &mut conn,
            current,
            host,
            78,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement-body",
            r#"{"proof":"host manifest"}"#,
        )
        .unwrap();

        let predecessor: String = conn
            .query_row(
                "SELECT predecessor_epoch FROM source_epoch_registry
                 WHERE source_epoch = ?1",
                [current.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(predecessor, host.to_string());
        let stale_position: i64 = conn
            .query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [stale.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stale_position, 0);
        let repaired = super::load_for_epoch(&conn, current).unwrap().unwrap();
        assert!(repaired.blocked_at.is_none());
        assert_eq!(repaired.request_body_zstd, b"replacement-body");
    }

    /// A successor blocked behind a predecessor the host has never seen, where
    /// that predecessor is an ended local epoch claiming `stale_position`.
    fn blocked_successor_of_phantom_predecessor(
        dir: &tempfile::TempDir,
        stale_position: i64,
    ) -> (rusqlite::Connection, Uuid, Uuid, PendingSourceEnvelope) {
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let current = Uuid::new_v4();
        let stale = Uuid::new_v4();
        register_epoch(&conn, current, "codex");
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, '2026-09-28T00:00:00Z')",
            [current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 predecessor_epoch, start_reason, max_observed_len,
                 source_revision, bound_session_id, created_at, updated_at,
                 ended_at, end_reason
             ) SELECT ?1, provider, opaque_source_id, file_incarnation,
                      NULL, 'initial', max_observed_len, source_revision,
                      bound_session_id, created_at, updated_at,
                      '2026-09-28T00:00:00Z', 'replacement'
               FROM source_epoch_registry WHERE source_epoch = ?2",
            params![stale.to_string(), current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', ?2, '2026-08-31T00:00:00Z')",
            params![stale.to_string(), stale_position],
        )
        .unwrap();
        conn.execute(
            "UPDATE source_epoch_registry
             SET predecessor_epoch = ?1, start_reason = 'replacement'
             WHERE source_epoch = ?2",
            params![stale.to_string(), current.to_string()],
        )
        .unwrap();
        persist_or_load(
            &mut conn,
            &candidate(current, "/tmp/rewritten-rollout.jsonl"),
        )
        .unwrap();
        quarantine(
            &conn,
            current,
            "source_epoch_conflict_unresolved",
            "predecessor the host has never seen",
        )
        .unwrap();
        let pending = super::load_for_epoch(&conn, current).unwrap().unwrap();
        (conn, current, stale, pending)
    }

    #[test]
    fn host_authority_recovery_steps_over_a_predecessor_whose_progress_the_host_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, current, stale, pending) =
            blocked_successor_of_phantom_predecessor(&dir, 78);
        let host = Uuid::new_v4();

        attach_host_authority_predecessor(
            &mut conn,
            current,
            host,
            78,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement-body",
            r#"{"proof":"host manifest"}"#,
        )
        .unwrap();

        let predecessor: String = conn
            .query_row(
                "SELECT predecessor_epoch FROM source_epoch_registry WHERE source_epoch = ?1",
                [current.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(predecessor, host.to_string());
        let host_lane: i64 = conn
            .query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [host.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(host_lane, 78);
        // The phantom is kept, ended, as the evidence of what local state said.
        let stale_ended: bool = conn
            .query_row(
                "SELECT ended_at IS NOT NULL FROM source_epoch_registry WHERE source_epoch = ?1",
                [stale.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(stale_ended);
        let repaired = super::load_for_epoch(&conn, current).unwrap().unwrap();
        assert!(repaired.blocked_at.is_none());
        assert_eq!(repaired.request_body_zstd, b"replacement-body");
    }

    #[test]
    fn host_authority_recovery_refuses_a_predecessor_claiming_more_than_the_host_holds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, current, _stale, pending) =
            blocked_successor_of_phantom_predecessor(&dir, 100);

        let error = attach_host_authority_predecessor(
            &mut conn,
            current,
            Uuid::new_v4(),
            78,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement-body",
            r#"{"proof":"host manifest"}"#,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("local predecessor is not an ended epoch whose progress the host holds"));
        let still_blocked = super::load_for_epoch(&conn, current).unwrap().unwrap();
        assert!(still_blocked.blocked_at.is_some());
    }

    #[test]
    fn host_authority_retarget_advances_a_closed_recovered_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let current = Uuid::new_v4();
        let closed = Uuid::new_v4();
        let open = Uuid::new_v4();
        register_epoch(&conn, current, "claude");
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, '2026-08-31T00:00:00Z')",
            [current.to_string()],
        )
        .unwrap();
        persist_or_load(&mut conn, &candidate(current, "/tmp/replaced-host.jsonl")).unwrap();
        quarantine(
            &conn,
            current,
            "source_epoch_conflict_unresolved",
            "recovered predecessor closed",
        )
        .unwrap();
        conn.execute(
            "UPDATE source_epoch_registry
             SET predecessor_epoch = ?1, start_reason = 'host_authority_reconciled'
             WHERE source_epoch = ?2",
            params![closed.to_string(), current.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 predecessor_epoch, start_reason, max_observed_len,
                 created_at, updated_at, ended_at, end_reason
             ) SELECT ?1, provider, opaque_source_id, file_incarnation,
                      NULL, 'host_authority_reconciled', max_observed_len,
                      created_at, updated_at, updated_at, 'host_authority_reconciled'
               FROM source_epoch_registry WHERE source_epoch = ?2",
            params![closed.to_string(), current.to_string()],
        )
        .unwrap();
        let pending = super::load_for_epoch(&conn, current).unwrap().unwrap();

        retarget_host_authority_predecessor(
            &mut conn,
            current,
            closed,
            open,
            211,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"retargeted-body",
            r#"{"proof":"replacement chain"}"#,
        )
        .unwrap();

        let predecessor: String = conn
            .query_row(
                "SELECT predecessor_epoch FROM source_epoch_registry
                 WHERE source_epoch = ?1",
                [current.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(predecessor, open.to_string());
        let open_position: i64 = conn
            .query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [open.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(open_position, 211);
        let repaired = super::load_for_epoch(&conn, current).unwrap().unwrap();
        assert!(repaired.blocked_at.is_none());
        assert_eq!(repaired.request_body_zstd, b"retargeted-body");
    }

    #[test]
    fn repeated_blocks_back_off_instead_of_spinning() {
        // Without a growing interval, removing the absorbing state just trades
        // it for a manifest fetch on every watcher tick.
        //
        // The interval must widen with how long the row has been *blocked*.
        // Driving it from `attempt_count` did not work: `mark_attempt` only
        // increments while `blocked_at IS NULL`, so a quarantined row's count
        // is frozen and every deferral recomputed the same delay. Two envelopes
        // sat at `attempt_count = 2` and were re-examined every 15 minutes for
        // three days.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        persist_or_load(&mut conn, &candidate(epoch, "/tmp/blocked.jsonl")).unwrap();
        quarantine(&conn, epoch, "source_epoch_conflict", "gap").unwrap();

        let read_wake = |conn: &rusqlite::Connection| -> chrono::DateTime<chrono::Utc> {
            let raw: String = conn
                .query_row("SELECT wake_at FROM pending_source_envelope", [], |row| {
                    row.get(0)
                })
                .unwrap();
            chrono::DateTime::parse_from_rfc3339(&raw)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };

        // Freshly blocked: shortest interval.
        assert!(
            read_wake(&conn).signed_duration_since(chrono::Utc::now())
                < chrono::Duration::minutes(5),
            "a freshly blocked row should be looked at again soon"
        );

        // Age the block by three days, exactly as the incident rows had.
        // attempt_count stays frozen at its pre-block value on purpose: if the
        // curve still read it, this would not widen.
        let long_ago = (chrono::Utc::now() - chrono::Duration::days(3)).to_rfc3339();
        conn.execute(
            "UPDATE pending_source_envelope SET blocked_at = ?1, attempt_count = 2",
            [&long_ago],
        )
        .unwrap();
        defer_reexamination(&conn, epoch).unwrap();

        let widened = read_wake(&conn).signed_duration_since(chrono::Utc::now());
        assert!(
            widened > chrono::Duration::hours(5),
            "a source blocked for three days must back off to hours, not keep \
             its original minutes-scale interval (got {widened})"
        );
    }

    #[test]
    fn a_block_with_no_local_recovery_is_examined_far_less_often() {
        // `retry_paths` refuses to filter blocked rows out, because filtering is
        // what created the original absorbing state. So the only lever left for
        // a block that cannot clear locally is to look at it rarely — otherwise
        // an unresolved source pays a manifest fetch forever for an answer that
        // cannot change.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();

        let reconciling = Uuid::new_v4();
        register_epoch(&conn, reconciling, "claude");
        persist_or_load(&mut conn, &candidate(reconciling, "/tmp/a.jsonl")).unwrap();
        quarantine(&conn, reconciling, "source_epoch_conflict", "gap").unwrap();

        let unresolved = Uuid::new_v4();
        register_epoch(&conn, unresolved, "claude");
        persist_or_load(&mut conn, &candidate(unresolved, "/tmp/b.jsonl")).unwrap();
        quarantine(
            &conn,
            unresolved,
            "source_epoch_conflict_unresolved",
            "host has no epoch",
        )
        .unwrap();

        defer_reexamination(&conn, reconciling).unwrap();
        defer_reexamination(&conn, unresolved).unwrap();

        let wake_of = |epoch: Uuid| -> chrono::Duration {
            let raw: String = conn
                .query_row(
                    "SELECT wake_at FROM pending_source_envelope WHERE source_epoch = ?1",
                    [epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            chrono::DateTime::parse_from_rfc3339(&raw)
                .unwrap()
                .with_timezone(&chrono::Utc)
                .signed_duration_since(chrono::Utc::now())
        };

        assert!(
            wake_of(reconciling) < chrono::Duration::hours(1),
            "a block a local path can settle should still be retried promptly"
        );
        assert!(
            wake_of(unresolved) >= chrono::Duration::hours(5),
            "a block needing remote authority must not be re-examined on the \
             same schedule as one this engine can actually fix"
        );
    }

    #[test]
    fn the_blocked_split_is_emitted_and_sums_to_the_total() {
        // These two counters were read by three consumers and produced by
        // nobody, so device.rs took its "requires repair" fallback for every
        // block and a healing source looked identical to a stuck one.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();

        let healing = Uuid::new_v4();
        register_epoch(&conn, healing, "claude");
        persist_or_load(&mut conn, &candidate(healing, "/tmp/healing.jsonl")).unwrap();
        quarantine(&conn, healing, "source_epoch_conflict", "range gap").unwrap();

        let stuck = Uuid::new_v4();
        register_epoch(&conn, stuck, "claude");
        persist_or_load(&mut conn, &candidate(stuck, "/tmp/stuck.jsonl")).unwrap();
        quarantine(
            &conn,
            stuck,
            "source_epoch_conflict_unresolved",
            "host has no epoch",
        )
        .unwrap();

        let state = snapshot(&conn).unwrap();
        assert_eq!(state.blocked_source_count, 2);
        assert_eq!(state.reconciling_blocked_source_count, 1);
        assert_eq!(state.unresolved_blocked_source_count, 1);
        assert_eq!(
            state.reconciling_blocked_source_count + state.unresolved_blocked_source_count,
            state.blocked_source_count,
            "the split must account for every blocked source or consumers will \
             silently under-report one side"
        );
    }

    #[test]
    fn an_unknown_block_kind_counts_as_needing_a_human() {
        // Failing closed matters here: a new block kind nobody has written
        // recovery for must not be reported as quietly healing.
        assert!(!block_kind_is_reconciling(Some("something_new")));
        assert!(!block_kind_is_reconciling(None));
        assert!(block_kind_is_reconciling(Some("source_epoch_conflict")));
        assert!(!block_kind_is_reconciling(Some(
            "source_epoch_conflict_unresolved"
        )));
    }

    #[test]
    fn a_host_code_this_engine_does_not_know_round_trips_intact() {
        // The kind can come from the Runtime Host (storage_v2_shipper blocks
        // with conflict.code), so a newer host can send something this binary
        // has never seen. It must survive parse/serialize unchanged, or the
        // diagnostic that would explain the block is destroyed by the engine
        // that failed to understand it.
        let kind = super::BlockKind::parse("some_future_host_code");
        assert_eq!(
            kind,
            super::BlockKind::Unrecognized("some_future_host_code".to_string())
        );
        assert_eq!(kind.as_str(), "some_future_host_code");
    }

    #[test]
    fn known_block_kinds_round_trip() {
        for value in [
            "source_epoch_conflict",
            "source_epoch_conflict_unresolved",
            "storage_target_changed",
        ] {
            assert_eq!(super::BlockKind::parse(value).as_str(), value);
        }
    }

    #[test]
    fn tiny_tail_is_atomic_with_its_row_and_verified_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let epoch = Uuid::new_v4();
        let original = candidate(epoch, "/tmp/tail.jsonl");
        {
            let mut conn = open_db(Some(&db)).unwrap();
            register_epoch(&conn, epoch, "codex");
            assert_eq!(
                super::persist_text_tail(&mut conn, &original).unwrap(),
                original
            );
            assert_eq!(retained_envelope_bytes(&conn).unwrap(), 2);
            let inline: bool = conn
                .query_row(
                    "SELECT request_body_path IS NULL AND media_objects_path IS NULL
                    AND length(request_body_zstd) = 1 AND length(media_objects_zstd) = 1
                 FROM pending_source_envelope",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(inline);
        }
        let mut conn = open_db(Some(&db)).unwrap();
        super::reconcile_frozen_payloads(&conn).unwrap();
        let mut changed = original.clone();
        changed.request_body_zstd = vec![9];
        assert_eq!(
            super::persist_text_tail(&mut conn, &changed).unwrap(),
            original
        );
        conn.execute(
            "UPDATE pending_source_envelope SET request_body_zstd = X'00'",
            [],
        )
        .unwrap();
        assert!(super::load_for_epoch(&conn, epoch)
            .unwrap_err()
            .to_string()
            .contains("recorded hash"));
    }

    #[test]
    fn text_tails_spill_to_files_for_large_bodies_or_a_full_working_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let mut persist_size = |size: u64| {
            let epoch = Uuid::new_v4();
            register_epoch(&conn, epoch, "codex");
            let mut row = candidate(epoch, "/tmp/tail.jsonl");
            // The fixture already has a one-byte media field.
            row.request_body_zstd = vec![3; size as usize - 1];
            assert_eq!(super::persist_text_tail(&mut conn, &row).unwrap(), row);
            conn.query_row(
                "SELECT request_body_path IS NULL AND media_objects_path IS NULL
                 FROM pending_source_envelope WHERE source_epoch = ?1",
                [epoch.to_string()],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        };
        assert!(!persist_size(super::MAX_INLINE_OUTBOX_BYTES + 1));
        for _ in 0..super::MAX_INLINE_OUTBOX_BYTES / super::MAX_INLINE_ENVELOPE_BYTES {
            assert!(persist_size(super::MAX_INLINE_ENVELOPE_BYTES));
        }
        assert!(!persist_size(2));
    }

    #[test]
    fn frozen_payloads_live_in_the_payload_store_not_the_row() {
        // The row keeps a reference; the bytes are a file. This is the shape
        // that lets the database stay small enough to answer a launch-time
        // write, and the ordering that keeps it safe: payloads go only after the
        // row that named them is gone.
        let dir = tempfile::tempdir().unwrap();
        {
            let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
            let epoch = Uuid::new_v4();
            register_epoch(&conn, epoch, "claude");
            // The acknowledgement compare-and-swaps the durable lane cursor, so
            // the lane has to exist, exactly as it does in production.
            conn.execute(
                "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
                 VALUES (?1, 'durable', 0, '2026-07-15T00:00:00Z')",
                [epoch.to_string()],
            )
            .unwrap();
            let candidate = candidate(epoch, "/tmp/media.jsonl");
            let media = candidate.media_objects_zstd.clone();

            let persisted = persist_or_load(&mut conn, &candidate).unwrap();
            assert_eq!(
                persisted.media_objects_zstd, media,
                "the round trip must return the exact bytes"
            );

            let (
                media_blob,
                media_path,
                media_sha,
                media_len,
                request_blob,
                request_path,
                request_len,
            ): (
                i64,
                Option<String>,
                Option<String>,
                Option<i64>,
                i64,
                Option<String>,
                Option<i64>,
            ) = conn
                .query_row(
                    "SELECT length(media_objects_zstd), media_objects_path,
                            media_objects_sha256, media_objects_len,
                            length(request_body_zstd), request_body_path, request_body_len
                     FROM pending_source_envelope WHERE source_epoch = ?1",
                    [epoch.to_string()],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                            row.get(6)?,
                        ))
                    },
                )
                .unwrap();
            assert_eq!(media_blob, 0, "the row must not keep a second media copy");
            assert_eq!(request_blob, 0, "the row must not keep a second body copy");
            assert_eq!(
                media_len,
                Some(media.len() as i64),
                "the cap counts media bytes"
            );
            assert_eq!(
                request_len,
                Some(persisted.request_body_zstd.len() as i64),
                "the cap counts body bytes"
            );
            let media_path = media_path.expect("a file-backed row names its media payload");
            let request_path = request_path.expect("a file-backed row names its body");
            assert!(media_sha.is_some_and(|sha| sha.len() == 64));
            let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
            assert!(
                root.join(&media_path).exists(),
                "the media payload must be on disk"
            );
            assert!(
                root.join(&request_path).exists(),
                "the body must be on disk"
            );

            super::acknowledge_and_delete(
                &mut conn,
                epoch,
                &persisted.envelope_id,
                persisted.range_start,
                persisted.range_end,
            )
            .unwrap();

            assert!(
                !root.join(&media_path).exists(),
                "an acknowledged media payload must be removed, and only after its row"
            );
            assert!(
                !root.join(&request_path).exists(),
                "an acknowledged request body must be removed, and only after its row"
            );
        }
    }

    #[test]
    fn shared_frozen_payload_survives_first_ack_and_reclaims_after_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let first_epoch = Uuid::new_v4();
        let second_epoch = Uuid::new_v4();
        for epoch in [first_epoch, second_epoch] {
            register_epoch(&conn, epoch, "claude");
            conn.execute(
                "INSERT INTO source_epoch_lane_state
                     (source_epoch, lane, last_position, updated_at)
                 VALUES (?1, 'durable', 0, '2026-07-15T00:00:00Z')",
                [epoch.to_string()],
            )
            .unwrap();
        }

        // Distinct rows can legitimately seal identical non-empty bytes. The
        // file is content-addressed, so its lifetime belongs to all row refs.
        let first = persist_or_load(
            &mut conn,
            &candidate(first_epoch, "/tmp/shared-first.jsonl"),
        )
        .unwrap();
        let second = persist_or_load(
            &mut conn,
            &candidate(second_epoch, "/tmp/shared-second.jsonl"),
        )
        .unwrap();
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        let paths: (String, String) = conn
            .query_row(
                "SELECT media_objects_path, request_body_path
                 FROM pending_source_envelope WHERE source_epoch = ?1",
                [first_epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let second_paths: (String, String) = conn
            .query_row(
                "SELECT media_objects_path, request_body_path
                 FROM pending_source_envelope WHERE source_epoch = ?1",
                [second_epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            paths, second_paths,
            "identical bytes share both sealed files"
        );
        assert!(root.join(&paths.0).exists());
        assert!(root.join(&paths.1).exists());

        super::acknowledge_and_delete(
            &mut conn,
            first_epoch,
            &first.envelope_id,
            first.range_start,
            first.range_end,
        )
        .unwrap();
        assert!(
            root.join(&paths.0).exists(),
            "the second row still references media"
        );
        assert!(
            root.join(&paths.1).exists(),
            "the second row still references body"
        );

        let remaining = super::load_for_epoch(&conn, second_epoch).unwrap().unwrap();
        assert_eq!(remaining.request_body_zstd, second.request_body_zstd);
        assert_eq!(remaining.media_objects_zstd, second.media_objects_zstd);

        super::acknowledge_and_delete(
            &mut conn,
            second_epoch,
            &second.envelope_id,
            second.range_start,
            second.range_end,
        )
        .unwrap();
        assert!(
            !root.join(&paths.0).exists(),
            "the final media ref was retired"
        );
        assert!(
            !root.join(&paths.1).exists(),
            "the final body ref was retired"
        );
    }

    #[test]
    fn a_rejected_envelope_leaves_no_payload_behind() {
        // The capacity check runs before sealing, so a refused candidate costs a
        // decision and nothing else. Sealing first would leave a file per
        // rejection for the sweep to clean.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();

        let refused =
            persist_or_load_with_limit(&mut conn, &candidate(epoch, "/tmp/too-big.jsonl"), 1);
        assert!(refused.is_err(), "the candidate must be refused");
        let leftovers = std::fs::read_dir(&root)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "a refused candidate must not seal anything");
        assert_eq!(super::count(&conn).unwrap(), 0);
    }

    #[test]
    fn a_payload_left_after_acknowledgement_is_swept() {
        // An unlink that never happened (a crash between commit and removal, or a
        // failed remove) leaves a file no row references. That is exactly the
        // orphan shape, and the next reconciliation deletes it.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES (?1, 'durable', 0, '2026-07-15T00:00:00Z')",
            [epoch.to_string()],
        )
        .unwrap();
        let persisted = persist_or_load(&mut conn, &candidate(epoch, "/tmp/sweep.jsonl")).unwrap();
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        let (media_path, request_path): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT media_objects_path, request_body_path FROM pending_source_envelope
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let paths: Vec<String> = [media_path, request_path].into_iter().flatten().collect();
        assert_eq!(paths.len(), 2);

        // Acknowledgement removes the row and its payloads...
        super::acknowledge_and_delete(
            &mut conn,
            epoch,
            &persisted.envelope_id,
            persisted.range_start,
            persisted.range_end,
        )
        .unwrap();
        assert_eq!(super::count(&conn).unwrap(), 0);

        // ...but a removal that did not happen leaves an orphan, and nothing may
        // ship from it.
        for relative in &paths {
            std::fs::create_dir_all(root.join(relative).parent().unwrap()).ok();
            std::fs::write(root.join(relative), b"leftover").unwrap();
        }
        let report = super::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(report.orphans_removed, paths.len());
        assert_eq!(report.missing_blocked, 0);
        for relative in &paths {
            assert!(!root.join(relative).exists());
        }
    }

    #[test]
    fn reconciliation_removes_orphans_and_holds_a_row_whose_payload_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        let persisted = persist_or_load(&mut conn, &candidate(epoch, "/tmp/lost.jsonl")).unwrap();

        // An orphan left by a crash between sealing and committing the row.
        std::fs::create_dir_all(root.join("ff")).unwrap();
        std::fs::write(root.join("ff/orphan.zst"), b"nobody references me").unwrap();

        let report = super::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(
            report.orphans_removed, 1,
            "an unreferenced payload is deleted"
        );
        assert_eq!(
            report.missing_blocked, 0,
            "every referenced payload is present"
        );
        assert!(!root.join("ff/orphan.zst").exists());

        // Now the payload is lost. The row must be held, not shipped empty.
        let (media_path, request_path): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT media_objects_path, request_body_path FROM pending_source_envelope
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        for relative in [media_path, request_path].into_iter().flatten() {
            std::fs::remove_file(root.join(&relative)).unwrap();
        }

        let report = super::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(report.missing_blocked, 2, "both payloads are gone");
        let (kind, detail): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT block_kind, block_detail FROM pending_source_envelope
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind.as_deref(), Some("payload_missing"));
        assert!(detail.unwrap_or_default().contains("is missing"));
        let state = snapshot(&conn).unwrap();
        assert_eq!(
            state.blocked_source_count, 1,
            "the held intent must be visible in the outbox diagnostics"
        );
        assert_eq!(state.pending_count, 0);
        assert_eq!(persisted.source_epoch, epoch);
    }

    #[test]
    fn reconciliation_clears_missing_payload_when_source_file_is_intact() {
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("session.jsonl");
        std::fs::write(&source_path, vec![b'x'; 256]).unwrap();
        let metadata = std::fs::metadata(&source_path).unwrap();
        let incarnation = crate::state::file_identity::identity_from_metadata(&metadata).unwrap();

        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        let epoch = Uuid::new_v4();
        let now = chrono::Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'claude', 'src', ?2, 'initial', 256, ?3, ?3)",
            params![epoch.to_string(), incarnation, now],
        )
        .unwrap();

        let env = candidate(epoch, source_path.to_str().unwrap());
        persist_or_load(&mut conn, &env).unwrap();

        // Simulate a WAL rollback after the frozen payload was unlinked on ACK:
        // the pending row remains, one or both .zst files are gone, and the
        // original source file is still intact on disk through range_end.
        let (media_path, request_path): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT media_objects_path, request_body_path FROM pending_source_envelope
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        std::fs::remove_file(root.join(request_path.unwrap())).unwrap();

        let report = super::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(report.missing_cleared, 1);
        assert_eq!(report.missing_blocked, 0);
        assert_eq!(
            super::count(&conn).unwrap(),
            0,
            "stale row must be cleared so shipping re-prepares from the intact source file"
        );
        // The surviving sibling media file is now unreferenced and swept as an orphan.
        if let Some(media_rel) = media_path {
            assert!(!root.join(media_rel).exists());
        }
    }

    #[test]
    fn reconciliation_keeps_truncated_and_store_provider_rows_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let truncated_path = dir.path().join("truncated.jsonl");
        std::fs::write(&truncated_path, vec![b'x'; 256]).unwrap();
        let truncated_incarnation = crate::state::file_identity::identity_from_metadata(
            &std::fs::metadata(&truncated_path).unwrap(),
        )
        .unwrap();

        let cursor_db_path = dir.path().join("state.vscdb");
        std::fs::write(&cursor_db_path, vec![b'y'; 4096]).unwrap();
        let cursor_incarnation = crate::state::file_identity::identity_from_metadata(
            &std::fs::metadata(&cursor_db_path).unwrap(),
        )
        .unwrap();

        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        let now = chrono::Utc::now().to_rfc3339();

        let truncated_epoch = Uuid::new_v4();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'claude', 'src-trunc', ?2, 'initial', 256, ?3, ?3)",
            params![truncated_epoch.to_string(), truncated_incarnation, now],
        )
        .unwrap();
        let mut truncated_env = candidate(truncated_epoch, truncated_path.to_str().unwrap());
        truncated_env.range_end = 256;
        persist_or_load(&mut conn, &truncated_env).unwrap();

        let cursor_epoch = Uuid::new_v4();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'cursor', 'src-cursor', ?2, 'initial', 4096, ?3, ?3)",
            params![cursor_epoch.to_string(), cursor_incarnation, now],
        )
        .unwrap();
        let mut cursor_env = candidate(cursor_epoch, cursor_db_path.to_str().unwrap());
        cursor_env.request_body_zstd = b"distinct-cursor-request-body".to_vec();
        persist_or_load(&mut conn, &cursor_env).unwrap();

        // Truncate the JSONL file below range_end, and remove request payloads for both.
        std::fs::write(&truncated_path, b"tiny").unwrap();
        for epoch in [truncated_epoch, cursor_epoch] {
            let req_path: Option<String> = conn
                .query_row(
                    "SELECT request_body_path FROM pending_source_envelope WHERE source_epoch = ?1",
                    [epoch.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            std::fs::remove_file(root.join(req_path.unwrap())).unwrap();
        }

        let report = super::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(
            report.missing_cleared, 0,
            "neither truncated file nor cursor store row may be auto-cleared"
        );
        assert_eq!(report.missing_blocked, 2);
        assert_eq!(super::count(&conn).unwrap(), 2);
    }

    #[test]
    fn quarantined_bytes_remain_inside_the_outbox_cap() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let blocked_epoch = Uuid::new_v4();
        register_epoch(&conn, blocked_epoch, "claude");
        let blocked = candidate(blocked_epoch, "blocked");
        persist_or_load(&mut conn, &blocked).unwrap();
        assert!(quarantine(
            &conn,
            blocked_epoch,
            "source_epoch_conflict",
            "proof mismatch"
        )
        .unwrap());
        let live_epoch = Uuid::new_v4();
        register_epoch(&conn, live_epoch, "claude");
        let live = candidate(live_epoch, "live");
        persist_or_load(&mut conn, &live).unwrap();

        let state = snapshot(&conn).unwrap();
        assert_eq!(state.blocked_source_count, 1);
        assert_eq!(state.pending_count, 1);
        assert_eq!(state.pending_bytes, 2);
        assert_eq!(state.blocked_bytes, 2);
        assert_eq!(
            retained_envelope_bytes(&conn).unwrap(),
            state.pending_bytes + state.blocked_bytes,
            "the capacity check must include quarantined evidence"
        );
    }

    #[test]
    fn blocked_bytes_at_the_limit_reject_a_new_envelope() {
        // Use a tiny limit so this exercises the real transactional capacity
        // gate without allocating a 1 GiB fixture.
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let blocked_epoch = Uuid::new_v4();
        register_epoch(&conn, blocked_epoch, "claude");
        persist_or_load_with_limit(
            &mut conn,
            &candidate(blocked_epoch, "/tmp/blocked.jsonl"),
            3,
        )
        .unwrap();
        quarantine(
            &conn,
            blocked_epoch,
            "source_epoch_conflict",
            "proof mismatch",
        )
        .unwrap();

        let next_epoch = Uuid::new_v4();
        register_epoch(&conn, next_epoch, "codex");
        let error =
            persist_or_load_with_limit(&mut conn, &candidate(next_epoch, "/tmp/next.jsonl"), 3)
                .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("pending outbox byte limit exceeded (3 bytes)"),
            "unexpected capacity error: {error:#}"
        );
        assert_eq!(retained_envelope_bytes(&conn).unwrap(), 2);
        assert!(super::load_for_epoch(&conn, next_epoch).unwrap().is_none());
    }

    #[test]
    fn retry_paths_are_provider_scoped_deduplicated_and_time_gated() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let active = Uuid::new_v4();
        let second = Uuid::new_v4();
        let blocked = Uuid::new_v4();
        for (epoch, provider, source_id) in [
            (active, "codex", "source-a"),
            (second, "codex", "source-b"),
            (blocked, "claude", "source-c"),
        ] {
            conn.execute(
                "INSERT INTO source_epoch_registry (
                     source_epoch, provider, opaque_source_id, file_incarnation,
                     start_reason, max_observed_len, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 'fixture', 'initial', 1, ?4, ?4)",
                params![
                    epoch.to_string(),
                    provider,
                    source_id,
                    "2026-07-15T00:00:00Z"
                ],
            )
            .unwrap();
        }
        let mut first = candidate(active, "/tmp/shared.jsonl");
        first.raw_bytes = 3;
        persist_or_load(&mut conn, &first).unwrap();
        let mut same_path = candidate(second, "/tmp/shared.jsonl");
        same_path.raw_bytes = 5;
        same_path.envelope_id = "b".repeat(64);
        persist_or_load(&mut conn, &same_path).unwrap();
        let blocked_envelope = candidate(blocked, "/tmp/blocked.jsonl");
        persist_or_load(&mut conn, &blocked_envelope).unwrap();
        quarantine(&conn, blocked, "fixture", "blocked").unwrap();

        // Selection is by time due. A freshly blocked source is postponed, not
        // excluded — it carries a future `wake_at` and returns on its own once
        // that passes. `a_blocked_source_is_postponed_rather_than_removed`
        // covers the full cycle including the return; this case exists for the
        // provider scoping and same-path deduplication.
        let paths = retry_paths(&conn).unwrap();
        assert_eq!(
            paths,
            vec![super::PendingSourceRetryPath {
                provider: "codex".to_string(),
                source_path: "/tmp/shared.jsonl".to_string(),
                raw_bytes: 8,
            }],
            "two epochs on one path collapse into a single job, and the blocked \
             claude source is due later rather than now"
        );
    }

    #[test]
    fn lineage_repair_is_audited_and_only_unblocks_missing_predecessors() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'cursor', 'fixture-source', 'fixture',
                       'initial', 1, ?2, ?2)",
            params![epoch.to_string(), "2026-07-15T00:00:00Z"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, ?2)",
            params![epoch.to_string(), "2026-07-15T00:00:00Z"],
        )
        .unwrap();
        let pending = candidate(epoch, "/tmp/cursor.db");
        persist_or_load(&mut conn, &pending).unwrap();
        quarantine(
            &conn,
            epoch,
            "source_epoch_conflict_unresolved",
            "source_epoch_not_found: predecessor is absent",
        )
        .unwrap();

        replace_request_body_after_lineage_repair(
            &mut conn,
            epoch,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"replacement",
            "fixture lineage proof",
            r#"{"v":1,"fixture":true}"#,
        )
        .unwrap();
        let repaired = super::load_for_epoch(&conn, epoch).unwrap().unwrap();
        assert_eq!(repaired.request_body_zstd, b"replacement");
        assert!(repaired.blocked_at.is_none());
        // The audit identifies the bodies rather than storing them. Keeping
        // both in full cost ~2.4MB a row and nothing in production ever read
        // them back, so a digest carries the property that matters: proof of
        // which body replaced which.
        let audit: (Vec<u8>, Vec<u8>, String, String, String, String, i64, i64) = conn
            .query_row(
                "SELECT old_request_body_zstd, new_request_body_zstd, reason, proof_json,
                        old_request_body_sha256, new_request_body_sha256,
                        old_request_body_len, new_request_body_len
                 FROM pending_source_envelope_supersession WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert!(audit.0.is_empty(), "bodies are no longer retained");
        assert!(audit.1.is_empty(), "bodies are no longer retained");
        assert_eq!(audit.2, "fixture lineage proof");
        assert_eq!(audit.3, r#"{"v":1,"fixture":true}"#);
        assert_eq!(audit.4, body_digest(&pending.request_body_zstd));
        assert_eq!(audit.5, body_digest(b"replacement"));
        assert_eq!(audit.6, pending.request_body_zstd.len() as i64);
        assert_eq!(audit.7, b"replacement".len() as i64);
        assert!(replace_request_body_after_lineage_repair(
            &mut conn,
            epoch,
            &pending.envelope_id,
            &pending.request_body_zstd,
            b"stale replacement",
            "stale proof",
            r#"{"v":1}"#,
        )
        .is_err());
        let audit_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_source_envelope_supersession WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(audit_count, 1);
    }

    #[test]
    fn host_replacement_proof_retires_exact_blocked_body_with_audit() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'cursor', 'fixture-source', 'fixture',
                       'initial', 1, ?2, ?2)",
            params![epoch.to_string(), "2026-07-15T00:00:00Z"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO source_epoch_lane_state (
                 source_epoch, lane, last_position, updated_at
             ) VALUES (?1, 'durable', 0, ?2)",
            params![epoch.to_string(), "2026-07-15T00:00:00Z"],
        )
        .unwrap();
        let pending = candidate(epoch, "/tmp/cursor.db");
        persist_or_load(&mut conn, &pending).unwrap();
        quarantine(
            &conn,
            epoch,
            "source_epoch_conflict",
            "fixture replacement conflict",
        )
        .unwrap();

        retire_after_host_replacement(
            &mut conn,
            epoch,
            &pending.envelope_id,
            pending.range_start,
            pending.range_end,
            &pending.request_body_zstd,
            "fixture host replacement proof",
            r#"{"v":1,"fixture":true}"#,
        )
        .unwrap();
        assert!(super::load_for_epoch(&conn, epoch).unwrap().is_none());
        assert_eq!(
            conn.query_row(
                "SELECT last_position FROM source_epoch_lane_state
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                [epoch.to_string()],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            1
        );
        let audit: (Vec<u8>, String, String, i64) = conn
            .query_row(
                "SELECT old_request_body_zstd, reason,
                        old_request_body_sha256, old_request_body_len
                 FROM pending_source_envelope_supersession WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert!(audit.0.is_empty(), "bodies are no longer retained");
        assert_eq!(audit.1, "fixture host replacement proof");
        assert_eq!(audit.2, body_digest(&pending.request_body_zstd));
        assert_eq!(audit.3, pending.request_body_zstd.len() as i64);
    }

    #[test]
    fn load_for_reads_do_not_block_on_concurrent_writer_lock() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.db");
        let mut writer = crate::state::db::open_db(Some(&db_path)).unwrap();
        let reader = crate::state::db::open_connection(&db_path).unwrap();
        reader
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();

        let epoch = Uuid::new_v4();
        register_epoch(&writer, epoch, "claude");
        let pending = candidate(epoch, "/tmp/concurrent.jsonl");
        let _ = persist_or_load(&mut writer, &pending).unwrap();

        // Hold an active SQLite write lock on `writer`. Pure reads on `reader`
        // must succeed immediately under WAL without acquiring a write lock.
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let by_path = super::load_for_path(&reader, "/tmp/concurrent.jsonl").unwrap();
        let by_source =
            super::load_for_source(&reader, "claude", &format!("source-{epoch}")).unwrap();
        let by_epoch = super::load_for_epoch(&reader, epoch).unwrap();
        writer.execute_batch("ROLLBACK").unwrap();

        assert_eq!(by_path.unwrap().source_epoch, epoch);
        assert_eq!(by_source.unwrap().source_epoch, epoch);
        assert_eq!(by_epoch.unwrap().source_epoch, epoch);
    }

    /// The first-import "database is locked" errors: every prepared envelope
    /// used to write and fsync its payload files while holding SQLite's writer
    /// lock, so on a busy disk the other path jobs' writes queued past the
    /// 5 s busy timeout. With a zero busy timeout the probe below fails with
    /// SQLITE_BUSY the moment the lock is held across the seal.
    #[test]
    fn sealing_payloads_does_not_hold_the_writer_lock() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("state.db");
        let mut conn = open_db(Some(&db_path)).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");

        let probe: std::rc::Rc<std::cell::RefCell<Option<rusqlite::Result<()>>>> =
            Default::default();
        let observed = probe.clone();
        let probe_db = db_path.clone();
        crate::state::payload_store::test_hooks::set_after_publish(move |_| {
            let other = crate::state::db::open_connection(&probe_db).unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            *observed.borrow_mut() = Some(other.execute_batch("BEGIN IMMEDIATE; COMMIT;"));
        });

        let pending = candidate(epoch, "/tmp/import.jsonl");
        let persisted = persist_or_load(&mut conn, &pending).unwrap();

        let probe = probe.borrow_mut().take().expect("a payload was sealed");
        assert!(
            probe.is_ok(),
            "another connection must be able to write while a payload is sealed: {probe:?}"
        );
        assert_eq!(persisted, pending);
    }

    #[test]
    fn a_payload_reclaimed_before_the_lock_is_sealed_again() {
        // Payloads are content-addressed, so another row's acknowledgement can
        // reclaim the same bytes between the unlocked seal and the insert. The
        // row must still be committed with its file on disk.
        let temp = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&temp.path().join("state.db"))).unwrap();
        let epoch = Uuid::new_v4();
        register_epoch(&conn, epoch, "claude");
        crate::state::payload_store::test_hooks::set_after_publish(|target| {
            std::fs::remove_file(target).unwrap();
        });

        let pending = candidate(epoch, "/tmp/reclaimed.jsonl");
        assert_eq!(persist_or_load(&mut conn, &pending).unwrap(), pending);
        assert_eq!(
            super::load_for_epoch(&conn, epoch).unwrap(),
            Some(pending),
            "the reloaded row hydrates from a payload that exists"
        );
    }

    /// Register the epoch a pending row points at.
    ///
    /// `pending_source_envelope` carries a foreign key to
    /// `source_epoch_registry`, so a fixture that skips this cannot insert at
    /// all. Tests that forgot it failed with a bare "FOREIGN KEY constraint
    /// failed" rather than anything about what they were checking.
    fn register_epoch(conn: &rusqlite::Connection, source_epoch: Uuid, provider: &str) {
        conn.execute(
            "INSERT OR IGNORE INTO source_epoch_registry (
                 source_epoch, provider, opaque_source_id, file_incarnation,
                 start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, ?2, ?3, 'fixture', 'initial', 1, ?4, ?4)",
            params![
                source_epoch.to_string(),
                provider,
                format!("source-{source_epoch}"),
                "2026-07-15T00:00:00Z"
            ],
        )
        .unwrap();
    }

    fn candidate(source_epoch: Uuid, source_path: &str) -> PendingSourceEnvelope {
        PendingSourceEnvelope {
            source_epoch,
            source_path: source_path.to_string(),
            range_start: 0,
            range_end: 1,
            envelope_id: "a".repeat(64),
            request_body_zstd: vec![1],
            media_objects_zstd: vec![2],
            media_objects_path: None,
            media_objects_sha256: None,
            request_body_path: None,
            request_body_sha256: None,
            raw_bytes: 1,
            event_count: 1,
            has_reply_evidence: true,
            has_more: false,
            created_at: "2026-07-15T00:00:00Z".to_string(),
            attempt_count: 0,
            last_attempt_at: None,
            blocked_at: None,
            block_kind: None,
            block_detail: None,
        }
    }
}
