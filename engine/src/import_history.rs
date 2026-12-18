//! What counts as imported history, and what the Machine Agent does differently
//! for it.
//!
//! A source is history when its last write is more than a day old: it is being
//! shipped because the machine was connected, not because a session is running.
//! History differs from live work in three ways, all decided here and nowhere
//! else:
//!
//! - its envelopes carry `X-Longhouse-Import: history`, so the Runtime Host can
//!   stop them at the tenant's import budget while live work keeps the rest of
//!   the plan's storage;
//! - after the host says the budget is reached, history waits (`BudgetHold`)
//!   instead of preparing and uploading envelopes that would be refused;
//! - inline images are downscaled and recompressed before they leave the
//!   machine (`media_redaction::ImageShrinkScope`), and the raw record that
//!   carried the inline image is stored as its redacted line (below). The
//!   source file is never written.
//!
//! Why history is its own class: before this, one large import could fill the
//! plan and leave the user unable to sync the next session, because the only
//! brake was the disk ceiling that refuses live uploads too. Order is newest
//! first per provider (the scheduler's recent-scan window), not one global
//! recency list, and a stop is "newest first within the in-flight window":
//! sessions in flight when the host refuses finish out of order.
//!
//! What a history source loses, exactly, and only for lines carrying an inline
//! image: the original pixels (at most 1280 px, JPEG quality 75, transparency
//! flattened onto white, stored media type `image/jpeg` while the transcript
//! line may still say `image/png`); and the original bytes of that raw line.
//! The media object records `original_line_sha256` and the placeholder records
//! the original base64 length so a copy on the user's machine can be matched,
//! but the host cannot rebuild the original line. After the machine loses its
//! local state, the host's first and last object for such a source no longer
//! hash to the local bytes, so the agent will not adopt the host's epoch and
//! ships the source again as a new one. Text, tool and timestamp records, every
//! image (none is dropped) and anything live or recent are untouched.
//!
//! Images are stored twice if left alone (inside the byte-exact raw record,
//! which zstd cannot shrink, and as a content-addressed media object), and
//! inline images were 38% of one heavy user's transcript bytes; that is why
//! history is rewritten and live work is not.
//!
//! Cursor and OpenCode sources are SQLite databases, so file age cannot call
//! them history: they use `is_wal_db_history` (newest mtime of the database and
//! its WAL) and `is_timestamp_ms_history` (per-session `updated_ms`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Request header that marks an envelope or media upload as imported history.
pub const IMPORT_HEADER: &str = "X-Longhouse-Import";
pub const IMPORT_HEADER_VALUE: &str = "history";
/// The typed refusal code the Runtime Host answers a history request with once
/// the import budget is spent.
pub const BUDGET_REACHED_CODE: &str = "import_budget_reached";

/// A source untouched for this long is history. A session already running at
/// install time is old by this rule and does not ship; the next one does.
const HISTORY_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const HISTORY_MIN_AGE_MS: i64 = 24 * 60 * 60 * 1_000;
/// Longest a budget hold lasts before the next probe, whatever the host asked.
/// The host normally asks for 15 minutes; the hold ends by asking again, so
/// history resumes on its own when space is freed or the budget is raised, with
/// no user action (the held sources are still pending on the machine). Only a
/// history client holds: a hold on any client would stall live work too.
pub const MAX_BUDGET_HOLD: Duration = Duration::from_secs(60 * 60);

/// When the budget hold ends, in Unix milliseconds; 0 when there is none. One
/// per process because one Runtime Host serves it, and the heartbeat reads it
/// to report the import as paused rather than importing.
static BUDGET_HOLD_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// The host refused history because the import budget is spent: wait `wait`
/// (at most [`MAX_BUDGET_HOLD`]) before asking again.
pub fn hold_for(wait: Duration) {
    let until = now_ms() + wait.min(MAX_BUDGET_HOLD).as_millis() as u64;
    BUDGET_HOLD_UNTIL_MS.fetch_max(until, Ordering::Relaxed);
}

/// How much longer history must wait, if it must.
pub fn hold_remaining() -> Option<Duration> {
    let until = BUDGET_HOLD_UNTIL_MS.load(Ordering::Relaxed);
    until
        .checked_sub(now_ms())
        .filter(|remaining| *remaining > 0)
        .map(Duration::from_millis)
}

#[cfg(test)]
pub fn clear_hold() {
    BUDGET_HOLD_UNTIL_MS.store(0, Ordering::Relaxed);
}

#[cfg(test)]
pub struct HoldTestGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

#[cfg(test)]
impl Drop for HoldTestGuard {
    fn drop(&mut self) {
        clear_hold();
    }
}

#[cfg(test)]
pub fn hold_test_guard() -> HoldTestGuard {
    static LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
    let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    clear_hold();
    HoldTestGuard(guard)
}

/// Store each history record that carried an inline image as its redacted
/// line: the line with every image replaced by its media reference, padded with
/// spaces before the line terminator to the length of the source line.
///
/// The raw archive is byte-offset framed, so records must still cover the
/// source range exactly; the padding keeps that true while the image bytes,
/// which a raw copy would store at full size beside the media object, are gone.
/// The result is the same JSON line the parser reads everywhere else, and the
/// spaces compress to nothing. `redacted` is the parse's `source_lines`.
pub fn redact_history_records(
    records: &mut [crate::raw_records::RawRecord],
    redacted: &[crate::pipeline::parser::ParsedSourceLine],
) {
    let by_offset: HashMap<u64, &str> = redacted
        .iter()
        .filter(|line| line.raw_line.contains("longhouse_media_ref:sha256="))
        .map(|line| (line.source_offset, line.raw_line.as_str()))
        .collect();
    if by_offset.is_empty() {
        return;
    }
    for record in records {
        let Some(line) = by_offset.get(&record.range_start) else {
            continue;
        };
        let body = record.bytes.strip_suffix(b"\n").unwrap_or(&record.bytes);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        let body_len = body.len();
        if line.len() >= body_len || !record.bytes.ends_with(b"\n") {
            continue;
        }
        let mut rewritten = Vec::with_capacity(record.bytes.len());
        rewritten.extend_from_slice(line.as_bytes());
        rewritten.resize(body_len, b' ');
        rewritten.extend_from_slice(&record.bytes[body_len..]);
        debug_assert_eq!(rewritten.len(), record.bytes.len());
        record.bytes = rewritten;
    }
}

/// Whether shipping `path` on `lane` is imported history. Only the backlog lane
/// can be: live work is never held, shrunk or counted against the budget.
pub fn is_history(lane: &str, path: &Path) -> bool {
    lane == "repair" && source_age(path).is_some_and(|age| age >= HISTORY_MIN_AGE)
}

/// Whether a source whose newest activity timestamp is `updated_ms` (Unix ms)
/// counts as imported history. Non-positive timestamps are treated as history.
pub fn is_timestamp_ms_history(updated_ms: i64) -> bool {
    if updated_ms <= 0 {
        return true;
    }
    let now = i64::try_from(now_ms()).unwrap_or(i64::MAX);
    now.saturating_sub(updated_ms) >= HISTORY_MIN_AGE_MS
}

/// Whether a WAL-backed SQLite database (`db_path` and optional `<db_path>-wal`)
/// on `lane` is imported history. Only the backlog lane can be, and the newest
/// modification time across both files decides the age.
pub fn is_wal_db_history(lane: &str, db_path: &Path) -> bool {
    if lane != "repair" {
        return false;
    }
    let db_mtime = std::fs::metadata(db_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let mut wal_path = db_path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal_mtime = std::fs::metadata(wal_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let Some(newest) = db_mtime.into_iter().chain(wal_mtime).max() else {
        return false;
    };
    SystemTime::now()
        .duration_since(newest)
        .is_ok_and(|age| age >= HISTORY_MIN_AGE)
}

/// How long ago the source was last written. A compressed Codex rollout is
/// known by the plain name it replaced, so that name is tried with `.zst`.
fn source_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path)
        .or_else(|_| {
            let mut compressed = path.as_os_str().to_owned();
            compressed.push(".zst");
            std::fs::metadata(compressed)
        })
        .ok()?
        .modified()
        .ok()?;
    SystemTime::now().duration_since(modified).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};

    fn aged(dir: &Path, name: &str, age: Duration) -> std::path::PathBuf {
        let path = dir.join(name);
        let file = File::create(&path).unwrap();
        file.set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
        path
    }

    #[test]
    fn old_sources_on_the_backlog_lane_are_history() {
        let dir = tempfile::tempdir().unwrap();
        let old = aged(dir.path(), "old.jsonl", Duration::from_secs(3 * 86_400));
        let fresh = aged(dir.path(), "fresh.jsonl", Duration::from_secs(60));
        assert!(is_history("repair", &old));
        assert!(!is_history("repair", &fresh));
        assert!(!is_history("live", &old), "live work is never history");
    }

    #[test]
    fn a_compressed_rollout_is_judged_by_its_compressed_file() {
        let dir = tempfile::tempdir().unwrap();
        aged(
            dir.path(),
            "rollout.jsonl.zst",
            Duration::from_secs(9 * 86_400),
        );
        assert!(is_history("repair", &dir.path().join("rollout.jsonl")));
    }

    #[test]
    fn a_redacted_record_keeps_the_length_and_terminator_of_its_source_line() {
        use crate::pipeline::parser::ParsedSourceLine;
        use crate::raw_records::RawRecord;
        let long = "x".repeat(900);
        let original = format!("{{\"data\":\"{long}\"}}\r\n").into_bytes();
        let untouched = b"{\"a\":1}\n".to_vec();
        let mut records = vec![
            RawRecord {
                range_start: 0,
                range_end: original.len() as u64,
                bytes: original.clone(),
            },
            RawRecord {
                range_start: original.len() as u64,
                range_end: (original.len() + untouched.len()) as u64,
                bytes: untouched.clone(),
            },
        ];
        let redacted = vec![ParsedSourceLine {
            source_offset: 0,
            raw_line: "{\"data\":\"longhouse_media_ref:sha256=ab;mime=image/jpeg;bytes=1;original_chars=900\"}".into(),
        }];
        redact_history_records(&mut records, &redacted);
        assert_eq!(records[0].bytes.len(), original.len());
        assert!(records[0].bytes.ends_with(b"}  \r\n") || records[0].bytes.ends_with(b" \r\n"));
        assert!(records[0]
            .bytes
            .starts_with(b"{\"data\":\"longhouse_media_ref:"));
        assert_eq!(records[1].bytes, untouched);
    }

    #[test]
    fn an_unreadable_source_is_not_history() {
        assert!(!is_history(
            "repair",
            Path::new("/nonexistent/source.jsonl")
        ));
    }

    #[test]
    fn timestamp_ms_history_checks_24h_boundary_and_non_positive_values() {
        let now = now_ms() as i64;
        assert!(is_timestamp_ms_history(0));
        assert!(is_timestamp_ms_history(-1));
        assert!(is_timestamp_ms_history(now - HISTORY_MIN_AGE_MS - 1_000));
        assert!(!is_timestamp_ms_history(now - 60_000));
        assert!(!is_timestamp_ms_history(now + 60_000));
    }

    #[test]
    fn wal_db_history_uses_newest_mtime_across_db_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let db = aged(dir.path(), "store.db", Duration::from_secs(3 * 86_400));
        assert!(is_wal_db_history("repair", &db));
        assert!(!is_wal_db_history("live", &db));

        // A recent -wal write means the store is active even if the main db
        // file has not checkpointed yet.
        let wal = aged(dir.path(), "store.db-wal", Duration::from_secs(60));
        assert!(!is_wal_db_history("repair", &db));

        // Once both the db and -wal are older than 24h, it is history again.
        let old = SystemTime::now() - Duration::from_secs(2 * 86_400);
        File::options()
            .write(true)
            .open(&wal)
            .unwrap()
            .set_times(FileTimes::new().set_modified(old))
            .unwrap();
        assert!(is_wal_db_history("repair", &db));
        assert!(!is_wal_db_history(
            "repair",
            Path::new("/nonexistent/store.db")
        ));
    }
}
