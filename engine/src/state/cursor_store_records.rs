//! Durable local spool for source-faithful Cursor raw records.
//!
//! The current Cursor SQLite snapshot can change before a Runtime Host receipt
//! arrives. Keeping exact wrapper bytes locally means a rejected envelope or a
//! machine restart retries the same evidence, even if Cursor has since written
//! a newer root or metadata value.

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub use crate::normalize::cursor::{cursor_record_hash, CursorRawRecord};

/// Keep each receipt-backed payload cleanup small enough that it cannot hold
/// SQLite's writer for the lifetime of the store. The next invocation starts
/// after rows already cleared, so repeated batches make forward progress.
/// An unbounded payload-cleanup UPDATE once stalled the installed engine.
pub const CURSOR_DRAIN_BATCH_RECORDS: u64 = 128;
pub const CURSOR_DRAIN_BATCH_BYTES: u64 = 4 * 1024 * 1024;

/// The payload store's subdirectory for Cursor raw records, beside the database.
fn records_root(conn: &Connection) -> Result<std::path::PathBuf> {
    Ok(crate::state::payload_store::root_for_connection(conn)?.join("records"))
}

/// Seal one record's bytes as a file named by its hash and return its length.
fn seal_record(root: &std::path::Path, hash: &str, bytes: &[u8]) -> Result<i64> {
    let sealed = crate::state::payload_store::seal_record(root, bytes)?;
    anyhow::ensure!(
        sealed.sha256 == hash,
        "Cursor record hash {hash} does not match its sealed payload {}",
        sealed.sha256
    );
    i64::try_from(sealed.len).context("Cursor record exceeds SQLite INTEGER")
}

/// Read a record's bytes back, whether it is file-backed or a legacy blob.
///
/// A drained row (`record_bytes_len` zero) has no bytes by design: the host has
/// receipted them. Anything else must produce the exact bytes or an error.
fn record_bytes_for(conn: &Connection, hash: &str, blob: &[u8], len: i64) -> Result<Vec<u8>> {
    if !blob.is_empty() {
        return Ok(blob.to_vec());
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let root = records_root(conn)?;
    crate::state::payload_store::read(
        &root,
        &crate::state::payload_store::relative_path_for(hash, "rec"),
        hash,
    )
}

/// Add unseen raw records to an epoch's durable local spool. A byte-identical
/// record is stored once per epoch; source positions are monotonically
/// assigned and never reused. If the sealed file disappeared after the row
/// committed, the same source record repairs that row in place: the row and
/// its position remain the durable identity, while the exact source bytes are
/// sealed again before shipping can continue.
///
/// Record files are written and fsynced before SQLite's writer lock is taken.
/// Sealing a page under the lock (up to 256 records, each a write, an fsync
/// and a rename) held the one writer for seconds on a busy disk during a
/// Cursor history import, and every live job's writes queued behind it until
/// the 5 s busy timeout. Under the lock the transaction only inserts rows and
/// stats the presealed files. Both deleters of record files (the receipted
/// drain and the startup sweep) run under the writer lock, so a file present
/// now stays present until this transaction commits the row that references
/// it; one removed in between is sealed again under the lock. A file sealed
/// here whose row is never committed is an orphan the startup sweep removes.
pub fn append_unseen_cursor_records(
    conn: &mut Connection,
    source_epoch: Uuid,
    records: &[Vec<u8>],
) -> Result<u64> {
    let epoch = source_epoch.to_string();
    let root = records_root(conn)?;
    // Deduplication is normally the hot path: an unchanged record has a row
    // with a file and costs one indexed read here, no stat or seal.
    let mut presealed = std::collections::HashSet::new();
    for bytes in records {
        let hash = hex_hash(bytes);
        if presealed.contains(&hash) {
            continue;
        }
        let existing = existing_record(conn, &epoch, &hash)?;
        let needs_file = match existing {
            None => true,
            // A live row with an empty inline blob owns a file; only a missing
            // one is repaired. A drained row (length 0) is never resurrected.
            Some((existing_len, ref existing_blob)) => {
                existing_len > 0
                    && existing_blob.is_empty()
                    && !crate::state::payload_store::exists(
                        &root,
                        &crate::state::payload_store::relative_path_for(&hash, "rec"),
                    )
            }
        };
        if needs_file {
            seal_record(&root, &hash, bytes)?;
            presealed.insert(hash);
        }
    }

    // IMMEDIATE, not deferred: the reads below would otherwise start a read
    // transaction that SQLite refuses to upgrade, at once and without the busy
    // wait, whenever another connection holds the writer.
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut next = next_position(&transaction, source_epoch)?;
    for bytes in records {
        let hash = hex_hash(bytes);
        let record_bytes_len =
            i64::try_from(bytes.len()).context("Cursor record exceeds SQLite INTEGER")?;
        if let Some((existing_len, existing_blob)) = existing_record(&transaction, &epoch, &hash)? {
            if existing_len > 0 && existing_blob.is_empty() {
                let sealed_len = keep_sealed_record(&root, &hash, bytes)?;
                anyhow::ensure!(
                    sealed_len == existing_len,
                    "Cursor raw record length changed while sealing missing payload repair"
                );
            }
            // A committed row is never deleted merely because its file
            // vanished, and a drained row must never be resurrected.
            continue;
        }
        transaction.execute(
            "INSERT INTO cursor_store_raw_record (
                 source_epoch, record_hash, source_position, record_bytes,
                 record_bytes_len, created_at
             ) VALUES (?1, ?2, ?3, X'', ?4, ?5)",
            params![epoch, hash, next, record_bytes_len, Utc::now().to_rfc3339()],
        )?;
        let sealed_len = keep_sealed_record(&root, &hash, bytes)?;
        anyhow::ensure!(
            sealed_len == record_bytes_len,
            "Cursor raw record length changed while sealing payload"
        );
        next = next
            .checked_add(1)
            .context("Cursor source position overflow")?;
    }
    transaction.commit()?;
    Ok(next)
}

/// The length and inline blob of an epoch's row for these record bytes.
fn existing_record(conn: &Connection, epoch: &str, hash: &str) -> Result<Option<(i64, Vec<u8>)>> {
    conn.query_row(
        "SELECT record_bytes_len, record_bytes
         FROM cursor_store_raw_record
         WHERE source_epoch = ?1 AND record_hash = ?2",
        params![epoch, hash],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Under the writer lock, the length of a record file sealed before it, sealing
/// it again only if a deleter removed it in between.
fn keep_sealed_record(root: &std::path::Path, hash: &str, bytes: &[u8]) -> Result<i64> {
    let relative = crate::state::payload_store::relative_path_for(hash, "rec");
    if crate::state::payload_store::exists(root, &relative) {
        return i64::try_from(bytes.len()).context("Cursor record exceeds SQLite INTEGER");
    }
    seal_record(root, hash, bytes)
}

/// Payloads of records that still hold unshipped bytes.
///
/// The startup reconciliation needs these: without them it would see a live
/// record's file as an orphan and delete the only copy of evidence that has not
/// been receipted yet.
pub fn referenced_payloads(conn: &Connection) -> Result<Vec<String>> {
    let mut statement =
        conn.prepare("SELECT record_hash FROM cursor_store_raw_record WHERE record_bytes_len > 0")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut referenced = Vec::new();
    for hash in rows {
        let hash = hash?;
        referenced.push(format!(
            "records/{}",
            crate::state::payload_store::relative_path_for(&hash, "rec")
        ));
    }
    Ok(referenced)
}

/// Rows kept for an epoch. Not its length: receipted rows of an ended one go.
#[cfg(test)]
pub fn cursor_record_count(conn: &Connection, source_epoch: Uuid) -> Result<u64> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cursor_store_raw_record WHERE source_epoch = ?1",
        [source_epoch.to_string()],
        |row| row.get(0),
    )?;
    u64::try_from(count).context("Cursor record count is negative")
}

/// Select the oldest epoch in one Cursor source lineage whose frozen records
/// extend beyond its receipt-gated durable cursor.
pub fn oldest_undrained_epoch(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<Option<Uuid>> {
    let epoch: Option<String> = conn
        .query_row(
            "SELECT epoch.source_epoch
             FROM source_epoch_registry AS epoch
             WHERE epoch.provider = ?1 AND epoch.opaque_source_id = ?2
               AND EXISTS (
                   SELECT 1 FROM cursor_store_raw_record AS raw
                   WHERE raw.source_epoch = epoch.source_epoch
                     AND raw.source_position >= COALESCE(
                         (SELECT lane.last_position
                          FROM source_epoch_lane_state AS lane
                          WHERE lane.source_epoch = epoch.source_epoch
                            AND lane.lane = 'durable'),
                         0
                     )
               )
             ORDER BY epoch.created_at, epoch.source_epoch
             LIMIT 1",
            params![provider, opaque_source_id],
            |row| row.get(0),
        )
        .optional()?;
    epoch
        .map(|value| Uuid::parse_str(&value).context("undrained Cursor epoch is not a UUID"))
        .transpose()
}

/// Discard copied Cursor payload bytes the Runtime Host has fully receipted.
///
/// Claude and Codex are re-read from their `.jsonl` files by byte offset, so
/// the engine keeps only a cursor for them. Cursor keeps chats in its own blob
/// database, so its records must be copied out and linearized here before they
/// can be shipped. That copy is necessary while an epoch is in flight and dead
/// weight afterwards — and nothing ever deleted it. On the machine that
/// motivated this, `cursor_store_raw_record` was 8.5GB of 9.7GB, with 501,511
/// rows (5.97GB) belonging to epochs that had been fully receipted and ended.
///
/// The compact hash/position rows remain as the source's identity and logical
/// length. Only `record_bytes` is emptied. Deleting the rows of an open epoch
/// would make it look truncated to capture, lose content-hash deduplication, and
/// cause already-receipted Cursor snapshot records to be spooled again. Once the
/// epoch ends, [`forget_ended_epochs`] deletes them.
///
/// The predicate is keyed on **positions, not row counts**. `last_position` is
/// exclusive: envelopes cover `[range_start, range_end)` and a receipt advances
/// the cursor to `range_end` (`pending_source_envelope.rs:894-903`), so an epoch
/// is fully durable exactly when it retains no record at or above it. The
/// undrained checks are keyed on retained source positions, so they remain
/// correct after an earlier fully receipted epoch was drained.
///
/// Safe against the lineage walk: `wire_predecessor_proof_for_epoch` returns on
/// `durable_position > 0` before it ever consults the raw-record count
/// (`source_epoch.rs:443-451`), and every epoch drained here has shipped, so it
/// can never be mistaken for an empty ancestor.
///
/// Historical supersession rows deliberately do not block a drain: they are an
/// audit trail with no production reader, not an in-flight operation. An epoch
/// need not be ended: a persistent Cursor source can remain open forever, and
/// a fully receipted prefix is just as safe to remove while its next position
/// is preserved by the durable lane cursor.
///
/// The cleanup has an explicit read phase and a short mutation phase. The read
/// phase selects at most `CURSOR_DRAIN_BATCH_RECORDS` eligible non-empty rows
/// and at most `CURSOR_DRAIN_BATCH_BYTES` of payload without copying payloads;
/// the first row is allowed through when it alone exceeds the byte bound. The
/// statement is fully finalized before the mutation transaction starts, so a
/// slow metadata scan never holds SQLite's writer. The mutation phase repeats
/// the receipt predicate for each indexed row and enforces the byte bound again.
/// After row retirement commits, a separate bounded writer phase checks each
/// deduplicated hash for live cross-epoch references and unlinks only while
/// that lock remains held.
pub fn drain_receipted_cursor_records(conn: &Connection) -> Result<u64> {
    let max_records = i64::try_from(CURSOR_DRAIN_BATCH_RECORDS)
        .context("Cursor drain record limit exceeds SQLite INTEGER")?;
    let max_bytes = i64::try_from(CURSOR_DRAIN_BATCH_BYTES)
        .context("Cursor drain byte limit exceeds SQLite INTEGER")?;
    let candidates = {
        // This is intentionally a standalone SELECT. Keep the statement and
        // its rows alive only for discovery so no write transaction can start
        // until SQLite has finished the potentially broad eligibility scan.
        let mut statement = conn.prepare(
            "WITH eligible_epochs AS (
                 SELECT epoch.source_epoch
                 FROM source_epoch_registry AS epoch
                 JOIN source_epoch_lane_state AS durable
                   ON durable.source_epoch = epoch.source_epoch
                  AND durable.lane = 'durable'
                 WHERE NOT EXISTS (
                       SELECT 1 FROM pending_source_envelope AS pending
                       WHERE pending.source_epoch = epoch.source_epoch
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM cursor_store_raw_record AS retained
                       WHERE retained.source_epoch = epoch.source_epoch
                         AND retained.source_position >= durable.last_position
                   )
             ), candidates AS (
                 SELECT raw.rowid AS raw_rowid,
                        raw.source_epoch,
                        raw.source_position,
                        raw.record_hash,
                        raw.record_bytes_len AS record_bytes_len
                 FROM cursor_store_raw_record AS raw
                 JOIN eligible_epochs AS epoch
                   ON epoch.source_epoch = raw.source_epoch
                 WHERE raw.record_bytes_len > 0
                 ORDER BY raw.source_epoch, raw.source_position
                 LIMIT ?1
             ), ranked AS (
                 SELECT candidates.*,
                        ROW_NUMBER() OVER (
                            ORDER BY candidates.source_epoch, candidates.source_position
                        ) AS batch_position,
                        SUM(candidates.record_bytes_len) OVER (
                            ORDER BY candidates.source_epoch, candidates.source_position
                            ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW
                        ) AS cumulative_bytes
                 FROM candidates
             )
             SELECT raw_rowid, source_epoch, source_position, record_hash, record_bytes_len
             FROM ranked
             WHERE batch_position = 1 OR cumulative_bytes <= ?2
             ORDER BY source_epoch, source_position",
        )?;
        let rows = statement.query_map([max_records, max_bytes], |row| {
            Ok(CursorDrainCandidate {
                raw_rowid: row.get(0)?,
                source_epoch: row.get(1)?,
                source_position: row.get(2)?,
                record_hash: row.get(3)?,
                record_bytes_len: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    // Do not open a write transaction when discovery found no useful work.
    if candidates.is_empty() {
        return Ok(0);
    }

    // Acquire SQLite's writer before mutating any rows. The immediate
    // transaction fences append, acknowledgement, and pending-envelope writes
    // while each candidate repeats its receipt predicate below.
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut drained_records = 0_u64;
    let mut drained_bytes = 0_u64;
    let mut drained_hashes: Vec<String> = Vec::new();
    let mut update = transaction.prepare(
        "UPDATE cursor_store_raw_record
            SET record_bytes = X'', record_bytes_len = 0
          WHERE rowid = ?1
            AND source_epoch = ?2
            AND source_position = ?3
            AND record_bytes_len = ?4
            AND record_bytes_len > 0
            AND NOT EXISTS (
                SELECT 1 FROM pending_source_envelope AS pending
                WHERE pending.source_epoch = cursor_store_raw_record.source_epoch
            )
            AND EXISTS (
                SELECT 1
                FROM source_epoch_lane_state AS durable
                WHERE durable.source_epoch = cursor_store_raw_record.source_epoch
                  AND durable.lane = 'durable'
                  AND NOT EXISTS (
                      SELECT 1
                      FROM cursor_store_raw_record AS retained
                      WHERE retained.source_epoch = cursor_store_raw_record.source_epoch
                        AND retained.source_position >= durable.last_position
                  )
            )",
    )?;
    for candidate in candidates {
        let record_bytes_len = u64::try_from(candidate.record_bytes_len)
            .context("Cursor record length is negative")?;
        // Enforce the byte bound at mutation time as well as during discovery.
        // A single oversized first record is allowed so one large row cannot
        // starve the cleanup forever.
        if drained_records > 0
            && drained_bytes
                .checked_add(record_bytes_len)
                .context("Cursor drain byte count overflow")?
                > CURSOR_DRAIN_BATCH_BYTES
        {
            break;
        }

        let changed = update.execute(params![
            candidate.raw_rowid,
            candidate.source_epoch,
            candidate.source_position,
            candidate.record_bytes_len,
        ])?;
        if changed == 1 {
            drained_records = drained_records
                .checked_add(1)
                .context("Cursor drain record count overflow")?;
            drained_bytes = drained_bytes
                .checked_add(record_bytes_len)
                .context("Cursor drain byte count overflow")?;
            drained_hashes.push(candidate.record_hash.clone());
        }
    }
    drop(update);
    transaction.commit()?;

    // Row retirement is durable before touching a file. Reacquire the writer
    // for a fresh cross-epoch reference check: the same content-addressed file
    // may still be owed by another epoch. Hold that lock through unlink so a
    // concurrent append or locked payload sweep cannot publish a new reference
    // between the check and reclamation.
    if !drained_hashes.is_empty() {
        drained_hashes.sort_unstable();
        drained_hashes.dedup();
        let cleanup = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let root = records_root(&cleanup)?;
        for hash in drained_hashes {
            let live: bool =
                cleanup.query_row(LIVE_RECORD_HASH_EXISTS_SQL, [&hash], |row| row.get(0))?;
            if !live {
                crate::state::payload_store::remove(
                    &root,
                    &crate::state::payload_store::relative_path_for(&hash, "rec"),
                )?;
            }
        }
        cleanup.commit()?;
    }
    Ok(drained_records)
}

/// Delete the rows of every ended epoch that has nothing left to send, and
/// return how many went.
///
/// Rows outlive their bytes only so that capture can tell which records an epoch
/// already holds. Capture reads the open epoch alone and an ended one never
/// reopens, so its rows answer nothing. On one laptop (2026-12-31) they were 3.0
/// of 3.3 million rows, about a gigabyte. A record that still has bytes is still
/// owed to the host and keeps its whole epoch.
///
/// One statement per epoch, so the writer is never held for all of them.
pub fn forget_ended_epochs(conn: &Connection) -> Result<usize> {
    let ended = conn
        .prepare(
            "SELECT source_epoch FROM source_epoch_registry AS epoch
             WHERE ended_at IS NOT NULL
               AND EXISTS (SELECT 1 FROM cursor_store_raw_record AS raw
                           WHERE raw.source_epoch = epoch.source_epoch)",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut forget = conn.prepare(
        "DELETE FROM cursor_store_raw_record WHERE source_epoch = ?1
           AND NOT EXISTS (SELECT 1 FROM cursor_store_raw_record
                           WHERE source_epoch = ?1 AND record_bytes_len > 0)",
    )?;
    ended
        .iter()
        .try_fold(0, |total, epoch| Ok(total + forget.execute([epoch])?))
}

/// Whether any epoch still holds live bytes for a content hash. Runs once per
/// drained hash while the drain holds the writer, so it must stay an index
/// probe (`idx_cursor_store_raw_record_live_hash`), never a table scan.
const LIVE_RECORD_HASH_EXISTS_SQL: &str = "SELECT EXISTS(
     SELECT 1 FROM cursor_store_raw_record
     WHERE record_hash = ?1 AND record_bytes_len > 0
 )";

#[derive(Debug)]
struct CursorDrainCandidate {
    raw_rowid: i64,
    source_epoch: String,
    source_position: i64,
    record_hash: String,
    record_bytes_len: i64,
}

pub fn cursor_record_exists(
    conn: &Connection,
    source_epoch: Uuid,
    record_hash: &str,
) -> Result<bool> {
    let found: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT record_bytes_len, record_bytes
             FROM cursor_store_raw_record
             WHERE source_epoch = ?1 AND record_hash = ?2",
            params![source_epoch.to_string(), record_hash],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((record_bytes_len, record_bytes)) = found else {
        return Ok(false);
    };
    // A drained row intentionally has no payload and must remain deduplicated;
    // only a live file-backed row whose payload disappeared needs re-reading
    // from Cursor.
    if record_bytes_len <= 0 || !record_bytes.is_empty() {
        return Ok(true);
    }
    let root = records_root(conn)?;
    Ok(crate::state::payload_store::exists(
        &root,
        &crate::state::payload_store::relative_path_for(record_hash, "rec"),
    ))
}

/// The sealed records an epoch has not shipped yet, with the length of what its
/// row holds inline (zero when the bytes are a file).
///
/// The lane position is a constant of the epoch, so it is a subquery rather than
/// a join: as a join the planner cannot use it to bound the search, and every row
/// of the epoch (all of them, for a source that is caught up and has nothing to
/// repair) was read only to be filtered out.
const MISSING_PAYLOAD_SQL: &str = "SELECT raw.record_hash, length(raw.record_bytes)
     FROM cursor_store_raw_record AS raw
     WHERE raw.source_epoch = ?1 AND raw.record_bytes_len > 0
       AND raw.source_position >= COALESCE(
           (SELECT lane.last_position FROM source_epoch_lane_state AS lane
            WHERE lane.source_epoch = ?1 AND lane.lane = 'durable'),
           0)";

fn has_missing_file_payload(conn: &Connection, source_epoch: Uuid) -> Result<bool> {
    let mut statement = conn.prepare(MISSING_PAYLOAD_SQL)?;
    let rows = statement.query_map([source_epoch.to_string()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let root = records_root(conn)?;
    for row in rows {
        let (hash, blob_len) = row?;
        if blob_len == 0
            && !crate::state::payload_store::exists(
                &root,
                &crate::state::payload_store::relative_path_for(&hash, "rec"),
            )
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where the next blob walk over the Cursor store starts.
pub struct CaptureWalk {
    pub after_blob_id: Option<String>,
    /// A committed row's sealed payload vanished, so the walk restarted at the
    /// head. The caller must then cover the whole store, not one page: a page
    /// counts records the spool already holds, so a page from the head never
    /// reaches a missing record that sorts past it, and every retry would
    /// re-read the same page.
    pub repairing: bool,
    /// The store's stamp when the walk cycle this position belongs to began at
    /// the head. Blob ids are unordered, so a cycle is only complete once it has
    /// read to the end, and it saw every blob only if nothing was written since
    /// it began: the stamp is taken before the first page, never at the end.
    pub cycle_stamp: Option<String>,
}

impl CaptureWalk {
    /// The last cycle read to the end of exactly this store, so a new walk
    /// could only find what the last one did. Never true while repairing, or
    /// for a store whose stamp is unknown.
    pub fn store_is_unchanged_since_last_cycle(&self, store_stamp: Option<&str>) -> bool {
        !self.repairing
            && self.after_blob_id.is_none()
            && self.cycle_stamp.is_some()
            && self.cycle_stamp.as_deref() == store_stamp
    }
}

pub fn capture_walk(conn: &Connection, source_epoch: Uuid) -> Result<CaptureWalk> {
    // Rewind the source scan when a prior capture committed a row but its
    // sealed payload vanished. The source bytes, not the row or cursor, are
    // the repair authority; deduplication then preserves every prior position.
    if has_missing_file_payload(conn, source_epoch)? {
        return Ok(CaptureWalk {
            after_blob_id: None,
            repairing: true,
            cycle_stamp: None,
        });
    }
    let value: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT last_blob_id, cycle_store_stamp FROM cursor_store_capture_cursor
             WHERE source_epoch = ?1",
            [source_epoch.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("reading Cursor blob capture cursor")?;
    let (after_blob_id, cycle_stamp) = value.unwrap_or_default();
    Ok(CaptureWalk {
        after_blob_id,
        repairing: false,
        cycle_stamp,
    })
}

/// Record where the blob walk ended and which store state its cycle began at.
///
/// A capture that ends where the last one did leaves the row as it is:
/// `updated_at` is when the position last moved, not when it was last checked.
pub fn store_capture_cursor(
    conn: &Connection,
    source_epoch: Uuid,
    last_blob_id: Option<&str>,
    cycle_stamp: Option<&str>,
) -> Result<()> {
    let recorded: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT last_blob_id, cycle_store_stamp FROM cursor_store_capture_cursor
             WHERE source_epoch = ?1",
            [source_epoch.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("reading Cursor blob capture cursor")?;
    if recorded.is_some_and(|(blob, stamp)| {
        blob.as_deref() == last_blob_id && stamp.as_deref() == cycle_stamp
    }) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO cursor_store_capture_cursor
             (source_epoch, last_blob_id, updated_at, cycle_store_stamp)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(source_epoch) DO UPDATE SET
             last_blob_id = excluded.last_blob_id,
             updated_at = excluded.updated_at,
             cycle_store_stamp = excluded.cycle_store_stamp",
        params![
            source_epoch.to_string(),
            last_blob_id,
            Utc::now().to_rfc3339(),
            cycle_stamp
        ],
    )?;
    Ok(())
}

/// What the last complete pass over a Cursor store found, keyed by its path.
///
/// `rest_key` folds together everything outside the database that the pass
/// depended on (the store's stat stamp, the launch claim naming its
/// conversation, the build), so the same key later means the same inputs. The
/// rest of the evidence, that the source is still on the same epoch and owes
/// nothing, is read live from the database when the key is used.
pub struct StoreRest {
    pub source_epoch: Uuid,
    pub conversation_uuid: String,
    pub rest_key: String,
}

pub fn load_store_rest(conn: &Connection, store_path: &str) -> Result<Option<StoreRest>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT source_epoch, conversation_uuid, rest_key FROM cursor_store_rest
             WHERE store_path = ?1",
            [store_path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("reading Cursor store rest state")?;
    row.map(|(source_epoch, conversation_uuid, rest_key)| {
        Ok(StoreRest {
            source_epoch: Uuid::parse_str(&source_epoch)
                .context("Cursor store rest epoch is not a UUID")?,
            conversation_uuid,
            rest_key,
        })
    })
    .transpose()
}

/// Record that a pass finished with the store at rest. A pass that ends where
/// the last one did leaves the row as it is.
pub fn record_store_rest(conn: &Connection, store_path: &str, rest: &StoreRest) -> Result<()> {
    if load_store_rest(conn, store_path)?.is_some_and(|recorded| {
        recorded.source_epoch == rest.source_epoch
            && recorded.conversation_uuid == rest.conversation_uuid
            && recorded.rest_key == rest.rest_key
    }) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO cursor_store_rest
             (store_path, source_epoch, conversation_uuid, rest_key, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(store_path) DO UPDATE SET
             source_epoch = excluded.source_epoch,
             conversation_uuid = excluded.conversation_uuid,
             rest_key = excluded.rest_key,
             updated_at = excluded.updated_at",
        params![
            store_path,
            rest.source_epoch.to_string(),
            rest.conversation_uuid,
            rest.rest_key,
            Utc::now().to_rfc3339()
        ],
    )?;
    Ok(())
}

/// [`next_position`] of a source's open epoch, zero without one.
pub fn active_logical_len(
    conn: &Connection,
    provider: &str,
    opaque_source_id: &str,
) -> Result<u64> {
    let epoch: Option<String> = conn
        .query_row(
            "SELECT source_epoch
             FROM source_epoch_registry
             WHERE provider = ?1 AND opaque_source_id = ?2 AND ended_at IS NULL",
            params![provider, opaque_source_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(epoch) = epoch else {
        return Ok(0);
    };
    let epoch = Uuid::parse_str(&epoch).context("active Cursor source epoch is not a UUID")?;
    next_position(conn, epoch)
}

pub fn cursor_records_from(
    conn: &Connection,
    source_epoch: Uuid,
    start: u64,
    max_records: u64,
    max_bytes: u64,
) -> Result<Vec<CursorRawRecord>> {
    let start = i64::try_from(start).context("Cursor source position exceeds SQLite INTEGER")?;
    let max_records = i64::try_from(max_records).context("record limit exceeds SQLite INTEGER")?;
    let mut statement = conn.prepare(
        "SELECT source_position, record_bytes, record_bytes_len, record_hash
         FROM cursor_store_raw_record
         WHERE source_epoch = ?1 AND source_position >= ?2
         ORDER BY source_position ASC
         LIMIT ?3",
    )?;
    let rows = statement.query_map(
        params![source_epoch.to_string(), start, max_records],
        |row| {
            let source_position: i64 = row.get(0)?;
            let bytes: Vec<u8> = row.get(1)?;
            let len: i64 = row.get(2)?;
            let hash: String = row.get(3)?;
            Ok((source_position, bytes, len, hash))
        },
    )?;
    let mut result = Vec::new();
    let mut total_bytes = 0u64;
    for row in rows {
        let (source_position, blob, len, hash) = row?;
        let source_position =
            u64::try_from(source_position).context("negative Cursor source position")?;
        let bytes = record_bytes_for(conn, &hash, &blob, len)?;
        let byte_len = u64::try_from(bytes.len()).context("Cursor record length exceeds u64")?;
        if byte_len > max_bytes {
            anyhow::bail!("one Cursor raw record exceeds the negotiated storage-v2 object bound");
        }
        if total_bytes
            .checked_add(byte_len)
            .context("Cursor raw byte count overflow")?
            > max_bytes
        {
            break;
        }
        total_bytes += byte_len;
        result.push(CursorRawRecord {
            source_position,
            bytes,
        });
    }
    Ok(result)
}

/// An epoch's logical length: the position its next record gets. Positions are
/// never reused, so it holds after receipted rows are deleted.
pub fn next_position(conn: &Connection, source_epoch: Uuid) -> Result<u64> {
    let source_epoch = source_epoch.to_string();
    let highest: Option<i64> = conn.query_row(
        "SELECT MAX(source_position) FROM cursor_store_raw_record WHERE source_epoch = ?1",
        [&source_epoch],
        |row| row.get(0),
    )?;
    let durable: Option<i64> = conn
        .query_row(
            "SELECT last_position FROM source_epoch_lane_state
             WHERE source_epoch = ?1 AND lane = 'durable'",
            [&source_epoch],
            |row| row.get(0),
        )
        .optional()?;
    let next_from_records = highest
        .map(|value| {
            u64::try_from(value)
                .context("negative Cursor source position")?
                .checked_add(1)
                .context("Cursor source position overflow")
        })
        .transpose()?;
    let next_from_durable = durable
        .map(|value| u64::try_from(value).context("negative durable Cursor source position"))
        .transpose()?;
    Ok(next_from_records
        .unwrap_or(0)
        .max(next_from_durable.unwrap_or(0)))
}

fn hex_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Where an epoch holds a record with these exact bytes, if it holds one.
pub fn record_position(
    conn: &Connection,
    source_epoch: Uuid,
    record_hash: &str,
) -> Result<Option<u64>> {
    let position: Option<i64> = conn
        .query_row(
            "SELECT source_position FROM cursor_store_raw_record
             WHERE source_epoch = ?1 AND record_hash = ?2",
            params![source_epoch.to_string(), record_hash],
            |row| row.get(0),
        )
        .optional()?;
    position
        .map(|value| u64::try_from(value).context("Cursor source position is negative"))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db::open_db;
    use std::time::Duration;

    fn seed_epoch(conn: &Connection, epoch: Uuid) {
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT INTO source_epoch_registry (
                source_epoch, provider, opaque_source_id, file_incarnation,
                start_reason, max_observed_len, created_at, updated_at
             ) VALUES (?1, 'cursor', ?2, 'fixture', 'fixture', 0, ?3, ?3)",
            params![epoch.to_string(), format!("fixture:{epoch}"), now],
        )
        .unwrap();
    }

    /// Set the durable cursor for an epoch. Exclusive: the next position that
    /// is *not* yet durable.
    fn set_durable_cursor(conn: &Connection, epoch: Uuid, last_position: u64) {
        conn.execute(
            "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
             VALUES (?1, 'durable', ?2, ?3)
             ON CONFLICT(source_epoch, lane) DO UPDATE SET last_position = ?2",
            params![
                epoch.to_string(),
                last_position as i64,
                Utc::now().to_rfc3339()
            ],
        )
        .unwrap();
    }

    fn end_epoch(conn: &Connection, epoch: Uuid) {
        conn.execute(
            "UPDATE source_epoch_registry SET ended_at = ?2 WHERE source_epoch = ?1",
            params![epoch.to_string(), Utc::now().to_rfc3339()],
        )
        .unwrap();
    }

    #[test]
    fn sealing_cursor_records_does_not_hold_the_writer_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let mut conn = open_db(Some(&db_path)).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let probe: std::rc::Rc<std::cell::RefCell<Option<rusqlite::Result<()>>>> =
            Default::default();
        let observed = probe.clone();
        crate::state::payload_store::test_hooks::set_after_publish(move |_| {
            let other = crate::state::db::open_connection(&db_path).unwrap();
            other.busy_timeout(std::time::Duration::ZERO).unwrap();
            *observed.borrow_mut() = Some(other.execute_batch("BEGIN IMMEDIATE; COMMIT;"));
        });

        append_unseen_cursor_records(&mut conn, epoch, &[b"record".to_vec()]).unwrap();

        let probe = probe.borrow_mut().take().expect("a record was sealed");
        assert!(
            probe.is_ok(),
            "another connection must be able to write while a record is sealed: {probe:?}"
        );
        assert_eq!(cursor_record_count(&conn, epoch).unwrap(), 1);
    }

    #[test]
    fn an_append_waits_for_a_busy_writer_instead_of_failing_at_once() {
        // A deferred transaction that has read cannot wait for the writer:
        // SQLite returns SQLITE_BUSY at once. On cinder 1,900 Cursor appends
        // failed that way within 250 ms of starting during one import.
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let mut conn = open_db(Some(&db_path)).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let holder = crate::state::db::open_connection(&db_path).unwrap();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            held_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            holder.execute_batch("COMMIT").unwrap();
        });
        held_rx.recv().unwrap();

        let appended = append_unseen_cursor_records(&mut conn, epoch, &[b"record".to_vec()]);
        release.join().unwrap();

        assert_eq!(appended.unwrap(), 1);
    }

    /// The live stalls of the 2026-12-11 Cursor history imports (cinder and
    /// cube-ws). Up to sixteen backlog jobs spooled Cursor pages at once, and
    /// each sealed (wrote, fsynced, renamed) every record file while holding
    /// SQLite's one writer lock, so a live job's own short writes queued
    /// behind those fsyncs until the 5 s busy timeout. The appends also read
    /// before they wrote in a deferred transaction, which SQLite refuses at
    /// once, without waiting, when another connection holds the writer.
    ///
    /// Four import workers spool pages on a disk where every fsync takes
    /// 10 ms. Before the fix the first live write failed after 5.0 s.
    #[test]
    fn a_live_write_does_not_wait_behind_a_cursor_import() {
        let import = live_writes_during_a_cursor_import(4, 32, Duration::from_millis(10));
        import.assert_live_never_waited(Duration::from_millis(250));
    }

    /// Short transactions alone leave the live job racing sixteen backlog
    /// writers for a lock SQLite does not queue: at the default backoff a live
    /// write waited 1.8 s here (p50 79 ms). The live lane polls every
    /// millisecond and took the writer within 24 ms.
    #[test]
    fn a_live_write_takes_the_writer_first_when_the_import_saturates_it() {
        let import = live_writes_during_a_cursor_import(16, 256, Duration::ZERO);
        import.assert_live_never_waited(Duration::from_millis(250));
    }

    struct ImportContention {
        pages: usize,
        live_waits: Vec<Duration>,
        live_failures: Vec<String>,
        append_failures: Vec<String>,
    }

    impl ImportContention {
        fn assert_live_never_waited(&self, bound: Duration) {
            let worst = self.live_waits.iter().max().copied().unwrap_or_default();
            assert!(self.pages > 0, "the import made no progress at all");
            assert!(
                self.live_failures.is_empty(),
                "live writes failed behind the import: {:?}",
                self.live_failures
            );
            assert!(
                worst < bound,
                "a live write waited {worst:?} behind the import (waits {:?})",
                self.live_waits
            );
            assert!(
                self.append_failures.is_empty(),
                "{} of the import's appends failed, first: {:?}",
                self.append_failures.len(),
                self.append_failures.first()
            );
        }
    }

    /// Run `workers` backlog connections that each spool fresh pages of
    /// `records_per_page` Cursor records, every fsync taking `sync_delay`,
    /// while a live connection makes twenty source-epoch writes (the IMMEDIATE
    /// write every live envelope does) through the live writer lane.
    fn live_writes_during_a_cursor_import(
        workers: usize,
        records_per_page: usize,
        sync_delay: Duration,
    ) -> ImportContention {
        use crate::state::db::{set_writer_lane, WriterLane};
        use crate::state::source_epoch::{observe_source, SourceChangeHint, SourceLane};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        drop(open_db(Some(&db_path)).unwrap());
        let pool = crate::state::db_pool::ConnectionPool::new(Some(&db_path), workers + 1).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let append_failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let pages = Arc::new(AtomicUsize::new(0));
        let epochs: Vec<Uuid> = {
            let conn = pool.get().unwrap();
            (0..workers)
                .map(|_| {
                    let epoch = Uuid::new_v4();
                    seed_epoch(&conn, epoch);
                    epoch
                })
                .collect()
        };
        let handles: Vec<_> = epochs
            .into_iter()
            .enumerate()
            .map(|(worker, epoch)| {
                let pool = pool.clone();
                let stop = Arc::clone(&stop);
                let append_failures = Arc::clone(&append_failures);
                let pages = Arc::clone(&pages);
                std::thread::spawn(move || {
                    crate::state::payload_store::test_hooks::set_sync_delay(sync_delay);
                    let mut conn = pool.get().unwrap();
                    set_writer_lane(&conn, WriterLane::Backlog).unwrap();
                    let mut page = 0;
                    while !stop.load(Ordering::Relaxed) {
                        let records: Vec<Vec<u8>> = (0..records_per_page)
                            .map(|record| format!("worker {worker} page {page} record {record}"))
                            .map(String::into_bytes)
                            .collect();
                        match append_unseen_cursor_records(&mut conn, epoch, &records) {
                            Ok(_) => {
                                pages.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(error) => {
                                append_failures.lock().unwrap().push(format!("{error:#}"))
                            }
                        }
                        page += 1;
                    }
                })
            })
            .collect();

        // Let the import take the writer before the live job arrives.
        std::thread::sleep(Duration::from_millis(200));
        let mut live = pool.get().unwrap();
        set_writer_lane(&live, WriterLane::Live).unwrap();
        let mut live_waits = Vec::new();
        let mut live_failures = Vec::new();
        for write in 1..=20u64 {
            let started = Instant::now();
            if let Err(error) = observe_source(
                &mut live,
                "cursor",
                "live-transcript",
                "live-incarnation",
                write * 1_000,
                SourceLane::Durable,
                0,
                None,
                None,
                SourceChangeHint::None,
            ) {
                // One 5 s timeout proves the point; do not wait out twenty.
                live_failures.push(format!("{error:#} after {:?}", started.elapsed()));
                break;
            }
            live_waits.push(started.elapsed());
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        for handle in handles {
            handle.join().unwrap();
        }
        let append_failures = std::mem::take(&mut *append_failures.lock().unwrap());
        ImportContention {
            pages: pages.load(Ordering::Relaxed),
            live_waits,
            live_failures,
            append_failures,
        }
    }

    #[test]
    fn drain_live_hash_probe_is_an_index_search_not_a_table_scan() {
        // The drain runs this once per drained hash while holding the writer.
        // As a scan it cost ~16s of a core per 30s batch on a 850k-row table.
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {LIVE_RECORD_HASH_EXISTS_SQL}"))
            .unwrap()
            .query_map(["hash"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step
                .contains("USING INDEX idx_cursor_store_raw_record_live_hash (record_hash=?)")),
            "live-hash probe must search the partial index, got {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| step.starts_with("SCAN cursor_store_raw_record")),
            "live-hash probe must not scan the table, got {plan:?}"
        );
    }

    #[test]
    fn the_drain_discards_only_receipted_payloads_and_preserves_identity() {
        // The whole risk of this feature is deleting evidence that was never
        // shipped, so every retention reason gets its own epoch here.
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();

        // (a) ended and fully receipted — safe to drain.
        let drained = Uuid::new_v4();
        seed_epoch(&conn, drained);
        append_unseen_cursor_records(&mut conn, drained, &[b"a0".to_vec(), b"a1".to_vec()])
            .unwrap();
        set_durable_cursor(&conn, drained, 2);
        end_epoch(&conn, drained);

        // (b) ended, but one record sits at the cursor — never shipped.
        let partial = Uuid::new_v4();
        seed_epoch(&conn, partial);
        append_unseen_cursor_records(&mut conn, partial, &[b"b0".to_vec(), b"b1".to_vec()])
            .unwrap();
        set_durable_cursor(&conn, partial, 1);
        end_epoch(&conn, partial);

        // (c) ended and receipted, but an envelope is still pending.
        let pending = Uuid::new_v4();
        seed_epoch(&conn, pending);
        append_unseen_cursor_records(&mut conn, pending, &[b"c0".to_vec()]).unwrap();
        set_durable_cursor(&conn, pending, 1);
        end_epoch(&conn, pending);
        conn.execute(
            "INSERT INTO pending_source_envelope (
                 source_epoch, source_path, range_start, range_end, envelope_id,
                 request_body_zstd, media_objects_zstd, raw_bytes, event_count,
                 has_reply_evidence, has_more, created_at
             ) VALUES (?1, '/tmp/c', 0, 1, 'env-c', x'00', x'00', 1, 1, 0, 0, ?2)",
            params![pending.to_string(), Utc::now().to_rfc3339()],
        )
        .unwrap();

        // (d) fully receipted but still open — the source may yet write more,
        // but its durable lane preserves the next source position.
        let open = Uuid::new_v4();
        seed_epoch(&conn, open);
        append_unseen_cursor_records(&mut conn, open, &[b"d0".to_vec()]).unwrap();
        set_durable_cursor(&conn, open, 1);

        let deleted = drain_receipted_cursor_records(&conn).unwrap();

        assert_eq!(deleted, 3, "expected every fully receipted epoch");
        assert_eq!(cursor_record_count(&conn, drained).unwrap(), 2);
        assert_eq!(cursor_record_count(&conn, partial).unwrap(), 2, "unshipped");
        assert_eq!(cursor_record_count(&conn, pending).unwrap(), 1, "pending");
        assert_eq!(
            cursor_record_count(&conn, open).unwrap(),
            1,
            "identity retained"
        );
        let payload_bytes = |epoch: Uuid| -> i64 {
            conn.query_row(
                "SELECT COALESCE(SUM(record_bytes_len), 0)
                 FROM cursor_store_raw_record WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(payload_bytes(drained), 0, "receipted bytes discarded");
        assert_eq!(payload_bytes(open), 0, "open receipted bytes discarded");
        assert_eq!(payload_bytes(partial), 4, "unshipped bytes retained");
        assert_eq!(payload_bytes(pending), 2, "pending bytes retained");

        // A later append to the still-open epoch must continue after the
        // durable cursor rather than restarting at position zero. The compact
        // hash row also prevents a fresh snapshot from re-adding d0.
        assert_eq!(
            append_unseen_cursor_records(&mut conn, open, &[b"d0".to_vec(), b"d1".to_vec()])
                .unwrap(),
            2
        );
        assert_eq!(
            cursor_records_from(&conn, open, 1, 10, 1024).unwrap(),
            vec![CursorRawRecord {
                source_position: 1,
                bytes: b"d1".to_vec()
            }]
        );
        assert_eq!(
            oldest_undrained_epoch(&conn, "cursor", &format!("fixture:{open}")).unwrap(),
            Some(open)
        );

        // Retained evidence must still be shippable byte-for-byte, not merely
        // present: a drain that corrupted the read path would pass a row count.
        assert_eq!(
            oldest_undrained_epoch(&conn, "cursor", &format!("fixture:{partial}")).unwrap(),
            Some(partial)
        );
        assert_eq!(
            cursor_records_from(&conn, partial, 1, 10, 1024).unwrap(),
            vec![CursorRawRecord {
                source_position: 1,
                bytes: b"b1".to_vec()
            }]
        );

        // Idempotent: empty payloads are not updated again, while the new
        // unshipped tail prevents the open epoch from qualifying.
        assert_eq!(drain_receipted_cursor_records(&conn).unwrap(), 0);
    }

    #[test]
    fn only_an_ended_epoch_with_nothing_left_to_send_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = open_db(Some(&dir.path().join("state.db"))).unwrap();
        let [received, unsent, open] = [(); 3].map(|()| Uuid::new_v4());
        for epoch in [received, unsent, open] {
            seed_epoch(&conn, epoch);
            let records = [b"one", b"two"].map(|bytes| bytes.to_vec());
            append_unseen_cursor_records(&mut conn, epoch, &records).unwrap();
            set_durable_cursor(&conn, epoch, if epoch == unsent { 1 } else { 2 });
        }
        end_epoch(&conn, received);
        end_epoch(&conn, unsent);

        assert_eq!(forget_ended_epochs(&conn).unwrap(), 0, "nothing is drained");
        while drain_receipted_cursor_records(&conn).unwrap() > 0 {}
        assert_eq!(forget_ended_epochs(&conn).unwrap(), 2);

        let rows = |epoch| cursor_record_count(&conn, epoch).unwrap();
        assert_eq!([rows(received), rows(unsent), rows(open)], [0, 2, 2]);
        assert_eq!(
            next_position(&conn, received).unwrap(),
            2,
            "its length stays"
        );
        let owed = cursor_records_from(&conn, unsent, 1, 10, 1024).unwrap();
        assert_eq!(owed[0].bytes, b"two");
    }

    #[test]
    fn exact_records_are_spooled_once_and_positions_are_contiguous() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        assert_eq!(
            append_unseen_cursor_records(
                &mut conn,
                epoch,
                &[b"meta-v1".to_vec(), b"blob-a".to_vec(), b"blob-a".to_vec()],
            )
            .unwrap(),
            2
        );
        assert_eq!(
            append_unseen_cursor_records(
                &mut conn,
                epoch,
                &[b"blob-a".to_vec(), b"root-b".to_vec()]
            )
            .unwrap(),
            3
        );
        assert_eq!(cursor_record_count(&conn, epoch).unwrap(), 3);
        assert_eq!(
            cursor_records_from(&conn, epoch, 0, 10, 1024).unwrap(),
            vec![
                CursorRawRecord {
                    source_position: 0,
                    bytes: b"meta-v1".to_vec()
                },
                CursorRawRecord {
                    source_position: 1,
                    bytes: b"blob-a".to_vec()
                },
                CursorRawRecord {
                    source_position: 2,
                    bytes: b"root-b".to_vec()
                },
            ]
        );
    }

    #[test]
    fn a_capture_that_ends_where_the_last_one_did_writes_nothing() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let stamp = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT updated_at FROM cursor_store_capture_cursor WHERE source_epoch = ?1",
                [epoch.to_string()],
                |row| row.get(0),
            )
            .unwrap()
        };

        store_capture_cursor(&conn, epoch, Some("blob-a"), None).unwrap();
        let before = stamp(&conn);
        let changes = conn.total_changes();
        store_capture_cursor(&conn, epoch, Some("blob-a"), None).unwrap();
        assert_eq!(conn.total_changes(), changes);
        assert_eq!(stamp(&conn), before);

        // Confirmed EOF clears the continuation once; repeating it is a no-op.
        store_capture_cursor(&conn, epoch, None, None).unwrap();
        assert_ne!(stamp(&conn), before);
        assert_eq!(capture_walk(&conn, epoch).unwrap().after_blob_id, None);
        let changes = conn.total_changes();
        store_capture_cursor(&conn, epoch, None, None).unwrap();
        assert_eq!(conn.total_changes(), changes);
    }

    #[test]
    fn a_walk_that_reached_the_end_of_an_unchanged_store_is_not_repeated() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);

        // Nothing is known about a fresh epoch, or about a store whose stamp
        // could not be trusted: walk.
        let walk = capture_walk(&conn, epoch).unwrap();
        assert!(!walk.store_is_unchanged_since_last_cycle(Some("stamp-1")));
        assert!(!walk.store_is_unchanged_since_last_cycle(None));

        // A cycle that began against stamp-1 and is still mid-walk has not seen
        // the whole store, whatever the store looks like now.
        store_capture_cursor(&conn, epoch, Some("blob-a"), Some("stamp-1")).unwrap();
        let walk = capture_walk(&conn, epoch).unwrap();
        assert_eq!(walk.after_blob_id.as_deref(), Some("blob-a"));
        assert!(!walk.store_is_unchanged_since_last_cycle(Some("stamp-1")));

        // Reaching the end settles it for exactly that store, and only that one.
        store_capture_cursor(&conn, epoch, None, Some("stamp-1")).unwrap();
        let walk = capture_walk(&conn, epoch).unwrap();
        assert!(walk.store_is_unchanged_since_last_cycle(Some("stamp-1")));
        assert!(!walk.store_is_unchanged_since_last_cycle(Some("stamp-2")));
        assert!(!walk.store_is_unchanged_since_last_cycle(None));

        // Restating it is not a write; moving to a new store state is one.
        let changes = conn.total_changes();
        store_capture_cursor(&conn, epoch, None, Some("stamp-1")).unwrap();
        assert_eq!(conn.total_changes(), changes);
        store_capture_cursor(&conn, epoch, None, Some("stamp-2")).unwrap();
        assert_eq!(conn.total_changes(), changes + 1);
    }

    #[test]
    fn a_missing_payload_reopens_the_walk_of_a_store_that_looked_unchanged() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let records = vec![b"kept".to_vec(), b"lost".to_vec()];
        append_unseen_cursor_records(&mut conn, epoch, &records).unwrap();
        store_capture_cursor(&conn, epoch, None, Some("stamp-1")).unwrap();
        assert!(capture_walk(&conn, epoch)
            .unwrap()
            .store_is_unchanged_since_last_cycle(Some("stamp-1")));

        // The store did not change; what the spool holds of it did.
        let root = records_root(&conn).unwrap();
        crate::state::payload_store::remove(
            &root,
            &crate::state::payload_store::relative_path_for(
                &cursor_record_hash(&records[1]),
                "rec",
            ),
        )
        .unwrap();

        let walk = capture_walk(&conn, epoch).unwrap();
        assert!(walk.repairing);
        assert!(!walk.store_is_unchanged_since_last_cycle(Some("stamp-1")));
    }

    /// Every pass asks each source whether a sealed payload was lost. For a
    /// source that has shipped everything the answer is no without looking at any
    /// of its records, so the search must be bounded by the lane position.
    #[test]
    fn asking_whether_a_caught_up_epoch_lost_a_payload_does_not_read_its_records() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let records: Vec<Vec<u8>> = (0..50)
            .map(|n| format!("record-{n}").into_bytes())
            .collect();
        append_unseen_cursor_records(&mut conn, epoch, &records).unwrap();
        set_durable_cursor(&conn, epoch, 50);

        let plan: Vec<String> = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {MISSING_PAYLOAD_SQL}"))
            .unwrap()
            .query_map([epoch.to_string()], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|step| step.contains("source_position>?")),
            "the payload check reads every record of the epoch: {plan:?}"
        );
        assert!(!has_missing_file_payload(&conn, epoch).unwrap());

        // The same question is still answered for what has not shipped.
        set_durable_cursor(&conn, epoch, 10);
        let hash = cursor_record_hash(&records[30]);
        let root = records_root(&conn).unwrap();
        crate::state::payload_store::remove(
            &root,
            &crate::state::payload_store::relative_path_for(&hash, "rec"),
        )
        .unwrap();
        assert!(has_missing_file_payload(&conn, epoch).unwrap());
    }

    #[test]
    fn missing_payload_rewinds_capture_and_repairs_without_new_position() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        let records = vec![b"before".to_vec(), b"missing".to_vec(), b"after".to_vec()];
        append_unseen_cursor_records(&mut conn, epoch, &records).unwrap();
        store_capture_cursor(&conn, epoch, Some("cursor-at-head"), None).unwrap();

        let hash = cursor_record_hash(&records[1]);
        let root = records_root(&conn).unwrap();
        let relative = crate::state::payload_store::relative_path_for(&hash, "rec");
        crate::state::payload_store::remove(&root, &relative).unwrap();
        assert!(!crate::state::payload_store::exists(&root, &relative));

        // A restart must not trust the high-water mark past a row whose
        // evidence disappeared. The source walk will revisit that record.
        let walk = capture_walk(&conn, epoch).unwrap();
        assert_eq!(walk.after_blob_id, None);
        assert!(walk.repairing);
        assert!(!cursor_record_exists(&conn, epoch, &hash).unwrap());

        // Re-reading the exact source record reseals the same hash row. No
        // source position or cursor identity is dropped, and no empty payload
        // can satisfy the shipper.
        let next = append_unseen_cursor_records(&mut conn, epoch, &[records[1].clone()]).unwrap();
        assert_eq!(next, 3);
        let walk = capture_walk(&conn, epoch).unwrap();
        assert_eq!(walk.after_blob_id.as_deref(), Some("cursor-at-head"));
        assert!(!walk.repairing);
        assert_eq!(
            cursor_records_from(&conn, epoch, 0, 10, 1024)
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            cursor_records_from(&conn, epoch, 1, 1, 1024).unwrap()[0].bytes,
            records[1]
        );
    }

    #[test]
    fn failed_receipt_retries_the_same_bounded_record_range() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        append_unseen_cursor_records(
            &mut conn,
            epoch,
            &[b"first".to_vec(), b"second".to_vec(), b"third".to_vec()],
        )
        .unwrap();
        let first = cursor_records_from(&conn, epoch, 0, 2, 1024).unwrap();
        let retry = cursor_records_from(&conn, epoch, 0, 2, 1024).unwrap();
        assert_eq!(first, retry);
        assert_eq!(
            cursor_records_from(&conn, epoch, 1, 10, 1024).unwrap(),
            vec![
                CursorRawRecord {
                    source_position: 1,
                    bytes: b"second".to_vec()
                },
                CursorRawRecord {
                    source_position: 2,
                    bytes: b"third".to_vec()
                },
            ]
        );
    }

    #[test]
    fn drain_batches_make_progress_past_ineligible_epochs_and_empty_rows() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();

        // An empty retained row must not consume the bounded candidate batch.
        // The non-empty tail keeps this epoch ineligible because it is not yet
        // covered by the durable cursor.
        let blocked = Uuid::new_v4();
        seed_epoch(&conn, blocked);
        append_unseen_cursor_records(
            &mut conn,
            blocked,
            &[b"already-cleared".to_vec(), b"held".to_vec()],
        )
        .unwrap();
        conn.execute(
            "UPDATE cursor_store_raw_record
             SET record_bytes = X'', record_bytes_len = 0
             WHERE source_epoch = ?1 AND source_position = 0",
            [blocked.to_string()],
        )
        .unwrap();
        set_durable_cursor(&conn, blocked, 1);

        let eligible = Uuid::new_v4();
        seed_epoch(&conn, eligible);
        let total_records = CURSOR_DRAIN_BATCH_RECORDS as usize + 3;
        let records = (0..total_records)
            .map(|index| format!("eligible-{index}").into_bytes())
            .collect::<Vec<_>>();
        append_unseen_cursor_records(&mut conn, eligible, &records).unwrap();
        set_durable_cursor(&conn, eligible, total_records as u64);

        let first = drain_receipted_cursor_records(&conn).unwrap();
        assert_eq!(first, CURSOR_DRAIN_BATCH_RECORDS);

        let mut drained = first;
        loop {
            let next = drain_receipted_cursor_records(&conn).unwrap();
            if next == 0 {
                break;
            }
            drained += next;
        }
        assert_eq!(drained, total_records as u64);
        assert_eq!(
            cursor_record_count(&conn, eligible).unwrap(),
            total_records as u64
        );
        assert_eq!(cursor_record_count(&conn, blocked).unwrap(), 2);
        // Read the retained tail the way the shipper does, so the assertion
        // covers the payload store rather than a raw column.
        let retained =
            cursor_records_from(&conn, blocked, 1, 4, 64 * 1024).expect("read retained tail");
        assert_eq!(retained.len(), 1);
        assert_eq!(retained[0].bytes, b"held");
    }

    #[test]
    fn shared_record_payload_survives_one_epoch_drain_until_last_reference() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        seed_epoch(&conn, first);
        seed_epoch(&conn, second);
        let bytes = b"identical-cross-epoch-record".to_vec();
        append_unseen_cursor_records(&mut conn, first, std::slice::from_ref(&bytes)).unwrap();
        append_unseen_cursor_records(&mut conn, second, std::slice::from_ref(&bytes)).unwrap();

        // Only the first epoch is currently fully receipted. Both rows point
        // at the same content-addressed file, so draining it must not unlink
        // bytes still owed by the second epoch.
        set_durable_cursor(&conn, first, 1);
        set_durable_cursor(&conn, second, 0);
        let root = records_root(&conn).unwrap();
        let relative =
            crate::state::payload_store::relative_path_for(&cursor_record_hash(&bytes), "rec");
        assert_eq!(drain_receipted_cursor_records(&conn).unwrap(), 1);
        assert_eq!(
            cursor_records_from(&conn, second, 0, 1, 1024).unwrap(),
            vec![CursorRawRecord {
                source_position: 0,
                bytes: bytes.clone(),
            }]
        );
        assert!(root.join(&relative).exists());

        // Once the second epoch is receipted, the next bounded drain may
        // reclaim the now-unreferenced file.
        set_durable_cursor(&conn, second, 1);
        assert_eq!(drain_receipted_cursor_records(&conn).unwrap(), 1);
        assert!(!root.join(&relative).exists());
    }

    #[test]
    fn a_live_record_payload_is_not_an_orphan() {
        // The startup reconciliation deletes files no row references. A record
        // that still holds unshipped bytes references its payload through
        // `record_bytes_len`, so the sweep must keep it — losing it would lose
        // the only copy of evidence the host has not receipted.
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);
        append_unseen_cursor_records(&mut conn, epoch, &[b"unshipped-evidence".to_vec()]).unwrap();

        let referenced = referenced_payloads(&conn).unwrap();
        assert_eq!(referenced.len(), 1, "a live record references its payload");
        let root = crate::state::payload_store::root_for_connection(&conn).unwrap();
        assert!(
            root.join(&referenced[0]).exists(),
            "and the payload is on disk"
        );

        let report =
            crate::state::pending_source_envelope::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(
            report.orphans_removed, 0,
            "a live payload must not be swept"
        );
        assert_eq!(report.missing_blocked, 0);
        assert!(root.join(&referenced[0]).exists());

        // Once drained, the row no longer references it and the sweep owns it.
        set_durable_cursor(&conn, epoch, 1);
        drain_receipted_cursor_records(&conn).unwrap();
        assert!(referenced_payloads(&conn).unwrap().is_empty());
        let report =
            crate::state::pending_source_envelope::reconcile_frozen_payloads(&conn).unwrap();
        assert_eq!(report.orphans_removed, 0, "the drain removed it already");
        assert!(!root.join(&referenced[0]).exists());
    }

    #[test]
    fn completed_blob_capture_cursor_round_trips_as_none() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        let epoch = Uuid::new_v4();
        seed_epoch(&conn, epoch);

        store_capture_cursor(&conn, epoch, Some("blob-123"), None).unwrap();
        assert_eq!(
            capture_walk(&conn, epoch).unwrap().after_blob_id.as_deref(),
            Some("blob-123")
        );
        store_capture_cursor(&conn, epoch, None, None).unwrap();
        assert_eq!(capture_walk(&conn, epoch).unwrap().after_blob_id, None);
    }

    #[test]
    fn oldest_undrained_epoch_preserves_lineage_order() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let mut conn = open_db(Some(temp.path())).unwrap();
        let first = Uuid::new_v4();
        let second = Uuid::new_v4();
        let now = Utc::now().to_rfc3339();
        for (epoch, created_at, ended_at) in [
            (first, "2026-07-21T00:00:00Z", Some("2026-07-21T00:00:30Z")),
            (second, "2026-07-21T00:01:00Z", None),
        ] {
            conn.execute(
                "INSERT INTO source_epoch_registry (
                    source_epoch, provider, opaque_source_id, file_incarnation,
                    start_reason, max_observed_len, created_at, updated_at, ended_at
                 ) VALUES (?1, 'cursor', 'shared-source', 'fixture', 'initial', 1, ?2, ?3, ?4)",
                params![epoch.to_string(), created_at, now, ended_at],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_epoch_lane_state (source_epoch, lane, last_position, updated_at)
                 VALUES (?1, 'durable', 0, ?2)",
                params![epoch.to_string(), now],
            )
            .unwrap();
            append_unseen_cursor_records(&mut conn, epoch, &[epoch.to_string().into_bytes()])
                .unwrap();
        }

        assert_eq!(
            oldest_undrained_epoch(&conn, "cursor", "shared-source").unwrap(),
            Some(first)
        );
        crate::state::source_epoch::acknowledge_position(
            &conn,
            first,
            crate::state::source_epoch::SourceLane::Durable,
            0,
            1,
        )
        .unwrap();
        assert_eq!(
            oldest_undrained_epoch(&conn, "cursor", "shared-source").unwrap(),
            Some(second)
        );
    }
}
