//! Storage-v2 write lane methods: source epochs, media commits, session deletion, and raw reclaim.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::title::{
    compute_title_retry_delay_secs, is_path_like_title, is_retryable_title_row_error,
    is_title_anchor_replaceable, LIVE_CONSOLE_TITLE_RETRY_DELAY_SECS,
    LIVE_CONSOLE_TITLE_TERMINAL_RETRY_SECS, MAX_TITLE_ATTEMPTS,
};
use longhouse_catalog_core::validation::u64_key;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::dto::{
    media_object_dto, media_ref_dto, source_epoch_dto, MEDIA_OBJECT_SELECT_COLS,
    MEDIA_REF_SELECT_COLS, SOURCE_EPOCH_SELECT_COLS,
};
use crate::store::{CatalogReadStore, StoreError};
use crate::store_title_dep::title_origin_exclusion_sql;
use crate::writer_runtime::CatalogWriteStore;

pub struct MediaSessionRefInput {
    pub session_id: String,
    pub envelope_id: Option<String>,
    pub ref_key: String,
}

/// Raise `transcript_revision` of each session to `commit_seq`: the catalog
/// commit that last changed anything a transcript row shows. It draws from the
/// global commit sequence, so it only rises (0 before the first transcript
/// write), and clients compare it with the one they hold to decide whether to
/// read. A writer that changes a row or its decoration must call this in its
/// own transaction: envelope commits, render generation recompute or
/// promotion, a semantic repair that re-seals an object or corrects an
/// abandoned count, provider facts backfilled for held bytes, an input receipt
/// linked to its user row, and a media object that changes (for every session
/// with an active ref). Writes that change no row must NOT call it: settling
/// objects, runtime, title and read-state writes. Doing so would make every
/// open page re-read several times a second during a turn. A render
/// generation's `commit_seq` was rejected as the coordinate: facts on raw-only
/// envelopes, input links written after the render commit, late media and
/// semantic repairs change rows without moving it.
pub fn advance_transcript_revision(
    conn: &Connection,
    session_ids: &[String],
    commit_seq: i64,
) -> Result<(), StoreError> {
    let mut ids: Vec<String> = session_ids
        .iter()
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    ids.sort();
    for chunk in ids.chunks(500) {
        let placeholders: String = (0..chunk.len())
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "UPDATE sessions SET transcript_revision = ?1 \
             WHERE session_id IN ({placeholders}) AND transcript_revision < ?1"
        );
        let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
        binds.push(&commit_seq);
        for sid in chunk {
            binds.push(sid);
        }
        conn.execute(&sql, rusqlite::params_from_iter(binds))
            .map_err(StoreError::from)?;
    }
    Ok(())
}

fn delete_bounded_live_session_state(
    conn: &Connection,
    session_key: &str,
    deleted_ts: &str,
) -> Result<i64, StoreError> {
    let mut stmt = conn
        .prepare("SELECT id FROM live_session_threads WHERE session_id = ?1")
        .map_err(StoreError::from)?;
    let thread_ids: Vec<String> = stmt
        .query_map([session_key], |r| r.get(0))
        .map_err(StoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)?;

    let mut run_ids: Vec<String> = Vec::new();
    if !thread_ids.is_empty() {
        let ph = (0..thread_ids.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let q = format!("SELECT id FROM live_session_runs WHERE thread_id IN ({ph})");
        let mut s = conn.prepare(&q).map_err(StoreError::from)?;
        run_ids = s
            .query_map(rusqlite::params_from_iter(thread_ids.iter()), |r| r.get(0))
            .map_err(StoreError::from)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)?;
    }

    let mut removed: i64 = 0;
    if !run_ids.is_empty() {
        let ph = (0..run_ids.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        removed += conn
            .execute(
                &format!("DELETE FROM live_session_connections WHERE run_id IN ({ph})"),
                rusqlite::params_from_iter(run_ids.iter()),
            )
            .map_err(StoreError::from)? as i64;
        removed += conn
            .execute(
                &format!("DELETE FROM live_session_runs WHERE id IN ({ph})"),
                rusqlite::params_from_iter(run_ids.iter()),
            )
            .map_err(StoreError::from)? as i64;
    }
    if !thread_ids.is_empty() {
        let ph = (0..thread_ids.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        removed += conn
            .execute(
                &format!("DELETE FROM live_session_thread_aliases WHERE thread_id IN ({ph})"),
                rusqlite::params_from_iter(thread_ids.iter()),
            )
            .map_err(StoreError::from)? as i64;
        removed += conn
            .execute(
                &format!("DELETE FROM live_session_threads WHERE id IN ({ph})"),
                rusqlite::params_from_iter(thread_ids.iter()),
            )
            .map_err(StoreError::from)? as i64;
    }

    for table in [
        "live_session_catalog",
        "live_timeline_cards",
        "live_session_launch_attempts",
        "live_sessions",
        "live_runtime_state",
        "live_interaction_requests",
        "live_control_leases",
        "live_launch_readiness",
        "live_session_live_previews",
        "live_machine_control_operations",
        "live_session_input_attachments",
        "live_session_input_receipts",
    ] {
        let q = format!("DELETE FROM {table} WHERE session_id = ?1");
        removed += conn.execute(&q, [session_key]).map_err(StoreError::from)? as i64;
    }

    conn.execute(
        "UPDATE notification_client_presence SET session_id = NULL, updated_at = ?1 WHERE session_id = ?2",
        params![deleted_ts, session_key],
    )
    .map_err(StoreError::from)?;
    conn.execute(
        "UPDATE apns_live_activity_registrations SET ended_at = ?1, updated_at = ?1 \
         WHERE session_id = ?2 AND ended_at IS NULL",
        params![deleted_ts, session_key],
    )
    .map_err(StoreError::from)?;

    Ok(removed)
}

impl CatalogReadStore {
    pub fn plan_retired_raw_reclaim(
        &self,
        retired_before: DateTime<Utc>,
        after_source: Option<&[String; 3]>,
        max_objects: i64,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let max_obj = max_objects.clamp(1, 50_000) as usize;
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut sources: Vec<Value> = Vec::new();
            let mut gathered: usize = 0;
            let mut cursor: Option<[String; 3]> = after_source.cloned();
            let mut done = false;

            while gathered < max_obj {
                let batch: Vec<[String; 3]> = if let Some(ref cur) = cursor {
                    let mut stmt = conn.prepare(
                        "SELECT DISTINCT machine_id, provider, opaque_source_id \
                         FROM raw_objects \
                         WHERE (machine_id, provider, opaque_source_id) > (?1, ?2, ?3) \
                         ORDER BY machine_id, provider, opaque_source_id \
                         LIMIT 200",
                    )?;
                    let rows = stmt
                        .query_map(params![cur[0], cur[1], cur[2]], |r| {
                            Ok([
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ])
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT DISTINCT machine_id, provider, opaque_source_id \
                         FROM raw_objects \
                         ORDER BY machine_id, provider, opaque_source_id \
                         LIMIT 200",
                    )?;
                    let rows = stmt
                        .query_map([], |r| {
                            Ok([
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                            ])
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    rows
                };

                if batch.is_empty() {
                    done = true;
                    break;
                }

                for source in batch {
                    cursor = Some(source.clone());
                    let mut stmt = conn.prepare(
                        "SELECT envelope_id, object_path, object_hash, compressed_size, retired_at, reclaimed_at \
                         FROM raw_objects \
                         WHERE machine_id = ?1 AND provider = ?2 AND opaque_source_id = ?3",
                    )?;
                    let rows: Vec<(String, String, String, i64, Option<String>, Option<String>)> =
                        stmt.query_map(params![source[0], source[1], source[2]], |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                                r.get(4)?,
                                r.get(5)?,
                            ))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;

                    let mut candidates: Vec<Value> = Vec::new();
                    let mut live: Vec<Value> = Vec::new();
                    for (env_id, obj_path, obj_hash, comp_size, retired_at, reclaimed_at) in rows {
                        let dto = json!({
                            "envelope_id": env_id,
                            "object_path": obj_path,
                            "object_hash": obj_hash,
                            "compressed_size": comp_size,
                        });
                        if retired_at.is_none() {
                            live.push(dto);
                        } else if reclaimed_at.is_none() {
                            if let Some(dt) = retired_at.as_deref().and_then(parse_sqlite_utc) {
                                if dt < retired_before {
                                    candidates.push(dto);
                                }
                            }
                        }
                    }

                    if candidates.is_empty() {
                        continue;
                    }
                    gathered += candidates.len() + live.len();
                    sources.push(json!({
                        "machine_id": source[0],
                        "provider": source[1],
                        "opaque_source_id": source[2],
                        "candidates": candidates,
                        "live": live,
                    }));
                    if gathered >= max_obj {
                        break;
                    }
                }
            }

            Ok(json!({
                "sources": sources,
                "next_source": cursor.map(|c| json!([c[0], c[1], c[2]])).unwrap_or(Value::Null),
                "done": done,
            }))
        })
    }
}

impl CatalogWriteStore {
    #[allow(clippy::too_many_arguments)]
    pub fn open_source_epoch(
        &mut self,
        tenant_id: &str,
        machine_id: &str,
        provider: &str,
        opaque_source_id: &str,
        source_epoch: &str,
        range_kind: &str,
        predecessor_source_epoch: Option<&str>,
        opened_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let opened_ts = format_sqlite_naive_utc(opened_at);
        self.with_write_tx(|conn| {
            let select_sql = format!(
                "SELECT {SOURCE_EPOCH_SELECT_COLS} FROM source_epochs WHERE source_epoch = ?1"
            );
            let existing = conn
                .query_row(&select_sql, [source_epoch], |r| {
                    Ok((
                        r.get::<_, String>("tenant_id")?,
                        r.get::<_, String>("machine_id")?,
                        r.get::<_, String>("provider")?,
                        r.get::<_, String>("opaque_source_id")?,
                        r.get::<_, String>("range_kind")?,
                        r.get::<_, Option<String>>("predecessor_source_epoch")?,
                        r.get::<_, String>("opened_at")?,
                        r.get::<_, i64>("commit_seq")?,
                        source_epoch_dto(r)?,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_t, ex_m, ex_p, ex_o, ex_rk, ex_pred, ex_opened, ex_cseq, dto)) =
                existing
            {
                let exact = ex_t == tenant_id
                    && ex_m == machine_id
                    && ex_p == provider
                    && ex_o == opaque_source_id
                    && ex_rk == range_kind
                    && ex_pred.as_deref() == predecessor_source_epoch
                    && parse_sqlite_utc(&ex_opened) == Some(opened_at);
                if !exact {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "source_epoch_conflict": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                return Ok(json!({
                    "created": false,
                    "exact_replay": true,
                    "source_epoch": dto,
                    "commit_seq": ex_cseq.to_string(),
                }));
            }

            let mut open_stmt = conn
                .prepare(
                    "SELECT source_epoch FROM source_epochs \
                     WHERE tenant_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                       AND opaque_source_id = ?4 AND state = 'open' \
                     ORDER BY opened_at DESC",
                )
                .map_err(StoreError::from)?;
            let open_ids: Vec<String> = open_stmt
                .query_map(
                    params![tenant_id, machine_id, provider, opaque_source_id],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;

            if let Some(pred_id) = predecessor_source_epoch {
                let pred = conn
                    .query_row(
                        "SELECT tenant_id, machine_id, provider, opaque_source_id, state \
                         FROM source_epochs WHERE source_epoch = ?1",
                        [pred_id],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let valid_pred = match pred {
                    Some((pt, pm, pp, po, ps)) => {
                        pt == tenant_id
                            && pm == machine_id
                            && pp == provider
                            && po == opaque_source_id
                            && ps == "open"
                    }
                    None => false,
                };
                if !valid_pred || open_ids.iter().any(|id| id != pred_id) {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "source_epoch_conflict": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            } else if !open_ids.is_empty() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "source_epoch_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let commit_ts = format_sqlite_naive_utc(commit_time);

            if let Some(pred_id) = predecessor_source_epoch {
                conn.execute(
                    "UPDATE source_epochs \
                     SET state = 'closed', replaced_by_source_epoch = ?1, closed_at = ?2, \
                         close_reason = 'replaced', closed_commit_seq = ?3, updated_at = ?4 \
                     WHERE source_epoch = ?5",
                    params![source_epoch, opened_ts, commit_seq, commit_ts, pred_id],
                )
                .map_err(StoreError::from)?;
            }

            let zero_key = u64_key(0);
            conn.execute(
                "INSERT INTO source_epochs (\
                    source_epoch, tenant_id, machine_id, provider, opaque_source_id, \
                    range_kind, state, predecessor_source_epoch, accepted_through, \
                    object_count, commit_seq, opened_at, created_at, updated_at\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7, ?8, 0, ?9, ?10, ?11, ?11)",
                params![
                    source_epoch,
                    tenant_id,
                    machine_id,
                    provider,
                    opaque_source_id,
                    range_kind,
                    predecessor_source_epoch,
                    zero_key,
                    commit_seq,
                    opened_ts,
                    commit_ts,
                ],
            )
            .map_err(StoreError::from)?;

            let dto = conn
                .query_row(&select_sql, [source_epoch], source_epoch_dto)
                .map_err(StoreError::from)?;
            Ok(json!({
                "created": true,
                "exact_replay": false,
                "source_epoch": dto,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_media_object(
        &mut self,
        media_hash: &str,
        state: &str,
        mime_type: Option<&str>,
        byte_size: Option<i64>,
        object_path: Option<&str>,
        session_refs: &[MediaSessionRefInput],
        observed_at: DateTime<Utc>,
        thumb_hash: Option<&str>,
        derived_from: Option<&str>,
        width: Option<i64>,
        height: Option<i64>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            for r in session_refs {
                let del: Option<i64> = conn
                    .query_row(
                        "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                        [&r.session_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                if let Some(del_rev) = del {
                    return Ok(json!({
                        "session_deleted": true,
                        "deletion_revision": del_rev.to_string(),
                    }));
                }
                if let Some(ref env_id) = r.envelope_id {
                    let raw_row = conn
                        .query_row(
                            "SELECT session_id, retired_at FROM raw_objects WHERE envelope_id = ?1",
                            [env_id],
                            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    let valid = match raw_row {
                        Some((sid, retired)) => retired.is_none() && sid == r.session_id,
                        None => false,
                    };
                    if !valid {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({
                            "manifest_conflict": true,
                            "commit_seq": cseq.to_string(),
                        }));
                    }
                }
            }

            let media_sql = format!(
                "SELECT {MEDIA_OBJECT_SELECT_COLS} FROM media_objects WHERE media_hash = ?1"
            );
            #[allow(clippy::type_complexity)]
            let existing = conn
                .query_row(&media_sql, [media_hash], |r| {
                    Ok((
                        r.get::<_, String>("state")?,
                        r.get::<_, Option<String>>("mime_type")?,
                        r.get::<_, Option<i64>>("byte_size")?,
                        r.get::<_, Option<String>>("object_path")?,
                        r.get::<_, Option<String>>("thumb_hash")?,
                        r.get::<_, Option<String>>("derived_from")?,
                        r.get::<_, Option<i64>>("width")?,
                        r.get::<_, Option<i64>>("height")?,
                        r.get::<_, Option<String>>("verified_at")?,
                        r.get::<_, i64>("commit_seq")?,
                        media_object_dto(r)?,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_state, _, ex_size, _, _, _, _, _, _, _, _)) = &existing {
                if ex_state == "deleted" && state != "deleted" {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "manifest_conflict": true, "commit_seq": cseq.to_string() }));
                }
                if let (Some(es), Some(bs)) = (ex_size, byte_size) {
                    if *es != bs {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({ "manifest_conflict": true, "commit_seq": cseq.to_string() }));
                    }
                }
                let allowed = match ex_state.as_str() {
                    "missing" => matches!(state, "missing" | "present" | "corrupt" | "deleted"),
                    "present" => matches!(state, "present" | "corrupt" | "deleted"),
                    "corrupt" => matches!(state, "corrupt" | "present" | "deleted"),
                    "deleted" => state == "deleted",
                    _ => false,
                };
                if !allowed {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "manifest_conflict": true, "commit_seq": cseq.to_string() }));
                }
                if state == "deleted" {
                    let active_ref: Option<i64> = conn
                        .query_row(
                            "SELECT id FROM session_media_refs WHERE media_hash = ?1 AND state = 'active' LIMIT 1",
                            [media_hash],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    if active_ref.is_some() {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({ "manifest_conflict": true, "commit_seq": cseq.to_string() }));
                    }
                    let still_named: Option<String> = conn
                        .query_row(
                            "SELECT media_hash FROM media_objects WHERE thumb_hash = ?1 AND state != 'deleted' LIMIT 1",
                            [media_hash],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    if still_named.is_some() {
                        let cseq = Self::current_commit_seq(conn)?;
                        return Ok(json!({ "manifest_conflict": true, "commit_seq": cseq.to_string() }));
                    }
                }
            }

            let mut existing_refs: HashMap<(String, Option<String>, String), (String, Option<String>, Option<i64>, Value)> =
                HashMap::new();
            if !session_refs.is_empty() {
                let mut sids: Vec<String> = session_refs
                    .iter()
                    .map(|r| r.session_id.clone())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                sids.sort();
                let ph: String = (0..sids.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT {MEDIA_REF_SELECT_COLS} FROM session_media_refs \
                     WHERE media_hash = ?1 AND session_id IN ({ph})"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(sids.len() + 1);
                binds.push(&media_hash);
                for s in &sids {
                    binds.push(s);
                }
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        Ok((
                            r.get::<_, String>("session_id")?,
                            r.get::<_, Option<String>>("envelope_id")?,
                            r.get::<_, String>("ref_key")?,
                            r.get::<_, String>("state")?,
                            r.get::<_, Option<String>>("retired_at")?,
                            r.get::<_, Option<i64>>("deletion_revision")?,
                            media_ref_dto(r)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for row in rows {
                    let (sid, env, rk, st, ret, drev, dto) = row.map_err(StoreError::from)?;
                    existing_refs.insert((sid, env, rk), (st, ret, drev, dto));
                }
            }

            let mut new_refs: Vec<&MediaSessionRefInput> = Vec::new();
            for r in session_refs {
                let key = (r.session_id.clone(), r.envelope_id.clone(), r.ref_key.clone());
                if let Some((st, ret, drev, _)) = existing_refs.get(&key) {
                    if st != "active" || ret.is_some() {
                        return Ok(json!({
                            "session_deleted": true,
                            "deletion_revision": drev.unwrap_or(0).to_string(),
                        }));
                    }
                } else {
                    new_refs.push(r);
                }
            }

            let object_changed = match &existing {
                None => true,
                Some((ex_state, ex_mime, ex_size, ex_path, ex_thumb, ex_deriv, ex_w, ex_h, _, _, _)) => {
                    ex_state != state
                        || (ex_mime.is_none() && mime_type.is_some())
                        || (ex_size.is_none() && byte_size.is_some())
                        || (ex_path.is_none() && object_path.is_some())
                        || (ex_thumb.is_none() && thumb_hash.is_some())
                        || (ex_deriv.is_none() && derived_from.is_some())
                        || (ex_w.is_none() && width.is_some())
                        || (ex_h.is_none() && height.is_some())
                }
            };

            if !object_changed && new_refs.is_empty() {
                let (_, _, _, _, _, _, _, _, _, ex_cseq, ex_dto) = existing.unwrap();
                let selected: Vec<Value> = session_refs
                    .iter()
                    .filter_map(|r| {
                        let k = (r.session_id.clone(), r.envelope_id.clone(), r.ref_key.clone());
                        existing_refs.get(&k).map(|(_, _, _, dto)| dto.clone())
                    })
                    .collect();
                return Ok(json!({
                    "created": false,
                    "changed": false,
                    "exact_replay": true,
                    "media": ex_dto,
                    "refs": selected,
                    "commit_seq": ex_cseq.to_string(),
                }));
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let verified_ts: Option<&str> = if state == "present" { Some(&obs_ts) } else { None };
            let deleted_ts: Option<&str> = if state == "deleted" { Some(&obs_ts) } else { None };

            if existing.is_none() {
                conn.execute(
                    "INSERT INTO media_objects (\
                        media_hash, state, mime_type, byte_size, object_path, thumb_hash, \
                        derived_from, width, height, commit_seq, observed_at, verified_at, \
                        deleted_at, created_at, updated_at\
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
                    params![
                        media_hash,
                        state,
                        mime_type,
                        byte_size,
                        object_path,
                        thumb_hash,
                        derived_from,
                        width,
                        height,
                        commit_seq,
                        obs_ts,
                        verified_ts,
                        deleted_ts,
                        commit_ts,
                    ],
                )
                .map_err(StoreError::from)?;
            } else if object_changed {
                let (_, ex_mime, ex_size, ex_path, ex_thumb, ex_deriv, ex_w, ex_h, ex_ver, _, _) =
                    existing.as_ref().unwrap();
                let next_thumb = ex_thumb.as_deref().or(thumb_hash);
                let next_deriv = ex_deriv.as_deref().or(derived_from);
                let next_w = (*ex_w).or(width);
                let next_h = (*ex_h).or(height);
                let next_mime = ex_mime.as_deref().or(mime_type);
                let next_size = (*ex_size).or(byte_size);
                let next_path = object_path.or(ex_path.as_deref());
                let next_ver = if state == "present" {
                    Some(obs_ts.as_str())
                } else {
                    ex_ver.as_deref()
                };
                conn.execute(
                    "UPDATE media_objects \
                     SET state = ?1, thumb_hash = ?2, derived_from = ?3, width = ?4, height = ?5, \
                         mime_type = ?6, byte_size = ?7, object_path = ?8, commit_seq = ?9, \
                         observed_at = ?10, verified_at = ?11, deleted_at = ?12, updated_at = ?13 \
                     WHERE media_hash = ?14",
                    params![
                        state,
                        next_thumb,
                        next_deriv,
                        next_w,
                        next_h,
                        next_mime,
                        next_size,
                        next_path,
                        commit_seq,
                        obs_ts,
                        next_ver,
                        deleted_ts,
                        commit_ts,
                        media_hash,
                    ],
                )
                .map_err(StoreError::from)?;
            }

            for r in &new_refs {
                conn.execute(
                    "INSERT INTO session_media_refs \
                     (session_id, media_hash, envelope_id, ref_key, state, commit_seq, created_at) \
                     VALUES (?1, ?2, ?3, ?4, 'active', ?5, ?6)",
                    params![r.session_id, media_hash, r.envelope_id, r.ref_key, commit_seq, commit_ts],
                )
                .map_err(StoreError::from)?;
            }

            let media_dto = conn
                .query_row(&media_sql, [media_hash], media_object_dto)
                .map_err(StoreError::from)?;

            let mut persisted_by_key: HashMap<(String, Option<String>, String), Value> =
                HashMap::new();
            if !session_refs.is_empty() {
                let mut sids: Vec<String> = session_refs
                    .iter()
                    .map(|r| r.session_id.clone())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                sids.sort();
                let ph: String = (0..sids.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT {MEDIA_REF_SELECT_COLS} FROM session_media_refs \
                     WHERE media_hash = ?1 AND session_id IN ({ph})"
                );
                let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(sids.len() + 1);
                binds.push(&media_hash);
                for s in &sids {
                    binds.push(s);
                }
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        Ok((
                            r.get::<_, String>("session_id")?,
                            r.get::<_, Option<String>>("envelope_id")?,
                            r.get::<_, String>("ref_key")?,
                            media_ref_dto(r)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for row in rows {
                    let (sid, env, rk, dto) = row.map_err(StoreError::from)?;
                    persisted_by_key.insert((sid, env, rk), dto);
                }
            }

            let ref_dtos: Vec<Value> = session_refs
                .iter()
                .filter_map(|r| {
                    let k = (r.session_id.clone(), r.envelope_id.clone(), r.ref_key.clone());
                    persisted_by_key.get(&k).cloned()
                })
                .collect();

            let mut aff_stmt = conn
                .prepare(
                    "SELECT DISTINCT session_id FROM session_media_refs \
                     WHERE media_hash = ?1 AND retired_at IS NULL ORDER BY session_id",
                )
                .map_err(StoreError::from)?;
            let affected_session_ids: Vec<String> = aff_stmt
                .query_map([media_hash], |r| r.get(0))
                .map_err(StoreError::from)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(StoreError::from)?;

            advance_transcript_revision(conn, &affected_session_ids, commit_seq)?;

            Ok(json!({
                "created": existing.is_none(),
                "changed": true,
                "affected_session_ids": affected_session_ids,
                "exact_replay": false,
                "media": media_dto,
                "refs": ref_dtos,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn delete_storage_session(
        &mut self,
        session_id: &str,
        deletion_id: &str,
        reason: Option<&str>,
        deleted_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let del_ts = format_sqlite_naive_utc(deleted_at);
        let embedding_id = self.embedding_projector_id.clone();
        self.with_write_tx(|conn| {
            let existing = conn
                .query_row(
                    "SELECT deletion_id, deletion_revision, commit_seq \
                     FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
                )
                .optional()
                .map_err(StoreError::from)?;

            if let Some((ex_del_id, ex_del_rev, ex_cseq)) = existing {
                return Ok(json!({
                    "changed": false,
                    "exact_replay": ex_del_id == deletion_id,
                    "session_id": session_id,
                    "deletion_id": ex_del_id,
                    "deletion_revision": ex_del_rev.to_string(),
                    "commit_seq": ex_cseq.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, deleted_at)?;
            conn.execute(
                "INSERT INTO session_tombstones \
                 (session_id, deletion_id, deletion_revision, deleted_at, reason, commit_seq) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?3)",
                params![session_id, deletion_id, commit_seq, del_ts, reason],
            )
            .map_err(StoreError::from)?;

            let retired_raw = conn
                .execute(
                    "UPDATE raw_objects SET retired_at = ?1, retirement_revision = ?2 \
                     WHERE session_id = ?3 AND retired_at IS NULL",
                    params![del_ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)? as i64;
            let retired_render = conn
                .execute(
                    "UPDATE render_objects SET retired_at = ?1, retirement_revision = ?2 \
                     WHERE session_id = ?3 AND retired_at IS NULL",
                    params![del_ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)? as i64;
            let retired_generations = conn
                .execute(
                    "UPDATE render_generations \
                     SET state = 'superseded', superseded_at = ?1, updated_at = ?1, commit_seq = ?2 \
                     WHERE session_id = ?3 AND state != 'superseded'",
                    params![del_ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)? as i64;
            let retired_media_refs = conn
                .execute(
                    "UPDATE session_media_refs \
                     SET state = 'retired', retired_at = ?1, deletion_revision = ?2, commit_seq = ?2 \
                     WHERE session_id = ?3 AND state = 'active'",
                    params![del_ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)? as i64;

            let updated_sessions = conn
                .execute(
                    "UPDATE sessions \
                     SET ended_at = COALESCE(ended_at, ?1), updated_at = ?1, commit_seq = ?2 \
                     WHERE session_id = ?3",
                    params![del_ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)?;

            if updated_sessions > 0 {
                let known_projectors = ["semantic-v2", "search-v2", embedding_id.as_str()];
                for proj in known_projectors {
                    let exists: Option<i64> = conn
                        .query_row(
                            "SELECT 1 FROM projector_state WHERE projector = ?1 AND session_id = ?2",
                            params![proj, session_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(StoreError::from)?;
                    if exists.is_none() {
                        conn.execute(
                            "INSERT INTO projector_state (\
                                projector, session_id, desired_revision, desired_at, \
                                completed_revision, status, failure_count, commit_seq, \
                                created_at, updated_at\
                             ) VALUES (?1, ?2, ?3, ?4, 0, 'idle', 0, ?3, ?4, ?4)",
                            params![proj, session_id, commit_seq, del_ts],
                        )
                        .map_err(StoreError::from)?;
                    } else {
                        conn.execute(
                            "UPDATE projector_state \
                             SET desired_revision = ?1, desired_at = ?2, claimed_revision = NULL, \
                                 claim_token = NULL, worker_id = NULL, claim_expires_at = NULL, \
                                 status = 'idle', retry_at = NULL, commit_seq = ?1, updated_at = ?2 \
                             WHERE projector = ?3 AND session_id = ?4",
                            params![commit_seq, del_ts, proj, session_id],
                        )
                        .map_err(StoreError::from)?;
                    }
                }
            }

            conn.execute(
                "DELETE FROM render_shadow_envelopes WHERE session_id = ?1",
                [session_id],
            )
            .map_err(StoreError::from)?;
            let live_deleted = delete_bounded_live_session_state(conn, session_id, &del_ts)?;

            Ok(json!({
                "changed": true,
                "exact_replay": false,
                "session_id": session_id,
                "deletion_id": deletion_id,
                "deletion_revision": commit_seq.to_string(),
                "retired_raw_objects": retired_raw,
                "retired_render_objects": retired_render,
                "retired_render_generations": retired_generations,
                "retired_media_refs": retired_media_refs,
                "live_rows_removed": live_deleted,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn mark_raw_objects_reclaimed(
        &mut self,
        envelope_ids: &[String],
        proof_envelope_ids: &[String],
        retired_before: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        if envelope_ids.is_empty() {
            return Ok(json!({ "marked": [], "stale_proof": false }));
        }
        let now_ts = format_sqlite_naive_utc(Utc::now());
        let unique_proofs: Vec<String> = proof_envelope_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        self.with_write_tx(|conn| {
            // The caller proves payload equality. Recheck membership under the
            // writer lock before marking anything, including across SQL chunks.
            let mut live_scopes = HashSet::new();
            for (ids, proving) in [(unique_proofs.as_slice(), true), (envelope_ids, false)] {
                for chunk in ids.chunks(500) {
                    let ph = vec!["?"; chunk.len()].join(",");
                    let q = format!(
                        "SELECT tenant_id, machine_id, provider, opaque_source_id, session_id, \
                                range_kind, provenance_kind, retired_at IS NULL \
                         FROM raw_objects WHERE envelope_id IN ({ph})"
                    );
                    let mut stmt = conn.prepare(&q)?;
                    let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
                    let mut found = 0;
                    while let Some(row) = rows.next()? {
                        found += 1;
                        let scope: [String; 7] = [
                            row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?,
                            row.get(4)?, row.get(5)?, row.get(6)?,
                        ];
                        let live: bool = row.get(7)?;
                        if proving && live {
                            live_scopes.insert(scope);
                        } else if proving || !live_scopes.contains(&scope) {
                            return Ok(json!({ "marked": [], "stale_proof": true }));
                        }
                    }
                    if found != chunk.len() {
                        return Ok(json!({ "marked": [], "stale_proof": true }));
                    }
                }
            }

            let mut marked: Vec<Value> = Vec::new();
            for chunk in envelope_ids.chunks(500) {
                let ph: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT envelope_id, object_path, object_hash, compressed_size, retired_at \
                     FROM raw_objects WHERE envelope_id IN ({ph}) AND reclaimed_at IS NULL"
                );
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rows: Vec<(String, String, String, i64, Option<String>)> = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .map_err(StoreError::from)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(StoreError::from)?;

                let mut to_mark: Vec<String> = Vec::new();
                for (env_id, obj_path, obj_hash, comp_size, retired_at) in rows {
                    if let Some(dt) = retired_at.as_deref().and_then(parse_sqlite_utc) {
                        if dt < retired_before {
                            to_mark.push(env_id.clone());
                            marked.push(json!({
                                "envelope_id": env_id,
                                "object_path": obj_path,
                                "object_hash": obj_hash,
                                "compressed_size": comp_size,
                            }));
                        }
                    }
                }
                if !to_mark.is_empty() {
                    let upd_ph: String = (0..to_mark.len())
                        .map(|i| format!("?{}", i + 2))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let upd_q = format!(
                        "UPDATE raw_objects SET reclaimed_at = ?1 WHERE envelope_id IN ({upd_ph})"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(to_mark.len() + 1);
                    binds.push(&now_ts);
                    for id in &to_mark {
                        binds.push(id);
                    }
                    conn.execute(&upd_q, rusqlite::params_from_iter(binds))
                        .map_err(StoreError::from)?;
                }
            }

            Ok(json!({ "marked": marked, "stale_proof": false }))
        })
    }

    pub fn complete_storage_title(
        &mut self,
        session_id: &str,
        title: &str,
        completed_at: DateTime<Utc>,
        source: &str,
    ) -> Result<Value, StoreError> {
        if is_path_like_title(title) {
            return Err(StoreError::Sqlite("path_like_title".to_string()));
        }
        let ts = format_sqlite_naive_utc(completed_at);
        let session_exclusion = title_origin_exclusion_sql(
            "s",
            "machine_id",
            Some("COALESCE(s.is_subagent, 0) = 1"),
        );
        let console_exclusion = title_origin_exclusion_sql("c", "device_id", None);
        self.with_write_tx(|conn| {
            let existing_sql = format!(
                "SELECT s.anchor_title, s.anchor_title_source, \
                        NOT {session_exclusion} AS origin_eligible, \
                        EXISTS (SELECT 1 FROM live_session_threads t WHERE t.session_id = s.session_id AND t.is_primary = 1 AND t.branch_kind = 'subagent') AS worker_only, \
                        EXISTS (SELECT 1 FROM live_session_threads t WHERE t.session_id = s.session_id AND t.is_primary = 1 AND t.branch_kind = 'continuation') AS is_continuation \
                 FROM sessions s WHERE s.session_id = ?1 LIMIT 1"
            );
            let existing = conn
                .query_row(&existing_sql, [session_id], |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)? != 0,
                        r.get::<_, i64>(3)? != 0,
                        r.get::<_, i64>(4)? != 0,
                    ))
                })
                .optional()
                .map_err(StoreError::from)?;

            let Some((anchor_title, anchor_source, origin_eligible, worker_only, is_continuation)) =
                existing
            else {
                let live_sql = format!(
                    "SELECT c.anchor_title, c.anchor_title_source, \
                            (COALESCE(c.hidden_from_default_timeline, 0) = 0 AND NOT {console_exclusion}) AS origin_eligible, \
                            COALESCE(t.branch_kind, 'root') AS branch_kind \
                     FROM live_session_catalog c \
                     LEFT JOIN live_session_threads t ON t.session_id = c.session_id AND t.is_primary = 1 \
                     WHERE c.session_id = ?1 AND COALESCE(c.origin_kind, '') = 'console' LIMIT 1"
                );
                let live = conn
                    .query_row(&live_sql, [session_id], |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i64>(2)? != 0,
                            r.get::<_, String>(3)?,
                        ))
                    })
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((anchor_title, anchor_source, origin_eligible, branch_kind)) = live else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "changed": false,
                        "title": title,
                        "missing": true,
                        "commit_seq": cseq.to_string(),
                    }));
                };
                if branch_kind != "root" && source != "user" {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "changed": false,
                        "title": title,
                        "ineligible": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let anchored = anchor_title.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
                let user_override = source == "user";
                let promotion = anchored
                    && source == "ai"
                    && is_title_anchor_replaceable(anchor_title.as_deref(), anchor_source.as_deref());
                if anchored && !promotion && !user_override {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "changed": false,
                        "title": anchor_title.unwrap_or_default(),
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let bypass_ai_eligibility = matches!(source, "provider" | "user");
                if !bypass_ai_eligibility && !origin_eligible {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "changed": false,
                        "title": title,
                        "ineligible": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let commit_seq = Self::advance_commit_seq(conn, completed_at)?;
                let changed = conn
                    .execute(
                        "UPDATE live_session_catalog \
                         SET anchor_title = ?1, anchor_title_source = ?2, summary_title = ?1, \
                             title_retry_at = NULL, title_last_error = NULL, updated_at = ?3 \
                         WHERE session_id = ?4",
                        params![title, source, ts, session_id],
                    )
                    .map_err(StoreError::from)?;
                if changed > 0 {
                    conn.execute(
                        "UPDATE live_timeline_cards SET summary_title = ?1 WHERE session_id = ?2",
                        params![title, session_id],
                    )
                    .map_err(StoreError::from)?;
                }
                return Ok(json!({
                    "changed": changed > 0,
                    "title": title,
                    "commit_seq": commit_seq.to_string(),
                }));
            };

            if is_continuation && source != "user" {
                let cseq = Self::current_commit_seq(conn)?;
                let cur_title = anchor_title
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(title);
                return Ok(json!({
                    "changed": false,
                    "title": cur_title,
                    "ineligible": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let anchored = anchor_title.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
            let user_override = source == "user";
            let promotion = anchored
                && source == "ai"
                && is_title_anchor_replaceable(anchor_title.as_deref(), anchor_source.as_deref());
            if anchored && !promotion && !user_override {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "changed": false,
                    "title": anchor_title.unwrap_or_default(),
                    "commit_seq": cseq.to_string(),
                }));
            }

            let bypass_ai_eligibility = matches!(source, "provider" | "user");
            if !bypass_ai_eligibility && (!origin_eligible || worker_only) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "changed": false,
                    "title": title,
                    "ineligible": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, completed_at)?;
            let changed = conn
                .execute(
                    "UPDATE sessions \
                     SET anchor_title = ?1, anchor_title_source = ?2, summary_title = ?1, \
                         title_last_attempt_at = ?3, title_retry_at = NULL, title_last_error = NULL, \
                         title_dependency_incident_id = NULL, commit_seq = ?4, updated_at = ?3 \
                     WHERE session_id = ?5",
                    params![title, source, ts, commit_seq, session_id],
                )
                .map_err(StoreError::from)?;

            if changed > 0 {
                conn.execute(
                    "UPDATE live_session_catalog \
                     SET anchor_title = ?1, anchor_title_source = ?2, summary_title = ?1, \
                         title_retry_at = NULL, title_last_error = NULL, updated_at = ?3 \
                     WHERE session_id = ?4",
                    params![title, source, ts, session_id],
                )
                .map_err(StoreError::from)?;
                conn.execute(
                    "UPDATE live_timeline_cards SET summary_title = ?1 WHERE session_id = ?2",
                    params![title, session_id],
                )
                .map_err(StoreError::from)?;
            }

            Ok(json!({
                "changed": changed > 0,
                "title": title,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn fail_storage_title(
        &mut self,
        session_id: &str,
        reason: &str,
        failed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let failed_ts = format_sqlite_naive_utc(failed_at);
        let reason_trunc: String = reason.chars().take(128).collect();
        self.with_write_tx(|conn| {
            let row = conn
                .query_row(
                    "SELECT anchor_title, title_attempt_count, title_last_error, anchor_title_source \
                     FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let Some((anchor_title, cur_attempts, last_err, anchor_source)) = row else {
                let live: Option<(Option<String>, Option<String>, String)> = conn
                    .query_row(
                        "SELECT c.anchor_title, c.anchor_title_source, \
                                COALESCE(t.branch_kind, 'root') \
                         FROM live_session_catalog c \
                         LEFT JOIN live_session_threads t \
                           ON t.session_id = c.session_id AND t.is_primary = 1 \
                         WHERE c.session_id = ?1 AND COALESCE(c.origin_kind, '') = 'console' \
                         LIMIT 1",
                        [session_id],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((anchor_title, anchor_source, branch_kind)) = live else {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
                };
                if branch_kind != "root" {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
                }
                if !is_title_anchor_replaceable(anchor_title.as_deref(), anchor_source.as_deref()) {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
                }
                let retryable = is_retryable_title_row_error(reason);
                let delay_secs = if retryable {
                    LIVE_CONSOLE_TITLE_RETRY_DELAY_SECS
                } else {
                    LIVE_CONSOLE_TITLE_TERMINAL_RETRY_SECS
                };
                let retry_dt = failed_at + ChronoDuration::seconds(delay_secs);
                let retry_ts = format_sqlite_naive_utc(retry_dt);
                let commit_seq = Self::advance_commit_seq(conn, failed_at)?;
                let keep_provider_anchor = anchor_title
                    .as_deref()
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
                    && anchor_source.as_deref() == Some("provider");
                if !retryable && !keep_provider_anchor {
                    conn.execute(
                        "UPDATE live_session_catalog \
                         SET anchor_title = NULL, summary_title = NULL, \
                             title_retry_at = ?1, title_last_error = ?2, updated_at = ?3 \
                         WHERE session_id = ?4",
                        params![retry_ts, reason_trunc, failed_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
                    conn.execute(
                        "UPDATE live_timeline_cards SET summary_title = NULL WHERE session_id = ?1",
                        [session_id],
                    )
                    .map_err(StoreError::from)?;
                } else {
                    conn.execute(
                        "UPDATE live_session_catalog \
                         SET title_retry_at = ?1, title_last_error = ?2, updated_at = ?3 \
                         WHERE session_id = ?4",
                        params![retry_ts, reason_trunc, failed_ts, session_id],
                    )
                    .map_err(StoreError::from)?;
                }
                return Ok(json!({
                    "changed": true,
                    "terminal": !retryable,
                    "title": Value::Null,
                    "attempt_count": 1,
                    "retry_at": format_python_utc_iso(retry_dt),
                    "commit_seq": commit_seq.to_string(),
                }));
            };

            let replaceable =
                is_title_anchor_replaceable(anchor_title.as_deref(), anchor_source.as_deref());
            let existing_retryable = last_err
                .as_deref()
                .map(is_retryable_title_row_error)
                .unwrap_or(false);

            if !replaceable || (cur_attempts >= MAX_TITLE_ATTEMPTS && !existing_retryable) {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({ "changed": false, "commit_seq": cseq.to_string() }));
            }

            let attempts = (cur_attempts + 1).min(MAX_TITLE_ATTEMPTS);
            let retryable = is_retryable_title_row_error(reason);
            let commit_seq = Self::advance_commit_seq(conn, failed_at)?;

            if attempts >= MAX_TITLE_ATTEMPTS && !retryable {
                let keep_provider_anchor = anchor_title
                    .as_deref()
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
                    && anchor_source.as_deref() == Some("provider");
                if keep_provider_anchor {
                    conn.execute(
                        "UPDATE sessions \
                         SET title_attempt_count = ?1, title_last_attempt_at = ?2, \
                             title_retry_at = ?2, title_last_error = ?3, \
                             commit_seq = ?4, updated_at = ?2 \
                         WHERE session_id = ?5",
                        params![attempts, failed_ts, reason_trunc, commit_seq, session_id],
                    )
                    .map_err(StoreError::from)?;
                    conn.execute(
                        "UPDATE live_session_catalog \
                         SET title_retry_at = ?1, title_last_error = ?2, updated_at = ?1 \
                         WHERE session_id = ?3",
                        params![failed_ts, reason_trunc, session_id],
                    )
                    .map_err(StoreError::from)?;
                } else {
                    conn.execute(
                        "UPDATE sessions \
                         SET anchor_title = NULL, summary_title = NULL, \
                             title_attempt_count = ?1, title_last_attempt_at = ?2, \
                             title_retry_at = ?2, title_last_error = ?3, \
                             commit_seq = ?4, updated_at = ?2 \
                         WHERE session_id = ?5",
                        params![attempts, failed_ts, reason_trunc, commit_seq, session_id],
                    )
                    .map_err(StoreError::from)?;
                    conn.execute(
                        "UPDATE live_session_catalog \
                         SET anchor_title = NULL, summary_title = NULL, \
                             title_retry_at = ?1, title_last_error = ?2, updated_at = ?1 \
                         WHERE session_id = ?3",
                        params![failed_ts, reason_trunc, session_id],
                    )
                    .map_err(StoreError::from)?;
                    conn.execute(
                        "UPDATE live_timeline_cards SET summary_title = NULL WHERE session_id = ?1",
                        [session_id],
                    )
                    .map_err(StoreError::from)?;
                }
                return Ok(json!({
                    "changed": true,
                    "terminal": true,
                    "title": Value::Null,
                    "attempt_count": attempts,
                    "retry_at": format_python_utc_iso(failed_at),
                    "commit_seq": commit_seq.to_string(),
                }));
            }

            let retry_dt = compute_title_retry_delay_secs(reason, attempts)
                .map(|secs| failed_at + ChronoDuration::seconds(secs));
            let retry_ts = retry_dt.map(format_sqlite_naive_utc);

            conn.execute(
                "UPDATE sessions \
                 SET title_attempt_count = ?1, title_last_attempt_at = ?2, \
                     title_retry_at = ?3, title_last_error = ?4, \
                     commit_seq = ?5, updated_at = ?2 \
                 WHERE session_id = ?6",
                params![attempts, failed_ts, retry_ts, reason_trunc, commit_seq, session_id],
            )
            .map_err(StoreError::from)?;
            conn.execute(
                "UPDATE live_session_catalog \
                 SET title_retry_at = ?1, title_last_error = ?2, updated_at = ?3 \
                 WHERE session_id = ?4",
                params![retry_ts, reason_trunc, failed_ts, session_id],
            )
            .map_err(StoreError::from)?;

            Ok(json!({
                "changed": true,
                "terminal": false,
                "title": Value::Null,
                "attempt_count": attempts,
                "retry_at": retry_dt.map(format_python_utc_iso),
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
