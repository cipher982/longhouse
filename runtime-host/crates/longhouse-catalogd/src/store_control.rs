//! Control-lane and storage batch/media read methods on `CatalogReadStore` (Phase 2b Cut 1).

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::time::{format_python_utc_iso, format_sqlite_naive_utc};
use longhouse_catalog_core::validation::u64_key;
use longhouse_catalog_core::CATALOG_SCHEMA_GENERATION;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, ToSql};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;

use crate::dto::{
    media_object_dto, media_ref_dto, raw_object_manifest_dto, raw_object_receipt_dto,
    read_int_or_decimal_text, source_epoch_dto, user_dto, LIVE_USER_SELECT_COLS,
    MEDIA_OBJECT_SELECT_COLS, MEDIA_REF_SELECT_COLS, RAW_OBJECT_SELECT_COLS,
    SOURCE_EPOCH_SELECT_COLS,
};
use crate::store::{CatalogReadStore, StoreError};

#[derive(Debug, Clone)]
pub struct SourceResumeTarget {
    pub provider: String,
    pub opaque_source_id: String,
    pub range_kind: String,
}

impl CatalogReadStore {
    // -------------------------------------------------------------------------
    // 17. auth.owner.get.v2
    // -------------------------------------------------------------------------
    pub fn get_active_owner(&self, deadline: Option<u128>) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let owner_id: Option<i64> = conn
                .query_row(
                    "SELECT id FROM users \
                     WHERE is_active = 1 AND (provider != 'service' OR provider IS NULL) \
                     ORDER BY id ASC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": owner_id.is_some(),
                "owner_id": owner_id,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 18. auth.user.get_cp.v2
    // -------------------------------------------------------------------------
    pub fn get_cp_user(
        &self,
        cp_user_id: i64,
        email: &str,
        email_verified: bool,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let sql =
                format!("SELECT {LIVE_USER_SELECT_COLS} FROM users WHERE cp_user_id = ?1 LIMIT 1");
            let user_opt: Option<Value> =
                conn.query_row(&sql, [cp_user_id], user_dto).optional()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            let Some(user) = user_opt else {
                return Ok(json!({
                    "found": false,
                    "sync_due": true,
                    "commit_seq": commit_seq.to_string(),
                }));
            };

            let user_id = user["id"].as_i64().unwrap_or(0);
            let cur_display = user["display_name"].as_str();
            let cur_avatar = user["avatar_url"].as_str();
            let desired_display = display_name.filter(|s| !s.is_empty()).or(cur_display);
            let desired_avatar = avatar_url.filter(|s| !s.is_empty()).or(cur_avatar);

            let email_collision: bool = conn
                .query_row(
                    "SELECT id FROM users WHERE email = ?1 AND id != ?2 LIMIT 1",
                    params![email, user_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some();

            let expected_puid = format!("cp:{cp_user_id}");
            let sync_due = user["provider"].as_str() != Some("control-plane")
                || user["provider_user_id"].as_str() != Some(expected_puid.as_str())
                || (user["email"].as_str() != Some(email) && !email_collision)
                || cur_display != desired_display
                || cur_avatar != desired_avatar
                || user["email_verified"].as_bool() != Some(email_verified)
                || user["is_active"].as_bool() != Some(true)
                || user["last_login"].is_null();

            Ok(json!({
                "found": true,
                "sync_due": sync_due,
                "user": user,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 19. storage.source_epoch.manifest.v2
    // -------------------------------------------------------------------------
    pub fn read_source_epoch_manifest(
        &self,
        source_epoch: &str,
        after_position: Option<u64>,
        limit: i64,
        owner_id: Option<i64>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let epoch_sql = format!(
                "SELECT {SOURCE_EPOCH_SELECT_COLS} FROM source_epochs WHERE source_epoch = ?1"
            );
            let epoch_opt: Option<Value> = conn
                .query_row(&epoch_sql, [source_epoch], source_epoch_dto)
                .optional()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            let Some(epoch_dto) = epoch_opt else {
                return Ok(json!({
                    "found": false,
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": observed_at_iso,
                }));
            };
            if let Some(oid) = owner_id {
                let expected_owner = oid.to_string();
                let owned_by_other: bool = conn.query_row(
                    "SELECT EXISTS(\
                            SELECT 1 FROM raw_objects ro \
                            JOIN sessions s ON s.session_id = ro.session_id \
                            WHERE ro.source_epoch = ?1 AND s.owner_id IS NOT NULL \
                              AND s.owner_id != '' AND s.owner_id != ?2\
                         )",
                    params![source_epoch, expected_owner],
                    |r| r.get(0),
                )?;
                if owned_by_other {
                    return Ok(json!({
                        "found": false,
                        "commit_seq": commit_seq.to_string(),
                        "observed_at": observed_at_iso,
                    }));
                }
            }

            let objects: Vec<Value> = if let Some(pos) = after_position {
                let key = u64_key(pos);
                let sql = format!(
                    "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                     WHERE source_epoch = ?1 AND range_start >= ?2 \
                     ORDER BY range_start ASC, range_end ASC, envelope_id ASC \
                     LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![source_epoch, key, limit], raw_object_manifest_dto)?
                    .collect::<Result<_, _>>()?;
                out
            } else {
                let sql = format!(
                    "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                     WHERE source_epoch = ?1 \
                     ORDER BY range_start ASC, range_end ASC, envelope_id ASC \
                     LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![source_epoch, limit], raw_object_manifest_dto)?
                    .collect::<Result<_, _>>()?;
                out
            };

            Ok(json!({
                "found": true,
                "source_epoch": epoch_dto,
                "objects": objects,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 20. storage.source_resume.read.v2
    // -------------------------------------------------------------------------
    pub fn read_source_resume(
        &self,
        tenant_id: &str,
        machine_id: &str,
        sources: &[SourceResumeTarget],
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let epoch_sql = format!(
                "SELECT {SOURCE_EPOCH_SELECT_COLS} FROM source_epochs \
                 WHERE tenant_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                   AND opaque_source_id = ?4 AND range_kind = ?5 AND state = 'open'"
            );
            let mut epoch_stmt = conn.prepare(&epoch_sql)?;
            let mut first_stmt = conn.prepare_cached(
                "SELECT session_id, range_start, range_end, record_count, record_hashes_hash, envelope_id \
                 FROM raw_objects \
                 WHERE source_epoch = ?1 AND retired_at IS NULL \
                 ORDER BY range_start ASC, range_end ASC LIMIT 1",
            )?;
            let mut last_stmt = conn.prepare_cached(
                "SELECT session_id, range_start, range_end, record_count, record_hashes_hash, envelope_id \
                 FROM raw_objects \
                 WHERE source_epoch = ?1 AND retired_at IS NULL \
                 ORDER BY range_start DESC, range_end DESC LIMIT 1",
            )?;

            let mut results: Vec<Value> = Vec::with_capacity(sources.len());
            for src in sources {
                let open_rows: Vec<Value> = epoch_stmt
                    .query_map(
                        params![
                            tenant_id,
                            machine_id,
                            &src.provider,
                            &src.opaque_source_id,
                            &src.range_kind
                        ],
                        source_epoch_dto,
                    )?
                    .collect::<Result<_, _>>()?;
                if open_rows.len() != 1 {
                    let reason = if open_rows.is_empty() {
                        "no_open_epoch"
                    } else {
                        "ambiguous_open_epochs"
                    };
                    results.push(json!({
                        "provider": src.provider,
                        "opaque_source_id": src.opaque_source_id,
                        "range_kind": src.range_kind,
                        "found": false,
                        "reason": reason,
                    }));
                    continue;
                }
                let epoch_dto = open_rows.into_iter().next().unwrap();
                let epoch_id = epoch_dto["source_epoch"].as_str().unwrap_or("");
                let first_opt = first_stmt
                    .query_row([epoch_id], map_resume_evidence)
                    .optional()?;
                let last_opt = last_stmt
                    .query_row([epoch_id], map_resume_evidence)
                    .optional()?;
                let (Some((_, first_ev)), Some((last_sid, last_ev))) = (first_opt, last_opt) else {
                    results.push(json!({
                        "provider": src.provider,
                        "opaque_source_id": src.opaque_source_id,
                        "range_kind": src.range_kind,
                        "found": false,
                        "reason": "epoch_has_no_objects",
                    }));
                    continue;
                };
                results.push(json!({
                    "provider": src.provider,
                    "opaque_source_id": src.opaque_source_id,
                    "range_kind": src.range_kind,
                    "found": true,
                    "source_epoch": epoch_dto,
                    "session_id": last_sid,
                    "first_object": first_ev,
                    "last_object": last_ev,
                }));
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "sources": results,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 21. storage.source_epoch.precheck.v2
    // -------------------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    pub fn precheck_source_epoch_admission(
        &self,
        tenant_id: &str,
        machine_id: &str,
        provider: &str,
        opaque_source_id: &str,
        session_id: &str,
        source_epoch: &str,
        predecessor_source_epoch: Option<&str>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let tombstoned: bool = conn
                .query_row(
                    "SELECT session_id FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_some();
            if tombstoned {
                return Ok(json!({ "source_epoch_conflict": false }));
            }
            let known: bool = conn
                .query_row(
                    "SELECT source_epoch FROM source_epochs WHERE source_epoch = ?1",
                    [source_epoch],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_some();
            if known {
                return Ok(json!({ "source_epoch_conflict": false, "source_epoch_known": true }));
            }

            let mut open_stmt = conn.prepare_cached(
                "SELECT source_epoch FROM source_epochs \
                 WHERE tenant_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                   AND opaque_source_id = ?4 AND state = 'open'",
            )?;
            let open_epochs: Vec<String> = open_stmt
                .query_map(
                    params![tenant_id, machine_id, provider, opaque_source_id],
                    |row| row.get(0),
                )?
                .collect::<Result<_, _>>()?;

            if let Some(expected_pred) = predecessor_source_epoch {
                let pred_row: Option<(String, String, String, String, String)> = conn
                    .query_row(
                        "SELECT tenant_id, machine_id, provider, opaque_source_id, state \
                         FROM source_epochs WHERE source_epoch = ?1",
                        [expected_pred],
                        |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        },
                    )
                    .optional()?;
                let invalid_pred = match &pred_row {
                    None => true,
                    Some((t, m, p, s, st)) => {
                        t != tenant_id
                            || m != machine_id
                            || p != provider
                            || s != opaque_source_id
                            || st != "open"
                    }
                };
                if invalid_pred {
                    let mut details = Map::new();
                    details.insert(
                        "reason".into(),
                        json!("predecessor_not_open_for_this_identity"),
                    );
                    details.insert("predecessor_exists".into(), json!(pred_row.is_some()));
                    details.insert("expected_predecessor".into(), json!(expected_pred));
                    if let Some((_, _, _, _, st)) = pred_row {
                        details.insert("predecessor_state".into(), json!(st));
                    }
                    details.insert("open_source_epochs".into(), json!(open_epochs));
                    return Ok(json!({
                        "source_epoch_conflict": true,
                        "conflict_details": Value::Object(details),
                    }));
                }
                if open_epochs.iter().any(|e| e != expected_pred) {
                    return Ok(json!({
                        "source_epoch_conflict": true,
                        "conflict_details": {
                            "reason": "open_epoch_is_not_the_named_predecessor",
                            "expected_predecessor": expected_pred,
                            "open_source_epochs": open_epochs,
                        },
                    }));
                }
            } else if !open_epochs.is_empty() {
                return Ok(json!({
                    "source_epoch_conflict": true,
                    "conflict_details": {
                        "reason": "another_epoch_is_already_open_for_this_source",
                        "open_source_epochs": open_epochs,
                    },
                }));
            }

            Ok(json!({ "source_epoch_conflict": false, "source_epoch_known": false }))
        })
    }

    // -------------------------------------------------------------------------
    // 22. deployment.read_consistency.v2
    // -------------------------------------------------------------------------
    pub fn read_cutover_consistency(
        &self,
        observed_at: DateTime<Utc>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let cutoff = format_sqlite_naive_utc(observed_at - Duration::days(1));
        self.with_snapshot(deadline, |conn| {
            let mut active_stmt = conn.prepare_cached(
                "SELECT l.session_id \
                 FROM live_sessions l \
                 JOIN live_session_catalog c ON c.session_id = l.session_id \
                 WHERE l.state NOT IN ('missing', 'ended') \
                   AND c.user_hidden_from_timeline = 0 \
                   AND l.last_seen_at >= ?1 \
                 ORDER BY l.last_seen_at DESC, l.updated_at DESC, l.session_id DESC \
                 LIMIT 1",
            )?;
            let active_ids: Vec<String> = active_stmt
                .query_map([&cutoff], |row| row.get(0))?
                .collect::<Result<_, _>>()?;

            let mut queued_stmt = conn.prepare_cached(
                "SELECT DISTINCT r.session_id \
                 FROM live_session_input_receipts r \
                 WHERE r.status = 'queued' \
                   AND r.id NOT IN ( \
                       SELECT ct.receipt_id \
                       FROM live_console_turns ct \
                       WHERE ct.state = 'queued' \
                         AND ct.receipt_id IS NOT NULL \
                         AND ct.thread_id IN ( \
                             SELECT active.thread_id \
                             FROM live_console_turns active \
                             WHERE active.state IN ('starting', 'active', 'draining') \
                         ) \
                   ) \
                 LIMIT 1",
            )?;
            let mut queued_ids: Vec<String> = Vec::new();
            let qrows = queued_stmt.query_map([], |row| row.get::<_, String>(0))?;
            for item in qrows {
                let raw = item?;
                if let Ok(parsed) = Uuid::parse_str(&raw) {
                    queued_ids.push(parsed.hyphenated().to_string());
                }
            }

            let (catalog_id, schema_version, commit_seq): (String, i64, i64) = conn.query_row(
                "SELECT catalog_id, schema_version, commit_seq FROM catalog_meta WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;

            let probe_session = served_read_probe_session(conn)?;
            Ok(json!({
                "catalog_id": catalog_id,
                "schema_version": schema_version,
                "commit_seq": commit_seq.to_string(),
                "active_session_ids": active_ids,
                "queued_session_ids": queued_ids,
                "probe_session": probe_session,
                "schema_generation": CATALOG_SCHEMA_GENERATION,
                "ready": true,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 23. storage.raw_object.exists.batch.v2
    // -------------------------------------------------------------------------
    pub fn raw_objects_exist_batch(
        &self,
        envelope_ids: &[String],
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let mut by_id: HashMap<String, (bool, String, i64, Value)> = HashMap::new();
            if !envelope_ids.is_empty() {
                let placeholders: Vec<String> = (1..=envelope_ids.len())
                    .map(|idx| format!("?{idx}"))
                    .collect();
                let sql = format!(
                    "SELECT envelope_id, object_hash, commit_seq, render_state, media_state, \
                            missing_media_hashes_json, retired_at \
                     FROM raw_objects WHERE envelope_id IN ({})",
                    placeholders.join(", ")
                );
                let mut stmt = conn.prepare(&sql)?;
                let bind_params: Vec<&dyn ToSql> =
                    envelope_ids.iter().map(|s| s as &dyn ToSql).collect();
                let rows = stmt.query_map(params_from_iter(bind_params), |row| {
                    let env_id: String = row.get("envelope_id")?;
                    let obj_hash: String = row.get("object_hash")?;
                    let commit_seq: i64 = row.get("commit_seq")?;
                    let retired_at: Option<String> = row.get("retired_at")?;
                    let receipt = raw_object_receipt_dto(row)?;
                    Ok((env_id, retired_at.is_some(), obj_hash, commit_seq, receipt))
                })?;
                for item in rows {
                    let (env_id, is_retired, obj_hash, commit_seq, receipt) = item?;
                    by_id.insert(env_id, (is_retired, obj_hash, commit_seq, receipt));
                }
            }
            let objects: Vec<Value> = envelope_ids
                .iter()
                .map(|eid| match by_id.get(eid) {
                    Some((is_retired, obj_hash, commit_seq, receipt)) => json!({
                        "envelope_id": eid,
                        "exists": true,
                        "state": if *is_retired { "deleted" } else { "durable" },
                        "object_hash": obj_hash,
                        "commit_seq": commit_seq.to_string(),
                        "receipt": receipt,
                    }),
                    None => json!({
                        "envelope_id": eid,
                        "exists": false,
                        "state": "missing",
                        "object_hash": Value::Null,
                        "commit_seq": Value::Null,
                        "receipt": Value::Null,
                    }),
                })
                .collect();
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "objects": objects,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 24. storage.render.objects.known.batch.v2
    // -------------------------------------------------------------------------
    pub fn render_objects_known_batch(
        &self,
        object_hashes: &[String],
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        if object_hashes.is_empty() {
            return Ok(json!({ "known": [] }));
        }
        self.with_snapshot(deadline, |conn| {
            let placeholders: Vec<String> = (1..=object_hashes.len())
                .map(|idx| format!("?{idx}"))
                .collect();
            let sql = format!(
                "SELECT object_hash FROM render_objects WHERE object_hash IN ({})",
                placeholders.join(", ")
            );
            let mut stmt = conn.prepare(&sql)?;
            let bind_params: Vec<&dyn ToSql> =
                object_hashes.iter().map(|s| s as &dyn ToSql).collect();
            let mut known: BTreeSet<String> = BTreeSet::new();
            let rows =
                stmt.query_map(params_from_iter(bind_params), |row| row.get::<_, String>(0))?;
            for item in rows {
                known.insert(item?);
            }
            let known_vec: Vec<String> = known.into_iter().collect();
            Ok(json!({ "known": known_vec }))
        })
    }

    // -------------------------------------------------------------------------
    // 25. storage.media.exists.batch.v2
    // -------------------------------------------------------------------------
    pub fn media_objects_exist_batch(
        &self,
        media_hashes: &[String],
        owner_id: &str,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let mut by_hash: HashMap<
                String,
                (String, Option<i64>, Option<String>, Option<String>, i64),
            > = HashMap::new();
            if !media_hashes.is_empty() {
                let placeholders: Vec<String> = (2..=(media_hashes.len() + 1))
                    .map(|idx| format!("?{idx}"))
                    .collect();
                let sql = format!(
                    "SELECT DISTINCT m.media_hash, m.state, m.byte_size, m.mime_type, m.object_path, m.commit_seq \
                     FROM media_objects m \
                     JOIN session_media_refs refs ON refs.media_hash = m.media_hash \
                     JOIN sessions s ON s.session_id = refs.session_id \
                     WHERE refs.state = 'active' AND s.owner_id = ?1 AND m.media_hash IN ({})",
                    placeholders.join(", ")
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut bind_params: Vec<&dyn ToSql> = Vec::with_capacity(1 + media_hashes.len());
                bind_params.push(&owner_id);
                for h in media_hashes {
                    bind_params.push(h);
                }
                let rows = stmt.query_map(params_from_iter(bind_params), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                })?;
                for item in rows {
                    let (h, st, sz, mime, path, seq) = item?;
                    by_hash.insert(h, (st, sz, mime, path, seq));
                }
            }
            let objects: Vec<Value> = media_hashes
                .iter()
                .map(|h| match by_hash.get(h) {
                    Some((st, sz, mime, path, seq)) => json!({
                        "media_hash": h,
                        "exists": true,
                        "state": st,
                        "byte_size": sz,
                        "mime_type": mime.as_deref().filter(|s| !s.is_empty()),
                        "object_path": path.as_deref().filter(|s| !s.is_empty()),
                        "commit_seq": seq.to_string(),
                    }),
                    None => json!({
                        "media_hash": h,
                        "exists": false,
                        "state": "missing",
                        "byte_size": Value::Null,
                        "mime_type": Value::Null,
                        "object_path": Value::Null,
                        "commit_seq": Value::Null,
                    }),
                })
                .collect();
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "objects": objects,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 26. storage.media.read.v2
    // -------------------------------------------------------------------------
    pub fn read_media_object(
        &self,
        media_hash: &str,
        session_id: Option<&str>,
        owner_id: &str,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let authorized: bool = if let Some(sid) = session_id {
                conn.query_row(
                    "SELECT refs.id FROM session_media_refs refs \
                     WHERE (refs.media_hash = ?1 OR refs.media_hash IN ( \
                                SELECT parent.media_hash FROM media_objects parent \
                                JOIN media_objects preview ON preview.media_hash = parent.thumb_hash \
                                WHERE parent.thumb_hash = ?1 AND preview.derived_from = parent.media_hash \
                            )) \
                       AND refs.state = 'active' \
                       AND refs.session_id IN (SELECT session_id FROM sessions WHERE owner_id = ?2) \
                       AND refs.session_id = ?3 \
                     LIMIT 1",
                    params![media_hash, owner_id, sid],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            } else {
                conn.query_row(
                    "SELECT refs.id FROM session_media_refs refs \
                     WHERE (refs.media_hash = ?1 OR refs.media_hash IN ( \
                                SELECT parent.media_hash FROM media_objects parent \
                                JOIN media_objects preview ON preview.media_hash = parent.thumb_hash \
                                WHERE parent.thumb_hash = ?1 AND preview.derived_from = parent.media_hash \
                            )) \
                       AND refs.state = 'active' \
                       AND refs.session_id IN (SELECT session_id FROM sessions WHERE owner_id = ?2) \
                     LIMIT 1",
                    params![media_hash, owner_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .is_some()
            };

            let commit_seq = Self::current_commit_seq(conn)?;
            if !authorized {
                return Ok(json!({
                    "found": false,
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": observed_at_iso,
                }));
            }

            let media_sql = format!(
                "SELECT {MEDIA_OBJECT_SELECT_COLS} FROM media_objects WHERE media_hash = ?1"
            );
            let media_opt: Option<Value> = conn
                .query_row(&media_sql, [media_hash], media_object_dto)
                .optional()?;
            let Some(media_dto) = media_opt else {
                return Ok(json!({
                    "found": false,
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": observed_at_iso,
                }));
            };

            let refs: Vec<Value> = if let Some(sid) = session_id {
                let sql = format!(
                    "SELECT {MEDIA_REF_SELECT_COLS} FROM session_media_refs \
                     WHERE media_hash = ?1 AND state = 'active' \
                       AND session_id IN (SELECT session_id FROM sessions WHERE owner_id = ?2) \
                       AND session_id = ?3 \
                     ORDER BY id ASC LIMIT ?4"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![media_hash, owner_id, sid, limit], media_ref_dto)?
                    .collect::<Result<_, _>>()?;
                out
            } else {
                let sql = format!(
                    "SELECT {MEDIA_REF_SELECT_COLS} FROM session_media_refs \
                     WHERE media_hash = ?1 AND state = 'active' \
                       AND session_id IN (SELECT session_id FROM sessions WHERE owner_id = ?2) \
                     ORDER BY id ASC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![media_hash, owner_id, limit], media_ref_dto)?
                    .collect::<Result<_, _>>()?;
                out
            };

            Ok(json!({
                "found": true,
                "media": media_dto,
                "refs": refs,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }
}

fn map_resume_evidence(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Value)> {
    let session_id: String = row.get("session_id")?;
    let range_start = read_int_or_decimal_text(row, "range_start")?;
    let range_end = read_int_or_decimal_text(row, "range_end")?;
    Ok((
        session_id,
        json!({
            "range_start": range_start.to_string(),
            "range_end": range_end.to_string(),
            "record_count": row.get::<_, i64>("record_count")?,
            "record_hashes_hash": row.get::<_, String>("record_hashes_hash")?,
            "envelope_id": row.get::<_, String>("envelope_id")?,
        }),
    ))
}

fn served_read_probe_session(conn: &Connection) -> Result<Option<Value>, StoreError> {
    let row_opt: Option<(String, rusqlite::types::Value)> = conn
        .query_row(
            "SELECT s.session_id, COALESCE(l.owner_id, s.owner_id) AS owner_id \
             FROM sessions s \
             LEFT OUTER JOIN live_sessions l ON l.session_id = s.session_id \
             WHERE s.user_hidden_from_timeline = 0 \
               AND s.hidden_from_default_timeline = 0 \
               AND COALESCE(l.owner_id, s.owner_id) IS NOT NULL \
             ORDER BY s.last_activity_at DESC, s.session_id DESC \
             LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((session_id, owner_val)) = row_opt else {
        return Ok(None);
    };
    let owner_str = match owner_val {
        rusqlite::types::Value::Integer(n) => n.to_string(),
        rusqlite::types::Value::Text(s) => s.trim().to_string(),
        _ => return Ok(None),
    };
    if owner_str.is_empty() || !owner_str.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    Ok(Some(json!({
        "session_id": session_id,
        "owner_id": owner_str,
    })))
}
