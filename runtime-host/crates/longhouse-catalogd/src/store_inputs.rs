//! SQLite implementations for session input attachments, receipts list/export, cancel, and refused steer withdrawal.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::inputs::{
    decide_requeue, delivery_was_unknown, input_event_id, resolve_unambiguous_text_links,
    stale_delivering_error_payload, RequeueOutcome, TextLinkCandidate, TextLinkReceipt,
    CONSOLE_TURN_FRESHNESS_SECS, CONTROL_LEASE_TTL_SECS, DELIVERING_STALE_AFTER_SECS,
    IDENTITY_LINK_LOOKBACK_SECS, RECENT_CANCELLED_WINDOW_SECS, RECENT_DELIVERED_WINDOW_SECS,
    RECENT_FAILED_WINDOW_SECS,
    UNLINKED_DELIVERED_HISTORY_LIMIT,
};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

use longhouse_catalog_core::control::console_steer_run_id;
use crate::store::{CatalogReadStore, StoreError};
use crate::store_input_admission::{refuse_automated_input, served_origin, ORIGIN_AUTOMATION};
use crate::store_storage_writes::advance_transcript_revision;
use crate::writer_runtime::CatalogWriteStore;

const ATTACHMENT_COLS: &str = "\
    id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, \
    blob_path, original_filename, original_byte_size, created_at, expires_at";

const RECEIPT_COLS: &str = "\
    r.id, r.owner_id, r.session_id, r.provider, r.text, r.intent, r.status, \
    r.client_request_id, r.origin, r.payload_digest, r.archive_session_input_id, \
    r.durable_event_id, r.durable_event_at, r.delivery_request_id, r.error_json, \
    r.command_json, r.created_at, r.updated_at";

#[derive(Debug, Clone)]
pub struct InputAttachmentInput {
    pub id: String,
    pub input_receipt_id: String,
    pub owner_id: i64,
    pub session_id: String,
    pub mime_type: String,
    pub byte_size: i64,
    pub sha256: String,
    pub blob_path: String,
    pub original_filename: Option<String>,
    pub original_byte_size: Option<i64>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct InputReceiptUpsertInput {
    pub owner_id: i64,
    pub session_id: String,
    pub provider: String,
    pub text: String,
    pub intent: String,
    pub status: String,
    pub client_request_id: Option<String>,
    pub payload_digest: Option<String>,
    pub device_id: Option<String>,
    pub thread_id: Option<String>,
    pub archive_session_input_id: Option<i64>,
    pub control_command_id: Option<String>,
    pub delivery_request_id: Option<String>,
    pub error: Option<Value>,
    pub expires_at: Option<DateTime<Utc>>,
    /// A machine sent this, not the owner: it must pass
    /// [`refuse_automated_input`] and counts toward its limit.
    pub automated: bool,
}

#[derive(Debug, Clone)]
pub struct InputLinkCandidateInput {
    pub event_id: String,
    pub timestamp: DateTime<Utc>,
    pub text: String,
    pub input_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct TurnBrief {
    pub id: String,
    pub thread_id: String,
    pub run_id: Option<String>,
    pub state: String,
    pub updated_at: Option<DateTime<Utc>>,
    pub terminal_at: Option<DateTime<Utc>>,
    /// When this turn's run began, immutable for the turn's lifetime.
    pub started_at: Option<DateTime<Utc>>,
    /// When this turn began on the executing machine's clock, the clock the
    /// transcript rows carry. Absent until the first runtime event for the run.
    pub transcript_started_at: Option<DateTime<Utc>>,
}

/// Mirrors `zerg.catalogd.store_mixins._console_turns._console_turn_state_is_fresh`.
pub(crate) fn console_turn_state_is_fresh(
    turn: &TurnBrief,
    observed_at: DateTime<Utc>,
    reporting_turn_ids: &HashSet<String>,
) -> bool {
    if turn.terminal_at.is_some() {
        return true;
    }
    let horizon = observed_at - Duration::seconds(CONSOLE_TURN_FRESHNESS_SECS);
    if let Some(updated_at) = turn.updated_at {
        if updated_at > horizon {
            return true;
        }
    }
    reporting_turn_ids.contains(&turn.id)
}

/// Mirrors `zerg.catalogd.store_mixins._common._open_run_holds_live_ownership`.
pub(crate) fn open_run_holds_live_ownership(
    conn: &Connection,
    run_id: &str,
    thread_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<bool, StoreError> {
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let lease_floor_ts =
        format_sqlite_naive_utc(observed_at - Duration::seconds(CONTROL_LEASE_TTL_SECS));

    let live_conn: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM live_session_connections \
             WHERE run_id = ?1 AND released_at IS NULL \
               AND state IN ('attached', 'detached', 'degraded') \
               AND last_health_at IS NOT NULL AND last_health_at > ?2 \
             LIMIT 1",
            params![run_id, lease_floor_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if live_conn.is_some() {
        return Ok(true);
    }

    // run_has_fresh_live_signal: typed session state first (unless terminal runtime state exists)
    let fresh_typed: Option<String> = conn
        .query_row(
            "SELECT s.session_id FROM live_session_state s \
             JOIN live_session_threads t ON t.session_id = s.session_id \
             WHERE t.id = ?1 AND s.activity_run_id = ?2 \
               AND NOT EXISTS ( \
                   SELECT 1 FROM live_runtime_state rs \
                   WHERE rs.run_id = ?2 AND rs.terminal_state IS NOT NULL \
               ) \
               AND ( \
                   s.activity_valid_until > ?3 \
                   OR s.activity_observed_at > ?4 \
                   OR s.activity_received_at > ?4 \
                   OR s.activity_asserted_at > ?4 \
               ) \
             LIMIT 1",
            params![thread_id, run_id, obs_ts, lease_floor_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if fresh_typed.is_some() {
        return Ok(true);
    }

    let fresh_runtime: Option<String> = conn
        .query_row(
            "SELECT runtime_key FROM live_runtime_state \
             WHERE run_id = ?1 AND terminal_state IS NULL \
               AND ( \
                   freshness_expires_at > ?2 \
                   OR last_runtime_signal_at > ?3 \
                   OR last_asserted_at > ?3 \
                   OR updated_at > ?3 \
               ) \
             LIMIT 1",
            params![run_id, obs_ts, lease_floor_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    if fresh_runtime.is_some() {
        return Ok(true);
    }

    let pending_attempt: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM live_session_launch_attempts \
             WHERE run_id = ?1 AND state = 'pending' \
               AND ( \
                   (expires_at IS NOT NULL AND expires_at > ?2) \
                   OR (expires_at IS NULL AND created_at > ?3) \
               ) \
             LIMIT 1",
            params![run_id, obs_ts, lease_floor_ts],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?;
    Ok(pending_attempt.is_some())
}

/// Mirrors `zerg.catalogd.store_mixins._console_turns._console_turns_with_reporting_run`.
pub(crate) fn console_turns_with_reporting_run(
    conn: &Connection,
    turns: &[TurnBrief],
    observed_at: DateTime<Utc>,
) -> Result<HashSet<String>, StoreError> {
    let horizon = observed_at - Duration::seconds(CONSOLE_TURN_FRESHNESS_SECS);
    let stale: Vec<&TurnBrief> = turns
        .iter()
        .filter(|t| {
            t.terminal_at.is_none()
                && matches!(t.state.as_str(), "queued" | "starting" | "active" | "draining")
                && !t.updated_at.map(|u| u > horizon).unwrap_or(false)
        })
        .collect();
    if stale.is_empty() {
        return Ok(HashSet::new());
    }

    let mut own_run_ids: Vec<String> = stale
        .iter()
        .filter_map(|t| t.run_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    own_run_ids.sort();

    let mut waiting_thread_ids: Vec<String> = stale
        .iter()
        .filter(|t| t.run_id.is_none())
        .map(|t| t.thread_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    waiting_thread_ids.sort();

    let mut candidate_runs: Vec<(String, String)> = Vec::new();
    if !own_run_ids.is_empty() {
        let ph: String = (1..=own_run_ids.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "SELECT id, thread_id FROM live_session_runs WHERE id IN ({ph}) AND ended_at IS NULL"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(own_run_ids.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            candidate_runs.push(r.map_err(StoreError::from)?);
        }
    }
    if !waiting_thread_ids.is_empty() {
        let ph: String = (1..=waiting_thread_ids.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "SELECT r.id, r.thread_id FROM live_session_runs r \
             JOIN live_console_turns t ON t.run_id = r.id \
             WHERE t.thread_id IN ({ph}) \
               AND t.state IN ('starting', 'active', 'draining') \
               AND t.terminal_at IS NULL AND r.ended_at IS NULL"
        );
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(waiting_thread_ids.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            candidate_runs.push(r.map_err(StoreError::from)?);
        }
    }

    let mut reporting_runs: HashSet<String> = HashSet::new();
    let mut reporting_threads: HashSet<String> = HashSet::new();
    for (run_id, thread_id) in candidate_runs {
        if open_run_holds_live_ownership(conn, &run_id, &thread_id, observed_at)? {
            reporting_runs.insert(run_id);
            reporting_threads.insert(thread_id);
        }
    }

    let mut out = HashSet::new();
    for t in stale {
        let is_reporting = match &t.run_id {
            Some(rid) => reporting_runs.contains(rid),
            None => reporting_threads.contains(&t.thread_id),
        };
        if is_reporting {
            out.insert(t.id.clone());
        }
    }
    Ok(out)
}

fn turn_identity_json(
    turn: &TurnBrief,
    origin: &str,
    observed_at: DateTime<Utc>,
    reporting_turn_ids: &HashSet<String>,
) -> Value {
    json!({
        "turn_id": turn.id,
        "run_id": turn.run_id,
        "state": turn.state,
        "origin": origin,
        "is_fresh": console_turn_state_is_fresh(turn, observed_at, reporting_turn_ids),
        "started_at": turn.started_at.map(format_python_utc_iso),
        "transcript_started_at": turn.transcript_started_at.map(format_python_utc_iso),
    })
}

fn load_attachment_summaries_by_receipt(
    conn: &Connection,
    session_id: &str,
    receipt_owners: &[(String, i64)],
) -> Result<HashMap<String, Vec<Value>>, StoreError> {
    if receipt_owners.is_empty() {
        return Ok(HashMap::new());
    }
    let owner_by_rid: HashMap<&str, i64> = receipt_owners
        .iter()
        .map(|(rid, oid)| (rid.as_str(), *oid))
        .collect();
    let mut out: HashMap<String, Vec<Value>> = HashMap::new();
    for chunk in receipt_owners.chunks(500) {
        let ph: String = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!(
            "SELECT input_receipt_id, owner_id, original_filename, mime_type, byte_size \
             FROM live_session_input_attachments \
             WHERE session_id = ?1 AND input_receipt_id IN ({ph}) \
             ORDER BY created_at ASC, id ASC"
        );
        let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        binds.push(&session_id);
        for (rid, _) in chunk {
            binds.push(rid);
        }
        let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(binds), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(StoreError::from)?;
        for row in rows {
            let (rid, oid, fname, mime, sz) = row.map_err(StoreError::from)?;
            if owner_by_rid.get(rid.as_str()).copied() != Some(oid) {
                continue;
            }
            out.entry(rid).or_default().push(json!({
                "filename": fname.filter(|s| !s.is_empty()).unwrap_or_else(|| "image".to_string()),
                "mime_type": mime,
                "byte_size": sz,
            }));
        }
    }
    Ok(out)
}

/// Any identity link is proof of delivery: it sets the receipt `delivered`,
/// including one the server had failed as `delivery_unknown` (a hosted session
/// had the message while its receipt said failed, 2026-12-03). Clients never
/// match by text or time; identical prompts stay distinct, and the text-and-time
/// fallback leaves ambiguous matches unlinked rather than guessing.
fn set_identity_link(
    conn: &Connection,
    receipt_id: &str,
    session_id: &str,
    event_id: &str,
    obs_ts: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE live_session_input_receipts \
         SET durable_event_id = NULL, durable_event_at = NULL, updated_at = ?1 \
         WHERE session_id = ?2 AND durable_event_id = ?3 AND id != ?4",
        params![obs_ts, session_id, event_id, receipt_id],
    )
    .map_err(StoreError::from)?;
    conn.execute(
        "UPDATE live_session_input_receipts \
         SET durable_event_id = ?2, durable_event_at = NULL \
         WHERE id = ?1 AND session_id = ?3 AND durable_event_id IS NOT ?2",
        params![receipt_id, event_id, session_id],
    )
    .map_err(StoreError::from)?;
    // A late echo resolves delivery ambiguity, but cannot undo a failed
    // Console run. Its error and timestamp feed the transcript notice.
    conn.execute(
        "UPDATE live_session_input_receipts \
         SET status = 'delivered', error_json = NULL, updated_at = ?1 \
         WHERE id = ?2 AND session_id = ?3 AND (status != 'failed' OR NOT EXISTS (\
             SELECT 1 FROM live_console_turns \
             WHERE session_id = ?3 AND receipt_id = ?2 AND state = 'failed'\
         ))",
        params![obs_ts, receipt_id, session_id],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

pub(crate) fn link_by_identity(
    conn: &Connection,
    receipt_id: &str,
    session_id: &str,
    event_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<Option<i64>, StoreError> {
    let current: Option<(Option<String>, String)> = conn
        .query_row(
            "SELECT durable_event_id, status FROM live_session_input_receipts WHERE id = ?1 LIMIT 1",
            [receipt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((cur_eid, cur_status)) = current else {
        return Ok(None);
    };
    if cur_eid.as_deref() == Some(event_id) && cur_status == "delivered" {
        return Ok(None);
    }
    let obs_ts = format_sqlite_naive_utc(observed_at);
    set_identity_link(conn, receipt_id, session_id, event_id, &obs_ts)?;
    let commit_seq = CatalogWriteStore::advance_commit_seq(conn, observed_at)?;
    advance_transcript_revision(conn, &[session_id.to_string()], commit_seq)?;
    Ok(Some(commit_seq))
}

pub(crate) fn load_full_receipt_dto(
    conn: &Connection,
    session_id: &str,
    receipt_id: &str,
    observed_at: DateTime<Utc>,
) -> Result<Option<Value>, StoreError> {
    let q = format!(
        "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
         WHERE r.id = ?1 LIMIT 1"
    );
    let found: Option<(String, i64, String, Value)> = conn
        .query_row(&q, [receipt_id], |r| {
            let rid: String = r.get("id")?;
            let oid: i64 = r.get("owner_id")?;
            let origin = served_origin(r)?;
            let dto = receipt_dto(r, Value::Null, json!([]))?;
            Ok((rid, oid, origin, dto))
        })
        .optional()
        .map_err(StoreError::from)?;

    let Some((rid, oid, origin, mut dto)) = found else {
        return Ok(None);
    };

    let turn: Option<TurnBrief> = conn
        .query_row(
            "SELECT t.id, t.thread_id, t.run_id, t.state, t.updated_at, t.terminal_at, \
                    r.started_at, t.transcript_started_at \
             FROM live_console_turns t \
             LEFT JOIN live_session_runs r ON r.id = t.run_id \
             WHERE t.receipt_id = ?1 LIMIT 1",
            [&rid],
            |r| {
                let upd: Option<String> = r.get(4)?;
                let term: Option<String> = r.get(5)?;
                let started: Option<String> = r.get(6)?;
                let transcript_started: Option<String> = r.get(7)?;
                Ok(TurnBrief {
                    id: r.get(0)?,
                    thread_id: r.get(1)?,
                    run_id: r.get(2)?,
                    state: r.get(3)?,
                    updated_at: upd.as_deref().and_then(parse_sqlite_utc),
                    terminal_at: term.as_deref().and_then(parse_sqlite_utc),
                    started_at: started.as_deref().and_then(parse_sqlite_utc),
                    transcript_started_at: transcript_started
                        .as_deref()
                        .and_then(parse_sqlite_utc),
                })
            },
        )
        .optional()
        .map_err(StoreError::from)?;

    let reporting = match &turn {
        Some(t) => console_turns_with_reporting_run(conn, std::slice::from_ref(t), observed_at)?,
        None => HashSet::new(),
    };
    let mut att_map =
        load_attachment_summaries_by_receipt(conn, session_id, &[(rid.clone(), oid)])?;

    if let Some(obj) = dto.as_object_mut() {
        if let Some(ref t) = turn {
            obj.insert(
                "turn".into(),
                turn_identity_json(t, &origin, observed_at, &reporting),
            );
        }
        obj.insert(
            "attachments".into(),
            Value::Array(att_map.remove(&rid).unwrap_or_default()),
        );
    }
    Ok(Some(dto))
}

fn load_receipt_dto_by_id(conn: &Connection, receipt_id: &str) -> Result<Option<Value>, StoreError> {
    let q = format!("SELECT {RECEIPT_COLS} FROM live_session_input_receipts r WHERE r.id = ?1 LIMIT 1");
    conn.query_row(&q, [receipt_id], |r| receipt_dto(r, Value::Null, json!([])))
        .optional()
        .map_err(StoreError::from)
}

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

fn attachment_dto(row: &Row<'_>) -> rusqlite::Result<Value> {
    let created_raw: Option<String> = row.get("created_at")?;
    let expires_raw: Option<String> = row.get("expires_at")?;
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "input_receipt_id": row.get::<_, String>("input_receipt_id")?,
        "owner_id": row.get::<_, i64>("owner_id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "mime_type": row.get::<_, String>("mime_type")?,
        "byte_size": row.get::<_, i64>("byte_size")?,
        "sha256": row.get::<_, String>("sha256")?,
        "blob_path": row.get::<_, String>("blob_path")?,
        "original_filename": row.get::<_, Option<String>>("original_filename")?,
        "original_byte_size": row.get::<_, Option<i64>>("original_byte_size")?,
        "created_at": enc_opt_ts(created_raw),
        "expires_at": enc_opt_ts(expires_raw),
    }))
}

/// The provider's answer to a slash command this receipt delivered
/// (`{name, ran, turn_started}`), or null: what the send's own response said,
/// kept for every later reader (a queue drain, a Console turn, a reload).
pub(crate) fn receipt_command(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(row
        .get::<_, Option<String>>("command_json")?
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or(Value::Null))
}

/// How long after a turn's end its last rows may still be arriving: OMP over
/// a Cursor model writes the whole turn as it ends, and the machine ships it
/// after reporting the end. An unread steer stands below them.
const TURN_END_ROWS_GRACE_SECS: i64 = 5;

/// When a delivered steer with no transcript row can no longer be waiting to
/// be read: its Console run ended, or for a session with no such run a turn
/// ended after it, or the agent read a message sent after it (providers read
/// in order). `None` while the agent may still read it. Always a server time
/// at or before the next message, so that message stands below it.
fn steer_closed_at(conn: &Connection, receipt_id: &str) -> Result<Option<String>, StoreError> {
    let (session_id, created_at, command_id): (String, String, Option<String>) = conn
        .prepare_cached(
            "SELECT session_id, created_at, control_command_id \
             FROM live_session_input_receipts WHERE id = ?1",
        )?
        .query_row([receipt_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    let run_id = command_id.as_deref().and_then(console_steer_run_id);
    let turn_ended: Option<String> = match run_id {
        Some(run_id) => conn
            .prepare_cached(
                "SELECT COALESCE(MIN(t.terminal_at), r.ended_at) FROM live_session_runs r \
                 LEFT JOIN live_console_turns t ON t.run_id = r.id WHERE r.id = ?1",
            )?
            .query_row([run_id], |r| r.get(0))?,
        None => conn
            .prepare_cached(
                "SELECT MIN(at) FROM session_provider_facts \
                 WHERE session_id = ?1 AND kind = 'turn.end' AND at > ?2",
            )?
            .query_row([&session_id, &created_at], |r| r.get(0))?,
    };
    let (next_sent, next_read): (Option<String>, bool) = conn
        .prepare_cached(
            "SELECT MIN(created_at), COALESCE(MAX(durable_event_id IS NOT NULL), 0) \
             FROM live_session_input_receipts \
             WHERE session_id = ?1 AND created_at > ?2 AND status = 'delivered'",
        )?
        .query_row([&session_id, &created_at], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let ended = turn_ended
        .as_deref()
        .and_then(parse_sqlite_utc)
        .map(|at| at + Duration::seconds(TURN_END_ROWS_GRACE_SECS));
    if ended.is_none() && !next_read {
        return Ok(None);
    }
    let next_sent = next_sent.as_deref().and_then(parse_sqlite_utc);
    Ok(ended
        .into_iter()
        .chain(next_sent)
        .min()
        .map(format_sqlite_naive_utc))
}

fn receipt_dto(
    row: &Row<'_>,
    turn: Value,
    attachments: Value,
) -> rusqlite::Result<Value> {
    let origin = served_origin(row)?;
    let durable_at: Option<String> = row.get("durable_event_at")?;
    let created_at: Option<String> = row.get("created_at")?;
    let updated_at: Option<String> = row.get("updated_at")?;
    Ok(json!({
        "id": row.get::<_, String>("id")?,
        "owner_id": row.get::<_, i64>("owner_id")?,
        "session_id": row.get::<_, String>("session_id")?,
        "provider": row.get::<_, String>("provider")?,
        "text": row.get::<_, String>("text")?,
        "intent": row.get::<_, String>("intent")?,
        "status": row.get::<_, String>("status")?,
        "client_request_id": row.get::<_, Option<String>>("client_request_id")?,
        "origin": origin,
        "payload_digest": row.get::<_, Option<String>>("payload_digest")?,
        "archive_session_input_id": row.get::<_, Option<i64>>("archive_session_input_id")?,
        "durable_event_id": row.get::<_, Option<String>>("durable_event_id")?,
        "durable_event_at": enc_opt_ts(durable_at),
        "delivery_request_id": row.get::<_, Option<String>>("delivery_request_id")?,
        "error_json": row.get::<_, Option<String>>("error_json")?,
        "command": receipt_command(row)?,
        "turn": turn,
        "attachments": attachments,
        "created_at": enc_opt_ts(created_at),
        "updated_at": enc_opt_ts(updated_at),
    }))
}

impl CatalogWriteStore {
    pub fn create_input_attachment(
        &mut self,
        attachment: &InputAttachmentInput,
        allow_unbound: bool,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let exp_ts = format_sqlite_naive_utc(attachment.expires_at);
        self.with_write_tx(|conn| {
            let mut pruned_blob_paths: Vec<String> = Vec::new();
            {
                let mut stmt = conn
                    .prepare("SELECT blob_path FROM live_session_input_attachments WHERE expires_at <= ?1")
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([&obs_ts], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    pruned_blob_paths.push(r.map_err(StoreError::from)?);
                }
            }
            conn.execute(
                "DELETE FROM live_session_input_attachments WHERE expires_at <= ?1",
                [&obs_ts],
            )
            .map_err(StoreError::from)?;

            if !allow_unbound {
                let exists: Option<String> = conn
                    .query_row(
                        "SELECT id FROM live_session_input_receipts \
                         WHERE id = ?1 AND owner_id = ?2 AND session_id = ?3 LIMIT 1",
                        params![
                            attachment.input_receipt_id,
                            attachment.owner_id,
                            attachment.session_id
                        ],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if exists.is_none() {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "created": false,
                        "attachment": Value::Null,
                        "reason": "input_receipt_not_found",
                        "pruned_blob_paths": pruned_blob_paths,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            let sel = format!(
                "SELECT {ATTACHMENT_COLS} FROM live_session_input_attachments WHERE id = ?1 LIMIT 1"
            );
            let existing = conn
                .query_row(&sel, [&attachment.id], |r| {
                    let dto = attachment_dto(r)?;
                    let ex_rid: String = r.get("input_receipt_id")?;
                    let ex_oid: i64 = r.get("owner_id")?;
                    let ex_sid: String = r.get("session_id")?;
                    let ex_mime: String = r.get("mime_type")?;
                    let ex_sz: i64 = r.get("byte_size")?;
                    let ex_sha: String = r.get("sha256")?;
                    let ex_blob: String = r.get("blob_path")?;
                    let ex_fn: Option<String> = r.get("original_filename")?;
                    let ex_osz: Option<i64> = r.get("original_byte_size")?;
                    let ex_exp: Option<String> = r.get("expires_at")?;
                    Ok((
                        dto, ex_rid, ex_oid, ex_sid, ex_mime, ex_sz, ex_sha, ex_blob, ex_fn,
                        ex_osz, ex_exp,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            if let Some((
                dto,
                ex_rid,
                ex_oid,
                ex_sid,
                ex_mime,
                ex_sz,
                ex_sha,
                ex_blob,
                ex_fn,
                ex_osz,
                ex_exp,
            )) = existing
            {
                let ex_exp_dt = ex_exp.as_deref().and_then(parse_sqlite_utc);
                let matches = ex_rid == attachment.input_receipt_id
                    && ex_oid == attachment.owner_id
                    && ex_sid == attachment.session_id
                    && ex_mime == attachment.mime_type
                    && ex_sz == attachment.byte_size
                    && ex_sha == attachment.sha256
                    && ex_blob == attachment.blob_path
                    && ex_fn == attachment.original_filename
                    && ex_osz == attachment.original_byte_size
                    && ex_exp_dt == Some(attachment.expires_at);
                let cseq = Self::current_commit_seq(conn)?;
                if !matches {
                    return Ok(json!({
                        "created": false,
                        "reason": "idempotency_conflict",
                        "pruned_blob_paths": pruned_blob_paths,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                return Ok(json!({
                    "created": false,
                    "attachment": dto,
                    "pruned_blob_paths": pruned_blob_paths,
                    "commit_seq": cseq.to_string(),
                }));
            }

            conn.execute(
                "INSERT INTO live_session_input_attachments (\
                    id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, \
                    blob_path, original_filename, original_byte_size, created_at, expires_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    attachment.id,
                    attachment.input_receipt_id,
                    attachment.owner_id,
                    attachment.session_id,
                    attachment.mime_type,
                    attachment.byte_size,
                    attachment.sha256,
                    attachment.blob_path,
                    attachment.original_filename,
                    attachment.original_byte_size,
                    obs_ts,
                    exp_ts,
                ],
            )
            .map_err(StoreError::from)?;

            let dto = conn
                .query_row(&sel, [&attachment.id], attachment_dto)
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "created": true,
                "attachment": dto,
                "pruned_blob_paths": pruned_blob_paths,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn delete_input_attachments(
        &mut self,
        owner_id: i64,
        session_id: &str,
        input_receipt_id: &str,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_write_tx(|conn| {
            let mut blob_paths: Vec<String> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT blob_path FROM live_session_input_attachments \
                         WHERE owner_id = ?1 AND session_id = ?2 AND input_receipt_id = ?3",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![owner_id, session_id, input_receipt_id], |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    blob_paths.push(r.map_err(StoreError::from)?);
                }
            }
            let deleted = conn
                .execute(
                    "DELETE FROM live_session_input_attachments \
                     WHERE owner_id = ?1 AND session_id = ?2 AND input_receipt_id = ?3",
                    params![owner_id, session_id, input_receipt_id],
                )
                .map_err(StoreError::from)?;
            let commit_seq = if deleted > 0 {
                Self::advance_commit_seq(conn, observed_at)?
            } else {
                Self::current_commit_seq(conn)?
            };
            Ok(json!({
                "deleted": deleted,
                "blob_paths": blob_paths,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn cancel_input_receipt(
        &mut self,
        session_id: &str,
        receipt_id: &str,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let found: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND id = ?2 AND status = 'queued' LIMIT 1",
                    params![session_id, receipt_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if found.is_none() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "cancelled": false,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let turn_row: Option<(String, Option<String>, String)> = conn
                .query_row(
                    "SELECT id, run_id, state FROM live_console_turns WHERE receipt_id = ?1 LIMIT 1",
                    [receipt_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((_, _, ref state)) = turn_row {
                if state != "queued" {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "cancelled": false,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            if let Some((ref turn_id, _, _)) = turn_row {
                conn.execute(
                    "UPDATE live_console_turns \
                     SET state = 'cancelled', error = 'cancelled by user', \
                         updated_at = ?1, terminal_at = ?1 \
                     WHERE id = ?2",
                    params![obs_ts, turn_id],
                )
                .map_err(StoreError::from)?;
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET status = 'cancelled', updated_at = ?1, \
                         error_json = '{\"code\":\"cancelled\",\"message\":\"cancelled by user\"}' \
                     WHERE id = ?2",
                    params![obs_ts, receipt_id],
                )
                .map_err(StoreError::from)?;
            } else {
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET status = 'cancelled', updated_at = ?1 \
                     WHERE id = ?2",
                    params![obs_ts, receipt_id],
                )
                .map_err(StoreError::from)?;
            }

            let sel = format!(
                "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r WHERE r.id = ?1 LIMIT 1"
            );
            let receipt_val = conn
                .query_row(&sel, [receipt_id], |r| {
                    let origin = served_origin(r)?;
                    let turn_val = match &turn_row {
                        Some((tid, rid, _)) => json!({
                            "turn_id": tid,
                            "run_id": rid,
                            "state": "cancelled",
                            "origin": origin,
                            "is_fresh": true,
                        }),
                        None => Value::Null,
                    };
                    receipt_dto(r, turn_val, json!([]))
                })
                .map_err(StoreError::from)?;

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "cancelled": true,
                "receipt": receipt_val,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Drop the receipt of an input the machine definitely refused, or that was
    /// never handed to it, so the sender may send the same request again. The
    /// delivery attempt must still own it, and a receipt a Console turn owns
    /// (a refused steer already moved to the next turn) stays.
    pub fn withdraw_refused_steer_receipt(
        &mut self,
        session_id: &str,
        receipt_id: &str,
        delivery_request_id: &str,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        self.with_write_tx(|conn| {
            let owned_by_turn: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_console_turns WHERE receipt_id = ?1 LIMIT 1",
                    [receipt_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if owned_by_turn.is_some() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "withdrawn": false,
                    "commit_seq": cseq.to_string(),
                }));
            }
            let deleted = conn
                .execute(
                    "DELETE FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND id = ?2 AND delivery_request_id = ?3 \
                       AND status = 'delivering'",
                    params![session_id, receipt_id, delivery_request_id],
                )
                .map_err(StoreError::from)?;
            if deleted == 0 {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "withdrawn": false,
                    "commit_seq": cseq.to_string(),
                }));
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "withdrawn": true,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn sweep_stale_delivering_inputs(&mut self, limit: i64) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let cutoff_ts = format_sqlite_naive_utc(
            observed_at - Duration::seconds(DELIVERING_STALE_AFTER_SECS),
        );
        self.with_write_tx(|conn| {
            let mut rows_to_fail: Vec<(String, Option<String>)> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, error_json FROM live_session_input_receipts \
                         WHERE status = 'delivering' AND updated_at < ?1 \
                           AND id NOT IN ( \
                               SELECT receipt_id FROM live_console_turns \
                               WHERE state IN ('starting', 'active', 'draining') \
                                 AND receipt_id IS NOT NULL \
                           ) \
                         ORDER BY updated_at ASC, id ASC \
                         LIMIT ?2",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![cutoff_ts, limit.max(1)], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    rows_to_fail.push(r.map_err(StoreError::from)?);
                }
            }
            if rows_to_fail.is_empty() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "swept": 0,
                    "commit_seq": cseq.to_string(),
                }));
            }
            for (rid, raw_err) in &rows_to_fail {
                let payload = stale_delivering_error_payload(raw_err.as_deref());
                let err_str = serde_json::to_string(&payload).unwrap_or_default();
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET status = 'failed', error_json = ?1, updated_at = ?2 \
                     WHERE id = ?3",
                    params![err_str, obs_ts, rid],
                )
                .map_err(StoreError::from)?;
            }
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "swept": rows_to_fail.len(),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn finish_queued_input(
        &mut self,
        receipt_id: &str,
        delivery_request_id: &str,
        status: &str,
        error: Option<&str>,
        durable_event_id: Option<&str>,
        command_json: Option<&str>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let row_info: Option<(
                String,
                Option<String>,
                String,
                Option<String>,
                Option<i64>,
                Option<String>,
                Option<String>,
                Value,
            )> = {
                let q = format!(
                    "SELECT {RECEIPT_COLS}, r.delivery_attempts, r.expires_at \
                     FROM live_session_input_receipts r WHERE r.id = ?1 LIMIT 1"
                );
                conn.query_row(&q, [receipt_id], |r| {
                    Ok((
                        r.get::<_, String>("session_id")?,
                        r.get::<_, Option<String>>("delivery_request_id")?,
                        r.get::<_, String>("status")?,
                        r.get::<_, Option<String>>("error_json")?,
                        r.get::<_, Option<i64>>("delivery_attempts")?,
                        r.get::<_, Option<String>>("created_at")?,
                        r.get::<_, Option<String>>("expires_at")?,
                        receipt_dto(r, Value::Null, json!([]))?,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?
            };

            let Some((
                session_id,
                cur_drid,
                cur_status,
                cur_err_json,
                prior_attempts,
                created_raw,
                expires_raw,
                initial_dto,
            )) = row_info
            else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };

            if cur_drid.as_deref().unwrap_or("") != delivery_request_id {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            }

            if cur_status == status {
                if status == "delivered" {
                    if let Some(eid) = durable_event_id.filter(|s| !s.is_empty()) {
                        if let Some(linked_cseq) =
                            link_by_identity(conn, receipt_id, &session_id, eid, observed_at)?
                        {
                            let dto = load_full_receipt_dto(
                                conn,
                                &session_id,
                                receipt_id,
                                observed_at,
                            )?
                            .unwrap_or(initial_dto);
                            return Ok(json!({
                                "found": true,
                                "changed": true,
                                "receipt": dto,
                                "commit_seq": linked_cseq.to_string(),
                            }));
                        }
                    }
                }
                let cseq = Self::current_commit_seq(conn)?;
                let dto = load_full_receipt_dto(conn, &session_id, receipt_id, observed_at)?
                    .unwrap_or(initial_dto);
                return Ok(json!({
                    "found": true,
                    "changed": false,
                    "receipt": dto,
                    "commit_seq": cseq.to_string(),
                }));
            }

            if cur_status != "delivering"
                && !(status == "delivered"
                    && delivery_was_unknown(&cur_status, cur_err_json.as_deref()))
            {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": true,
                    "changed": false,
                    "reason": "receipt_not_delivering",
                    "commit_seq": cseq.to_string(),
                }));
            }

            match status {
                "delivered" => {
                    conn.execute(
                        "UPDATE live_session_input_receipts \
                         SET status = 'delivered', delivery_request_id = ?1, \
                             error_json = NULL, updated_at = ?2, \
                             command_json = COALESCE(?4, command_json) \
                         WHERE id = ?3",
                        params![delivery_request_id, obs_ts, receipt_id, command_json],
                    )
                    .map_err(StoreError::from)?;
                }
                "queued" => {
                    let created_dt = created_raw.as_deref().and_then(parse_sqlite_utc);
                    let expires_dt = expires_raw.as_deref().and_then(parse_sqlite_utc);
                    let outcome = decide_requeue(
                        prior_attempts.unwrap_or(0),
                        created_dt,
                        expires_dt,
                        observed_at,
                        error.unwrap_or("session input delivery deferred"),
                    );
                    match outcome {
                        RequeueOutcome::Requeue {
                            attempts,
                            error_json,
                        } => {
                            // A refused steer now waits for the next turn, so
                            // it no longer reads as steered once delivered.
                            conn.execute(
                                "UPDATE live_session_input_receipts \
                                 SET status = 'queued', delivery_request_id = NULL, \
                                     intent = CASE intent WHEN 'steer' THEN 'auto' ELSE intent END, \
                                     delivery_attempts = ?1, error_json = ?2, updated_at = ?3 \
                                 WHERE id = ?4",
                                params![attempts, error_json, obs_ts, receipt_id],
                            )
                            .map_err(StoreError::from)?;
                        }
                        RequeueOutcome::Fail {
                            attempts,
                            error_json,
                        } => {
                            conn.execute(
                                "UPDATE live_session_input_receipts \
                                 SET status = 'failed', delivery_attempts = ?1, \
                                     error_json = ?2, updated_at = ?3 \
                                 WHERE id = ?4",
                                params![attempts, error_json, obs_ts, receipt_id],
                            )
                            .map_err(StoreError::from)?;
                        }
                    }
                }
                _ => {
                    let msg: String = error
                        .unwrap_or("session input delivery failed")
                        .chars()
                        .take(500)
                        .collect();
                    let err_json = serde_json::to_string(&json!({ "message": msg }))
                        .unwrap_or_default();
                    conn.execute(
                        "UPDATE live_session_input_receipts \
                         SET status = 'failed', error_json = ?1, updated_at = ?2 \
                         WHERE id = ?3",
                        params![err_json, obs_ts, receipt_id],
                    )
                    .map_err(StoreError::from)?;
                }
            }

            if status == "delivered" {
                if let Some(eid) = durable_event_id.filter(|s| !s.is_empty()) {
                    if let Some(linked_cseq) =
                        link_by_identity(conn, receipt_id, &session_id, eid, observed_at)?
                    {
                        let dto = load_full_receipt_dto(
                            conn,
                            &session_id,
                            receipt_id,
                            observed_at,
                        )?
                        .unwrap_or(initial_dto);
                        return Ok(json!({
                            "found": true,
                            "changed": true,
                            "receipt": dto,
                            "commit_seq": linked_cseq.to_string(),
                        }));
                    }
                }
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let dto = load_full_receipt_dto(conn, &session_id, receipt_id, observed_at)?
                .unwrap_or(initial_dto);
            Ok(json!({
                "found": true,
                "changed": true,
                "receipt": dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Admit one input: insert its receipt, or answer with the receipt an
    /// earlier or concurrent request with the same `client_request_id` already
    /// has. The existing receipt is never changed, so only the request that gets
    /// `created: true` may hand the input to a machine, and an outcome that
    /// became unknown stays unknown until evidence settles it.
    ///
    /// The answer has `created`, `idempotency_conflict` (same id, other
    /// content), `blocked` (`{code, message}`, automated input only) and
    /// `receipt`.
    pub fn upsert_input_receipt(
        &mut self,
        input: &InputReceiptUpsertInput,
    ) -> Result<Result<Value, (&'static str, String)>, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let client_key = input
            .client_request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let norm_intent = {
            let trimmed = input.intent.trim();
            if trimmed.is_empty() {
                "auto".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let norm_provider = {
            let trimmed = input.provider.trim();
            if trimmed.is_empty() {
                "unknown".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let norm_status = {
            let trimmed = input.status.trim();
            if trimmed.is_empty() {
                "created".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let thread_id = input
            .thread_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let device_id = input
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let control_command_id = input
            .control_command_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let delivery_request_id = input
            .delivery_request_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let err_json = input
            .error
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());
        let exp_ts = input.expires_at.map(format_sqlite_naive_utc);

        self.with_write_tx(|conn| {
            let existing: Option<(String, String, Option<String>)> =
                if let Some(ref ckey) = client_key {
                    conn.query_row(
                        "SELECT id, text, payload_digest \
                         FROM live_session_input_receipts \
                         WHERE owner_id = ?1 AND session_id = ?2 AND client_request_id = ?3 \
                         LIMIT 1",
                        params![input.owner_id, input.session_id, ckey],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                } else {
                    None
                };

            if let Some((existing_id, ex_text, ex_digest)) = existing {
                let dto =
                    load_full_receipt_dto(conn, &input.session_id, &existing_id, observed_at)?
                        .unwrap_or(Value::Null);
                // The intent may differ: a refused steer's receipt moves on to
                // the next turn. A Console turn keeps its digest on the turn.
                let same_files =
                    ex_digest == input.payload_digest || !dto["turn"].is_null();
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(Ok(json!({
                    "created": false,
                    "idempotency_conflict": ex_text != input.text || !same_files,
                    "receipt": dto,
                    "commit_seq": cseq.to_string(),
                })));
            }

            if input.automated {
                if let Some(refusal) =
                    refuse_automated_input(conn, &input.session_id, observed_at)?
                {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(Ok(json!({
                        "created": false,
                        "idempotency_conflict": false,
                        "blocked": refusal.to_json(),
                        "receipt": Value::Null,
                        "commit_seq": cseq.to_string(),
                    })));
                }
            }

            let receipt_id = Uuid::new_v4().to_string();
            conn.execute(
                "INSERT INTO live_session_input_receipts (\
                    id, owner_id, session_id, thread_id, provider, device_id, origin, \
                    client_request_id, intent, status, text, payload_digest, \
                    archive_session_input_id, control_command_id, delivery_request_id, \
                    delivery_attempts, error_json, created_at, updated_at, expires_at\
                 ) VALUES (\
                    ?1, ?2, ?3, ?4, ?5, ?6, ?18, \
                    ?7, ?8, ?9, ?10, ?11, \
                    ?12, ?13, ?14, \
                    0, ?15, ?16, ?16, ?17\
                 )",
                params![
                    receipt_id,
                    input.owner_id,
                    input.session_id,
                    thread_id,
                    norm_provider,
                    device_id,
                    client_key,
                    norm_intent,
                    norm_status,
                    input.text,
                    input.payload_digest,
                    input.archive_session_input_id,
                    control_command_id,
                    delivery_request_id,
                    err_json,
                    obs_ts,
                    exp_ts,
                    if input.automated { ORIGIN_AUTOMATION } else { "user" },
                ],
            )
            .map_err(StoreError::from)?;

            let dto = load_receipt_dto_by_id(conn, &receipt_id)?
                .ok_or_else(|| StoreError::Sqlite("input receipt disappeared after upsert".into()))?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(Ok(json!({
                "created": true,
                "idempotency_conflict": false,
                "receipt": dto,
                "commit_seq": commit_seq.to_string(),
            })))
        })
    }

    pub fn link_input_receipts_to_events(
        &mut self,
        session_id: &str,
        candidates: &[InputLinkCandidateInput],
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            link_input_receipts_in_tx(conn, session_id, candidates, observed_at)
        })
    }
}

pub(crate) fn link_input_receipts_in_tx(
    conn: &Connection,
    session_id: &str,
    candidates: &[InputLinkCandidateInput],
    observed_at: DateTime<Utc>,
) -> Result<Value, StoreError> {
    // Imported sessions usually have no managed inputs. Avoid building large
    // IN lists and issuing a timestamp update for every historical record.
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM live_session_input_receipts WHERE session_id = ?1)",
        [session_id],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(json!({
            "linked": [],
            "commit_seq": CatalogWriteStore::current_commit_seq(conn)?.to_string(),
        }));
    }
    let obs_ts = format_sqlite_naive_utc(observed_at);
    {
        let mut linked: Vec<Value> = Vec::new();

            // 1. Link by identity first (input_event_id or explicit input_id).
            if !candidates.is_empty() {
                let oldest = candidates
                    .iter()
                    .map(|c| c.timestamp)
                    .min()
                    .unwrap_or(observed_at);
                let lookback_ts = format_sqlite_naive_utc(
                    oldest - Duration::seconds(IDENTITY_LINK_LOOKBACK_SECS),
                );
                let mut by_event: HashMap<String, (String, String, Option<String>)> =
                    HashMap::new();
                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, client_request_id, durable_event_id \
                             FROM live_session_input_receipts \
                             WHERE session_id = ?1 AND client_request_id IS NOT NULL \
                               AND status != 'cancelled' AND created_at >= ?2",
                        )
                        .map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(params![session_id, lookback_ts], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        })
                        .map_err(StoreError::from)?;
                    for r in rows {
                        let (rid, crid, deid) = r.map_err(StoreError::from)?;
                        let expected_eid = input_event_id(session_id, &crid);
                        by_event.insert(expected_eid, (rid, crid, deid));
                    }
                }

                let mut named: Vec<String> = candidates
                    .iter()
                    .filter_map(|c| c.input_id.clone())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                named.sort();
                let mut by_request: HashMap<String, (String, String, Option<String>)> =
                    HashMap::new();
                if !named.is_empty() {
                    let ph: String = (0..named.len())
                        .map(|i| format!("?{}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let q = format!(
                        "SELECT id, client_request_id, durable_event_id \
                         FROM live_session_input_receipts \
                         WHERE session_id = ?1 AND client_request_id IN ({ph}) \
                           AND status != 'cancelled'"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(named.len() + 1);
                    binds.push(&session_id);
                    for n in &named {
                        binds.push(n);
                    }
                    let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(binds), |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        })
                        .map_err(StoreError::from)?;
                    for r in rows {
                        let (rid, crid, deid) = r.map_err(StoreError::from)?;
                        by_request.insert(crid.clone(), (rid, crid, deid));
                    }
                }

                for cand in candidates {
                    let matched = match &cand.input_id {
                        Some(iid) => by_request.get(iid),
                        None => by_event.get(&cand.event_id),
                    };
                    let Some((rid, crid, cur_deid)) = matched else {
                        continue;
                    };
                    if cur_deid.as_deref() == Some(cand.event_id.as_str()) {
                        continue;
                    }
                    set_identity_link(conn, rid, session_id, &cand.event_id, &obs_ts)?;
                    linked.push(json!({
                        "receipt_id": rid,
                        "client_request_id": crid,
                        "durable_event_id": cand.event_id,
                    }));
                }
            }

            // 2. Remaining untaken candidates -> unambiguous text/time matching.
            let mut taken: HashSet<String> = HashSet::new();
            if !candidates.is_empty() {
                let ph: String = (0..candidates.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT durable_event_id FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND durable_event_id IN ({ph})"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> =
                    Vec::with_capacity(candidates.len() + 1);
                binds.push(&session_id);
                for c in candidates {
                    binds.push(&c.event_id);
                }
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(binds), |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    taken.insert(r.map_err(StoreError::from)?);
                }
            }

            let remaining_candidates: Vec<TextLinkCandidate> = candidates
                .iter()
                .filter(|c| !taken.contains(&c.event_id))
                .map(|c| TextLinkCandidate {
                    event_id: c.event_id.clone(),
                    timestamp: c.timestamp,
                    text: c.text.clone(),
                })
                .collect();

            if !remaining_candidates.is_empty() {
                let mut eligible_receipts: Vec<TextLinkReceipt> = Vec::new();
                {
                    let mut stmt = conn
                        .prepare(
                            "SELECT id, client_request_id, text, status, error_json, created_at \
                             FROM live_session_input_receipts \
                             WHERE session_id = ?1 AND durable_event_id IS NULL \
                               AND status IN ('delivered', 'delivering', 'failed') \
                             ORDER BY created_at ASC, id ASC",
                        )
                        .map_err(StoreError::from)?;
                    let rows = stmt
                        .query_map([session_id], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, Option<String>>(5)?,
                            ))
                        })
                        .map_err(StoreError::from)?;
                    for r in rows {
                        let (rid, crid, text, status, err_json, created_raw) =
                            r.map_err(StoreError::from)?;
                        if status == "failed"
                            && !delivery_was_unknown(&status, err_json.as_deref())
                        {
                            continue;
                        }
                        eligible_receipts.push(TextLinkReceipt {
                            receipt_id: rid,
                            client_request_id: crid,
                            text,
                            created_at: created_raw.as_deref().and_then(parse_sqlite_utc),
                        });
                    }
                }

                let text_links =
                    resolve_unambiguous_text_links(&eligible_receipts, &remaining_candidates);
                for link in text_links {
                    conn.execute(
                        "UPDATE live_session_input_receipts \
                         SET durable_event_id = ?1, status = 'delivered', \
                             error_json = NULL, updated_at = ?2 \
                         WHERE id = ?3",
                        params![link.durable_event_id, obs_ts, link.receipt_id],
                    )
                    .map_err(StoreError::from)?;
                    taken.insert(link.durable_event_id.clone());
                    linked.push(json!({
                        "receipt_id": link.receipt_id,
                        "client_request_id": link.client_request_id,
                        "durable_event_id": link.durable_event_id,
                    }));
                }
            }

            // 3. Fill durable_event_at for all candidates that are now linked.
            for cand in candidates.iter().filter(|cand| taken.contains(&cand.event_id)) {
                let at_ts = format_sqlite_naive_utc(cand.timestamp);
                conn.execute(
                    "UPDATE live_session_input_receipts \
                     SET durable_event_at = ?1 \
                     WHERE session_id = ?2 AND durable_event_id = ?3 \
                       AND durable_event_at IS NULL",
                    params![at_ts, session_id, cand.event_id],
                )
                .map_err(StoreError::from)?;
            }

            let commit_seq = if !linked.is_empty() {
                let cseq = CatalogWriteStore::advance_commit_seq(conn, observed_at)?;
                advance_transcript_revision(conn, &[session_id.to_string()], cseq)?;
                cseq
            } else {
                CatalogWriteStore::current_commit_seq(conn)?
            };
            Ok(json!({
                "linked": linked,
                "commit_seq": commit_seq.to_string(),
            }))
    }
}

impl CatalogReadStore {
    pub fn list_input_attachments(
        &self,
        owner_id: i64,
        session_id: &str,
        input_receipt_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(Utc::now());
        self.with_snapshot(deadline_mono_ns, |conn| {
            let q = format!(
                "SELECT {ATTACHMENT_COLS} FROM live_session_input_attachments \
                 WHERE input_receipt_id = ?1 AND owner_id = ?2 AND session_id = ?3 \
                   AND expires_at > ?4 \
                 ORDER BY created_at ASC, id ASC"
            );
            let mut out = Vec::new();
            {
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![input_receipt_id, owner_id, session_id, obs_ts], attachment_dto)
                    .map_err(StoreError::from)?;
                for r in rows {
                    out.push(r.map_err(StoreError::from)?);
                }
            }
            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "attachments": out,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn read_input_attachment(
        &self,
        owner_id: i64,
        session_id: &str,
        input_receipt_id: &str,
        attachment_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(Utc::now());
        self.with_snapshot(deadline_mono_ns, |conn| {
            let q = format!(
                "SELECT {ATTACHMENT_COLS} FROM live_session_input_attachments \
                 WHERE id = ?1 AND input_receipt_id = ?2 AND owner_id = ?3 \
                   AND session_id = ?4 AND expires_at > ?5 LIMIT 1"
            );
            let row = conn
                .query_row(
                    &q,
                    params![attachment_id, input_receipt_id, owner_id, session_id, obs_ts],
                    attachment_dto,
                )
                .optional()
                .map_err(StoreError::from)?;
            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": row.is_some(),
                "attachment": row.unwrap_or(Value::Null),
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn export_session_inputs(
        &self,
        owner_id: i64,
        session_id: &str,
        after: Option<(DateTime<Utc>, String)>,
        limit: usize,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let fetch_limit = (limit + 1) as i64;
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut rows_out: Vec<(String, Value)> = Vec::new();
            if let Some((after_dt, ref after_id)) = after {
                let after_ts = format_sqlite_naive_utc(after_dt);
                let q = format!(
                    "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
                     WHERE r.session_id = ?1 AND r.owner_id = ?2 \
                       AND (r.created_at > ?3 OR (r.created_at = ?3 AND r.id > ?4)) \
                     ORDER BY r.created_at ASC, r.id ASC \
                     LIMIT ?5"
                );
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(
                        params![session_id, owner_id, after_ts, after_id, fetch_limit],
                        |r| Ok((r.get::<_, String>("id")?, receipt_dto(r, Value::Null, json!([]))?)),
                    )
                    .map_err(StoreError::from)?;
                for r in rows {
                    rows_out.push(r.map_err(StoreError::from)?);
                }
            } else {
                let q = format!(
                    "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
                     WHERE r.session_id = ?1 AND r.owner_id = ?2 \
                     ORDER BY r.created_at ASC, r.id ASC \
                     LIMIT ?3"
                );
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, owner_id, fetch_limit], |r| {
                        Ok((r.get::<_, String>("id")?, receipt_dto(r, Value::Null, json!([]))?))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    rows_out.push(r.map_err(StoreError::from)?);
                }
            }

            let has_more = rows_out.len() > limit;
            rows_out.truncate(limit);

            let mut att_map: HashMap<String, Vec<Value>> = HashMap::new();
            if !rows_out.is_empty() {
                let ph: String = (0..rows_out.len())
                    .map(|i| format!("?{}", i + 3))
                    .collect::<Vec<_>>()
                    .join(", ");
                let aq = format!(
                    "SELECT {ATTACHMENT_COLS} FROM live_session_input_attachments \
                     WHERE session_id = ?1 AND owner_id = ?2 AND input_receipt_id IN ({ph}) \
                     ORDER BY created_at ASC, id ASC"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(rows_out.len() + 2);
                binds.push(&session_id);
                binds.push(&owner_id);
                for (rid, _) in &rows_out {
                    binds.push(rid);
                }
                let mut astmt = conn.prepare(&aq).map_err(StoreError::from)?;
                let arows = astmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        Ok((r.get::<_, String>("input_receipt_id")?, attachment_dto(r)?))
                    })
                    .map_err(StoreError::from)?;
                for ar in arows {
                    let (rid, adto) = ar.map_err(StoreError::from)?;
                    att_map.entry(rid).or_default().push(adto);
                }
            }

            let receipts: Vec<Value> = rows_out
                .into_iter()
                .map(|(rid, mut dto)| {
                    if let Some(obj) = dto.as_object_mut() {
                        obj.insert(
                            "attachments".into(),
                            Value::Array(att_map.remove(&rid).unwrap_or_default()),
                        );
                    }
                    dto
                })
                .collect();

            Ok(json!({
                "receipts": receipts,
                "has_more": has_more,
            }))
        })
    }

    pub fn read_input_receipt(
        &self,
        owner_id: i64,
        session_id: &str,
        client_request_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let client_key = client_request_id.trim();
        let observed_at = Utc::now();
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = Self::current_commit_seq(conn)?;
            if client_key.is_empty() {
                return Ok(json!({
                    "found": false,
                    "receipt": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            }
            let rid: Option<String> = conn
                .query_row(
                    "SELECT id FROM live_session_input_receipts \
                     WHERE owner_id = ?1 AND session_id = ?2 AND client_request_id = ?3 \
                     LIMIT 1",
                    params![owner_id, session_id, client_key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some(rid) = rid else {
                return Ok(json!({
                    "found": false,
                    "receipt": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            };

            let Some(dto) = load_full_receipt_dto(conn, session_id, &rid, observed_at)? else {
                return Ok(json!({
                    "found": false,
                    "receipt": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            };

            Ok(json!({
                "found": true,
                "receipt": dto,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn list_recent_input_receipts(
        &self,
        session_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let failed_cutoff =
            format_sqlite_naive_utc(observed_at - Duration::seconds(RECENT_FAILED_WINDOW_SECS));
        let cancelled_cutoff =
            format_sqlite_naive_utc(observed_at - Duration::seconds(RECENT_CANCELLED_WINDOW_SECS));
        let delivered_cutoff =
            format_sqlite_naive_utc(observed_at - Duration::seconds(RECENT_DELIVERED_WINDOW_SECS));
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut rows_by_id: HashMap<String, (Option<DateTime<Utc>>, i64, String, Value)> =
                HashMap::new();
            let q1 = format!(
                "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
                 WHERE r.session_id = ?1 \
                   AND ( \
                       r.status = 'queued' \
                       OR r.status = 'delivering' \
                       OR (r.status = 'failed' AND r.updated_at >= ?2) \
                       OR (r.status = 'cancelled' AND r.updated_at >= ?4 \
                           AND r.id IN ( \
                               SELECT receipt_id FROM live_console_turns \
                               WHERE session_id = ?1 AND state = 'cancelled' \
                                 AND receipt_id IS NOT NULL \
                           )) \
                       OR (r.status = 'delivered' AND r.updated_at >= ?3) \
                       OR r.id IN ( \
                           SELECT receipt_id FROM live_console_turns \
                           WHERE session_id = ?1 \
                             AND state IN ('queued', 'starting', 'active', 'draining') \
                             AND receipt_id IS NOT NULL \
                       ) \
                       OR r.origin = 'longhouse' \
                   ) \
                 ORDER BY r.created_at ASC, r.id ASC"
            );
            {
                let mut stmt = conn.prepare(&q1).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, failed_cutoff, delivered_cutoff, cancelled_cutoff], |r| {
                        let rid: String = r.get("id")?;
                        let oid: i64 = r.get("owner_id")?;
                        let origin = served_origin(r)?;
                        let created_raw: Option<String> = r.get("created_at")?;
                        let created_dt = created_raw.as_deref().and_then(parse_sqlite_utc);
                        let dto = receipt_dto(r, Value::Null, json!([]))?;
                        Ok((rid, created_dt, oid, origin, dto))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (rid, cdt, oid, origin, dto) = r.map_err(StoreError::from)?;
                    rows_by_id.insert(rid, (cdt, oid, origin, dto));
                }
            }

            // A new parser can link the send before its history is ready to serve.
            // Keep the input row until the source is visible. Only the recent-read
            // DTO changes, so the durable link and its attachments survive promotion.
            let q2 = format!(
                "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
                 WHERE r.session_id = ?1 \
                   AND r.status = 'delivered' \
                   AND (r.durable_event_id IS NULL OR r.durable_event_id IN (
                       SELECT json_extract(t.value, '$.event_id')
                       FROM render_generations g JOIN sessions s ON s.session_id = g.session_id
                       CROSS JOIN render_objects o ON o.generation_id = g.generation_id
                       CROSS JOIN json_each(o.user_turns) t
                       WHERE g.session_id = ?1 AND g.state = 'pending'
                         AND o.retired_at IS NULL AND o.user_messages > 0
                         AND NOT EXISTS (
                             SELECT 1 FROM render_objects live
                             WHERE live.generation_id = s.current_render_generation
                               AND live.source_envelope_id = o.source_envelope_id
                               AND live.retired_at IS NULL AND live.user_messages > 0
                         )
                   )) \
                   AND (r.origin IS NULL OR r.origin IN ('user', 'automation')) \
                   AND r.id NOT IN ( \
                       SELECT receipt_id FROM live_console_turns \
                       WHERE session_id = ?1 AND origin = 'wake' AND receipt_id IS NOT NULL \
                   ) \
                 ORDER BY r.created_at DESC, r.id DESC \
                 LIMIT ?2"
            );
            {
                let mut stmt = conn.prepare(&q2).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, UNLINKED_DELIVERED_HISTORY_LIMIT], |r| {
                        let rid: String = r.get("id")?;
                        let oid: i64 = r.get("owner_id")?;
                        let origin = served_origin(r)?;
                        let created_raw: Option<String> = r.get("created_at")?;
                        let created_dt = created_raw.as_deref().and_then(parse_sqlite_utc);
                        let mut dto = receipt_dto(r, Value::Null, json!([]))?;
                        dto["durable_event_id"] = Value::Null;
                        dto["durable_event_at"] = Value::Null;
                        Ok((rid, created_dt, oid, origin, dto))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (rid, cdt, oid, origin, dto) = r.map_err(StoreError::from)?;
                    rows_by_id.insert(rid, (cdt, oid, origin, dto));
                }
            }

            let mut ordered: Vec<(String, Option<DateTime<Utc>>, i64, String, Value)> = rows_by_id
                .into_iter()
                .map(|(rid, (cdt, oid, origin, dto))| (rid, cdt, oid, origin, dto))
                .collect();
            ordered.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));

            let mut turns_by_receipt: HashMap<String, TurnBrief> = HashMap::new();
            for chunk in ordered.chunks(500) {
                let ph: String = (1..=chunk.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let tq = format!(
                    "SELECT t.id, t.receipt_id, t.thread_id, t.run_id, t.state, t.updated_at, \
                            t.terminal_at, r.started_at, t.transcript_started_at \
                     FROM live_console_turns t \
                     LEFT JOIN live_session_runs r ON r.id = t.run_id \
                     WHERE t.receipt_id IN ({ph})"
                );
                let mut stmt = conn.prepare(&tq).map_err(StoreError::from)?;
                let rids: Vec<&str> = chunk.iter().map(|(rid, _, _, _, _)| rid.as_str()).collect();
                let trows = stmt
                    .query_map(rusqlite::params_from_iter(rids), |r| {
                        let rec_id: String = r.get(1)?;
                        let upd: Option<String> = r.get(5)?;
                        let term: Option<String> = r.get(6)?;
                        let started: Option<String> = r.get(7)?;
                        let transcript_started: Option<String> = r.get(8)?;
                        Ok((
                            rec_id,
                            TurnBrief {
                                id: r.get(0)?,
                                thread_id: r.get(2)?,
                                run_id: r.get(3)?,
                                state: r.get(4)?,
                                updated_at: upd.as_deref().and_then(parse_sqlite_utc),
                                terminal_at: term.as_deref().and_then(parse_sqlite_utc),
                                started_at: started.as_deref().and_then(parse_sqlite_utc),
                                transcript_started_at: transcript_started
                                    .as_deref()
                                    .and_then(parse_sqlite_utc),
                            },
                        ))
                    })
                    .map_err(StoreError::from)?;
                for tr in trows {
                    let (rec_id, tb) = tr.map_err(StoreError::from)?;
                    turns_by_receipt.insert(rec_id, tb);
                }
            }

            let all_turns: Vec<TurnBrief> = turns_by_receipt.values().cloned().collect();
            let reporting = console_turns_with_reporting_run(conn, &all_turns, observed_at)?;

            let receipt_owners: Vec<(String, i64)> = ordered
                .iter()
                .map(|(rid, _, oid, _, _)| (rid.clone(), *oid))
                .collect();
            let mut att_map =
                load_attachment_summaries_by_receipt(conn, session_id, &receipt_owners)?;

            let queued_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM live_session_input_receipts \
                     WHERE session_id = ?1 AND status = 'queued'",
                    [session_id],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;

            for (rid, _, _, _, dto) in &mut ordered {
                if dto["intent"] == "steer"
                    && dto["status"] == "delivered"
                    && dto["durable_event_id"].is_null()
                {
                    dto["steer_closed_at"] = enc_opt_ts(steer_closed_at(conn, rid)?);
                }
            }

            let receipts: Vec<Value> = ordered
                .into_iter()
                .map(|(rid, _, _, origin, mut dto)| {
                    if let Some(obj) = dto.as_object_mut() {
                        if let Some(t) = turns_by_receipt.get(&rid) {
                            obj.insert(
                                "turn".into(),
                                turn_identity_json(t, &origin, observed_at, &reporting),
                            );
                        }
                        obj.insert(
                            "attachments".into(),
                            Value::Array(att_map.remove(&rid).unwrap_or_default()),
                        );
                    }
                    dto
                })
                .collect();

            let cseq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "receipts": receipts,
                "queued_count": queued_count,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    /// The receipts linked to these transcript events: where each Longhouse
    /// send on a page of the transcript came from, with its attachments. That
    /// is a lasting fact about the row, so unlike the recent list this has no
    /// time window. Per event, receipts come oldest first.
    pub fn list_input_receipts_for_events(
        &self,
        session_id: &str,
        event_ids: &[String],
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut rows: Vec<(String, i64, Value)> = Vec::new();
            for chunk in event_ids.chunks(500) {
                let ph: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT {RECEIPT_COLS} FROM live_session_input_receipts r \
                     WHERE r.session_id = ?1 AND r.durable_event_id IN ({ph}) \
                     ORDER BY r.created_at ASC, r.id ASC"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
                binds.push(&session_id);
                for event_id in chunk {
                    binds.push(event_id);
                }
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let found = stmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        Ok((
                            r.get::<_, String>("id")?,
                            r.get::<_, i64>("owner_id")?,
                            receipt_dto(r, Value::Null, json!([]))?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for row in found {
                    rows.push(row.map_err(StoreError::from)?);
                }
            }
            let owners: Vec<(String, i64)> = rows
                .iter()
                .map(|(rid, oid, _)| (rid.clone(), *oid))
                .collect();
            let mut attachments = load_attachment_summaries_by_receipt(conn, session_id, &owners)?;
            let receipts: Vec<Value> = rows
                .into_iter()
                .map(|(rid, _, mut dto)| {
                    dto["attachments"] = Value::Array(attachments.remove(&rid).unwrap_or_default());
                    dto
                })
                .collect();
            Ok(json!({ "receipts": receipts }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    #[test]
    fn origins_for_events_reach_back_past_the_recent_window() {
        let dir = std::env::temp_dir().join(format!("lh-input-origins-{}", Uuid::new_v4()));
        let db = dir.join("live.db");
        crate::schema::initialize_catalog_schema(&db).unwrap();
        let session = Uuid::new_v4().to_string();
        let other_session = Uuid::new_v4().to_string();
        let long_ago = format_sqlite_naive_utc(Utc::now() - Duration::hours(3));
        {
            let conn = Connection::open(&db).unwrap();
            let receipt = |id: &str, session: &str, event: Option<&str>| {
                conn.execute(
                    "INSERT INTO live_session_input_receipts \
                     (id, owner_id, session_id, provider, text, intent, status, \
                      client_request_id, durable_event_id, origin, created_at, updated_at) \
                     VALUES (?1, 1, ?2, 'codex', 'look at this', 'auto', 'delivered', \
                             ?3, ?4, 'user', ?5, ?5)",
                    params![id, session, format!("req-{id}"), event, long_ago],
                )
                .unwrap();
            };
            receipt("linked", &session, Some("event-1"));
            receipt("unlinked", &session, None);
            receipt("elsewhere", &other_session, Some("event-1"));
            conn.execute(
                "INSERT INTO live_session_input_attachments \
                 (id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, \
                  blob_path, original_filename, created_at, expires_at) \
                 VALUES ('att-1', 'linked', 1, ?1, 'image/png', 42, ?2, 'blobs/a', 'photo.png', ?3, ?3)",
                params![session, "a".repeat(64), long_ago],
            )
            .unwrap();
        }
        let store = CatalogReadStore::open_readonly(db).unwrap();

        // Three hours after delivery the recent list has let it go...
        let recent = store.list_recent_input_receipts(&session, None).unwrap();
        assert!(recent["receipts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["id"] != "linked"));

        // ...but the row it became still knows where it came from.
        let found = store
            .list_input_receipts_for_events(
                &session,
                &["event-1".to_string(), "event-2".to_string()],
                None,
            )
            .unwrap();
        let receipts = found["receipts"].as_array().unwrap();
        assert_eq!(receipts.len(), 1, "{found}");
        assert_eq!(receipts[0]["id"], "linked");
        assert_eq!(receipts[0]["client_request_id"], "req-linked");
        assert_eq!(receipts[0]["attachments"][0]["mime_type"], "image/png");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_steer_closes_when_its_turn_ends_or_a_later_message_is_read() {
        let dir = std::env::temp_dir().join(format!("lh-steer-closed-{}", Uuid::new_v4()));
        let db = dir.join("live.db");
        crate::schema::initialize_catalog_schema(&db).unwrap();
        let start = Utc::now().with_nanosecond(0).unwrap() - Duration::minutes(30);
        let at = |second: i64| format_sqlite_naive_utc(start + Duration::seconds(second));
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let send = |id: &str, session: &str, intent: &str, command: Option<&str>, event: Option<&str>, second: i64| {
            conn.execute(
                "INSERT INTO live_session_input_receipts \
                 (id, owner_id, session_id, provider, text, intent, status, client_request_id, \
                  control_command_id, durable_event_id, origin, created_at, updated_at) \
                 VALUES (?1, 1, ?2, 'omp', ?1, ?3, 'delivered', ?1, ?4, ?5, 'user', ?6, ?6)",
                params![id, session, intent, command, event, at(second)],
            )
            .unwrap();
        };
        let store = CatalogReadStore::open_readonly(db.clone()).unwrap();
        let closed = |session: &str, id: &str| {
            let recent = store.list_recent_input_receipts(session, None).unwrap();
            let row = recent["receipts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["id"] == id)
                .unwrap()
                .clone();
            row["steer_closed_at"]
                .as_str()
                .map(|raw| (DateTime::parse_from_rfc3339(raw).unwrap().with_timezone(&Utc) - start).num_seconds())
        };

        // Console: open while its run is, however much the session writes.
        conn.execute(
            "INSERT INTO live_session_runs (id, thread_id, provider, host_id, launch_origin, started_at) \
             VALUES ('run-1', 't', 'omp', 'cinder', 'console', ?1)",
            [at(0)],
        )
        .unwrap();
        send("console", "s1", "steer", Some("run-1:steer:console"), None, 46);
        assert_eq!(closed("s1", "console"), None);
        conn.execute("UPDATE live_session_runs SET ended_at = ?1 WHERE id = 'run-1'", [at(300)])
            .unwrap();
        // Below the rows the turn's end is still bringing.
        assert_eq!(closed("s1", "console"), Some(300 + TURN_END_ROWS_GRACE_SECS));
        // Never below the message that came next.
        send("next", "s1", "auto", None, None, 302);
        assert_eq!(closed("s1", "console"), Some(302));

        // Helm, with no run on the command: a later message has to be read, not only sent.
        send("helm", "s2", "steer", None, None, 10);
        send("later", "s2", "steer", None, None, 20);
        assert_eq!(closed("s2", "helm"), None);
        conn.execute("UPDATE live_session_input_receipts SET durable_event_id = 'e1' WHERE id = 'later'", [])
            .unwrap();
        assert_eq!(closed("s2", "helm"), Some(20));

        // Helm, alone: the turn's end.
        send("alone", "s3", "steer", None, None, 10);
        for (id, second) in [(1, 5), (2, 40)] {
            conn.execute(
                "INSERT INTO session_provider_facts \
                 (id, session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at) \
                 VALUES (?1, 's3', 'turn.end', ?2, 'e', ?1, '{}', 1, ?2)",
                params![id, at(second)],
            )
            .unwrap();
        }
        assert_eq!(closed("s3", "alone"), Some(40 + TURN_END_ROWS_GRACE_SECS));
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delivered_command_keeps_the_providers_answer_on_its_receipt() {
        let dir = std::env::temp_dir().join(format!("lh-input-command-{}", Uuid::new_v4()));
        let db = dir.join("live.db");
        crate::schema::initialize_catalog_schema(&db).unwrap();
        let session = Uuid::new_v4().to_string();
        {
            let conn = Connection::open(&db).unwrap();
            let now = format_sqlite_naive_utc(Utc::now());
            conn.execute(
                "INSERT INTO live_session_input_receipts \
                 (id, owner_id, session_id, provider, text, intent, status, \
                  client_request_id, delivery_request_id, origin, created_at, updated_at) \
                 VALUES ('cmd', 1, ?1, 'codex', '/goal clear', 'auto', 'delivering', \
                         'req-cmd', 'drain-1', 'user', ?2, ?2)",
                params![session, now],
            )
            .unwrap();
        }
        let mut writer = CatalogWriteStore::open(&db, None).unwrap();
        let answer = r#"{"name":"goal","ran":true,"turn_started":false}"#;
        let done = writer
            .finish_queued_input("cmd", "drain-1", "delivered", None, None, Some(answer))
            .unwrap();
        assert_eq!(done["receipt"]["command"]["name"], "goal", "{done}");
        assert_eq!(done["receipt"]["command"]["ran"], true);
        assert_eq!(done["receipt"]["command"]["turn_started"], false);

        // A repeat finish that carries no answer keeps the one stored.
        writer
            .finish_queued_input("cmd", "drain-1", "delivered", None, None, None)
            .unwrap();
        let store = CatalogReadStore::open_readonly(db).unwrap();
        let recent = store.list_recent_input_receipts(&session, None).unwrap();
        assert_eq!(recent["receipts"][0]["command"]["ran"], true, "{recent}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receipt_turn_identity_carries_its_own_start_time() {
        let at = DateTime::parse_from_rfc3339("2026-12-16T04:35:53Z")
            .unwrap()
            .with_timezone(&Utc);
        let brief = TurnBrief {
            id: "turn-1".to_string(),
            thread_id: "thread-1".to_string(),
            run_id: Some("run-1".to_string()),
            state: "active".to_string(),
            updated_at: Some(at),
            terminal_at: None,
            started_at: Some(at),
            transcript_started_at: Some(at),
        };
        let value = turn_identity_json(&brief, "user", at, &HashSet::new());
        assert_eq!(value["started_at"], "2026-12-16T04:35:53+00:00");
        assert_eq!(value["transcript_started_at"], "2026-12-16T04:35:53+00:00");
        assert_eq!(value["state"], "active");
    }
}
