//! Model failures agy records only in its conversation database.
//!
//! When the model provider refuses a request outright (a rejected key, a model
//! that does not exist: HTTP 400 and 404, which agy does not retry), agy 1.5.6
//! writes nothing to its transcript, prints `⚠ agent executor error: ...` in its
//! terminal, and in ACP sends only `⚠ Agent execution terminated due to error.`
//! with a usage-less `end_turn`. A failure it retries (429, 5xx) is different:
//! the transcript gets an `ERROR_MESSAGE` record per attempt.
//!
//! The conversation database (`conversations/<id>.db`) keeps the refused
//! request as a step of its own, `step_type` 17, in every mode (observed on
//! 1.5.6, 2026-12-08, Terminal Truth `error_auth` cells). Its payload's field
//! 24 holds, in field 3: a summary (1, "Agent execution terminated due to
//! error."), the error in agy's words (2, "agent executor error: generating and
//! executing: Error 400, Message: <the vendor's message>, Status: ..."), the
//! same with a stack trace (3), an error id (6) and the HTTP status (7). Field 5
//! of the payload is the step's metadata; its field 1 is when the step was made
//! (a protobuf `Timestamp`).
//!
//! The database is private and undocumented, so this reads it the way
//! `antigravity_helm_live` does: read-only, only while agy has its WAL sidecars
//! open, after the schema gate, and any payload that does not parse is skipped.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::antigravity_helm_live::{fields, open_read_only, Wire};

/// `steps.step_type` of a step that ended agy's turn on an error.
pub(crate) const STEP_TYPE_ERROR: i64 = 17;
/// `steps.step_type` of the person's message.
const STEP_TYPE_USER_INPUT: i64 = 14;

/// What the person is shown when agy reported a failure without saying what it
/// was.
pub(crate) const UNSPECIFIED_FAILURE: &str = "Antigravity reported an internal error";

/// One error step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StepError {
    pub idx: i64,
    /// agy's own account of the failure, with the vendor's message inside it.
    pub error: String,
    /// The HTTP status the vendor answered with, when agy recorded one.
    pub status: Option<u64>,
    /// When agy made the step.
    pub at: Option<DateTime<Utc>>,
}

fn text(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn timestamp(metadata: &[u8]) -> Option<DateTime<Utc>> {
    let created = fields(metadata)
        .ok()?
        .into_iter()
        .find_map(|field| match field {
            (1, Wire::Bytes(bytes)) => Some(bytes),
            _ => None,
        })?;
    let (mut seconds, mut nanos) = (None, 0u64);
    for field in fields(created).ok()? {
        match field {
            (1, Wire::Varint(value)) => seconds = Some(value),
            (2, Wire::Varint(value)) => nanos = value,
            _ => {}
        }
    }
    DateTime::from_timestamp(i64::try_from(seconds?).ok()?, u32::try_from(nanos).ok()?)
}

/// The error an error step's payload carries, or `None` when the payload is not
/// that shape.
pub(crate) fn parse_error_step(idx: i64, payload: &[u8]) -> Option<StepError> {
    let mut is_error = false;
    let (mut metadata, mut body) = (None, None);
    for field in fields(payload).ok()? {
        match field {
            (1, Wire::Varint(value)) => is_error = value == STEP_TYPE_ERROR as u64,
            (5, Wire::Bytes(bytes)) => metadata = Some(bytes),
            (24, Wire::Bytes(bytes)) => body = Some(bytes),
            _ => {}
        }
    }
    if !is_error {
        return None;
    }
    let detail = fields(body?)
        .ok()?
        .into_iter()
        .find_map(|field| match field {
            (3, Wire::Bytes(bytes)) => Some(bytes),
            _ => None,
        })?;
    let (mut summary, mut error, mut status) = (None, None, None);
    for field in fields(detail).ok()? {
        match field {
            (1, Wire::Bytes(bytes)) => summary = text(bytes),
            (2, Wire::Bytes(bytes)) => error = text(bytes),
            (7, Wire::Varint(value)) => status = Some(value),
            _ => {}
        }
    }
    Some(StepError {
        idx,
        error: error.or(summary)?,
        status,
        at: metadata.and_then(timestamp),
    })
}

/// The error steps after `after_idx`, oldest first.
pub(crate) fn error_steps_after(
    conn: &Connection,
    after_idx: i64,
) -> rusqlite::Result<Vec<StepError>> {
    let mut statement = conn.prepare(
        "SELECT idx, step_payload FROM steps WHERE step_type = ?1 AND idx > ?2 ORDER BY idx",
    )?;
    let rows = statement.query_map([STEP_TYPE_ERROR, after_idx], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default(),
        ))
    })?;
    let mut errors = Vec::new();
    for row in rows {
        let (idx, payload) = row?;
        errors.extend(parse_error_step(idx, &payload));
    }
    Ok(errors)
}

/// The newest step index in the database, or -1 when it has none.
pub(crate) fn newest_step(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT COALESCE(MAX(idx), -1) FROM steps", [], |row| {
        row.get(0)
    })
}

/// The error that ended the conversation's latest turn: the newest error step
/// after the person's newest message.
fn latest_turn_error(conn: &Connection) -> rusqlite::Result<Option<StepError>> {
    let last_input: i64 = conn.query_row(
        "SELECT COALESCE(MAX(idx), -1) FROM steps WHERE step_type = ?1",
        [STEP_TYPE_USER_INPUT],
        |row| row.get(0),
    )?;
    Ok(error_steps_after(conn, last_input)?.pop())
}

/// `<store root>/conversations/<id>.db`, or `None` for an id that could leave
/// that directory.
pub(crate) fn conversation_db(store_root: &Path, conversation: &str) -> Option<PathBuf> {
    (!conversation.is_empty()
        && !conversation.contains(['/', '\\'])
        && conversation != "."
        && conversation != "..")
        .then(|| {
            store_root
                .join("conversations")
                .join(format!("{conversation}.db"))
        })
}

/// agy's state directory on this machine (`~/.gemini/antigravity-cli`).
pub(crate) fn store_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".gemini").join("antigravity-cli"))
}

/// What agy recorded about the failure that ended `conversation`'s latest
/// turn, read while agy still has the conversation open. `None` when the
/// database is not there, not the known schema, or holds no such step.
pub(crate) fn turn_failure(store_root: &Path, conversation: &str) -> Option<StepError> {
    let conn = open_read_only(&conversation_db(store_root, conversation)?).ok()??;
    crate::antigravity_helm_live::check_schema(&conn).ok()?;
    latest_turn_error(&conn).ok()?
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    fn bytes_field(number: u64, bytes: &[u8]) -> Vec<u8> {
        let mut out = varint(number << 3 | 2);
        out.extend(varint(bytes.len() as u64));
        out.extend_from_slice(bytes);
        out
    }

    fn varint_field(number: u64, value: u64) -> Vec<u8> {
        let mut out = varint(number << 3);
        out.extend(varint(value));
        out
    }

    /// An error step payload shaped like agy 1.5.6's.
    pub(crate) fn error_payload(error: &str, status: u64, seconds: u64) -> Vec<u8> {
        let mut detail = bytes_field(1, b"Agent execution terminated due to error.");
        detail.extend(bytes_field(2, error.as_bytes()));
        detail.extend(bytes_field(
            3,
            format!("{error}\n(1) attached stack trace").as_bytes(),
        ));
        detail.extend(bytes_field(6, b"error-id-1"));
        detail.extend(varint_field(7, status));
        detail.extend(bytes_field(9, error.as_bytes()));
        let mut created = varint_field(1, seconds);
        created.extend(varint_field(2, 5));
        let metadata = bytes_field(1, &created);
        let mut payload = varint_field(1, STEP_TYPE_ERROR as u64);
        payload.extend(varint_field(4, 3));
        payload.extend(bytes_field(5, &metadata));
        payload.extend(bytes_field(24, &bytes_field(3, &detail)));
        payload
    }

    /// A conversation database with agy's `steps` columns, and its WAL sidecars.
    pub(crate) fn make_db(path: &Path) -> Connection {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute_batch(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER, status INTEGER, \
             has_subtrajectory INTEGER, metadata BLOB, error_details BLOB, permissions BLOB, \
             task_details BLOB, render_info BLOB, step_payload BLOB, step_format INTEGER)",
        )
        .unwrap();
        conn
    }

    pub(crate) fn add_step(conn: &Connection, idx: i64, step_type: i64, payload: &[u8]) {
        conn.execute(
            "INSERT INTO steps (idx, step_type, status, step_payload) VALUES (?1, ?2, 3, ?3)",
            rusqlite::params![idx, step_type, payload],
        )
        .unwrap();
    }

    const REJECTED: &str = "agent executor error: generating and executing: Error 400, Message: Incorrect API key provided., Status: INVALID_ARGUMENT";

    #[test]
    fn an_error_step_yields_agys_words_status_and_time() {
        let parsed = parse_error_step(1, &error_payload(REJECTED, 400, 1_796_713_707)).unwrap();
        assert_eq!(parsed.error, REJECTED);
        assert_eq!(parsed.status, Some(400));
        assert_eq!(
            parsed.at.unwrap().to_rfc3339(),
            "2026-12-08T07:08:27.000000005+00:00"
        );
    }

    #[test]
    fn a_step_of_another_type_or_shape_is_not_an_error() {
        let mut other = varint_field(1, 15);
        other.extend(bytes_field(20, &bytes_field(1, b"reply")));
        assert_eq!(parse_error_step(1, &other), None);
        assert_eq!(parse_error_step(1, b"\xff\xff"), None);
        let mut empty = varint_field(1, STEP_TYPE_ERROR as u64);
        empty.extend(bytes_field(24, b""));
        assert_eq!(parse_error_step(1, &empty), None);
    }

    #[test]
    fn the_turn_failure_is_the_error_after_the_newest_message() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = conversation_db(root, "c1").unwrap();
        let conn = make_db(&db);
        add_step(&conn, 0, STEP_TYPE_USER_INPUT, b"");
        add_step(
            &conn,
            1,
            STEP_TYPE_ERROR,
            &error_payload("an older failure", 404, 1),
        );
        assert_eq!(turn_failure(root, "c1").unwrap().error, "an older failure");
        add_step(&conn, 2, STEP_TYPE_USER_INPUT, b"");
        assert_eq!(
            turn_failure(root, "c1"),
            None,
            "a failure before the newest message is not this turn's"
        );
        add_step(&conn, 3, STEP_TYPE_ERROR, &error_payload(REJECTED, 400, 2));
        let failure = turn_failure(root, "c1").unwrap();
        assert_eq!((failure.idx, failure.error.as_str()), (3, REJECTED));
        assert_eq!(
            error_steps_after(&conn, 0)
                .unwrap()
                .iter()
                .map(|e| e.idx)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert_eq!(newest_step(&conn).unwrap(), 3);
    }

    #[test]
    fn a_missing_database_or_an_escaping_id_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(turn_failure(dir.path(), "absent"), None);
        assert_eq!(conversation_db(dir.path(), "../x"), None);
        assert_eq!(conversation_db(dir.path(), ".."), None);
    }
}
