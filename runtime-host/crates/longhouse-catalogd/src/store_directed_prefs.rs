//! Fail-closed session ownership, session preferences, and directed input store methods.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::{
    encode_sqlite_datetime, format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::store::{CatalogReadStore, StoreError};
use crate::store_input_admission::{live_work, live_work_message, refuse_automated_input};
use crate::writer_runtime::CatalogWriteStore;

const INPUT_RECEIPT_SELECT_COLS: &str = "\
    id, owner_id, session_id, provider, text, intent, status, client_request_id, \
    origin, payload_digest, archive_session_input_id, durable_event_id, durable_event_at, \
    delivery_request_id, error_json, command_json, created_at, updated_at";

const DIRECTED_INPUT_SELECT_COLS: &str = "\
    id, owner_id, source_session_id, target_session_id, body, reply_to_id, \
    client_request_id, input_receipt_id, created_at";

// Keep owner IDs as text through authorization. A non-null live or storage
// owner is authoritative even when it isn't a canonical numeric user id.
// COALESCE skips launch history and outbox JSON when an earlier source wins.
const SESSION_OWNERS: &str = "
    SELECT req.value, COALESCE(
        (SELECT owner_id FROM live_sessions WHERE session_id = req.value),
        (SELECT owner_id FROM sessions WHERE session_id = req.value),
        (SELECT min(owner_id) FROM (
            SELECT DISTINCT owner_id FROM live_session_launch_attempts
            WHERE session_id = req.value AND typeof(owner_id) IN ('integer','text')
              AND owner_id != '' LIMIT 2
        ) HAVING count(*) = 1),
        CASE WHEN (SELECT origin_kind FROM live_session_catalog WHERE session_id = req.value) = 'console'
            THEN (SELECT json_extract(payload_json, '$.session.owner_id')
                  FROM live_archive_outbox
                  WHERE idempotency_key = 'console_session_create.v1:' || req.value)
        END
    )
    FROM json_each(?1) req";

pub(crate) fn resolve_session_owners(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, String>, StoreError> {
    let ids = serde_json::to_string(session_ids).map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let mut stmt = conn.prepare_cached(SESSION_OWNERS)?;
    let mut rows = stmt.query([ids])?;
    let mut owners = HashMap::new();
    while let Some(row) = rows.next()? {
        let owner = match row.get_ref(1)? {
            rusqlite::types::ValueRef::Integer(id) => id.to_string(),
            rusqlite::types::ValueRef::Text(text) => String::from_utf8_lossy(text).into_owned(),
            _ => continue,
        };
        owners.insert(row.get(0)?, owner);
    }
    Ok(owners)
}

pub fn resolve_session_owner_id(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<String>, StoreError> {
    Ok(resolve_session_owners(conn, &[session_id.to_owned()])?.remove(session_id))
}

pub(crate) fn owner_is_active(conn: &Connection, owner_id: i64) -> Result<bool, StoreError> {
    Ok(conn
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1 AND is_active = 1)")?
        .query_row([owner_id], |r| r.get(0))?)
}

pub fn session_explicitly_belongs_to_owner(
    conn: &Connection,
    session_id: &str,
    owner_id: i64,
) -> Result<bool, StoreError> {
    Ok(owner_is_active(conn, owner_id)?
        && resolve_session_owner_id(conn, session_id)?.as_deref() == Some(&owner_id.to_string()))
}

fn input_receipt_dto(row: &Row<'_>) -> rusqlite::Result<Value> {
    let origin = crate::store_input_admission::served_origin(row)?;
    let durable_event_at: Option<String> = row.get("durable_event_at")?;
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
        "client_request_id": row.get::<_, String>("client_request_id")?,
        "origin": origin,
        "payload_digest": row.get::<_, Option<String>>("payload_digest")?,
        "archive_session_input_id": row.get::<_, Option<i64>>("archive_session_input_id")?,
        "durable_event_id": row.get::<_, Option<String>>("durable_event_id")?,
        "durable_event_at": encode_sqlite_datetime(durable_event_at.as_deref()),
        "delivery_request_id": row.get::<_, Option<String>>("delivery_request_id")?,
        "error_json": row.get::<_, Option<String>>("error_json")?,
        "command": crate::store_inputs::receipt_command(row)?,
        "turn": Value::Null,
        "attachments": [],
        "created_at": encode_sqlite_datetime(created_at.as_deref()),
        "updated_at": encode_sqlite_datetime(updated_at.as_deref()),
    }))
}

struct DirectedInputRow {
    id: i64,
    source_session_id: String,
    target_session_id: String,
    body: String,
    reply_to_id: Option<i64>,
    client_request_id: String,
    input_receipt_id: Option<String>,
    created_at: Option<String>,
}

fn read_directed_input_row(row: &Row<'_>) -> rusqlite::Result<DirectedInputRow> {
    Ok(DirectedInputRow {
        id: row.get("id")?,
        source_session_id: row.get("source_session_id")?,
        target_session_id: row.get("target_session_id")?,
        body: row.get("body")?,
        reply_to_id: row.get("reply_to_id")?,
        client_request_id: row.get("client_request_id")?,
        input_receipt_id: row.get("input_receipt_id")?,
        created_at: row.get("created_at")?,
    })
}

fn directed_input_dto(row: &DirectedInputRow, receipt: Option<Value>) -> Value {
    json!({
        "id": row.id,
        "source_session_id": row.source_session_id,
        "target_session_id": row.target_session_id,
        "text": row.body,
        "reply_to_id": row.reply_to_id,
        "client_request_id": row.client_request_id,
        "created_at": encode_sqlite_datetime(row.created_at.as_deref()),
        "input_receipt": receipt.unwrap_or(Value::Null),
    })
}

fn load_receipt_by_id(conn: &Connection, receipt_id: &str) -> Result<Option<Value>, StoreError> {
    let sql = format!(
        "SELECT {INPUT_RECEIPT_SELECT_COLS} FROM live_session_input_receipts WHERE id = ?1 LIMIT 1"
    );
    conn.query_row(&sql, [receipt_id], input_receipt_dto)
        .optional()
        .map_err(StoreError::from)
}

impl CatalogReadStore {
    pub fn list_directed_inputs(
        &self,
        owner_id: i64,
        session_id: &str,
        direction: &str,
        after_id: i64,
        limit: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let bounded_limit = limit.clamp(1, 200);
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            if !session_explicitly_belongs_to_owner(conn, session_id, owner_id)? {
                return Ok(json!({
                    "found": false,
                    "directed_inputs": [],
                    "commit_seq": cseq.to_string(),
                }));
            }

            let dir_clause = match direction {
                "inbound" => "target_session_id = ?3",
                "outbound" => "source_session_id = ?3",
                _ => "(target_session_id = ?3 OR source_session_id = ?3)",
            };
            let sql = format!(
                "SELECT {DIRECTED_INPUT_SELECT_COLS} FROM directed_inputs \
                 WHERE owner_id = ?1 AND id > ?2 AND {dir_clause} \
                 ORDER BY id ASC LIMIT ?4"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows: Vec<DirectedInputRow> = stmt
                .query_map(
                    params![owner_id, after_id, session_id, bounded_limit],
                    read_directed_input_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;

            let receipt_ids: Vec<String> = rows
                .iter()
                .filter_map(|r| r.input_receipt_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let mut receipts: HashMap<String, Value> = HashMap::new();
            if !receipt_ids.is_empty() {
                let ph: String = (0..receipt_ids.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let rq = format!(
                    "SELECT {INPUT_RECEIPT_SELECT_COLS} FROM live_session_input_receipts WHERE id IN ({ph})"
                );
                let mut rstmt = conn.prepare(&rq)?;
                let rrows = rstmt.query_map(rusqlite::params_from_iter(receipt_ids.iter()), |r| {
                    Ok((r.get::<_, String>("id")?, input_receipt_dto(r)?))
                })?;
                for item in rrows {
                    let (rid, dto) = item?;
                    receipts.insert(rid, dto);
                }
            }

            let next_cursor = rows.last().map(|r| r.id).unwrap_or(after_id);
            let dtos: Vec<Value> = rows
                .iter()
                .map(|r| {
                    let rec = r
                        .input_receipt_id
                        .as_deref()
                        .and_then(|rid| receipts.get(rid).cloned());
                    directed_input_dto(r, rec)
                })
                .collect();

            Ok(json!({
                "found": true,
                "directed_inputs": dtos,
                "next_cursor": next_cursor,
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn read_directed_input(
        &self,
        owner_id: i64,
        directed_input_id: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            let sql = format!(
                "SELECT {DIRECTED_INPUT_SELECT_COLS} FROM directed_inputs \
                 WHERE id = ?1 AND owner_id = ?2 LIMIT 1"
            );
            let row = conn
                .query_row(&sql, params![directed_input_id, owner_id], read_directed_input_row)
                .optional()?;
            let Some(r) = row else {
                return Ok(json!({
                    "found": false,
                    "commit_seq": cseq.to_string(),
                }));
            };
            let receipt = match r.input_receipt_id.as_deref() {
                Some(rid) => load_receipt_by_id(conn, rid)?,
                None => None,
            };
            Ok(json!({
                "found": true,
                "directed_input": directed_input_dto(&r, receipt),
                "commit_seq": cseq.to_string(),
            }))
        })
    }
}

impl CatalogWriteStore {
    #[allow(clippy::too_many_arguments)]
    pub fn create_directed_input(
        &mut self,
        owner_id: i64,
        source_session_id: &str,
        target_session_id: &str,
        text: &str,
        reply_to_id: Option<i64>,
        client_request_id: &str,
        created_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let created_ts = format_sqlite_naive_utc(created_at);
        self.with_write_tx(|conn| {
            let sel = format!(
                "SELECT {DIRECTED_INPUT_SELECT_COLS} FROM directed_inputs \
                 WHERE owner_id = ?1 AND source_session_id = ?2 AND client_request_id = ?3 LIMIT 1"
            );
            let existing = conn
                .query_row(
                    &sel,
                    params![owner_id, source_session_id, client_request_id],
                    read_directed_input_row,
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some(ex) = existing {
                let exact = ex.target_session_id == target_session_id
                    && ex.body == text
                    && ex.reply_to_id == reply_to_id;
                let receipt = if exact {
                    match ex.input_receipt_id.as_deref() {
                        Some(rid) => load_receipt_by_id(conn, rid)?,
                        None => None,
                    }
                } else {
                    None
                };
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "idempotency_conflict": !exact,
                    "directed_input": if exact { directed_input_dto(&ex, receipt) } else { Value::Null },
                    "commit_seq": cseq.to_string(),
                }));
            }

            if source_session_id == target_session_id {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "invalid": "same_session", "commit_seq": cseq.to_string() }));
            }
            if !session_explicitly_belongs_to_owner(conn, source_session_id, owner_id)? {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "not_found": "source", "commit_seq": cseq.to_string() }));
            }
            if !session_explicitly_belongs_to_owner(conn, target_session_id, owner_id)? {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "not_found": "target", "commit_seq": cseq.to_string() }));
            }
            if let Some(rid) = reply_to_id {
                let parent = conn
                    .query_row(
                        "SELECT source_session_id, target_session_id FROM directed_inputs \
                         WHERE id = ?1 AND owner_id = ?2 LIMIT 1",
                        params![rid, owner_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((p_src, p_tgt)) = parent else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "not_found": "reply", "commit_seq": cseq.to_string() }));
                };
                if p_tgt != source_session_id || p_src != target_session_id {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "invalid": "reply_direction",
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            // Refused here, an agent's message is not stored at all: the sender
            // gets the reason and nothing waits for the target. Its receipt is
            // admitted by the same rule when it is delivered.
            if let Some(refusal) = refuse_automated_input(conn, target_session_id, Utc::now())? {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "created": false,
                    "idempotency_conflict": false,
                    "blocked": refusal.to_json(),
                    "directed_input": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let new_id: i64 = conn
                .query_row(
                    "INSERT INTO directed_inputs \
                     (owner_id, source_session_id, target_session_id, body, reply_to_id, client_request_id, created_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
                    params![
                        owner_id,
                        source_session_id,
                        target_session_id,
                        text,
                        reply_to_id,
                        client_request_id,
                        created_ts,
                    ],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, created_at)?;
            let q = format!("SELECT {DIRECTED_INPUT_SELECT_COLS} FROM directed_inputs WHERE id = ?1");
            let row = conn
                .query_row(&q, [new_id], read_directed_input_row)
                .map_err(StoreError::from)?;
            Ok(json!({
                "created": true,
                "idempotency_conflict": false,
                "directed_input": directed_input_dto(&row, None),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn link_directed_input_receipt(
        &mut self,
        owner_id: i64,
        directed_input_id: i64,
        input_receipt_id: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let q = format!(
                "SELECT {DIRECTED_INPUT_SELECT_COLS} FROM directed_inputs \
                 WHERE id = ?1 AND owner_id = ?2 LIMIT 1"
            );
            let existing = conn
                .query_row(&q, params![directed_input_id, owner_id], read_directed_input_row)
                .optional()
                .map_err(StoreError::from)?;
            let Some(mut row) = existing else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "not_found": "directed_input",
                    "commit_seq": cseq.to_string(),
                }));
            };

            let rq = format!(
                "SELECT {INPUT_RECEIPT_SELECT_COLS} FROM live_session_input_receipts \
                 WHERE id = ?1 AND owner_id = ?2 AND session_id = ?3 LIMIT 1"
            );
            let receipt = conn
                .query_row(
                    &rq,
                    params![input_receipt_id, owner_id, row.target_session_id],
                    input_receipt_dto,
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some(rec_dto) = receipt else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "not_found": "receipt",
                    "commit_seq": cseq.to_string(),
                }));
            };

            if let Some(ref cur_rid) = row.input_receipt_id {
                if cur_rid != input_receipt_id {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "conflict": true, "commit_seq": cseq.to_string() }));
                }
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "directed_input": directed_input_dto(&row, Some(rec_dto)),
                    "commit_seq": cseq.to_string(),
                }));
            }

            conn.execute(
                "UPDATE directed_inputs SET input_receipt_id = ?1 WHERE id = ?2",
                params![input_receipt_id, directed_input_id],
            )
            .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            row.input_receipt_id = Some(input_receipt_id.to_string());
            Ok(json!({
                "directed_input": directed_input_dto(&row, Some(rec_dto)),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// `user_hidden_from_timeline` is the owner's "Hide from timeline"
    /// preference and is separate from `hidden_from_default_timeline`, the
    /// producer/origin classification. Hiding changes neither `origin_kind`,
    /// launch provenance, raw objects nor `user_state`, and ingest never clears
    /// it; direct owner-authorized detail still opens. It is not archive (work
    /// organization) and not delete, so copy says "Hide from timeline".
    /// Default visibility needs both flags false.
    #[allow(clippy::too_many_arguments)]
    pub fn update_session_preferences(
        &mut self,
        session_id: &str,
        owner_id: i64,
        done: Option<bool>,
        done_through: Option<DateTime<Utc>>,
        expected_version: Option<&str>,
        notification_muted: Option<bool>,
        user_hidden_from_timeline: Option<bool>,
        observed_at: DateTime<Utc>,
        last_read_at: Option<DateTime<Utc>>,
        last_user_input_at: Option<DateTime<Utc>>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            if !session_explicitly_belongs_to_owner(conn, session_id, owner_id)? {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "preferences": Value::Null,
                    "commit_seq": cseq.to_string(),
                }));
            }

            // A lost response can leave a delayed retry racing a reopen or a new
            // result. Check the observed row inside the same transaction as Done.
            if let Some(version) = expected_version {
                let matches = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM live_session_catalog WHERE session_id = ?1 AND COALESCE(updated_at, 'initial') = ?2)",
                    params![session_id, version],
                    |row| row.get::<_, bool>(0),
                ).map_err(StoreError::from)?;
                if !matches {
                    return Ok(json!({"found": true, "version_changed": true}));
                }
            }
            // Done and the admission of new work commit in this one writer, so
            // whichever is first, the other sees it. Reopening (`done: false`)
            // is never refused.
            if done == Some(true) {
                let work = live_work(conn, session_id, observed_at)?;
                if !work.is_empty() {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "found": true,
                        "live_work": work,
                        "live_work_message": live_work_message(&work),
                        "preferences": Value::Null,
                        "updated": false,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            let current = conn
                .query_row(
                    "SELECT notification_muted, user_hidden_from_timeline, user_hidden_at, \
                            last_console_result_at, last_read_at, done_at, last_user_input_at \
                     FROM live_session_catalog WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<i64>>(0)?.unwrap_or(0) != 0,
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((
                cur_muted,
                cur_hidden,
                cur_hidden_at_s,
                cur_result_s,
                cur_read_s,
                cur_done_s,
                cur_input_s,
            )) = current
            else {
                // Fallback to sessions table when no live_session_catalog row exists.
                let storage_cur = conn
                    .query_row(
                        "SELECT notification_muted, user_hidden_from_timeline, last_user_input_at \
                         FROM sessions WHERE session_id = ?1 LIMIT 1",
                        [session_id],
                        |r| {
                            Ok((
                                r.get::<_, Option<i64>>(0)?.unwrap_or(0) != 0,
                                r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                                r.get::<_, Option<String>>(2)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((st_muted, st_hidden, st_input_s)) = storage_cur else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "found": false,
                        "preferences": Value::Null,
                        "commit_seq": cseq.to_string(),
                    }));
                };

                let st_input_dt = st_input_s.as_deref().and_then(parse_sqlite_utc);
                let mut changed = false;
                let next_muted = if let Some(m) = notification_muted {
                    changed = true;
                    m
                } else {
                    st_muted
                };
                let (next_hidden, next_hidden_at): (bool, Option<String>) =
                    if let Some(h) = user_hidden_from_timeline {
                        changed = true;
                        (h, if h { Some(obs_ts.clone()) } else { None })
                    } else {
                        (st_hidden, None)
                    };
                let next_input_dt = match (last_user_input_at, st_input_dt) {
                    (Some(req), None) => {
                        changed = true;
                        Some(req)
                    }
                    (Some(req), Some(cur)) if req > cur => {
                        changed = true;
                        Some(req)
                    }
                    (_, cur) => cur,
                };
                if changed {
                    let next_input_ts = next_input_dt.map(format_sqlite_naive_utc);
                    if user_hidden_from_timeline.is_some() {
                        conn.execute(
                            "UPDATE sessions \
                             SET notification_muted = ?1, user_hidden_from_timeline = ?2, \
                                 user_hidden_at = ?3, last_user_input_at = ?4, updated_at = ?5 \
                             WHERE session_id = ?6",
                            params![
                                i64::from(next_muted),
                                i64::from(next_hidden),
                                next_hidden_at,
                                next_input_ts,
                                obs_ts,
                                session_id,
                            ],
                        )
                        .map_err(StoreError::from)?;
                    } else {
                        conn.execute(
                            "UPDATE sessions \
                             SET notification_muted = ?1, last_user_input_at = ?2, updated_at = ?3 \
                             WHERE session_id = ?4",
                            params![i64::from(next_muted), next_input_ts, obs_ts, session_id],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
                let commit_seq = if changed {
                    Self::advance_commit_seq(conn, observed_at)?
                } else {
                    Self::current_commit_seq(conn)?
                };
                return Ok(json!({
                    "found": true,
                    "preferences": {
                        "notification_muted": next_muted,
                        "user_hidden_from_timeline": next_hidden,
                        "last_read_at": Value::Null,
                        "done_at": Value::Null,
                        "last_user_input_at": next_input_dt.map(format_python_utc_iso),
                    },
                    "updated": changed,
                    "commit_seq": commit_seq.to_string(),
                }));
            };

            let cur_result_dt = cur_result_s.as_deref().and_then(parse_sqlite_utc);
            if let (Some(req_read), Some(res_dt)) = (last_read_at, cur_result_dt) {
                if req_read > res_dt {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "found": true,
                        "read_through_rejected": true,
                        "preferences": Value::Null,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            let cur_read_dt = cur_read_s.as_deref().and_then(parse_sqlite_utc);
            let cur_done_dt = cur_done_s.as_deref().and_then(parse_sqlite_utc);
            let cur_input_dt = cur_input_s.as_deref().and_then(parse_sqlite_utc);

            let mut catalog_changed = false;
            let mut eff_muted = cur_muted;
            let mut eff_hidden = cur_hidden;
            let mut eff_hidden_at_s = cur_hidden_at_s;
            let mut eff_read_dt = cur_read_dt;
            let mut eff_done_dt = cur_done_dt;
            let mut eff_input_dt = cur_input_dt;

            if let Some(m) = notification_muted {
                if m != cur_muted {
                    eff_muted = m;
                    catalog_changed = true;
                }
            }
            if let Some(h) = user_hidden_from_timeline {
                if h != cur_hidden {
                    eff_hidden = h;
                    eff_hidden_at_s = if h { Some(obs_ts.clone()) } else { None };
                    catalog_changed = true;
                }
            }
            if let Some(req_read) = last_read_at {
                if eff_read_dt.map(|d| req_read > d).unwrap_or(true) {
                    eff_read_dt = Some(req_read);
                    catalog_changed = true;
                }
            }
            match done {
                Some(true) => {
                    // History sorts by when the owner clicked Done, so that is
                    // the time to keep. `done_through` is the newest result
                    // the owner had seen: when a later one exists, Done covers
                    // only what was seen and the session stays Open.
                    let target_done = match (done_through, cur_result_dt) {
                        (Some(seen), Some(result)) if result > seen => seen,
                        (_, Some(result)) => result.max(observed_at),
                        (_, None) => observed_at,
                    };
                    if eff_done_dt.map(|d| target_done > d).unwrap_or(true) {
                        eff_done_dt = Some(target_done);
                        catalog_changed = true;
                    }
                    let ack_through = done_through.or(cur_result_dt);
                    if let Some(ack) = ack_through {
                        if eff_read_dt.map(|d| ack > d).unwrap_or(true) {
                            eff_read_dt = Some(ack);
                            catalog_changed = true;
                        }
                    }
                }
                Some(false) => {
                    if cur_done_dt.is_some() {
                        eff_done_dt = None;
                        catalog_changed = true;
                    }
                }
                None => {}
            }
            if let Some(req_in) = last_user_input_at {
                if cur_input_dt.map(|d| req_in > d).unwrap_or(true) {
                    eff_input_dt = Some(req_in);
                    catalog_changed = true;
                }
            }

            if catalog_changed {
                let read_ts = eff_read_dt.map(format_sqlite_naive_utc);
                let done_ts = eff_done_dt.map(format_sqlite_naive_utc);
                let input_ts = eff_input_dt.map(format_sqlite_naive_utc);
                conn.execute(
                    "UPDATE live_session_catalog \
                     SET notification_muted = ?1, user_hidden_from_timeline = ?2, \
                         user_hidden_at = ?3, last_read_at = ?4, done_at = ?5, \
                         last_user_input_at = ?6, updated_at = ?7 \
                     WHERE session_id = ?8",
                    params![
                        i64::from(eff_muted),
                        i64::from(eff_hidden),
                        eff_hidden_at_s,
                        read_ts,
                        done_ts,
                        input_ts,
                        obs_ts,
                        session_id,
                    ],
                )
                .map_err(StoreError::from)?;
            }

            let mut storage_changed = conn
                .execute(
                    "UPDATE sessions \
                     SET notification_muted = ?1, user_hidden_from_timeline = ?2, \
                         user_hidden_at = ?3, updated_at = ?4 \
                     WHERE session_id = ?5 \
                       AND (notification_muted IS NOT ?1 \
                            OR user_hidden_from_timeline IS NOT ?2 \
                            OR user_hidden_at IS NOT ?3)",
                    params![
                        i64::from(eff_muted),
                        i64::from(eff_hidden),
                        eff_hidden_at_s,
                        obs_ts,
                        session_id,
                    ],
                )
                .map_err(StoreError::from)?;

            if let Some(req_in) = last_user_input_at {
                let req_in_ts = format_sqlite_naive_utc(req_in);
                storage_changed += conn
                    .execute(
                        "UPDATE sessions \
                         SET last_user_input_at = ?1, updated_at = ?2 \
                         WHERE session_id = ?3 \
                           AND (last_user_input_at IS NULL OR last_user_input_at < ?1)",
                        params![req_in_ts, obs_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
            }

            let card_changed = conn
                .execute(
                    "UPDATE live_timeline_cards \
                     SET user_hidden_from_timeline = ?1, user_hidden_at = ?2, updated_at = ?3 \
                     WHERE session_id = ?4 \
                       AND (user_hidden_from_timeline IS NOT ?1 OR user_hidden_at IS NOT ?2)",
                    params![i64::from(eff_hidden), eff_hidden_at_s, obs_ts, session_id],
                )
                .map_err(StoreError::from)?;

            let changed = catalog_changed || storage_changed > 0 || card_changed > 0;
            let commit_seq = if changed {
                Self::advance_commit_seq(conn, observed_at)?
            } else {
                Self::current_commit_seq(conn)?
            };

            Ok(json!({
                "found": true,
                "preferences": {
                    "preference_version": if catalog_changed { Some(obs_ts.as_str()) } else { expected_version },
                    "notification_muted": eff_muted,
                    "user_hidden_from_timeline": eff_hidden,
                    "last_read_at": eff_read_dt.map(format_python_utc_iso),
                    "done_at": eff_done_dt.map(format_python_utc_iso),
                    "last_user_input_at": eff_input_dt.map(format_python_utc_iso),
                },
                "updated": changed,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
