//! SQLite implementations for session input attachments, receipts list/export, cancel, and refused steer withdrawal.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

const ATTACHMENT_COLS: &str = "\
    id, input_receipt_id, owner_id, session_id, mime_type, byte_size, sha256, \
    blob_path, original_filename, original_byte_size, created_at, expires_at";

const RECEIPT_COLS: &str = "\
    r.id, r.owner_id, r.session_id, r.provider, r.text, r.intent, r.status, \
    r.client_request_id, r.origin, r.payload_digest, r.archive_session_input_id, \
    r.durable_event_id, r.durable_event_at, r.delivery_request_id, r.error_json, \
    r.created_at, r.updated_at";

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

fn receipt_dto(
    row: &Row<'_>,
    turn: Value,
    attachments: Value,
) -> rusqlite::Result<Value> {
    let origin = row
        .get::<_, Option<String>>("origin")?
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "user".to_string());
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
                    let origin = r
                        .get::<_, Option<String>>("origin")?
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "user".to_string());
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
                       AND intent = 'steer' AND status = 'delivering'",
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

    pub fn list_session_input_receipts(
        &self,
        session_id: &str,
        limit: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(Utc::now());
        self.with_snapshot(deadline_mono_ns, |conn| {
            let q = format!(
                "SELECT {RECEIPT_COLS}, t.state AS turn_state \
                 FROM live_session_input_receipts r \
                 LEFT JOIN live_console_turns t ON t.receipt_id = r.id \
                 WHERE r.session_id = ?1 \
                 ORDER BY r.created_at DESC, r.id DESC \
                 LIMIT ?2"
            );
            let mut rows_out: Vec<(String, Value, Option<String>)> = Vec::new();
            {
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, limit], |r| {
                        let rid: String = r.get("id")?;
                        let turn_state: Option<String> = r.get("turn_state")?;
                        let dto = receipt_dto(r, Value::Null, json!([]))?;
                        Ok((rid, dto, turn_state))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    rows_out.push(r.map_err(StoreError::from)?);
                }
            }

            let mut att_map: HashMap<String, Vec<Value>> = HashMap::new();
            if !rows_out.is_empty() {
                let ph: String = (0..rows_out.len())
                    .map(|i| format!("?{}", i + 3))
                    .collect::<Vec<_>>()
                    .join(", ");
                let aq = format!(
                    "SELECT input_receipt_id, original_filename, mime_type, byte_size \
                     FROM live_session_input_attachments \
                     WHERE session_id = ?1 AND expires_at > ?2 AND input_receipt_id IN ({ph}) \
                     ORDER BY created_at ASC, id ASC"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(rows_out.len() + 2);
                binds.push(&session_id);
                binds.push(&obs_ts);
                for (rid, _, _) in &rows_out {
                    binds.push(rid);
                }
                let mut astmt = conn.prepare(&aq).map_err(StoreError::from)?;
                let arows = astmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for ar in arows {
                    let (rid, fname, mime, sz) = ar.map_err(StoreError::from)?;
                    att_map.entry(rid).or_default().push(json!({
                        "filename": fname.filter(|s| !s.is_empty()).unwrap_or_else(|| "image".to_string()),
                        "mime_type": mime,
                        "byte_size": sz,
                    }));
                }
            }

            let receipts: Vec<Value> = rows_out
                .into_iter()
                .map(|(rid, mut dto, turn_state)| {
                    if let Some(obj) = dto.as_object_mut() {
                        obj.insert("turn_state".into(), turn_state.map(Value::String).unwrap_or(Value::Null));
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
}
