//! Sessions the Runtime Host has deleted.
//!
//! A user can delete a session that is still running. The host keeps a
//! tombstone and answers every later envelope for it with 410
//! `session_deleted`. Without a local record the shipper offered the same
//! envelope again on every retry, forever, so the session is recorded here and
//! the shipper passes its later bytes over instead.
//!
//! The record must not outlive the fact it stands for. A tenant restored from
//! a backup, an undelete, or a 410 that was stale or replayed would otherwise
//! stop a live session from shipping for good, with nothing to show for it. So
//! a record:
//! - holds only for the host that answered 410 (`host_key`: the tenant and
//!   machine the envelope was addressed to); another host ignores it;
//! - lapses after [`RECHECK_AFTER`], when the session's next envelope goes to
//!   the host once more; another 410 renews it, an accepted envelope clears it;
//! - can be cleared by hand (`longhouse-engine device shipping-resume`);
//! - is counted in the storage outbox snapshot that local health reads.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

/// How long a 410 is trusted before the host is asked again.
pub const RECHECK_AFTER: chrono::Duration = chrono::Duration::hours(1);

/// The host a 410 came from: the tenant and machine an envelope names.
pub fn host_key(tenant_id: &str, machine_id: &str) -> String {
    format!("{tenant_id}\u{1f}{machine_id}")
}

pub fn record(conn: &Connection, session_id: &str, host_key: &str, detail: &str) -> Result<()> {
    let now = Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO session_tombstone (session_id, host_key, detail, deleted_at, checked_at)
         VALUES (?1, ?2, ?3, ?4, ?4)
         ON CONFLICT(session_id) DO UPDATE SET
             host_key = excluded.host_key,
             detail = excluded.detail,
             checked_at = excluded.checked_at",
        params![session_id, host_key, detail, now],
    )?;
    Ok(())
}

/// Whether the shipper should pass this session's bytes over for `host_key`
/// now: a 410 from this same host, recent enough not to be due a recheck.
pub fn suppresses(conn: &Connection, session_id: &str, host_key: &str) -> Result<bool> {
    suppresses_at(conn, session_id, host_key, Utc::now())
}

pub fn suppresses_at(
    conn: &Connection,
    session_id: &str,
    host_key: &str,
    now: DateTime<Utc>,
) -> Result<bool> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT host_key, checked_at FROM session_tombstone WHERE session_id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((recorded_host, checked_at)) = row else {
        return Ok(false);
    };
    if recorded_host != host_key {
        return Ok(false);
    }
    // An unreadable time is due: the host is the authority, not this row.
    Ok(DateTime::parse_from_rfc3339(&checked_at)
        .is_ok_and(|checked| now - checked.with_timezone(&Utc) < RECHECK_AFTER))
}

/// Forget a session's tombstone. Returns true when there was one.
pub fn clear(conn: &Connection, session_id: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM session_tombstone WHERE session_id = ?1",
        [session_id],
    )? == 1)
}

/// Sessions currently recorded as deleted by a host.
pub fn count(conn: &Connection) -> Result<u64> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM session_tombstone", [], |row| {
        row.get(0)
    })?;
    Ok(u64::try_from(count)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tombstone_holds_only_for_its_host_and_lapses_for_a_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::state::db::open_db(Some(&dir.path().join("state.db"))).unwrap();
        let host = host_key("tenant-a", "machine-1");
        record(&conn, "s1", &host, "deleted").unwrap();
        assert!(suppresses(&conn, "s1", &host).unwrap());
        assert!(!suppresses(&conn, "s1", &host_key("tenant-b", "machine-1")).unwrap());
        assert!(!suppresses(&conn, "s2", &host).unwrap());
        let later = Utc::now() + RECHECK_AFTER + chrono::Duration::seconds(1);
        assert!(!suppresses_at(&conn, "s1", &host, later).unwrap());
        assert_eq!(count(&conn).unwrap(), 1);
        assert!(clear(&conn, "s1").unwrap());
        assert!(!suppresses(&conn, "s1", &host).unwrap());
        assert_eq!(count(&conn).unwrap(), 0);
    }
}
