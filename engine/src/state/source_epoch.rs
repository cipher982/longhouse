//! Durable parser-independent source epochs shared by live and archive lanes.
//!
//! A path or provider source id is not an epoch: files can be replaced in
//! place, truncated, or replayed from an earlier cursor. This registry gives
//! both shipping lanes the same durable UUID while retaining every superseded
//! epoch as a predecessor chain.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

use super::file_identity::{
    file_identities_match, identity_from_metadata, strongest_matching_file_identity,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceLane {
    Durable,
}

impl SourceLane {
    fn as_str(self) -> &'static str {
        match self {
            Self::Durable => "durable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpochStartReason {
    Initial,
    Replacement,
    Truncation,
    RevisionChange,
    Rewrite,
    Rewind,
    SessionRebind,
    HostAuthorityReconciled,
}

impl EpochStartReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Replacement => "replacement",
            Self::Truncation => "truncation",
            Self::RevisionChange => "revision_change",
            Self::Rewrite => "rewrite",
            Self::Rewind => "rewind",
            Self::SessionRebind => "session_rebind",
            Self::HostAuthorityReconciled => "host_authority_reconciled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceChangeHint {
    None,
    Rewrite,
    #[allow(dead_code)]
    Rewind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEpochResolution {
    pub source_epoch: Uuid,
    pub predecessor_epoch: Option<Uuid>,
    pub created: bool,
    pub start_reason: EpochStartReason,
    pub opened_at: String,
    pub bound_session_id: Option<String>,
}

#[derive(Debug, Clone)]
struct ActiveEpoch {
    source_epoch: Uuid,
    file_incarnation: String,
    predecessor_epoch: Option<Uuid>,
    start_reason: EpochStartReason,
    max_observed_len: u64,
    source_revision: Option<String>,
    bound_session_id: Option<String>,
    opened_at: String,
}

/// Observe a real file and resolve its shared durable source epoch.
pub fn observe_file(
    conn: &mut Connection,
    provider: &str,
    opaque_source_id: &str,
    path: &Path,
    lane: SourceLane,
    position: u64,
    source_revision: Option<&str>,
    bound_session_id: Option<&str>,
    change_hint: SourceChangeHint,
) -> Result<SourceEpochResolution> {
    let metadata = path
        .metadata()
        .with_context(|| format!("reading source metadata: {}", path.display()))?;
    let incarnation = identity_from_metadata(&metadata).ok_or_else(|| {
        anyhow::anyhow!("source file has no stable incarnation: {}", path.display())
    })?;
    observe_source(
        conn,
        provider,
        opaque_source_id,
        &incarnation,
        metadata.len(),
        lane,
        position,
        source_revision,
        bound_session_id,
        change_hint,
    )
}

/// Resolve an epoch from an already-captured file observation.
pub fn observe_source(
    conn: &mut Connection,
    provider: &str,
    opaque_source_id: &str,
    file_incarnation: &str,
    source_len: u64,
    lane: SourceLane,
    position: u64,
    source_revision: Option<&str>,
    bound_session_id: Option<&str>,
    change_hint: SourceChangeHint,
) -> Result<SourceEpochResolution> {
    if provider.is_empty() || opaque_source_id.is_empty() || file_incarnation.is_empty() {
        bail!("source epoch identity fields must be non-empty");
    }
    let observed_source_len = source_len;
    let observed_position = position;
    let source_revision = source_revision
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let bound_session_id = bound_session_id
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let source_len = i64::try_from(source_len).context("source length exceeds SQLite INTEGER")?;
    let position = i64::try_from(position).context("source position exceeds SQLite INTEGER")?;
    let observation = Observation {
        file_incarnation,
        source_len,
        position,
        source_revision,
        bound_session_id,
        change_hint,
    };

    // A reconciliation scan re-observes every source on the machine and almost
    // none of them moved. Decide that from a read-only snapshot: an unchanged
    // source must not take SQLite's writer lock, dirty a WAL page, or move a
    // timestamp. Anything that would change the registry falls through to the
    // write path below, which re-reads under the writer lock.
    {
        let snapshot = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        if let Some(active) = load_active_epoch(&snapshot, provider, opaque_source_id)? {
            if let Some(lane_position) = load_lane_position(&snapshot, active.source_epoch, lane)? {
                let reason = effective_rotation_reason(
                    &snapshot,
                    provider,
                    opaque_source_id,
                    &active,
                    lane_position,
                    &observation,
                )?;
                // A braked source is answered from the snapshot too, so a
                // file that keeps changing does not take the writer lock on
                // every look while it waits.
                if reason.is_some() {
                    check_rotation_budget(&snapshot, provider, opaque_source_id)?;
                }
                if reason.is_none() && registry_row_is_current(&active, &observation) {
                    return Ok(SourceEpochResolution {
                        source_epoch: active.source_epoch,
                        predecessor_epoch: active.predecessor_epoch,
                        created: false,
                        start_reason: active.start_reason,
                        opened_at: active.opened_at,
                        bound_session_id: active
                            .bound_session_id
                            .or_else(|| bound_session_id.map(str::to_string)),
                    });
                }
            }
        }
    }

    let now = Utc::now().to_rfc3339();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let active = load_active_epoch(&tx, provider, opaque_source_id)?;
    let active_lane_position = match active.as_ref() {
        Some(active) => load_lane_position(&tx, active.source_epoch, lane)?.unwrap_or(0),
        None => 0,
    };
    if active.is_none() && observed_position > observed_source_len {
        bail!(
            "source position {observed_position} exceeds new source length {observed_source_len}"
        );
    }
    let rotate_reason = match active.as_ref() {
        Some(active) => effective_rotation_reason(
            &tx,
            provider,
            opaque_source_id,
            active,
            active_lane_position,
            &observation,
        )?,
        None => None,
    };
    if rotate_reason.is_some() {
        check_rotation_budget(&tx, provider, opaque_source_id)?;
    }
    let previous_revision = active
        .as_ref()
        .and_then(|active| active.source_revision.clone());

    let resolved = match (active, rotate_reason) {
        (Some(active), None) => {
            let persisted_incarnation =
                strongest_matching_file_identity(&active.file_incarnation, file_incarnation)
                    .expect("non-rotated source identities must match");
            tx.execute(
                "UPDATE source_epoch_registry
                 SET file_incarnation = ?1,
                     max_observed_len = MAX(max_observed_len, ?2),
                     source_revision = COALESCE(?3, source_revision),
                     bound_session_id = COALESCE(?4, bound_session_id),
                     updated_at = ?5
                 WHERE source_epoch = ?6",
                params![
                    persisted_incarnation,
                    source_len,
                    source_revision,
                    bound_session_id,
                    now,
                    active.source_epoch.to_string()
                ],
            )?;

            SourceEpochResolution {
                source_epoch: active.source_epoch,
                predecessor_epoch: active.predecessor_epoch,
                created: false,
                start_reason: active.start_reason,
                opened_at: active.opened_at,
                bound_session_id: active
                    .bound_session_id
                    .or_else(|| bound_session_id.map(str::to_string)),
            }
        }
        (Some(active), Some(reason)) => {
            tx.execute(
                "UPDATE source_epoch_registry
                 SET ended_at = ?1, end_reason = ?2, updated_at = ?1
                 WHERE source_epoch = ?3",
                params![now, reason.as_str(), active.source_epoch.to_string()],
            )?;
            let next = Uuid::new_v4();
            insert_epoch(
                &tx,
                next,
                provider,
                opaque_source_id,
                file_incarnation,
                Some(active.source_epoch),
                reason,
                source_len,
                source_revision,
                bound_session_id,
                &now,
            )?;
            SourceEpochResolution {
                source_epoch: next,
                predecessor_epoch: Some(active.source_epoch),
                created: true,
                start_reason: reason,
                opened_at: now.clone(),
                bound_session_id: bound_session_id.map(str::to_string),
            }
        }
        (None, _) => {
            let epoch = Uuid::new_v4();
            insert_epoch(
                &tx,
                epoch,
                provider,
                opaque_source_id,
                file_incarnation,
                None,
                EpochStartReason::Initial,
                source_len,
                source_revision,
                bound_session_id,
                &now,
            )?;
            SourceEpochResolution {
                source_epoch: epoch,
                predecessor_epoch: None,
                created: true,
                start_reason: EpochStartReason::Initial,
                opened_at: now.clone(),
                bound_session_id: bound_session_id.map(str::to_string),
            }
        }
    };

    let initial_position = if resolved.created && resolved.start_reason != EpochStartReason::Initial
    {
        0
    } else {
        position.min(source_len)
    };
    tx.execute(
        "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(source_epoch, lane) DO NOTHING",
        params![
            resolved.source_epoch.to_string(),
            lane.as_str(),
            initial_position,
            now
        ],
    )?;
    for revision in [previous_revision.as_deref(), source_revision]
        .into_iter()
        .flatten()
        .filter(|revision| is_sidecar_revision(revision))
    {
        tx.execute(
            "INSERT OR IGNORE INTO source_epoch_seen_revision
                 (provider, opaque_source_id, source_revision, first_seen_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![provider, opaque_source_id, revision, now],
        )?;
    }
    tx.commit()?;
    Ok(resolved)
}

/// A revision that describes a file beside the transcript, not the
/// transcript's own bytes. Only these may skip a rotation when they flip back:
/// any other revision changing means the bytes already shipped changed.
fn is_sidecar_revision(revision: &str) -> bool {
    revision.starts_with("claude-subagent-meta:")
}

/// Whether this source already held `revision` in an earlier epoch or earlier
/// in the active one.
fn sidecar_revision_seen(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
    revision: &str,
) -> Result<bool> {
    let seen: bool = conn
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM source_epoch_seen_revision
                 WHERE provider = ?1 AND opaque_source_id = ?2 AND source_revision = ?3
             ) OR EXISTS (
                 SELECT 1 FROM source_epoch_registry
                 WHERE provider = ?1 AND opaque_source_id = ?2 AND source_revision = ?3
             )",
        )?
        .query_row(params![provider, opaque_source_id, revision], |row| {
            row.get(0)
        })?;
    Ok(seen)
}

/// Why this observation ends the active epoch, after sidecar flips.
///
/// Claude marks a subagent `"finished": true` in `agent-<id>.meta.json` and
/// back to `false` when the subagent is resumed, so a resumed subagent flips
/// that sidecar's revision between two values. Each flip used to open an epoch
/// and ship the whole transcript again: one 4 MB transcript went 146 times
/// (cinder, 2026-11-16), and Claude subagents were most of the raw history
/// retired on david010 in December. The transcript itself only grew.
///
/// A sidecar revision now opens an epoch only the first time the source holds
/// it. The Runtime Host keeps the delegation fact of the first epoch that saw
/// `finished: true` (`_runtime_delegation.py` reads `finished` from it), so
/// after a resume it may still say finished while the subagent runs again;
/// the live status, which wins over that fact, comes from Claude's hooks.
fn effective_rotation_reason(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
    active: &ActiveEpoch,
    active_lane_position: u64,
    observed: &Observation<'_>,
) -> Result<Option<EpochStartReason>> {
    let reason = rotation_reason(active, active_lane_position, observed);
    if reason != Some(EpochStartReason::RevisionChange) {
        return Ok(reason);
    }
    let Some(revision) = observed.source_revision else {
        return Ok(reason);
    };
    if !is_sidecar_revision(revision)
        || !sidecar_revision_seen(conn, provider, opaque_source_id, revision)?
    {
        return Ok(reason);
    }
    let mut held = active.clone();
    held.source_revision = Some(revision.to_string());
    Ok(rotation_reason(&held, active_lane_position, observed))
}

/// Epochs one source may open in an hour before further rotations wait.
///
/// Every rotation ships the whole file again, so a bug that rotates a source
/// on each change multiplies its bytes by the number of changes. Measured on
/// cinder and cube-ws (2026-11-14 to 2026-12-10), the most epochs a source
/// opened in an hour without a bug was 8 (a Cursor transcript); the larger
/// counts were all bugs: Antigravity revision changes (2,009 a day for one
/// file, before 4f7cc7a55), Antigravity session rebinds (up to 50 an hour on
/// cube-ws, 2026-11-24) and the Claude subagent sidecar flip above (40 an
/// hour). 12 leaves room above 8 and caps a runaway at 12 copies of the file
/// an hour instead of thousands a day.
pub const MAX_EPOCHS_PER_SOURCE_PER_HOUR: u32 = 12;
const ROTATION_WINDOW: Duration = Duration::from_secs(3600);

/// A rotation held back because its source used its hourly epoch budget.
///
/// Callers treat it as a hold: the source is looked at again after
/// `retry_after`, when its oldest epoch in the window has aged out. Nothing is
/// dropped; the file keeps its bytes and the active epoch keeps its cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationDeferred {
    pub provider: String,
    pub opaque_source_id: String,
    pub epochs_last_hour: u32,
    pub retry_after: Duration,
}

impl std::fmt::Display for RotationDeferred {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} source {} opened {} epochs in the last hour; next rotation waits {}s",
            self.provider,
            self.opaque_source_id,
            self.epochs_last_hour,
            self.retry_after.as_secs()
        )
    }
}

impl std::error::Error for RotationDeferred {}

fn check_rotation_budget(conn: &Connection, provider: &str, opaque_source_id: &str) -> Result<()> {
    let now = Utc::now();
    let window = chrono::Duration::from_std(ROTATION_WINDOW).expect("window fits chrono");
    let cutoff = (now - window).to_rfc3339();
    let (count, oldest): (u32, Option<String>) = conn
        .prepare_cached(
            "SELECT COUNT(*), MIN(created_at) FROM source_epoch_registry
             WHERE provider = ?1 AND opaque_source_id = ?2 AND created_at >= ?3",
        )?
        .query_row(params![provider, opaque_source_id, cutoff], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if count < MAX_EPOCHS_PER_SOURCE_PER_HOUR {
        return Ok(());
    }
    let retry_after = oldest
        .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
        .and_then(|oldest| (oldest.with_timezone(&Utc) + window - now).to_std().ok())
        .unwrap_or(ROTATION_WINDOW)
        .max(Duration::from_secs(30));
    Err(RotationDeferred {
        provider: provider.to_string(),
        opaque_source_id: opaque_source_id.to_string(),
        epochs_last_hour: count,
        retry_after,
    }
    .into())
}

/// Deferred rotations in the last hour, and when each braked source was last
/// warned about, for engine status and one log line per source per window.
struct DeferralLog {
    recent: VecDeque<Instant>,
    warned: HashMap<(String, String), Instant>,
}

static DEFERRALS: LazyLock<Mutex<DeferralLog>> = LazyLock::new(|| {
    Mutex::new(DeferralLog {
        recent: VecDeque::new(),
        warned: HashMap::new(),
    })
});

/// Count one deferred rotation. True when the caller should log it: the first
/// deferral of this source in a window, so a braked source logs once an hour.
pub fn note_rotation_deferred(deferred: &RotationDeferred) -> bool {
    let now = Instant::now();
    let Ok(mut log) = DEFERRALS.lock() else {
        return true;
    };
    while log
        .recent
        .front()
        .is_some_and(|at| now.duration_since(*at) > ROTATION_WINDOW)
    {
        log.recent.pop_front();
    }
    log.recent.push_back(now);
    log.warned
        .retain(|_, at| now.duration_since(*at) <= ROTATION_WINDOW);
    let key = (deferred.provider.clone(), deferred.opaque_source_id.clone());
    if log.warned.contains_key(&key) {
        return false;
    }
    log.warned.insert(key, now);
    true
}

/// How many rotations were deferred in the last hour (each held retry counts).
pub fn rotations_deferred_last_hour() -> u32 {
    let now = Instant::now();
    DEFERRALS.lock().map_or(0, |log| {
        log.recent
            .iter()
            .filter(|at| now.duration_since(**at) <= ROTATION_WINDOW)
            .count() as u32
    })
}

/// Continue an epoch the Runtime Host already holds, on a machine with no local
/// shipping state for the source.
///
/// The epoch keeps the host's id, its opening time and the host-bound session,
/// and its durable lane starts at the host's `accepted_through`, so the next
/// envelope is exactly the next contiguous range of the same epoch. Only an
/// initial epoch (no predecessor) can be adopted: a replacement's predecessor
/// has no local registry row to prove its lineage from.
///
/// Returns false, changing nothing, when the source already has an active epoch.
pub fn adopt_host_epoch(
    conn: &mut Connection,
    provider: &str,
    opaque_source_id: &str,
    path: &Path,
    source_epoch: Uuid,
    opened_at: &str,
    bound_session_id: Option<&str>,
    accepted_through: u64,
) -> Result<bool> {
    let metadata = path
        .metadata()
        .with_context(|| format!("reading source metadata: {}", path.display()))?;
    let incarnation = identity_from_metadata(&metadata).ok_or_else(|| {
        anyhow::anyhow!("source file has no stable incarnation: {}", path.display())
    })?;
    if accepted_through > metadata.len() {
        bail!(
            "host accepted_through {accepted_through} exceeds source length {}",
            metadata.len()
        );
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if load_active_epoch(&tx, provider, opaque_source_id)?.is_some() {
        return Ok(false);
    }
    insert_epoch(
        &tx,
        source_epoch,
        provider,
        opaque_source_id,
        &incarnation,
        None,
        EpochStartReason::Initial,
        i64::try_from(metadata.len()).context("source length exceeds SQLite INTEGER")?,
        None,
        bound_session_id,
        opened_at,
    )?;
    tx.execute(
        "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            source_epoch.to_string(),
            SourceLane::Durable.as_str(),
            i64::try_from(accepted_through).context("host position exceeds SQLite INTEGER")?,
            Utc::now().to_rfc3339()
        ],
    )?;
    tx.commit()?;
    Ok(true)
}

/// How many bytes before a prepared range's end are kept as its content anchor.
pub const CONTENT_ANCHOR_BYTES: usize = 4096;

/// A hash of the bytes that ended a prepared range, so the next read from that
/// position can prove the file still holds them. Identity and length catch a
/// replaced or shortened file; only content catches one rewritten in place to
/// the same or a greater length.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentAnchor {
    pub position: u64,
    pub tail_len: u64,
    pub tail_sha256: String,
}

impl ContentAnchor {
    /// The anchor for a range ending at `position` whose last bytes are
    /// `tail`; at most [`CONTENT_ANCHOR_BYTES`] of them are kept.
    pub fn new(position: u64, tail: &[u8]) -> Self {
        let tail = &tail[tail.len().saturating_sub(CONTENT_ANCHOR_BYTES)..];
        Self {
            position,
            tail_len: tail.len() as u64,
            tail_sha256: sha256_hex(tail),
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(bytes))
}

pub fn record_content_anchor(
    conn: &Connection,
    source_epoch: Uuid,
    anchor: &ContentAnchor,
) -> Result<()> {
    conn.execute(
        "INSERT INTO source_epoch_content_anchor (source_epoch, position, tail_len, tail_sha256)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(source_epoch) DO UPDATE SET
             position = excluded.position,
             tail_len = excluded.tail_len,
             tail_sha256 = excluded.tail_sha256",
        params![
            source_epoch.to_string(),
            i64::try_from(anchor.position).context("anchor position exceeds SQLite INTEGER")?,
            i64::try_from(anchor.tail_len).context("anchor length exceeds SQLite INTEGER")?,
            anchor.tail_sha256,
        ],
    )?;
    Ok(())
}

/// Remember the clock the parse of the range ending at `position` ended on.
/// Written after the anchor for the same position; a row anchored elsewhere
/// is left alone.
pub fn record_last_clock(
    conn: &Connection,
    source_epoch: Uuid,
    position: u64,
    clock: DateTime<Utc>,
) -> Result<()> {
    conn.execute(
        "UPDATE source_epoch_content_anchor SET last_clock = ?3
         WHERE source_epoch = ?1 AND position = ?2",
        params![
            source_epoch.to_string(),
            i64::try_from(position).context("anchor position exceeds SQLite INTEGER")?,
            clock.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        ],
    )?;
    Ok(())
}

/// The clock a parse starting at `position` continues from, if the range
/// ending there recorded one.
pub fn last_clock_at(
    conn: &Connection,
    source_epoch: Uuid,
    position: u64,
) -> Result<Option<DateTime<Utc>>> {
    let stored: Option<Option<String>> = conn
        .query_row(
            "SELECT last_clock FROM source_epoch_content_anchor
             WHERE source_epoch = ?1 AND position = ?2",
            params![
                source_epoch.to_string(),
                i64::try_from(position).context("anchor position exceeds SQLite INTEGER")?,
            ],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored
        .flatten()
        .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
        .map(|time| time.with_timezone(&Utc)))
}

pub fn content_anchor(conn: &Connection, source_epoch: Uuid) -> Result<Option<ContentAnchor>> {
    conn.query_row(
        "SELECT position, tail_len, tail_sha256 FROM source_epoch_content_anchor
         WHERE source_epoch = ?1",
        [source_epoch.to_string()],
        |row| {
            Ok(ContentAnchor {
                position: row.get::<_, i64>(0)?.max(0) as u64,
                tail_len: row.get::<_, i64>(1)?.max(0) as u64,
                tail_sha256: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Whether the source still holds the anchored bytes just before
/// `anchor.position`. A source too short to hold them does not; the caller's
/// truncation check normally sees that first.
pub fn content_anchor_holds(
    source: &mut impl std::io::Read,
    anchor: &ContentAnchor,
) -> Result<bool> {
    let tail_len = usize::try_from(anchor.tail_len).context("anchor length exceeds usize")?;
    if tail_len > CONTENT_ANCHOR_BYTES || anchor.tail_len > anchor.position {
        bail!("content anchor is malformed");
    }
    let mut skip = std::io::Read::take(&mut *source, anchor.position - anchor.tail_len);
    std::io::copy(&mut skip, &mut std::io::sink())?;
    let mut tail = vec![0u8; tail_len];
    let mut read = 0;
    while read < tail_len {
        match source.read(&mut tail[read..])? {
            0 => return Ok(false),
            n => read += n,
        }
    }
    Ok(sha256_hex(&tail) == anchor.tail_sha256)
}

/// [`content_anchor_holds`] for a plain file, reading only the anchored bytes.
pub fn file_content_anchor_holds(path: &Path, anchor: &ContentAnchor) -> Result<bool> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path)
        .with_context(|| format!("opening source for its content anchor: {}", path.display()))?;
    let start = anchor.position.saturating_sub(anchor.tail_len);
    file.seek(SeekFrom::Start(start))?;
    let shifted = ContentAnchor {
        position: anchor.tail_len,
        ..anchor.clone()
    };
    content_anchor_holds(&mut file, &shifted)
}

pub fn lane_position(conn: &Connection, source_epoch: Uuid, lane: SourceLane) -> Result<u64> {
    load_lane_position(conn, source_epoch, lane)?
        .ok_or_else(|| anyhow::anyhow!("source epoch lane is not registered"))
}

/// A fingerprint of the durable lane of every active epoch of one provider: which
/// epochs there are and how far the host has received each. It changes when a
/// lane is rewound (however another lane moved at the same time), an epoch is
/// added or rotated away, or a receipt lands, and otherwise reads the same.
pub fn active_lane_fingerprint(conn: &Connection, provider: &str) -> Result<String> {
    let mut statement = conn.prepare(
        "SELECT lane.source_epoch, lane.last_position
         FROM source_epoch_lane_state AS lane
         JOIN source_epoch_registry AS epoch ON epoch.source_epoch = lane.source_epoch
         WHERE epoch.provider = ?1 AND epoch.ended_at IS NULL AND lane.lane = 'durable'
         ORDER BY lane.source_epoch",
    )?;
    let mut rows = statement.query([provider])?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut lanes = 0usize;
    while let Some(row) = rows.next()? {
        sha2::Digest::update(&mut hasher, row.get::<_, String>(0)?.as_bytes());
        sha2::Digest::update(&mut hasher, row.get::<_, i64>(1)?.to_be_bytes());
        lanes += 1;
    }
    Ok(format!("{lanes}:{:x}", sha2::Digest::finalize(hasher)))
}

pub fn active_source_incarnation(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<String>> {
    Ok(load_active_epoch(conn, provider, opaque_source_id)?.map(|epoch| epoch.file_incarnation))
}

/// The active epoch id for a source, or `None` when it was never shipped.
pub fn active_source_epoch(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<Uuid>> {
    Ok(load_active_epoch(conn, provider, opaque_source_id)?.map(|epoch| epoch.source_epoch))
}

pub fn active_source_revision(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<String>> {
    Ok(
        load_active_epoch(conn, provider, opaque_source_id)?
            .and_then(|epoch| epoch.source_revision),
    )
}

/// Record what an epoch now vouches for, without ending it. Only a source that
/// keeps its own revision chain does this (the OpenCode stream); every other
/// source hands `observe_source` a revision it computed fresh.
pub fn set_source_revision(conn: &Connection, source_epoch: Uuid, revision: &str) -> Result<()> {
    conn.execute(
        "UPDATE source_epoch_registry SET source_revision = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND ended_at IS NULL",
        params![revision, Utc::now().to_rfc3339(), source_epoch.to_string()],
    )?;
    Ok(())
}

/// Attach the upstream conversation identity observed in this source epoch.
pub fn record_provider_session_id(
    conn: &Connection,
    source_epoch: Uuid,
    provider_session_id: &str,
) -> Result<()> {
    let provider_session_id = provider_session_id.trim();
    if provider_session_id.is_empty() {
        bail!("provider session id must be non-empty");
    }
    let changed = conn.execute(
        "UPDATE source_epoch_registry
         SET provider_session_id = ?1, updated_at = ?2
         WHERE source_epoch = ?3",
        params![
            provider_session_id,
            Utc::now().to_rfc3339(),
            source_epoch.to_string()
        ],
    )?;
    if changed != 1 {
        bail!("source epoch is unavailable while recording provider identity");
    }
    Ok(())
}

/// Return the newest different source identity already bound to this managed
/// Longhouse session. The current epoch is excluded so callers can query before
/// recording the newly observed provider conversation.
pub fn previous_provider_session_id(
    conn: &Connection,
    current_source_epoch: Uuid,
    provider: &str,
    bound_session_id: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT provider_session_id
         FROM source_epoch_registry
         WHERE provider = ?1
           AND bound_session_id = ?2
           AND source_epoch != ?3
           AND provider_session_id IS NOT NULL
           AND provider_session_id != ''
         ORDER BY created_at DESC, source_epoch DESC
         LIMIT 1",
        params![provider, bound_session_id, current_source_epoch.to_string()],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub fn resolution_for_epoch(
    conn: &Connection,
    source_epoch: Uuid,
) -> Result<SourceEpochResolution> {
    conn.query_row(
        "SELECT predecessor_epoch, start_reason, created_at, bound_session_id
         FROM source_epoch_registry WHERE source_epoch = ?1",
        [source_epoch.to_string()],
        |row| {
            let predecessor: Option<String> = row.get(0)?;
            let reason: String = row.get(1)?;
            Ok((
                predecessor,
                reason,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )
    .context("loading source epoch resolution")
    .and_then(|(predecessor, reason, opened_at, bound_session_id)| {
        Ok(SourceEpochResolution {
            source_epoch,
            predecessor_epoch: predecessor
                .map(|value| Uuid::parse_str(&value))
                .transpose()?,
            created: false,
            start_reason: parse_reason(&reason)?,
            opened_at,
            bound_session_id,
        })
    })
}

/// Return the nearest prior materialized epoch. Any skipped epoch must be
/// empty and unacknowledged; a non-empty undrained ancestor is a hard ordering
/// failure and must be selected before this descendant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirePredecessorProof {
    pub wire_predecessor: Option<Uuid>,
    pub skipped_empty_epochs: Vec<Uuid>,
}

pub fn wire_predecessor_proof_for_epoch(
    conn: &Connection,
    source_epoch: Uuid,
) -> Result<WirePredecessorProof> {
    let mut predecessor = resolution_for_epoch(conn, source_epoch)?.predecessor_epoch;
    let mut skipped_empty_epochs = Vec::new();
    while let Some(epoch) = predecessor {
        let (parent, raw_count, durable_position, pending_count): (Option<String>, i64, i64, i64) =
            conn.query_row(
                "SELECT registry.predecessor_epoch,
                    (SELECT COUNT(*) FROM cursor_store_raw_record AS raw
                     WHERE raw.source_epoch = registry.source_epoch),
                    COALESCE((SELECT lane.last_position
                              FROM source_epoch_lane_state AS lane
                              WHERE lane.source_epoch = registry.source_epoch
                                AND lane.lane = 'durable'), 0),
                    (SELECT COUNT(*) FROM pending_source_envelope AS pending
                     WHERE pending.source_epoch = registry.source_epoch)
             FROM source_epoch_registry AS registry
             WHERE registry.source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
        if durable_position > 0 {
            return Ok(WirePredecessorProof {
                wire_predecessor: Some(epoch),
                skipped_empty_epochs,
            });
        }
        if raw_count > 0 {
            bail!("source epoch descendant selected before non-empty ancestor {epoch}");
        }
        if pending_count > 0 {
            bail!("source epoch descendant selected before pending ancestor {epoch}");
        }
        skipped_empty_epochs.push(epoch);
        predecessor = parent.map(|value| Uuid::parse_str(&value)).transpose()?;
    }
    Ok(WirePredecessorProof {
        wire_predecessor: None,
        skipped_empty_epochs,
    })
}

pub fn wire_predecessor_for_epoch(conn: &Connection, source_epoch: Uuid) -> Result<Option<Uuid>> {
    Ok(wire_predecessor_proof_for_epoch(conn, source_epoch)?.wire_predecessor)
}

fn load_lane_position(
    conn: &Connection,
    source_epoch: Uuid,
    lane: SourceLane,
) -> Result<Option<u64>> {
    conn.prepare_cached(
        "SELECT last_position FROM source_epoch_lane_state WHERE source_epoch = ?1 AND lane = ?2",
    )?
    .query_row(params![source_epoch.to_string(), lane.as_str()], |row| {
        row.get::<_, i64>(0)
    })
    .optional()?
    .map(|value| u64::try_from(value).context("source epoch lane position is negative"))
    .transpose()
}

/// Move a lane cursor back to a position the Runtime Host has proven it holds.
///
/// The forward-only rule in [`acknowledge_position`] is right for acknowledging
/// work: progress claimed without a receipt is how a cursor runs ahead of the
/// host in the first place. But it left no way to *correct* a cursor that had
/// already run ahead, which is why a `range_gap` conflict was terminal — the
/// engine could see the disagreement, and had no operation that resolved it.
///
/// This is the correction, and it is deliberately narrow:
///
/// - `host_accepted_through` must come from a Runtime Host manifest for this
///   exact epoch, not from local state. The host is the authority for what is
///   durable; the local cursor is a cache of that fact.
/// - It only ever moves backward. A manifest that claims more than the local
///   cursor is not a rewind and must not be laundered into one here.
/// - The source bytes below the new position must still be readable, which the
///   caller checks. Rewinding to a position the file can no longer serve would
///   trade a stuck source for a permanently failing one.
///
/// Safe because the range being re-shipped is content-addressed: re-sending
/// bytes the host already holds is idempotent, and the gap it opens is exactly
/// the bytes the host says it never received.
/// Takes `&Connection` rather than `&mut Connection` so callers can pass a
/// `&Transaction`. The rewind and the removal of the now-obsolete pending
/// envelope must commit together: a crash between them leaves a rewound cursor
/// beside a blocked envelope, and the next attempt then fails this function's
/// own "not behind" precondition and sticks the source permanently — the exact
/// absorbing state this path exists to remove.
pub fn resync_to_host_watermark(
    conn: &Connection,
    source_epoch: Uuid,
    lane: SourceLane,
    host_accepted_through: u64,
) -> Result<u64> {
    let current = lane_position(conn, source_epoch, lane)?;
    if host_accepted_through >= current {
        bail!(
            "host watermark {host_accepted_through} is not behind local cursor {current}; \
             nothing to resync"
        );
    }
    let changed = conn.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = ?4 AND last_position = ?5",
        params![
            i64::try_from(host_accepted_through)
                .context("host watermark exceeds SQLite INTEGER")?,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            lane.as_str(),
            i64::try_from(current).context("source position exceeds SQLite INTEGER")?,
        ],
    )?;
    if changed != 1 {
        bail!("source epoch lane cursor changed before resync");
    }
    Ok(current)
}

pub fn acknowledge_position(
    conn: &mut Connection,
    source_epoch: Uuid,
    lane: SourceLane,
    expected_start: u64,
    acknowledged_through: u64,
) -> Result<()> {
    if acknowledged_through < expected_start {
        bail!("source epoch acknowledgement cannot move backward");
    }
    let expected_start =
        i64::try_from(expected_start).context("source position exceeds SQLite INTEGER")?;
    let acknowledged_through =
        i64::try_from(acknowledged_through).context("source position exceeds SQLite INTEGER")?;
    let changed = conn.execute(
        "UPDATE source_epoch_lane_state
         SET last_position = ?1, updated_at = ?2
         WHERE source_epoch = ?3 AND lane = ?4 AND last_position = ?5",
        params![
            acknowledged_through,
            Utc::now().to_rfc3339(),
            source_epoch.to_string(),
            lane.as_str(),
            expected_start
        ],
    )?;
    if changed != 1 {
        bail!("source epoch lane cursor changed before acknowledgement");
    }
    Ok(())
}

/// One observation of a source, as the registry sees it.
struct Observation<'a> {
    file_incarnation: &'a str,
    source_len: i64,
    position: i64,
    source_revision: Option<&'a str>,
    bound_session_id: Option<&'a str>,
    change_hint: SourceChangeHint,
}

/// Why an observation ends the active epoch, if it does.
fn rotation_reason(
    active: &ActiveEpoch,
    active_lane_position: u64,
    observed: &Observation<'_>,
) -> Option<EpochStartReason> {
    if !file_identities_match(
        Some(active.file_incarnation.as_str()),
        Some(observed.file_incarnation),
    ) {
        Some(EpochStartReason::Replacement)
    } else if observed.source_len < active.max_observed_len as i64
        || observed.position > observed.source_len
    {
        Some(EpochStartReason::Truncation)
    } else if active.source_revision.as_deref().is_some()
        && observed.source_revision.is_some()
        && active.source_revision.as_deref() != observed.source_revision
    {
        Some(EpochStartReason::RevisionChange)
    } else if observed.bound_session_id.is_some()
        && active.bound_session_id.as_deref() != observed.bound_session_id
        && (active.bound_session_id.is_some() || active_lane_position > 0)
    {
        Some(EpochStartReason::SessionRebind)
    } else {
        match observed.change_hint {
            SourceChangeHint::None => None,
            SourceChangeHint::Rewrite => Some(EpochStartReason::Rewrite),
            SourceChangeHint::Rewind => Some(EpochStartReason::Rewind),
        }
    }
}

/// Whether the registry row already says everything this observation would
/// record. `updated_at` is the time the row last changed, so an observation
/// that changes nothing leaves it alone.
fn registry_row_is_current(active: &ActiveEpoch, observed: &Observation<'_>) -> bool {
    let persisted_incarnation =
        strongest_matching_file_identity(&active.file_incarnation, observed.file_incarnation)
            .expect("non-rotated source identities must match");
    persisted_incarnation == active.file_incarnation
        && observed.source_len <= active.max_observed_len as i64
        && observed
            .source_revision
            .is_none_or(|revision| active.source_revision.as_deref() == Some(revision))
        && observed
            .bound_session_id
            .is_none_or(|bound| active.bound_session_id.as_deref() == Some(bound))
}

fn load_active_epoch(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<ActiveEpoch>> {
    // Cached: asked per source by every scan, reconcile pass and path job.
    conn.prepare_cached(
        "SELECT source_epoch, file_incarnation, predecessor_epoch, start_reason,
                max_observed_len, source_revision, bound_session_id, created_at
         FROM source_epoch_registry
         WHERE provider = ?1 AND opaque_source_id = ?2 AND ended_at IS NULL",
    )?
    .query_row(params![provider, opaque_source_id], |row| {
        let epoch: String = row.get(0)?;
        let predecessor: Option<String> = row.get(2)?;
        let reason: String = row.get(3)?;
        Ok((
            epoch,
            row.get(1)?,
            predecessor,
            reason,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, String>(7)?,
        ))
    })
    .optional()?
    .map(
        |(
            epoch,
            incarnation,
            predecessor,
            reason,
            max_len,
            source_revision,
            bound_session_id,
            opened_at,
        )| {
            Ok(ActiveEpoch {
                source_epoch: Uuid::parse_str(&epoch)?,
                file_incarnation: incarnation,
                predecessor_epoch: predecessor
                    .map(|value| Uuid::parse_str(&value))
                    .transpose()?,
                start_reason: parse_reason(&reason)?,
                max_observed_len: u64::try_from(max_len).context("negative source length")?,
                source_revision,
                bound_session_id,
                opened_at,
            })
        },
    )
    .transpose()
}

#[allow(clippy::too_many_arguments)]
fn insert_epoch(
    conn: &Connection,
    epoch: Uuid,
    provider: &str,
    opaque_source_id: &str,
    file_incarnation: &str,
    predecessor: Option<Uuid>,
    reason: EpochStartReason,
    source_len: i64,
    source_revision: Option<&str>,
    bound_session_id: Option<&str>,
    now: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO source_epoch_registry (
             source_epoch, provider, opaque_source_id, file_incarnation,
             predecessor_epoch, start_reason, max_observed_len, source_revision,
             bound_session_id, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            epoch.to_string(),
            provider,
            opaque_source_id,
            file_incarnation,
            predecessor.map(|value| value.to_string()),
            reason.as_str(),
            source_len,
            source_revision,
            bound_session_id,
            now
        ],
    )?;
    Ok(())
}

fn parse_reason(value: &str) -> Result<EpochStartReason> {
    match value {
        "initial" => Ok(EpochStartReason::Initial),
        "replacement" => Ok(EpochStartReason::Replacement),
        "truncation" => Ok(EpochStartReason::Truncation),
        "revision_change" => Ok(EpochStartReason::RevisionChange),
        "rewrite" => Ok(EpochStartReason::Rewrite),
        "rewind" => Ok(EpochStartReason::Rewind),
        "session_rebind" => Ok(EpochStartReason::SessionRebind),
        "host_authority_reconciled" => Ok(EpochStartReason::HostAuthorityReconciled),
        other => bail!("invalid source epoch reason {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    use super::*;

    /// A throwaway shipper database for one test.
    ///
    /// Six tests in this module called `open_db(None)`, which resolves to
    /// `default_db_path()` — the machine's **real** shipper database. On a
    /// developer's Mac that meant every run mutated live state: a fake `codex`
    /// epoch with `opaque_source_id = "path-sha256:stable"` was found sitting
    /// in a 9.7GB production database, first written in July and last touched
    /// by running these tests today.
    ///
    /// It also made them fail. State persisted between runs, so the second and
    /// every later run found a cursor already advanced and
    /// `acknowledge_position(expected_start: 0)` matched no rows. Linux CI
    /// passed throughout because the default path does not exist there, so each
    /// run got a fresh empty database — the failure was invisible to exactly
    /// the automation meant to catch it.
    struct IsolatedDb {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    impl IsolatedDb {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("shipper.db");
            Self { _dir: dir, path }
        }

        fn open(&self) -> Connection {
            crate::state::db::open_db(Some(&self.path)).unwrap()
        }
    }

    /// An epoch with its durable cursor advanced to `position`.
    fn epoch_at(dir: &std::path::Path, position: u64) -> (Connection, Uuid) {
        let db_path = dir.join("state.db");
        let source = dir.join("history.jsonl");
        fs::write(&source, vec![b'x'; 4096]).unwrap();
        let mut conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let resolution = observe_file(
            &mut conn,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            position,
            Some("revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        (conn, resolution.source_epoch)
    }

    #[test]
    fn the_lane_fingerprint_notices_a_rewind_that_another_lane_cancels_out() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, first) = epoch_at(dir.path(), 100);
        let other = dir.path().join("other.jsonl");
        fs::write(&other, vec![b'x'; 4096]).unwrap();
        let second = observe_file(
            &mut conn,
            "claude",
            "other.jsonl",
            &other,
            SourceLane::Durable,
            200,
            Some("revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap()
        .source_epoch;
        let before = active_lane_fingerprint(&conn, "claude").unwrap();
        assert_eq!(active_lane_fingerprint(&conn, "claude").unwrap(), before);

        // One lane rewound by what another advanced: the total does not move.
        for (epoch, position) in [(first, 99), (second, 201)] {
            conn.execute(
                "UPDATE source_epoch_lane_state SET last_position = ?2
                 WHERE source_epoch = ?1 AND lane = 'durable'",
                params![epoch.to_string(), position],
            )
            .unwrap();
        }
        assert_ne!(active_lane_fingerprint(&conn, "claude").unwrap(), before);
    }

    #[test]
    fn resync_moves_the_cursor_back_to_the_host_watermark() {
        // The gap case: the host accepted less than the engine believes it
        // shipped, and the engine has to be corrected to the host's truth.
        // Positions stay inside the fixture file because observe_file refuses a
        // cursor past the source length.
        let dir = tempfile::tempdir().unwrap();
        let (conn, epoch) = epoch_at(dir.path(), 4000);
        let previous = resync_to_host_watermark(&conn, epoch, SourceLane::Durable, 3081).unwrap();
        assert_eq!(previous, 4000);
        assert_eq!(
            lane_position(&conn, epoch, SourceLane::Durable).unwrap(),
            3081
        );
    }

    #[test]
    fn resync_refuses_to_move_the_cursor_forward() {
        // A manifest claiming more than local progress is not a rewind, and
        // laundering it into one would acknowledge bytes never receipted.
        let dir = tempfile::tempdir().unwrap();
        let (conn, epoch) = epoch_at(dir.path(), 100);
        assert!(resync_to_host_watermark(&conn, epoch, SourceLane::Durable, 500).is_err());
        assert!(resync_to_host_watermark(&conn, epoch, SourceLane::Durable, 100).is_err());
        assert_eq!(
            lane_position(&conn, epoch, SourceLane::Durable).unwrap(),
            100
        );
    }

    #[test]
    fn a_resynced_cursor_can_acknowledge_forward_again() {
        // The point of the rewind is to re-ship the gap; the forward path must
        // still work from the corrected position.
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, epoch) = epoch_at(dir.path(), 900);
        resync_to_host_watermark(&conn, epoch, SourceLane::Durable, 500).unwrap();
        acknowledge_position(&mut conn, epoch, SourceLane::Durable, 500, 900).unwrap();
        assert_eq!(
            lane_position(&conn, epoch, SourceLane::Durable).unwrap(),
            900
        );
    }

    #[test]
    fn re_observing_an_unchanged_source_writes_nothing_and_a_change_still_does() {
        let dir = tempfile::tempdir().unwrap();
        let (mut conn, epoch) = epoch_at(dir.path(), 100);
        let source = dir.path().join("history.jsonl");
        let observe = |conn: &mut Connection| {
            observe_file(
                conn,
                "claude",
                "history.jsonl",
                &source,
                SourceLane::Durable,
                100,
                Some("revision-1"),
                None,
                SourceChangeHint::None,
            )
            .unwrap()
        };
        let row = |conn: &Connection| -> (String, i64) {
            conn.query_row(
                "SELECT updated_at, max_observed_len FROM source_epoch_registry
                 WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        let (updated_at, max_len) = row(&conn);
        let changes = conn.total_changes();

        // Every reconciliation scan re-observes the source exactly like this.
        for _ in 0..3 {
            let resolution = observe(&mut conn);
            assert_eq!(resolution.source_epoch, epoch);
            assert!(!resolution.created);
        }
        assert_eq!(conn.total_changes(), changes, "an unchanged source wrote");
        assert_eq!(row(&conn), (updated_at.clone(), max_len));

        // Growth is a change: it is recorded and the row's clock moves.
        fs::write(&source, vec![b'x'; 8192]).unwrap();
        assert_eq!(observe(&mut conn).source_epoch, epoch);
        let (grown_at, grown_len) = row(&conn);
        assert_eq!(grown_len, 8192);
        assert_ne!(grown_at, updated_at);
        assert!(conn.total_changes() > changes);

        // ...and once recorded it is unchanged again.
        let changes = conn.total_changes();
        observe(&mut conn);
        assert_eq!(conn.total_changes(), changes);
        assert_eq!(row(&conn), (grown_at, 8192));
    }

    #[test]
    fn an_unchanged_observation_that_would_bind_a_session_still_writes() {
        // The one-way attach of a managed owner to an as-yet unbound epoch is
        // a change to the registry row, so it must not be mistaken for a no-op.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let source = dir.path().join("history.jsonl");
        fs::write(&source, vec![b'x'; 4096]).unwrap();
        let mut conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let observe = |conn: &mut Connection, bound: Option<&str>| {
            observe_file(
                conn,
                "claude",
                "history.jsonl",
                &source,
                SourceLane::Durable,
                0,
                None,
                bound,
                SourceChangeHint::None,
            )
            .unwrap()
        };
        let first = observe(&mut conn, None);
        let changes = conn.total_changes();
        let bound = observe(&mut conn, Some("managed-session"));
        assert_eq!(bound.source_epoch, first.source_epoch);
        assert_eq!(bound.bound_session_id.as_deref(), Some("managed-session"));
        assert!(conn.total_changes() > changes);
        let stored: Option<String> = conn
            .query_row(
                "SELECT bound_session_id FROM source_epoch_registry WHERE source_epoch = ?1",
                [first.source_epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored.as_deref(), Some("managed-session"));
    }

    #[test]
    fn epoch_survives_restart_and_is_shared_across_lanes() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let source = dir.path().join("history.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        let mut conn = crate::state::db::open_db(Some(&db_path)).unwrap();

        let archive = observe_file(
            &mut conn,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            4,
            Some("provider-revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        let live = observe_file(
            &mut conn,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            8,
            Some("provider-revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(archive.source_epoch, live.source_epoch);
        assert_eq!(
            lane_position(&conn, archive.source_epoch, SourceLane::Durable).unwrap(),
            4
        );
        assert!(!archive.opened_at.is_empty());
        drop(conn);

        let mut reopened = crate::state::db::open_db(Some(&db_path)).unwrap();
        let after_restart = observe_file(
            &mut reopened,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            2,
            Some("provider-revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(archive.source_epoch, after_restart.source_epoch);
        assert!(!after_restart.created);
        assert_eq!(after_restart.opened_at, archive.opened_at);
        assert_eq!(
            lane_position(&reopened, archive.source_epoch, SourceLane::Durable).unwrap(),
            4
        );
        acknowledge_position(
            &mut reopened,
            archive.source_epoch,
            SourceLane::Durable,
            4,
            8,
        )
        .unwrap();
        assert_eq!(
            lane_position(&reopened, archive.source_epoch, SourceLane::Durable).unwrap(),
            8
        );
    }

    #[test]
    fn host_authority_reconciled_epoch_remains_readable() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("history.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();

        let initial = observe_file(
            &mut conn,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        conn.execute(
            "UPDATE source_epoch_registry
             SET start_reason = 'host_authority_reconciled'
             WHERE source_epoch = ?1",
            [initial.source_epoch.to_string()],
        )
        .unwrap();

        let reconciled = observe_file(
            &mut conn,
            "claude",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();

        assert_eq!(reconciled.source_epoch, initial.source_epoch);
        assert_eq!(
            reconciled.start_reason,
            EpochStartReason::HostAuthorityReconciled
        );
        assert!(!reconciled.created);
    }

    #[test]
    fn replacement_truncation_and_lane_rewind_create_predecessor_chain() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let source = dir.path().join("history.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        let mut conn = crate::state::db::open_db(Some(&db_path)).unwrap();

        let first = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            8,
            Some("revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();

        fs::rename(&source, dir.path().join("history.old")).unwrap();
        fs::write(&source, b"new\nrecord\n").unwrap();
        let replacement = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            Some("revision-2"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(replacement.start_reason, EpochStartReason::Replacement);
        assert_eq!(replacement.predecessor_epoch, Some(first.source_epoch));

        OpenOptions::new()
            .write(true)
            .open(&source)
            .unwrap()
            .set_len(3)
            .unwrap();
        let truncation = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            8,
            Some("revision-2"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(truncation.start_reason, EpochStartReason::Truncation);
        assert_eq!(truncation.predecessor_epoch, Some(replacement.source_epoch));

        let mut file = OpenOptions::new().append(true).open(&source).unwrap();
        file.write_all(b"more bytes").unwrap();
        observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            8,
            Some("revision-2"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        let ordinary_retry = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            2,
            Some("revision-2"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(ordinary_retry.source_epoch, truncation.source_epoch);
        assert!(!ordinary_retry.created);

        let rewind = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            2,
            Some("revision-2"),
            None,
            SourceChangeHint::Rewind,
        )
        .unwrap();
        assert_eq!(rewind.start_reason, EpochStartReason::Rewind);
        assert_eq!(rewind.predecessor_epoch, Some(truncation.source_epoch));

        fs::write(&source, b"ABCDEFGHIJKLM").unwrap();
        let revision_change = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            Some("revision-3"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(
            revision_change.start_reason,
            EpochStartReason::RevisionChange
        );
        assert_eq!(revision_change.predecessor_epoch, Some(rewind.source_epoch));

        let explicit_rewrite = observe_file(
            &mut conn,
            "codex",
            "/stable/history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            Some("revision-3"),
            None,
            SourceChangeHint::Rewrite,
        )
        .unwrap();
        assert_eq!(explicit_rewrite.start_reason, EpochStartReason::Rewrite);
        assert_eq!(
            explicit_rewrite.predecessor_epoch,
            Some(revision_change.source_epoch)
        );

        let retained: i64 = conn
            .query_row("SELECT COUNT(*) FROM source_epoch_registry", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(retained, 6);
    }

    fn observe_revision(
        conn: &mut Connection,
        provider: &str,
        len: u64,
        revision: &str,
    ) -> Result<SourceEpochResolution> {
        observe_source(
            conn,
            provider,
            "path-sha256:flip",
            "unix:1:1",
            len,
            SourceLane::Durable,
            0,
            Some(revision),
            None,
            SourceChangeHint::None,
        )
    }

    #[test]
    fn a_subagent_sidecar_flipping_back_does_not_open_another_epoch() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        let unfinished = "claude-subagent-meta:unfinished";
        let finished = "claude-subagent-meta:finished";
        let first = observe_revision(&mut conn, "claude", 100, unfinished).unwrap();
        let done = observe_revision(&mut conn, "claude", 200, finished).unwrap();
        assert!(done.created, "a revision never held before rotates once");
        assert_eq!(done.start_reason, EpochStartReason::RevisionChange);
        assert_eq!(done.predecessor_epoch, Some(first.source_epoch));

        // Resumed, then finished again: both values were held before.
        let resumed = observe_revision(&mut conn, "claude", 300, unfinished).unwrap();
        let done_again = observe_revision(&mut conn, "claude", 400, finished).unwrap();
        let resumed_again = observe_revision(&mut conn, "claude", 500, unfinished).unwrap();
        for resolution in [&resumed, &done_again, &resumed_again] {
            assert_eq!(resolution.source_epoch, done.source_epoch);
            assert!(!resolution.created);
        }
        // The registry follows the sidecar, so the next look takes the fast path.
        assert_eq!(
            active_source_revision(&conn, "claude", "path-sha256:flip")
                .unwrap()
                .as_deref(),
            Some(unfinished)
        );
        let epochs: i64 = conn
            .query_row("SELECT COUNT(*) FROM source_epoch_registry", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(epochs, 2);
    }

    #[test]
    fn a_transcript_revision_flipping_back_still_rotates() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        observe_revision(&mut conn, "omp", 100, "head-a").unwrap();
        observe_revision(&mut conn, "omp", 100, "head-b").unwrap();
        let back = observe_revision(&mut conn, "omp", 100, "head-a").unwrap();
        assert!(
            back.created,
            "a changed transcript head means changed bytes"
        );
    }

    #[test]
    fn a_source_that_keeps_rotating_is_held_after_its_hourly_budget() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        for index in 0..MAX_EPOCHS_PER_SOURCE_PER_HOUR {
            let resolution =
                observe_revision(&mut conn, "omp", 100, &format!("head-{index}")).unwrap();
            assert!(resolution.created);
        }
        let error = observe_revision(&mut conn, "omp", 100, "head-over").unwrap_err();
        let deferred = error
            .downcast_ref::<RotationDeferred>()
            .expect("the rotation over budget is deferred");
        assert_eq!(deferred.epochs_last_hour, MAX_EPOCHS_PER_SOURCE_PER_HOUR);
        assert!(deferred.retry_after > Duration::from_secs(3000));
        let epochs = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM source_epoch_registry", [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        assert_eq!(epochs(&conn), i64::from(MAX_EPOCHS_PER_SOURCE_PER_HOUR));

        // An observation that does not rotate is not held.
        let last = format!("head-{}", MAX_EPOCHS_PER_SOURCE_PER_HOUR - 1);
        assert!(
            !observe_revision(&mut conn, "omp", 150, &last)
                .unwrap()
                .created
        );

        // Once the window has passed, the held rotation goes through.
        let earlier = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        conn.execute(
            "UPDATE source_epoch_registry SET created_at = ?1",
            [earlier],
        )
        .unwrap();
        assert!(
            observe_revision(&mut conn, "omp", 100, "head-over")
                .unwrap()
                .created
        );
    }

    #[test]
    fn deferred_rotations_log_once_per_source_and_are_counted() {
        let deferred = RotationDeferred {
            provider: "omp".to_string(),
            opaque_source_id: "path-sha256:count-test".to_string(),
            epochs_last_hour: 12,
            retry_after: Duration::from_secs(60),
        };
        let before = rotations_deferred_last_hour();
        assert!(note_rotation_deferred(&deferred));
        assert!(!note_rotation_deferred(&deferred));
        assert!(rotations_deferred_last_hour() >= before + 2);
    }

    #[test]
    fn device_remap_preserves_epoch_lane_and_upgrades_identity() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        let initial = observe_source(
            &mut conn,
            "codex",
            "path-sha256:stable",
            "unix:16777230:4242",
            100,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        acknowledge_position(&mut conn, initial.source_epoch, SourceLane::Durable, 0, 80).unwrap();

        let after_reboot = observe_source(
            &mut conn,
            "codex",
            "path-sha256:stable",
            "file-v1:4242:999",
            100,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();

        assert_eq!(after_reboot.source_epoch, initial.source_epoch);
        assert!(!after_reboot.created);
        assert_eq!(
            lane_position(&conn, initial.source_epoch, SourceLane::Durable).unwrap(),
            80
        );
        assert_eq!(
            active_source_incarnation(&conn, "codex", "path-sha256:stable").unwrap(),
            Some("file-v1:4242:999".to_string())
        );
    }

    #[test]
    fn inode_reuse_with_new_birth_time_still_rotates() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        let initial = observe_source(
            &mut conn,
            "codex",
            "path-sha256:reused",
            "macos-file-v1:4242:999",
            100,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        let replacement = observe_source(
            &mut conn,
            "codex",
            "path-sha256:reused",
            "macos-file-v1:4242:1000",
            100,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();

        assert!(replacement.created);
        assert_eq!(replacement.start_reason, EpochStartReason::Replacement);
        assert_eq!(replacement.predecessor_epoch, Some(initial.source_epoch));
    }

    #[test]
    fn late_managed_binding_rotates_once_and_survives_hintless_repair() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("history.jsonl");
        fs::write(&source, b"one\ntwo\n").unwrap();
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();

        let parsed = observe_file(
            &mut conn,
            "codex",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        acknowledge_position(&mut conn, parsed.source_epoch, SourceLane::Durable, 0, 4).unwrap();
        let managed = observe_file(
            &mut conn,
            "codex",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            None,
            Some("managed-session"),
            SourceChangeHint::None,
        )
        .unwrap();

        assert_eq!(managed.start_reason, EpochStartReason::SessionRebind);
        assert_eq!(managed.predecessor_epoch, Some(parsed.source_epoch));
        assert_eq!(managed.bound_session_id.as_deref(), Some("managed-session"));
        assert_eq!(
            lane_position(&conn, managed.source_epoch, SourceLane::Durable).unwrap(),
            0
        );

        let repair = observe_file(
            &mut conn,
            "codex",
            "history.jsonl",
            &source,
            SourceLane::Durable,
            0,
            None,
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        assert_eq!(repair.source_epoch, managed.source_epoch);
        assert_eq!(repair.bound_session_id.as_deref(), Some("managed-session"));
        assert!(!repair.created);
    }

    #[test]
    fn provider_identity_follows_ordered_sources_in_one_managed_session() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        let first = observe_source(
            &mut conn,
            "claude",
            "source-one",
            "incarnation-one",
            1,
            SourceLane::Durable,
            0,
            None,
            Some("managed-session"),
            SourceChangeHint::None,
        )
        .unwrap();
        record_provider_session_id(&conn, first.source_epoch, "provider-one").unwrap();
        let second = observe_source(
            &mut conn,
            "claude",
            "source-two",
            "incarnation-two",
            1,
            SourceLane::Durable,
            0,
            None,
            Some("managed-session"),
            SourceChangeHint::None,
        )
        .unwrap();

        assert_eq!(
            previous_provider_session_id(&conn, second.source_epoch, "claude", "managed-session")
                .unwrap()
                .as_deref(),
            Some("provider-one")
        );
        record_provider_session_id(&conn, second.source_epoch, "provider-two").unwrap();
        assert_eq!(
            previous_provider_session_id(&conn, first.source_epoch, "claude", "managed-session")
                .unwrap()
                .as_deref(),
            Some("provider-two")
        );
    }

    #[test]
    fn wire_predecessor_collapses_only_empty_unadmitted_epochs() {
        let _isolated = IsolatedDb::new();
        let mut conn = _isolated.open();
        let first = observe_source(
            &mut conn,
            "cursor",
            "shared",
            "fixture",
            1,
            SourceLane::Durable,
            0,
            Some("revision-1"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        crate::state::cursor_store_records::append_unseen_cursor_records(
            &mut conn,
            first.source_epoch,
            &[b"first".to_vec()],
        )
        .unwrap();
        acknowledge_position(&mut conn, first.source_epoch, SourceLane::Durable, 0, 1).unwrap();
        let empty = observe_source(
            &mut conn,
            "cursor",
            "shared",
            "fixture",
            0,
            SourceLane::Durable,
            0,
            Some("revision-2"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();
        let descendant = observe_source(
            &mut conn,
            "cursor",
            "shared",
            "fixture",
            0,
            SourceLane::Durable,
            0,
            Some("revision-3"),
            None,
            SourceChangeHint::None,
        )
        .unwrap();

        assert_eq!(
            wire_predecessor_for_epoch(&conn, descendant.source_epoch).unwrap(),
            Some(first.source_epoch)
        );
        crate::state::cursor_store_records::append_unseen_cursor_records(
            &mut conn,
            empty.source_epoch,
            &[b"preserved".to_vec()],
        )
        .unwrap();
        assert!(wire_predecessor_for_epoch(&conn, descendant.source_epoch).is_err());
    }
}
