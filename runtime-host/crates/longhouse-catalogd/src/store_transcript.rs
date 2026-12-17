//! Hot interactive transcript-page and provider-metadata read methods (Phase 2b Cut 3: methods 38-43).

use chrono::{Duration, Utc};
use longhouse_catalog_core::paging::{select_turn_index_objects, TurnIndexOutlineRow};
use longhouse_catalog_core::time::{
    encode_sqlite_datetime, format_python_utc_iso, format_sqlite_naive_utc,
};
use longhouse_catalog_core::transcript::ANCHOR_AFTER_PAGE;
use longhouse_catalog_core::validation::{RenderObjectCursor, RenderOrderKey};
use rusqlite::{params, params_from_iter, OptionalExtension, ToSql};
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::dto::{
    render_generation_dto, render_object_manifest_dto, RENDER_GENERATION_SELECT_COLS,
    RENDER_OBJECT_SELECT_COLS,
};
use crate::store::{CatalogReadStore, StoreError};

impl CatalogReadStore {
    // -------------------------------------------------------------------------
    // 38. storage.session.render_manifest.v2
    // -------------------------------------------------------------------------
    #[allow(clippy::too_many_arguments)]
    pub fn read_storage_session_render_manifest(
        &self,
        session_id: &str,
        owner_id: &str,
        generation_id: Option<&str>,
        anchor: &str,
        after_order_key: Option<&RenderOrderKey>,
        before_order_key: Option<&RenderOrderKey>,
        limit: i64,
        object_cursor: Option<&RenderObjectCursor>,
        paths_only: bool,
        input_anchor_requests: &[InputAnchorRequest],
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()?;
            let session_row: Option<Option<String>> = conn
                .query_row(
                    "SELECT current_render_generation FROM sessions \
                     WHERE session_id = ?1 AND owner_id = ?2",
                    params![session_id, owner_id],
                    |row| row.get(0),
                )
                .optional()?;
            let current_generation: Option<String> = session_row.as_ref().and_then(|g| g.clone());
            let requested_generation: Option<String> = match generation_id {
                Some(g) => Some(g.to_string()),
                None => current_generation.clone(),
            };
            let stale_generation =
                generation_id.is_some() && requested_generation != current_generation;

            let mut generation_dto: Option<Value> = None;
            let mut abandoned_events: Option<i64> = None;
            let mut objects: Vec<Value> = Vec::new();
            // The page's object ids, for `input_anchor_keys` (a paths-only
            // reader does not get them).
            let mut object_ids: Vec<String> = Vec::new();

            if deleted.is_none() && !stale_generation {
                if let Some(ref req_gen) = requested_generation {
                    let gen_sql = format!(
                        "SELECT {RENDER_GENERATION_SELECT_COLS} FROM render_generations \
                         WHERE generation_id = ?1"
                    );
                    generation_dto = conn
                        .query_row(&gen_sql, [req_gen], render_generation_dto)
                        .optional()?;

                    if object_cursor.is_none() {
                        let (total_rows, non_null_abandoned, sum_abandoned): (i64, i64, i64) = conn
                            .query_row(
                                "SELECT COUNT(*), COUNT(abandoned_events), COALESCE(SUM(abandoned_events), 0) \
                                 FROM render_objects \
                                 WHERE generation_id = ?1 AND retired_at IS NULL AND event_count > 0",
                                [req_gen],
                                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                            )?;
                        if total_rows == non_null_abandoned {
                            abandoned_events = Some(sum_abandoned);
                        }
                    }

                    // A page reader needs only two fields per immutable object.
                    // Avoid copying previews and metadata across the catalog socket.
                    let columns = if paths_only {
                        "object_hash, object_path, object_id"
                    } else {
                        RENDER_OBJECT_SELECT_COLS
                    };
                    let mut sql = format!(
                        "SELECT {columns} FROM render_objects \
                         WHERE generation_id = ?1 AND retired_at IS NULL AND event_count > 0"
                    );
                    let mut binds: Vec<rusqlite::types::Value> =
                        vec![rusqlite::types::Value::Text(req_gen.clone())];

                    if let Some(after) = after_order_key {
                        let base = binds.len() + 1;
                        sql.push_str(&format!(
                            " AND (last_order_time_us, last_machine_id, last_provider, \
                                   last_opaque_source_id, last_source_epoch, \
                                   last_source_position, last_event_subordinal) \
                                  > (?{b0}, ?{b1}, ?{b2}, ?{b3}, ?{b4}, ?{b5}, ?{b6})",
                            b0 = base,
                            b1 = base + 1,
                            b2 = base + 2,
                            b3 = base + 3,
                            b4 = base + 4,
                            b5 = base + 5,
                            b6 = base + 6,
                        ));
                        push_order_key(&mut binds, after);
                    }
                    if let Some(before) = before_order_key {
                        let base = binds.len() + 1;
                        sql.push_str(&format!(
                            " AND (first_order_time_us, first_machine_id, first_provider, \
                                   first_opaque_source_id, first_source_epoch, \
                                   first_source_position, first_event_subordinal) \
                                  < (?{b0}, ?{b1}, ?{b2}, ?{b3}, ?{b4}, ?{b5}, ?{b6})",
                            b0 = base,
                            b1 = base + 1,
                            b2 = base + 2,
                            b3 = base + 3,
                            b4 = base + 4,
                            b5 = base + 5,
                            b6 = base + 6,
                        ));
                        push_order_key(&mut binds, before);
                    }
                    if let Some(cur) = object_cursor {
                        let base = binds.len() + 1;
                        let (edge, op) = if anchor == "tail" {
                            ("last", "<")
                        } else {
                            ("first", ">")
                        };
                        sql.push_str(&format!(
                            " AND ({e}_order_time_us, {e}_machine_id, {e}_provider, \
                                   {e}_opaque_source_id, {e}_source_epoch, \
                                   {e}_source_position, {e}_event_subordinal, object_id) \
                                  {op} (?{b0}, ?{b1}, ?{b2}, ?{b3}, ?{b4}, ?{b5}, ?{b6}, ?{b7})",
                            e = edge,
                            op = op,
                            b0 = base,
                            b1 = base + 1,
                            b2 = base + 2,
                            b3 = base + 3,
                            b4 = base + 4,
                            b5 = base + 5,
                            b6 = base + 6,
                            b7 = base + 7,
                        ));
                        push_order_key(&mut binds, &cur.key);
                        binds.push(rusqlite::types::Value::Text(cur.object_id.clone()));
                    }

                    let limit_idx = binds.len() + 1;
                    binds.push(rusqlite::types::Value::Integer(limit + 1));
                    if anchor == "tail" {
                        sql.push_str(&format!(
                            " ORDER BY last_order_time_us DESC, last_machine_id DESC, \
                                       last_provider DESC, last_opaque_source_id DESC, \
                                       last_source_epoch DESC, last_source_position DESC, \
                                       last_event_subordinal DESC, object_id DESC \
                              LIMIT ?{limit_idx}"
                        ));
                    } else {
                        sql.push_str(&format!(
                            " ORDER BY first_order_time_us ASC, first_machine_id ASC, \
                                       first_provider ASC, first_opaque_source_id ASC, \
                                       first_source_epoch ASC, first_source_position ASC, \
                                       first_event_subordinal ASC, object_id ASC \
                              LIMIT ?{limit_idx}"
                        ));
                    }

                    let mut stmt = conn.prepare(&sql)?;
                    let bind_refs: Vec<&dyn ToSql> = binds.iter().map(|v| v as &dyn ToSql).collect();
                    let mapped = stmt.query_map(params_from_iter(bind_refs), |row| {
                        let object_id: String = row.get("object_id")?;
                        let dto = if paths_only {
                            json!({
                                "object_hash": row.get::<_, String>(0)?,
                                "object_path": row.get::<_, String>(1)?,
                            })
                        } else {
                            render_object_manifest_dto(row)?
                        };
                        Ok((dto, object_id))
                    })?;
                    for item in mapped {
                        let (dto, object_id) = item?;
                        objects.push(dto);
                        object_ids.push(object_id);
                    }
                }
            }

            let objects_truncated = objects.len() > limit as usize;
            objects.truncate(limit as usize);
            object_ids.truncate(limit as usize);
            let anchor_keys = match (&requested_generation, stale_generation || deleted.is_some()) {
                (Some(req_gen), false) => {
                    let object_ids: Vec<&str> = object_ids.iter().map(String::as_str).collect();
                    input_anchor_keys(
                        conn,
                        session_id,
                        req_gen,
                        input_anchor_requests,
                        &object_ids,
                    )?
                }
                _ => vec![Value::Null; input_anchor_requests.len()],
            };
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "input_anchors": anchor_keys,
                "found": session_row.is_some() && deleted.is_none(),
                "deleted": deleted.is_some(),
                "deletion_revision": deleted.map(|d| d.to_string()),
                "stale_generation": stale_generation,
                "current_generation_id": current_generation,
                "generation": generation_dto,
                "abandoned_events": abandoned_events,
                "objects": objects,
                "objects_truncated": objects_truncated,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 39. storage.session.turn_index.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_session_turn_index(
        &self,
        session_id: &str,
        owner_id: &str,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()?;
            let session_row: Option<(Option<String>, String, String)> = conn
                .query_row(
                    "SELECT current_render_generation, raw_state, render_state \
                     FROM sessions WHERE session_id = ?1 AND owner_id = ?2",
                    params![session_id, owner_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;

            let generation_id: Option<String> = session_row.as_ref().and_then(|(g, _, _)| g.clone());
            let retired = session_row
                .as_ref()
                .map(|(_, raw_st, ren_st)| raw_st == "retired" || ren_st == "retired")
                .unwrap_or(false);

            let mut first_order_key: Option<String> = None;
            let mut objects: Vec<Value> = Vec::new();

            if deleted.is_none() {
                if let Some(ref gen_id) = generation_id {
                    first_order_key = conn
                        .query_row(
                            "SELECT first_order_key FROM render_generations WHERE generation_id = ?1",
                            [gen_id],
                            |row| row.get(0),
                        )
                        .optional()?
                        .flatten();

                    let mut outline_stmt = conn.prepare_cached(
                        "SELECT object_id, first_machine_id, first_provider, first_opaque_source_id, \
                                first_source_epoch, event_count, user_messages, \
                                semantic_projection_version, \
                                (user_turns IS NULL) AS turns_missing, \
                                (user_turns = '[]') AS turns_empty \
                         FROM render_objects \
                         WHERE generation_id = ?1 AND retired_at IS NULL \
                         ORDER BY first_order_time_us ASC, first_source_position ASC, \
                                  first_event_subordinal ASC, object_id ASC",
                    )?;
                    let outline: Vec<TurnIndexOutlineRow> = outline_stmt
                        .query_map([gen_id], |row| {
                            Ok(TurnIndexOutlineRow {
                                object_id: row.get(0)?,
                                first_machine_id: row.get(1)?,
                                first_provider: row.get(2)?,
                                first_opaque_source_id: row.get(3)?,
                                first_source_epoch: row.get(4)?,
                                event_count: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                                user_messages: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
                                semantic_projection_version: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                                turns_missing: row.get::<_, i64>(8)? != 0,
                                turns_empty: row.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
                            })
                        })?
                        .collect::<Result<_, _>>()?;

                    let (wanted, decode) = select_turn_index_objects(&outline);
                    let mut fetched: HashMap<String, Value> = HashMap::with_capacity(wanted.len());
                    for chunk in wanted.chunks(500) {
                        let placeholders: Vec<String> = (1..=chunk.len())
                            .map(|idx| format!("?{idx}"))
                            .collect();
                        let sql = format!(
                            "SELECT object_id, object_hash, object_path, source_envelope_id, \
                                    first_provider, semantic_projection_version, user_turns \
                             FROM render_objects WHERE object_id IN ({})",
                            placeholders.join(", ")
                        );
                        let mut stmt = conn.prepare(&sql)?;
                        let bind_params: Vec<&dyn ToSql> =
                            chunk.iter().map(|s| s as &dyn ToSql).collect();
                        let mapped = stmt.query_map(params_from_iter(bind_params), |row| {
                            let oid: String = row.get(0)?;
                            let ohash: String = row.get(1)?;
                            let opath: String = row.get(2)?;
                            let senv: String = row.get(3)?;
                            let provider: Option<String> = row.get(4)?;
                            let user_turns_raw: Option<String> = row.get(6)?;
                            let user_turns = if !decode.contains(&oid) {
                                user_turns_raw
                                    .as_deref()
                                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                    .unwrap_or(Value::Null)
                            } else {
                                Value::Null
                            };
                            Ok((
                                oid.clone(),
                                json!({
                                    "object_id": oid,
                                    "object_hash": ohash,
                                    "object_path": opath,
                                    "source_envelope_id": senv,
                                    "provider": provider,
                                    "user_turns": user_turns,
                                }),
                            ))
                        })?;
                        for item in mapped {
                            let (oid, val) = item?;
                            fetched.insert(oid, val);
                        }
                    }
                    for oid in &wanted {
                        if let Some(val) = fetched.remove(oid) {
                            objects.push(val);
                        }
                    }
                }
            }

            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": session_row.is_some() && deleted.is_none(),
                "deleted": deleted.is_some(),
                "retired": retired,
                "generation_id": generation_id,
                "first_order_key": first_order_key,
                "objects": objects,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 40. session.prefix.resolve.v2
    // -------------------------------------------------------------------------
    pub fn resolve_session_prefix(
        &self,
        prefix: &str,
        owner_id: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        let like_pattern = format!("{prefix}%");
        let owner_str = owner_id.to_string();
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT c.session_id, c.provider, c.device_name, c.started_at, c.ended_at \
                 FROM live_session_catalog c \
                 WHERE c.session_id LIKE ?1 \
                   AND ( \
                       EXISTS (SELECT 1 FROM live_sessions l WHERE l.session_id = c.session_id AND l.owner_id = ?2) \
                       OR EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = c.session_id AND s.owner_id = ?2) \
                   ) \
                 ORDER BY c.session_id ASC LIMIT 2",
            )?;
            let matches: Vec<(String, String, Option<String>, Option<String>, Option<String>)> =
                stmt.query_map(params![&like_pattern, &owner_str], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;

            let status = match matches.len() {
                1 => "unique",
                n if n > 1 => "ambiguous",
                _ => "missing",
            };

            let mut session_preview: Option<Value> = None;
            let mut owner_preview: Option<Value> = None;
            let mut matched_sid: Option<String> = None;

            if status == "unique" {
                let (sid, provider, device_name, started_at, ended_at) = &matches[0];
                matched_sid = Some(sid.clone());
                session_preview = Some(json!({
                    "session_id": sid,
                    "provider": provider,
                    "device_name": device_name,
                    "started_at": encode_sqlite_datetime(started_at.as_deref()),
                    "ended_at": encode_sqlite_datetime(ended_at.as_deref()),
                }));
                if let Some(owner_ref) = Self::resolve_session_owner_id(conn, sid)? {
                    let owner_row: Option<(Option<String>, Option<String>)> = conn
                        .query_row(
                            "SELECT display_name, email FROM users WHERE id = ?1",
                            [&owner_ref],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    if let Some((disp, email_opt)) = owner_row {
                        let display_name = disp
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let email_local = email_opt
                            .as_deref()
                            .map(str::trim)
                            .and_then(|e| e.split_once('@').map(|(local, _)| local))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        owner_preview = Some(json!({
                            "display_name": display_name,
                            "email_local": email_local,
                        }));
                    }
                }
            }

            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
                "status": status,
                "session_id": matched_sid,
                "session": session_preview,
                "owner": owner_preview,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 41. session.provider_facts.list.v2
    // -------------------------------------------------------------------------
    pub fn list_session_provider_facts(
        &self,
        session_id: &str,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT kind, at, source_epoch, source_position, payload_json, commit_seq \
                 FROM session_provider_facts \
                 WHERE session_id = ?1 AND kind NOT LIKE 'capture.%' \
                 ORDER BY at DESC, source_position DESC, id DESC \
                 LIMIT ?2",
            )?;
            let facts: Vec<Value> = stmt
                .query_map(params![session_id, limit], |row| {
                    let at_raw: String = row.get(1)?;
                    let cseq: i64 = row.get(5)?;
                    Ok(json!({
                        "kind": row.get::<_, String>(0)?,
                        "at": encode_sqlite_datetime(Some(&at_raw)).unwrap_or(at_raw),
                        "source_epoch": row.get::<_, Option<String>>(2)?,
                        "source_position": row.get::<_, i64>(3)?,
                        "payload": row.get::<_, String>(4)?,
                        "commit_seq": cseq.to_string(),
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "facts": facts,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 42. session.provider_recency.list.v2
    // -------------------------------------------------------------------------
    pub fn list_provider_recency(
        &self,
        owner_id: i64,
        days_back: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let observed_at_iso = format_python_utc_iso(observed_at);
        let cutoff = format_sqlite_naive_utc(observed_at - Duration::days(days_back));
        let owner_str = owner_id.to_string();
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT provider, MAX(last_activity_at) AS last_used_at \
                 FROM sessions \
                 WHERE owner_id = ?1 \
                   AND last_activity_at >= ?2 \
                   AND environment NOT IN ('test', 'e2e') \
                 GROUP BY provider \
                 ORDER BY MAX(last_activity_at) DESC, provider ASC",
            )?;
            let providers: Vec<Value> = stmt
                .query_map(params![&owner_str, &cutoff], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .filter_map(|(prov, last_used)| {
                    let prov = prov.filter(|s| !s.trim().is_empty())?;
                    Some(json!({
                        "provider": prov,
                        "last_used_at": encode_sqlite_datetime(last_used.as_deref()),
                    }))
                })
                .collect();
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
                "days_back": days_back,
                "providers": providers,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 43. session.provider_versions.summary.v2
    // -------------------------------------------------------------------------
    pub fn summarize_provider_versions(
        &self,
        owner_id: i64,
        days_back: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let observed_at_iso = format_python_utc_iso(observed_at);
        let window_start = format_sqlite_naive_utc(observed_at - Duration::days(days_back));
        let owner_str = owner_id.to_string();
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT provider, provider_version, COUNT(*) AS sessions, \
                        COUNT(DISTINCT machine_id) AS devices, \
                        MIN(started_at) AS first_seen, MAX(last_activity_at) AS last_seen \
                 FROM sessions \
                 WHERE owner_id = ?1 \
                   AND provider_version IS NOT NULL \
                   AND started_at >= ?2 \
                   AND environment NOT IN ('test', 'e2e') \
                 GROUP BY provider, provider_version \
                 ORDER BY provider ASC, MAX(last_activity_at) DESC, provider_version ASC",
            )?;
            let versions: Vec<Value> = stmt
                .query_map(params![&owner_str, &window_start], |row| {
                    let first_seen: Option<String> = row.get(4)?;
                    let last_seen: Option<String> = row.get(5)?;
                    Ok(json!({
                        "provider": row.get::<_, String>(0)?,
                        "provider_version": row.get::<_, String>(1)?,
                        "sessions": row.get::<_, i64>(2)?,
                        "devices": row.get::<_, i64>(3)?,
                        "first_seen": encode_sqlite_datetime(first_seen.as_deref()),
                        "last_seen": encode_sqlite_datetime(last_seen.as_deref()),
                    }))
                })?
                .collect::<Result<_, _>>()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "observed_at": observed_at_iso,
                "window_days": days_back,
                "versions": versions,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}

fn order_key_from_row(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<RenderOrderKey> {
    Ok(RenderOrderKey {
        order_time_us: row.get(at)?,
        machine_id: row.get(at + 1)?,
        provider: row.get(at + 2)?,
        opaque_source_id: row.get(at + 3)?,
        source_epoch: row.get(at + 4)?,
        source_position: row.get(at + 5)?,
        event_subordinal: row.get(at + 6)?,
    })
}

type KeyTuple = (i64, String, String, String, String, i64, i64);

fn key_tuple(key: &RenderOrderKey) -> KeyTuple {
    (
        key.order_time_us,
        key.machine_id.clone(),
        key.provider.clone(),
        key.opaque_source_id.clone(),
        key.source_epoch.clone(),
        key.source_position,
        key.event_subordinal,
    )
}

fn order_key_json(key: &KeyTuple) -> Value {
    json!([key.0, key.1, key.2, key.3, key.4, key.5, key.6])
}

/// One anchored input's place request (`input_anchor_requests` in
/// catalog-core): its server time, and whether it is a steer that stands
/// after the step running at that time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAnchorRequest {
    pub at: String,
    pub next_step: bool,
}

/// Where Longhouse inputs stand, for the page of render objects `object_ids`
/// just read.
///
/// An input stands right after the newest transcript row the server had
/// committed when it accepted it: the greatest `last_order_key` among this
/// generation's render objects whose source envelope was committed at or
/// before that time. A steer (`next_step`) stands after the newest row as of
/// the first commit after it: the step it arrived during. Both clocks are the
/// server's own (`raw_objects.created_at`, the input's `created_at`), so no
/// machine or provider clock decides where an input sits.
///
/// The work follows the page, not the session's history: one walk in commit
/// order (the `(session_id, commit_seq)` index) from the page's first commit
/// to the first commit of a row beyond the page. An input accepted before the
/// page's first commit stands before the page (`null`, which also means
/// before every row when the page is the oldest), and one accepted once a row
/// beyond the page was committed stands after it (`"after"`).
fn input_anchor_keys(
    conn: &rusqlite::Connection,
    session_id: &str,
    generation_id: &str,
    requests: &[InputAnchorRequest],
    object_ids: &[&str],
) -> Result<Vec<Value>, StoreError> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    if object_ids.is_empty() {
        // No rows on this page: every input is before or after nothing.
        return Ok(vec![Value::Null; requests.len()]);
    }
    let ids_json = Value::from(object_ids.to_vec()).to_string();
    let page_high = key_tuple(&conn.query_row(
        "SELECT last_order_time_us, last_machine_id, last_provider, last_opaque_source_id, \
                last_source_epoch, last_source_position, last_event_subordinal \
         FROM render_objects WHERE object_id IN (SELECT value FROM json_each(?1)) \
         ORDER BY 1 DESC, 2 DESC, 3 DESC, 4 DESC, 5 DESC, 6 DESC, 7 DESC LIMIT 1",
        [&ids_json],
        |row| order_key_from_row(row, 0),
    )?);
    let page_low = conn.query_row(
        "SELECT first_order_time_us, first_machine_id, first_provider, first_opaque_source_id, \
                first_source_epoch, first_source_position, first_event_subordinal \
         FROM render_objects WHERE object_id IN (SELECT value FROM json_each(?1)) \
         ORDER BY 1, 2, 3, 4, 5, 6, 7 LIMIT 1",
        [&ids_json],
        |row| order_key_from_row(row, 0),
    )?;
    let page_seq: Option<i64> = conn.query_row(
        "SELECT MIN(r.commit_seq) FROM render_objects ro \
         JOIN raw_objects r ON r.envelope_id = ro.source_envelope_id \
         WHERE ro.object_id IN (SELECT value FROM json_each(?1))",
        [&ids_json],
        |row| row.get(0),
    )?;
    let Some(page_seq) = page_seq else {
        return Ok(vec![Value::Null; requests.len()]);
    };
    // The row just before the page (a forward read's cursor row, usually)
    // joins the walk: an input standing right after it resolves to its key,
    // so the page that starts after that row can hold it.
    let mut binds = vec![rusqlite::types::Value::Text(generation_id.to_string())];
    push_order_key(&mut binds, &page_low);
    let previous_seq: Option<i64> = conn
        .query_row(
            "SELECT r.commit_seq FROM render_objects ro \
             JOIN raw_objects r ON r.envelope_id = ro.source_envelope_id \
             WHERE ro.generation_id = ?1 AND ro.retired_at IS NULL AND ro.event_count > 0 \
               AND (ro.last_order_time_us, ro.last_machine_id, ro.last_provider, \
                    ro.last_opaque_source_id, ro.last_source_epoch, ro.last_source_position, \
                    ro.last_event_subordinal) < (?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ORDER BY ro.last_order_time_us DESC, ro.last_machine_id DESC, \
                      ro.last_provider DESC, ro.last_opaque_source_id DESC, \
                      ro.last_source_epoch DESC, ro.last_source_position DESC, \
                      ro.last_event_subordinal DESC \
             LIMIT 1",
            params_from_iter(binds.iter()),
            |row| row.get(0),
        )
        .optional()?;
    let first_seq = previous_seq.map_or(page_seq, |prev| prev.min(page_seq));
    // The commit just before the walk's first: a steer accepted before it
    // ended its step there, before the page.
    let before_page: Option<String> = conn
        .query_row(
            "SELECT created_at FROM raw_objects WHERE session_id = ?1 AND commit_seq < ?2 \
             ORDER BY commit_seq DESC LIMIT 1",
            params![session_id, first_seq],
            |row| row.get(0),
        )
        .optional()?;

    // This generation's commits from the page's first, in commit order, up to
    // the first commit of a row beyond the page.
    let mut stmt = conn.prepare_cached(
        "SELECT r.created_at, ro.last_order_time_us, ro.last_machine_id, ro.last_provider, \
                ro.last_opaque_source_id, ro.last_source_epoch, ro.last_source_position, \
                ro.last_event_subordinal \
         FROM raw_objects r JOIN render_objects ro ON ro.source_envelope_id = r.envelope_id \
         WHERE r.session_id = ?1 AND r.commit_seq >= ?2 AND ro.generation_id = ?3 \
           AND ro.retired_at IS NULL AND ro.event_count > 0 \
         ORDER BY r.commit_seq",
    )?;
    let mut rows = stmt.query(params![session_id, first_seq, generation_id])?;
    let mut commits: Vec<(String, KeyTuple)> = Vec::new();
    let mut beyond_page: Option<String> = None;
    while let Some(row) = rows.next()? {
        let at: String = row.get(0)?;
        let key = key_tuple(&order_key_from_row(row, 1)?);
        if key > page_high {
            beyond_page = Some(at);
            break;
        }
        commits.push((at, key));
    }
    // The newest row committed by each commit.
    let mut newest: Vec<KeyTuple> = Vec::with_capacity(commits.len());
    for (_, key) in &commits {
        let next = match newest.last() {
            Some(prev) if prev > key => prev.clone(),
            _ => key.clone(),
        };
        newest.push(next);
    }

    let after = || json!(ANCHOR_AFTER_PAGE);
    Ok(requests
        .iter()
        .map(|req| {
            let at = req.at.as_str();
            if beyond_page.as_deref().is_some_and(|first| at >= first) {
                return after();
            }
            // Commits at or before the input's time.
            let done = commits.partition_point(|(c, _)| c.as_str() <= at);
            if !req.next_step {
                return match done {
                    0 => Value::Null,
                    n => order_key_json(&newest[n - 1]),
                };
            }
            // The step running then ended at the next commit.
            match commits.get(done) {
                Some(_) if done == 0 && before_page.as_deref().is_some_and(|b| b > at) => {
                    Value::Null
                }
                Some(_) => order_key_json(&newest[done]),
                // No commit after it yet: it stands after every row so far.
                None => after(),
            }
        })
        .collect())
}

fn push_order_key(binds: &mut Vec<rusqlite::types::Value>, key: &RenderOrderKey) {
    binds.push(rusqlite::types::Value::Integer(key.order_time_us));
    binds.push(rusqlite::types::Value::Text(key.machine_id.clone()));
    binds.push(rusqlite::types::Value::Text(key.provider.clone()));
    binds.push(rusqlite::types::Value::Text(key.opaque_source_id.clone()));
    binds.push(rusqlite::types::Value::Text(key.source_epoch.clone()));
    binds.push(rusqlite::types::Value::Integer(key.source_position));
    binds.push(rusqlite::types::Value::Integer(key.event_subordinal));
}
