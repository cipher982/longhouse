//! SQLite implementations for storage maintenance: migration run summary, cursor activity repair,
//! retired render reclaim, relinked legacy reconcile, and legacy twin retire.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::{
    format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::ACTIVE_PROJECTORS;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

fn enc_opt_ts(raw: Option<String>) -> Value {
    match raw.and_then(|s| parse_sqlite_utc(&s)) {
        Some(dt) => Value::String(format_python_utc_iso(dt)),
        None => Value::Null,
    }
}

#[derive(Debug, Clone)]
struct RenderReclaimRow {
    row_id: i64,
    object_id: String,
    object_hash: String,
    object_path: String,
    compressed_size: i64,
    session_id: String,
    generation_id: String,
    retirement_revision: i64,
    retired_at: Option<DateTime<Utc>>,
}

fn filter_render_reclaim_candidates(
    conn: &Connection,
    rows: Vec<RenderReclaimRow>,
) -> Result<(Vec<RenderReclaimRow>, usize, usize), StoreError> {
    if rows.is_empty() {
        return Ok((Vec::new(), 0, 0));
    }
    let mut session_keys: Vec<String> = rows
        .iter()
        .map(|r| r.session_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    session_keys.sort();

    let mut unrendered: HashSet<String> = HashSet::new();
    let mut current: HashMap<String, String> = HashMap::new();
    for chunk in session_keys.chunks(500) {
        let ph: String = (0..chunk.len())
            .map(|i| format!("?{}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        let binds: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
        {
            let q = format!(
                "SELECT DISTINCT session_id FROM raw_objects \
                 WHERE session_id IN ({ph}) AND retired_at IS NULL \
                   AND (render_state IS NULL OR render_state != 'ready')"
            );
            let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
            let rs = stmt
                .query_map(rusqlite::params_from_iter(binds.iter().copied()), |r| {
                    r.get::<_, String>(0)
                })
                .map_err(StoreError::from)?;
            for r in rs {
                unrendered.insert(r.map_err(StoreError::from)?);
            }
        }
        {
            let q = format!(
                "SELECT session_id, current_render_generation FROM sessions \
                 WHERE session_id IN ({ph}) AND current_render_generation IS NOT NULL"
            );
            let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
            let rs = stmt
                .query_map(rusqlite::params_from_iter(binds.iter().copied()), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(StoreError::from)?;
            for r in rs {
                let (sid, gen_id) = r.map_err(StoreError::from)?;
                current.insert(sid, gen_id);
            }
        }
    }

    if !current.is_empty() {
        let mut gen_ids: Vec<String> = current
            .values()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        gen_ids.sort();
        let mut served: HashSet<String> = HashSet::new();
        for chunk in gen_ids.chunks(500) {
            let ph: String = (0..chunk.len())
                .map(|i| format!("?{}", i + 1))
                .collect::<Vec<_>>()
                .join(", ");
            let binds: Vec<&dyn rusqlite::ToSql> = chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
            let q = format!(
                "SELECT DISTINCT generation_id FROM render_objects \
                 WHERE generation_id IN ({ph}) AND retired_at IS NULL"
            );
            let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
            let rs = stmt
                .query_map(rusqlite::params_from_iter(binds), |r| r.get::<_, String>(0))
                .map_err(StoreError::from)?;
            for r in rs {
                served.insert(r.map_err(StoreError::from)?);
            }
        }
        current.retain(|_, g| !served.contains(g));
    }

    let mut keep = Vec::new();
    let mut skipped_unrendered = 0usize;
    let mut skipped_current_generation = 0usize;
    for row in rows {
        if unrendered.contains(&row.session_id) {
            skipped_unrendered += 1;
        } else if current.get(&row.session_id).map(String::as_str) == Some(row.generation_id.as_str())
        {
            skipped_current_generation += 1;
        } else {
            keep.push(row);
        }
    }
    Ok((keep, skipped_unrendered, skipped_current_generation))
}

fn retire_session_render_tx(
    conn: &Connection,
    session_key: &str,
    observed_at: DateTime<Utc>,
    commit_seq: i64,
) -> Result<(usize, usize), StoreError> {
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let retired_render = conn
        .execute(
            "UPDATE render_objects SET retired_at = ?1, retirement_revision = ?2 \
             WHERE session_id = ?3 AND retired_at IS NULL",
            params![obs_ts, commit_seq, session_key],
        )
        .map_err(StoreError::from)?;
    let retired_generations = conn
        .execute(
            "UPDATE render_generations \
             SET state = 'superseded', superseded_at = ?1, commit_seq = ?2, updated_at = ?1 \
             WHERE session_id = ?3 AND state != 'superseded'",
            params![obs_ts, commit_seq, session_key],
        )
        .map_err(StoreError::from)?;
    conn.execute(
        "UPDATE sessions \
         SET hidden_from_default_timeline = 1, render_state = 'retired', \
             commit_seq = ?1, updated_at = ?2 \
         WHERE session_id = ?3",
        params![commit_seq, obs_ts, session_key],
    )
    .map_err(StoreError::from)?;

    for proj in ACTIVE_PROJECTORS {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM projector_state WHERE projector = ?1 AND session_id = ?2 LIMIT 1",
                params![proj, session_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        if exists.is_some() {
            conn.execute(
                "UPDATE projector_state \
                 SET desired_revision = ?1, desired_at = ?2, claimed_revision = NULL, \
                     claim_token = NULL, worker_id = NULL, claim_expires_at = NULL, \
                     status = 'idle', failure_count = 0, last_error_code = NULL, \
                     last_error_message = NULL, retry_at = NULL, commit_seq = ?1, updated_at = ?2 \
                 WHERE projector = ?3 AND session_id = ?4",
                params![commit_seq, obs_ts, proj, session_key],
            )
            .map_err(StoreError::from)?;
        } else {
            conn.execute(
                "INSERT INTO projector_state (\
                    projector, session_id, desired_revision, desired_at, completed_revision, \
                    status, failure_count, commit_seq, created_at, updated_at\
                 ) VALUES (?1, ?2, ?3, ?4, 0, 'idle', 0, ?3, ?4, ?4)",
                params![proj, session_key, commit_seq, obs_ts],
            )
            .map_err(StoreError::from)?;
        }
    }
    Ok((retired_render, retired_generations))
}

impl CatalogReadStore {
    pub fn summarize_legacy_migration_run(
        &self,
        run_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            let run = conn
                .query_row(
                    "SELECT run_id, legacy_high_watermark, expected_session_count, state, \
                            commit_seq, created_at, updated_at, completed_at \
                     FROM legacy_migration_runs WHERE run_id = ?1 LIMIT 1",
                    [run_id],
                    |r| {
                        let hw = match r.get_ref(1)? {
                            rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                            rusqlite::types::ValueRef::Text(t) => {
                                String::from_utf8_lossy(t).to_string()
                            }
                            _ => String::new(),
                        };
                        Ok(json!({
                            "run_id": r.get::<_, String>(0)?,
                            "legacy_high_watermark": hw,
                            "expected_session_count": r.get::<_, i64>(2)?,
                            "state": r.get::<_, String>(3)?,
                            "commit_seq": r.get::<_, i64>(4)?.to_string(),
                            "created_at": enc_opt_ts(r.get::<_, Option<String>>(5)?),
                            "updated_at": enc_opt_ts(r.get::<_, Option<String>>(6)?),
                            "completed_at": enc_opt_ts(r.get::<_, Option<String>>(7)?),
                        }))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let cseq = Self::current_commit_seq(conn)?;
            let Some(run_dto) = run else {
                return Ok(json!({
                    "run_missing": true,
                    "commit_seq": cseq.to_string(),
                }));
            };

            let mut state_counts: HashMap<String, i64> = HashMap::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT state, COUNT(*) FROM legacy_migration_sessions \
                         WHERE run_id = ?1 GROUP BY state",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([run_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (st, cnt) = r.map_err(StoreError::from)?;
                    state_counts.insert(st, cnt);
                }
            }

            let totals: (i64, i64, i64, i64, i64, i64, i64) = conn
                .query_row(
                    "SELECT COUNT(*), \
                            COALESCE(SUM(source_expected), 0), COALESCE(SUM(source_covered), 0), \
                            COALESCE(SUM(source_missing), 0), COALESCE(SUM(media_expected), 0), \
                            COALESCE(SUM(media_covered), 0), COALESCE(SUM(media_missing), 0) \
                     FROM legacy_migration_sessions WHERE run_id = ?1",
                    [run_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .map_err(StoreError::from)?;

            Ok(json!({
                "run": run_dto,
                "summary": {
                    "registered_session_count": totals.0,
                    "state_counts": {
                        "pending": state_counts.get("pending").copied().unwrap_or(0),
                        "migrating": state_counts.get("migrating").copied().unwrap_or(0),
                        "verified": state_counts.get("verified").copied().unwrap_or(0),
                        "degraded": state_counts.get("degraded").copied().unwrap_or(0),
                    },
                    "source_expected": totals.1,
                    "source_covered": totals.2,
                    "source_missing": totals.3,
                    "media_expected": totals.4,
                    "media_covered": totals.5,
                    "media_missing": totals.6,
                },
                "commit_seq": cseq.to_string(),
            }))
        })
    }

    pub fn plan_retired_render_reclaim(
        &self,
        retired_before: DateTime<Utc>,
        limit: i64,
        after_revision: Option<i64>,
        after_rowid: Option<i64>,
        deadline_mono_ns: Option<u128>,
    ) -> Result<(Value, Vec<String>), StoreError> {
        self.with_snapshot(deadline_mono_ns, |conn| {
            let mut rows: Vec<RenderReclaimRow> = Vec::new();
            if let (Some(rev), Some(rid)) = (after_revision, after_rowid) {
                let mut stmt = conn
                    .prepare(
                        "SELECT rowid, object_id, object_hash, object_path, compressed_size, \
                                session_id, generation_id, retirement_revision, retired_at \
                         FROM render_objects \
                         WHERE retirement_revision IS NOT NULL \
                           AND (retirement_revision > ?1 OR (retirement_revision = ?1 AND rowid > ?2)) \
                         ORDER BY retirement_revision ASC, rowid ASC \
                         LIMIT ?3",
                    )
                    .map_err(StoreError::from)?;
                let rs = stmt
                    .query_map(params![rev, rid, limit], |r| {
                        let ret_raw: Option<String> = r.get(8)?;
                        Ok(RenderReclaimRow {
                            row_id: r.get(0)?,
                            object_id: r.get(1)?,
                            object_hash: r.get(2)?,
                            object_path: r.get(3)?,
                            compressed_size: r.get(4)?,
                            session_id: r.get(5)?,
                            generation_id: r.get(6)?,
                            retirement_revision: r.get(7)?,
                            retired_at: ret_raw.as_deref().and_then(parse_sqlite_utc),
                        })
                    })
                    .map_err(StoreError::from)?;
                for r in rs {
                    rows.push(r.map_err(StoreError::from)?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT rowid, object_id, object_hash, object_path, compressed_size, \
                                session_id, generation_id, retirement_revision, retired_at \
                         FROM render_objects \
                         WHERE retirement_revision IS NOT NULL \
                         ORDER BY retirement_revision ASC, rowid ASC \
                         LIMIT ?1",
                    )
                    .map_err(StoreError::from)?;
                let rs = stmt
                    .query_map(params![limit], |r| {
                        let ret_raw: Option<String> = r.get(8)?;
                        Ok(RenderReclaimRow {
                            row_id: r.get(0)?,
                            object_id: r.get(1)?,
                            object_hash: r.get(2)?,
                            object_path: r.get(3)?,
                            compressed_size: r.get(4)?,
                            session_id: r.get(5)?,
                            generation_id: r.get(6)?,
                            retirement_revision: r.get(7)?,
                            retired_at: ret_raw.as_deref().and_then(parse_sqlite_utc),
                        })
                    })
                    .map_err(StoreError::from)?;
                for r in rs {
                    rows.push(r.map_err(StoreError::from)?);
                }
            }

            let scanned = rows.len();
            let last_rev = rows.last().map(|r| r.retirement_revision.to_string());
            let last_rid = rows.last().map(|r| r.row_id);
            let old: Vec<RenderReclaimRow> = rows
                .into_iter()
                .filter(|r| r.retired_at.map(|dt| dt < retired_before).unwrap_or(false))
                .collect();
            let skipped_recent = scanned - old.len();
            let (candidates, skipped_unrendered, skipped_current_generation) =
                filter_render_reclaim_candidates(conn, old)?;
            let cand_ids: Vec<String> = candidates.into_iter().map(|r| r.object_id).collect();
            let meta = json!({
                "scanned": scanned,
                "skipped_recent": skipped_recent,
                "skipped_unrendered": skipped_unrendered,
                "skipped_current_generation": skipped_current_generation,
                "next_revision": last_rev,
                "next_rowid": last_rid,
                "done": (scanned as i64) < limit,
            });
            Ok((meta, cand_ids))
        })
    }
}

impl CatalogWriteStore {
    pub fn delete_retired_render_candidates(
        &mut self,
        object_ids: &[String],
        retired_before: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        if object_ids.is_empty() {
            return Ok(json!({
                "deleted_rows": 0,
                "kept_on_recheck": 0,
                "objects": [],
            }));
        }
        let mut unique_ids: Vec<String> = object_ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        unique_ids.sort();

        self.with_write_tx(|conn| {
            let mut rows: Vec<RenderReclaimRow> = Vec::new();
            for chunk in unique_ids.chunks(500) {
                let ph: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT rowid, object_id, object_hash, object_path, compressed_size, \
                            session_id, generation_id, COALESCE(retirement_revision, 0), retired_at \
                     FROM render_objects WHERE object_id IN ({ph})"
                );
                let binds: Vec<&dyn rusqlite::ToSql> =
                    chunk.iter().map(|s| s as &dyn rusqlite::ToSql).collect();
                let mut stmt = conn.prepare(&q).map_err(StoreError::from)?;
                let rs = stmt
                    .query_map(rusqlite::params_from_iter(binds), |r| {
                        let ret_raw: Option<String> = r.get(8)?;
                        Ok(RenderReclaimRow {
                            row_id: r.get(0)?,
                            object_id: r.get(1)?,
                            object_hash: r.get(2)?,
                            object_path: r.get(3)?,
                            compressed_size: r.get(4)?,
                            session_id: r.get(5)?,
                            generation_id: r.get(6)?,
                            retirement_revision: r.get(7)?,
                            retired_at: ret_raw.as_deref().and_then(parse_sqlite_utc),
                        })
                    })
                    .map_err(StoreError::from)?;
                for r in rs {
                    let row = r.map_err(StoreError::from)?;
                    if row.retired_at.map(|dt| dt < retired_before).unwrap_or(false) {
                        rows.push(row);
                    }
                }
            }

            let (deleted, _, _) = filter_render_reclaim_candidates(conn, rows)?;
            let del_rowids: Vec<i64> = deleted.iter().map(|r| r.row_id).collect();
            for chunk in del_rowids.chunks(500) {
                let ph: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "DELETE FROM render_objects WHERE rowid IN ({ph}) AND retired_at IS NOT NULL"
                );
                let binds: Vec<&dyn rusqlite::ToSql> =
                    chunk.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
                conn.execute(&q, rusqlite::params_from_iter(binds))
                    .map_err(StoreError::from)?;
            }

            let objs: Vec<Value> = deleted
                .iter()
                .map(|r| {
                    json!({
                        "object_path": r.object_path,
                        "object_hash": r.object_hash,
                        "compressed_size": r.compressed_size,
                    })
                })
                .collect();
            Ok(json!({
                "deleted_rows": deleted.len(),
                "kept_on_recheck": object_ids.len().saturating_sub(deleted.len()),
                "objects": objs,
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn repair_cursor_activity(
        &mut self,
        session_id: &str,
        expected_started_at: DateTime<Utc>,
        source_started_at: DateTime<Utc>,
        expected_last_activity_at: DateTime<Utc>,
        source_last_activity_at: DateTime<Utc>,
        now: DateTime<Utc>,
        dry_run: bool,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let row = conn
                .query_row(
                    "SELECT provider, started_at, last_activity_at FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let cseq = Self::current_commit_seq(conn)?;
            let Some((provider, start_raw, act_raw)) = row else {
                return Ok(json!({
                    "repaired": false,
                    "reason": "cursor_session_not_found",
                    "commit_seq": cseq.to_string(),
                }));
            };
            if provider != "cursor" {
                return Ok(json!({
                    "repaired": false,
                    "reason": "cursor_session_not_found",
                    "commit_seq": cseq.to_string(),
                }));
            }
            let current_start = start_raw.as_deref().and_then(parse_sqlite_utc);
            let current = act_raw.as_deref().and_then(parse_sqlite_utc);
            if current != Some(expected_last_activity_at)
                || current_start != Some(expected_started_at)
            {
                return Ok(json!({
                    "repaired": false,
                    "reason": "compare_and_set_failed",
                    "commit_seq": cseq.to_string(),
                }));
            }
            let (Some(cur_start), Some(cur_act)) = (current_start, current) else {
                return Ok(json!({
                    "repaired": false,
                    "reason": "compare_and_set_failed",
                    "commit_seq": cseq.to_string(),
                }));
            };
            if source_started_at > cur_start
                || source_started_at > source_last_activity_at
                || source_last_activity_at > cur_act
            {
                return Ok(json!({
                    "repaired": false,
                    "reason": "source_clock_out_of_bounds",
                    "commit_seq": cseq.to_string(),
                }));
            }
            if source_last_activity_at == cur_act && source_started_at == cur_start {
                return Ok(json!({
                    "repaired": false,
                    "reason": "already_current",
                    "commit_seq": cseq.to_string(),
                }));
            }

            if dry_run {
                return Ok(json!({
                    "session_id": session_id,
                    "previous_started_at": format_python_utc_iso(cur_start),
                    "source_started_at": format_python_utc_iso(source_started_at),
                    "previous_last_activity_at": format_python_utc_iso(cur_act),
                    "source_last_activity_at": format_python_utc_iso(source_last_activity_at),
                    "dry_run": true,
                    "repaired": false,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, now)?;
            let src_start_ts = format_sqlite_naive_utc(source_started_at);
            let src_act_ts = format_sqlite_naive_utc(source_last_activity_at);
            let exp_act_ts = format_sqlite_naive_utc(expected_last_activity_at);
            let now_ts = format_sqlite_naive_utc(now);

            conn.execute(
                "UPDATE sessions \
                 SET started_at = ?1, last_activity_at = ?2, updated_at = ?3, commit_seq = ?4 \
                 WHERE session_id = ?5",
                params![src_start_ts, src_act_ts, now_ts, commit_seq, session_id],
            )
            .map_err(StoreError::from)?;

            for tbl in ["live_session_catalog", "live_timeline_cards"] {
                let q = format!(
                    "UPDATE {tbl} \
                     SET started_at = MIN(COALESCE(started_at, ?1), ?1), last_activity_at = ?2, updated_at = ?3 \
                     WHERE session_id = ?4 AND last_activity_at <= ?5"
                );
                conn.execute(&q, params![src_start_ts, src_act_ts, now_ts, session_id, exp_act_ts])
                    .map_err(StoreError::from)?;
            }

            Ok(json!({
                "session_id": session_id,
                "previous_started_at": format_python_utc_iso(cur_start),
                "source_started_at": format_python_utc_iso(source_started_at),
                "previous_last_activity_at": format_python_utc_iso(cur_act),
                "source_last_activity_at": format_python_utc_iso(source_last_activity_at),
                "dry_run": false,
                "repaired": true,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn retire_legacy_twin_session(
        &mut self,
        session_id: &str,
        twin_session_id: &str,
        window_seconds: i64,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let cseq = Self::current_commit_seq(conn)?;
            let conflict = |code: &str| {
                json!({
                    "proof_conflict": code,
                    "commit_seq": cseq.to_string(),
                })
            };
            if session_id == twin_session_id {
                return Ok(conflict("twin_is_session"));
            }
            let fetch_sess = |sid: &str| -> Result<
                Option<(
                    Option<String>,
                    String,
                    String,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    i64,
                )>,
                StoreError,
            > {
                conn.query_row(
                    "SELECT owner_id, provider, machine_id, provider_session_id, \
                            started_at, render_state, commit_seq \
                     FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [sid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)
            };

            let Some(sess) = fetch_sess(session_id)? else {
                return Ok(json!({ "session_missing": true, "commit_seq": cseq.to_string() }));
            };
            let Some(twin) = fetch_sess(twin_session_id)? else {
                return Ok(conflict("twin_missing"));
            };
            let tomb: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM session_tombstones WHERE session_id IN (?1, ?2) LIMIT 1",
                    params![session_id, twin_session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if tomb.is_some() {
                return Ok(conflict("session_tombstoned"));
            }
            if twin.0 != sess.0 || twin.1 != sess.1 || twin.2 != sess.2 {
                return Ok(conflict("twin_identity_mismatch"));
            }
            let sp_nonempty = sess.3.as_deref().filter(|s| !s.is_empty());
            let tp_nonempty = twin.3.as_deref().filter(|s| !s.is_empty());
            if let (Some(sp), Some(tp)) = (sp_nonempty, tp_nonempty) {
                if sp != tp {
                    return Ok(conflict("twin_identity_mismatch"));
                }
            } else {
                let s_dt = sess.4.as_deref().and_then(parse_sqlite_utc);
                let t_dt = twin.4.as_deref().and_then(parse_sqlite_utc);
                match (s_dt, t_dt) {
                    (Some(a), Some(b)) if (b - a).num_seconds().abs() <= window_seconds => {}
                    _ => return Ok(conflict("twin_outside_window")),
                }
            }
            if twin.5.as_deref() != Some("ready") {
                return Ok(conflict("twin_not_ready"));
            }

            let fetch_prov = |sid: &str| -> Result<Vec<String>, StoreError> {
                let mut stmt = conn
                    .prepare(
                        "SELECT provenance_kind FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([sid], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(StoreError::from)?);
                }
                Ok(out)
            };
            let owned = fetch_prov(session_id)?;
            if owned.is_empty() {
                return Ok(conflict("active_legacy_source_missing"));
            }
            if owned.iter().any(|k| !k.starts_with("legacy_")) {
                return Ok(conflict("active_nonlegacy_source_present"));
            }
            let twin_owned = fetch_prov(twin_session_id)?;
            if !twin_owned.iter().any(|k| k == "native")
                || twin_owned.iter().any(|k| k.starts_with("legacy_"))
            {
                return Ok(conflict("twin_not_native"));
            }

            if sess.5.as_deref() == Some("retired") {
                return Ok(json!({
                    "changed": false,
                    "already_retired": true,
                    "session_id": session_id,
                    "twin_session_id": twin_session_id,
                    "preserved_raw_objects": owned.len(),
                    "commit_seq": sess.6.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let (retired_render, retired_generations) =
                retire_session_render_tx(conn, session_id, observed_at, commit_seq)?;
            Ok(json!({
                "changed": true,
                "session_id": session_id,
                "twin_session_id": twin_session_id,
                "preserved_raw_objects": owned.len(),
                "retired_render_objects": retired_render,
                "retired_render_generations": retired_generations,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn reconcile_relinked_legacy_session(
        &mut self,
        session_id: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let cseq = Self::current_commit_seq(conn)?;
            let sess = conn
                .query_row(
                    "SELECT current_render_generation, render_state, commit_seq \
                     FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some((cur_gen_opt, render_state, sess_cseq)) = sess else {
                return Ok(json!({ "session_missing": true, "commit_seq": cseq.to_string() }));
            };
            let tomb: Option<String> = conn
                .query_row(
                    "SELECT session_id FROM session_tombstones WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            if tomb.is_some() {
                return Ok(json!({ "proof_conflict": "session_tombstoned", "commit_seq": cseq.to_string() }));
            }
            let Some(gen_id) = cur_gen_opt else {
                return Ok(json!({ "proof_conflict": "current_generation_missing", "commit_seq": cseq.to_string() }));
            };

            #[allow(clippy::type_complexity)]
            let mut current_objects: Vec<(
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
                Option<i64>,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT ro.retired_at, r.envelope_id, r.tenant_id, r.machine_id, r.provider, \
                                r.opaque_source_id, r.range_kind, r.range_start, r.range_end, \
                                r.record_hashes_hash, r.session_id, r.retired_at \
                         FROM render_objects ro \
                         LEFT JOIN raw_objects r ON r.envelope_id = ro.source_envelope_id \
                         WHERE ro.session_id = ?1 AND ro.generation_id = ?2 \
                         ORDER BY ro.object_id ASC",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![session_id, gen_id], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                            r.get(8)?,
                            r.get(9)?,
                            r.get(10)?,
                            r.get(11)?,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    current_objects.push(r.map_err(StoreError::from)?);
                }
            }

            if current_objects.is_empty() {
                return Ok(json!({ "proof_conflict": "current_generation_empty", "commit_seq": cseq.to_string() }));
            }
            if current_objects
                .iter()
                .any(|o| o.0.is_none() || o.1.is_none() || o.11.is_none())
            {
                return Ok(json!({ "proof_conflict": "current_generation_not_retired", "commit_seq": cseq.to_string() }));
            }

            let mut replacement_proofs = Vec::with_capacity(current_objects.len());
            for o in &current_objects {
                let rep: Option<(String, String)> = conn
                    .query_row(
                        "SELECT envelope_id, session_id FROM raw_objects \
                         WHERE tenant_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                           AND opaque_source_id = ?4 AND range_kind = ?5 \
                           AND range_start = ?6 AND range_end = ?7 \
                           AND record_hashes_hash = ?8 AND session_id != ?9 \
                           AND retired_at IS NULL LIMIT 1",
                        params![o.2, o.3, o.4, o.5, o.6, o.7, o.8, o.9, o.10],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(StoreError::from)?;
                let Some((rep_env, rep_sid)) = rep else {
                    return Ok(json!({
                        "proof_conflict": "exact_active_replacement_missing",
                        "commit_seq": cseq.to_string(),
                    }));
                };
                replacement_proofs.push(json!({
                    "retired_envelope_id": o.1.as_deref().unwrap_or(""),
                    "replacement_envelope_id": rep_env,
                    "replacement_session_id": rep_sid,
                }));
            }

            let mut active_owned: Vec<String> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT provenance_kind FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map([session_id], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    active_owned.push(r.map_err(StoreError::from)?);
                }
            }
            if active_owned.is_empty() {
                return Ok(json!({ "proof_conflict": "active_legacy_source_missing", "commit_seq": cseq.to_string() }));
            }
            if active_owned.iter().any(|k| !k.starts_with("legacy_")) {
                return Ok(json!({ "proof_conflict": "active_nonlegacy_source_present", "commit_seq": cseq.to_string() }));
            }

            if render_state.as_deref() == Some("retired") {
                return Ok(json!({
                    "changed": false,
                    "already_retired": true,
                    "session_id": session_id,
                    "preserved_raw_objects": active_owned.len(),
                    "replacement_proofs": replacement_proofs,
                    "commit_seq": sess_cseq.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let (retired_render, retired_generations) =
                retire_session_render_tx(conn, session_id, observed_at, commit_seq)?;
            Ok(json!({
                "changed": true,
                "session_id": session_id,
                "preserved_raw_objects": active_owned.len(),
                "retired_render_objects": retired_render,
                "retired_render_generations": retired_generations,
                "replacement_proofs": replacement_proofs,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }
}
