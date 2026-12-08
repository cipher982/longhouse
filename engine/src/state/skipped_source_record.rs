//! Source records too large to ship.
//!
//! A record over the host's per-record limit used to stop its transcript for
//! good: the shipper retried it forever and every later turn waited behind it.
//! It now ships as a same-length stand-in (`raw_records::SkippedRecord`) that
//! the timeline shows as a notice. Each one is recorded here, so the shipper
//! can parse an epoch the way the host holds it and local health can say that
//! bytes were left out.

use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use uuid::Uuid;

use crate::raw_records::SkippedRecord;

/// Record a skip. Returns true the first time this range is recorded.
pub fn record(
    conn: &Connection,
    source_epoch: Uuid,
    provider: &str,
    source_path: &str,
    skipped: SkippedRecord,
) -> Result<bool> {
    let inserted = conn.execute(
        "INSERT INTO skipped_source_record
             (source_epoch, range_start, range_end, provider, source_path, skipped_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(source_epoch, range_start) DO NOTHING",
        params![
            source_epoch.to_string(),
            i64::try_from(skipped.start)?,
            i64::try_from(skipped.end)?,
            provider,
            source_path,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(inserted == 1)
}

/// The epoch's skipped records that start before `before`, in source order.
pub fn for_epoch(conn: &Connection, source_epoch: Uuid, before: u64) -> Result<Vec<SkippedRecord>> {
    let mut statement = conn.prepare(
        "SELECT range_start, range_end FROM skipped_source_record
         WHERE source_epoch = ?1 AND range_start < ?2
         ORDER BY range_start",
    )?;
    let rows = statement
        .query_map(
            params![
                source_epoch.to_string(),
                i64::try_from(before.min(i64::MAX as u64))?
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|(start, end)| SkippedRecord {
            start: start as u64,
            end: end as u64,
        })
        .collect())
}

/// What local health reports about skipped records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SkippedRecordSummary {
    pub count: u64,
    pub bytes: u64,
    pub latest_at: Option<String>,
    pub latest_path: Option<String>,
}

pub fn summary(conn: &Connection) -> Result<SkippedRecordSummary> {
    let (count, bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(range_end - range_start), 0) FROM skipped_source_record",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let latest = conn
        .query_row(
            "SELECT skipped_at, source_path FROM skipped_source_record
             ORDER BY skipped_at DESC LIMIT 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    Ok(SkippedRecordSummary {
        count: u64::try_from(count)?,
        bytes: u64::try_from(bytes)?,
        latest_at: latest.as_ref().map(|value| value.0.clone()),
        latest_path: latest.map(|value| value.1),
    })
}

/// Record a transcript line that is not UTF-8. Its bytes ship; only its
/// content cannot be shown. Returns true the first time it is recorded.
pub fn record_unreadable_line(
    conn: &Connection,
    source_epoch: Uuid,
    provider: &str,
    source_path: &str,
    range_start: u64,
) -> Result<bool> {
    let inserted = conn.execute(
        "INSERT INTO unreadable_source_line
             (source_epoch, range_start, provider, source_path, seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(source_epoch, range_start) DO NOTHING",
        params![
            source_epoch.to_string(),
            i64::try_from(range_start)?,
            provider,
            source_path,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(inserted == 1)
}

pub fn unreadable_line_count(conn: &Connection) -> Result<u64> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM unreadable_source_line", [], |row| {
        row.get(0)
    })?;
    Ok(u64::try_from(count)?)
}
