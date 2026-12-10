//! Logical Cursor root ordering evidence.
//!
//! Cursor's SQLite root changes as a conversation grows. File size, WAL
//! churn, and root hash changes alone do not prove a new transcript epoch. The
//! only positive append proof is that the current conversation order (the
//! compaction archives' messages and summaries, then the root's field-1
//! message IDs) extends the previously observed order by prefix. A compaction
//! usually still fails that test and replays the epoch: each new root carries
//! a new system prompt and user_info, and most archives leave the old ones
//! out. Unknown root encodings are explicitly inconclusive rather than guessed
//! as rewrites.

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};

use crate::cursor_store::RootMessageBlobIds;
use crate::state::source_epoch::SourceChangeHint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorRootOrderRelation {
    Initial,
    PrefixExtension,
    Rewrite,
    Inconclusive,
}

impl CursorRootOrderRelation {
    pub fn source_change_hint(self) -> SourceChangeHint {
        match self {
            Self::Rewrite => SourceChangeHint::Rewrite,
            Self::Initial | Self::PrefixExtension | Self::Inconclusive => SourceChangeHint::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredRootState {
    message_blob_ids: Option<Vec<String>>,
}

pub fn previous_message_blob_ids(
    conn: &Connection,
    conversation_uuid: &str,
) -> Result<Option<Vec<String>>> {
    Ok(load_root_state(conn, conversation_uuid)?.and_then(|state| state.message_blob_ids))
}

/// Record the latest parseable Cursor root ordering for one provider-native
/// conversation and classify its relationship to prior evidence.
#[cfg(test)]
pub fn observe_cursor_root(
    conn: &Connection,
    conversation_uuid: &str,
    root_blob_id: &str,
    ordering: &RootMessageBlobIds,
) -> Result<CursorRootOrderRelation> {
    let relation = classify_cursor_root(conn, conversation_uuid, ordering)?;
    record_cursor_root(conn, conversation_uuid, root_blob_id, ordering)?;
    Ok(relation)
}

pub fn classify_cursor_root(
    conn: &Connection,
    conversation_uuid: &str,
    ordering: &RootMessageBlobIds,
) -> Result<CursorRootOrderRelation> {
    let conversation_uuid = require_nonempty(conversation_uuid, "conversation_uuid")?;
    let previous = load_root_state(conn, conversation_uuid)?;
    let RootMessageBlobIds::Parsed(current_ids) = ordering else {
        return Ok(CursorRootOrderRelation::Inconclusive);
    };

    let relation = match previous
        .as_ref()
        .and_then(|state| state.message_blob_ids.as_ref())
    {
        None if previous.is_none() => CursorRootOrderRelation::Initial,
        None => CursorRootOrderRelation::Inconclusive,
        Some(previous_ids) if current_ids.starts_with(previous_ids) => {
            CursorRootOrderRelation::PrefixExtension
        }
        Some(_) => CursorRootOrderRelation::Rewrite,
    };
    Ok(relation)
}

pub fn record_cursor_root(
    conn: &Connection,
    conversation_uuid: &str,
    root_blob_id: &str,
    ordering: &RootMessageBlobIds,
) -> Result<()> {
    let conversation_uuid = require_nonempty(conversation_uuid, "conversation_uuid")?;
    let root_blob_id = require_nonempty(root_blob_id, "root_blob_id")?;
    let message_blob_ids = match ordering {
        RootMessageBlobIds::Parsed(ids) => Some(ids.clone()),
        RootMessageBlobIds::Unavailable { .. } => {
            load_root_state(conn, conversation_uuid)?.and_then(|state| state.message_blob_ids)
        }
    };
    upsert_root_state(conn, conversation_uuid, root_blob_id, message_blob_ids)
}

fn load_root_state(conn: &Connection, conversation_uuid: &str) -> Result<Option<StoredRootState>> {
    conn.query_row(
        "SELECT message_blob_ids_json
         FROM cursor_store_root_state
         WHERE conversation_uuid = ?1",
        [conversation_uuid],
        |row| {
            let raw_ids: Option<String> = row.get(0)?;
            let message_blob_ids = raw_ids
                .as_deref()
                .map(serde_json::from_str)
                .transpose()
                .map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        error.into(),
                    )
                })?;
            Ok(StoredRootState { message_blob_ids })
        },
    )
    .optional()
    .context("loading Cursor root ordering state")
}

fn upsert_root_state(
    conn: &Connection,
    conversation_uuid: &str,
    root_blob_id: &str,
    message_blob_ids: Option<Vec<String>>,
) -> Result<()> {
    let message_blob_ids_json = message_blob_ids
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("encoding Cursor root message IDs")?;
    // Every reconciliation scan re-records the root it just read. When it is the
    // root already on file there is nothing to write, and `updated_at` keeps
    // meaning "when the root last changed".
    let recorded: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT root_blob_id, message_blob_ids_json
             FROM cursor_store_root_state WHERE conversation_uuid = ?1",
            [conversation_uuid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("loading recorded Cursor root")?;
    if recorded.is_some_and(|(root, ids)| root == root_blob_id && ids == message_blob_ids_json) {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO cursor_store_root_state (
             conversation_uuid, root_blob_id, message_blob_ids_json, updated_at
         ) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(conversation_uuid) DO UPDATE SET
             root_blob_id = excluded.root_blob_id,
             message_blob_ids_json = excluded.message_blob_ids_json,
             updated_at = excluded.updated_at",
        params![
            conversation_uuid,
            root_blob_id,
            message_blob_ids_json,
            Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

fn require_nonempty<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        anyhow::bail!("{field} must be non-empty");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::db::open_db;

    fn parsed(ids: &[&str]) -> RootMessageBlobIds {
        RootMessageBlobIds::Parsed(ids.iter().map(|id| (*id).to_string()).collect())
    }

    #[test]
    fn root_prefix_extension_stays_in_the_epoch_and_rewrite_rotates() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        assert_eq!(
            observe_cursor_root(&conn, "conversation", "root-a", &parsed(&["a", "b"])).unwrap(),
            CursorRootOrderRelation::Initial
        );
        assert_eq!(
            observe_cursor_root(&conn, "conversation", "root-b", &parsed(&["a", "b", "c"]))
                .unwrap(),
            CursorRootOrderRelation::PrefixExtension
        );
        assert_eq!(
            observe_cursor_root(&conn, "conversation", "root-c", &parsed(&["a", "x"])).unwrap(),
            CursorRootOrderRelation::Rewrite
        );
        assert_eq!(
            CursorRootOrderRelation::Rewrite.source_change_hint(),
            SourceChangeHint::Rewrite
        );
    }

    #[test]
    fn unrecorded_rewrite_remains_a_rewrite_after_restart_boundary() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        observe_cursor_root(&conn, "conversation", "root-a", &parsed(&["a", "b"])).unwrap();

        let rewrite = parsed(&["a", "x"]);
        assert_eq!(
            classify_cursor_root(&conn, "conversation", &rewrite).unwrap(),
            CursorRootOrderRelation::Rewrite
        );
        // Simulate epoch rotation committing and the process dying before the
        // new root ordering is recorded.
        assert_eq!(
            classify_cursor_root(&conn, "conversation", &rewrite).unwrap(),
            CursorRootOrderRelation::Rewrite
        );
        record_cursor_root(&conn, "conversation", "root-b", &rewrite).unwrap();
        assert_eq!(
            classify_cursor_root(&conn, "conversation", &rewrite).unwrap(),
            CursorRootOrderRelation::PrefixExtension
        );
    }

    #[test]
    fn unknown_root_does_not_destroy_prior_prefix_proof() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        observe_cursor_root(&conn, "conversation", "root-a", &parsed(&["a", "b"])).unwrap();
        assert_eq!(
            observe_cursor_root(
                &conn,
                "conversation",
                "unknown-root",
                &RootMessageBlobIds::Unavailable {
                    reason: "new Cursor wire type".to_string(),
                },
            )
            .unwrap(),
            CursorRootOrderRelation::Inconclusive
        );
        assert_eq!(
            observe_cursor_root(&conn, "conversation", "root-c", &parsed(&["a", "b", "c"]))
                .unwrap(),
            CursorRootOrderRelation::PrefixExtension
        );
    }

    #[test]
    fn re_recording_the_root_already_on_file_writes_nothing() {
        let temp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(temp.path())).unwrap();
        record_cursor_root(&conn, "conversation", "root-a", &parsed(&["a", "b"])).unwrap();
        let stamp = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT updated_at FROM cursor_store_root_state WHERE conversation_uuid = 'conversation'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        let before = stamp(&conn);
        let changes = conn.total_changes();

        // A scan that reads the same root, with or without a parsed ordering.
        record_cursor_root(&conn, "conversation", "root-a", &parsed(&["a", "b"])).unwrap();
        record_cursor_root(
            &conn,
            "conversation",
            "root-a",
            &RootMessageBlobIds::Unavailable {
                reason: "unchanged".to_string(),
            },
        )
        .unwrap();
        assert_eq!(conn.total_changes(), changes);
        assert_eq!(stamp(&conn), before);

        // A new root, or a new ordering under the same root, is recorded.
        record_cursor_root(&conn, "conversation", "root-b", &parsed(&["a", "b", "c"])).unwrap();
        assert_ne!(stamp(&conn), before);
        assert_eq!(
            previous_message_blob_ids(&conn, "conversation").unwrap(),
            Some(vec!["a".to_string(), "b".to_string(), "c".to_string()])
        );
    }
}
