//! Sessions the Runtime Host has deleted.
//!
//! A user can delete a session that is still running. The host keeps a
//! permanent tombstone and answers every later envelope for it with 410
//! `session_deleted`. Without a local record the shipper offered the same
//! envelope again on every retry, forever. Recording the session here lets the
//! shipper drop its bytes locally, as the host already did, so nothing
//! retries and nothing re-sends the session.

use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

pub fn record(conn: &Connection, session_id: &str, detail: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO deleted_session (session_id, detail, deleted_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(session_id) DO NOTHING",
        params![session_id, detail, Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

pub fn is_deleted(conn: &Connection, session_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM deleted_session WHERE session_id = ?1",
            [session_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}
