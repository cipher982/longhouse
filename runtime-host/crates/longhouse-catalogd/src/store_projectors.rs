//! Derived & projector write lane methods on `CatalogWriteStore` (+ idle-poll preflight on `CatalogReadStore`).

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use longhouse_catalog_core::writer_policy::{
    is_permanent_projector_error, PERMANENT_FAILURE_RETRY_SECS, SEARCH_CLAIM_WALK_BACKLOG,
    SEARCH_CLAIM_WALK_RESTART_SECS, SEARCH_REPROJECT_SETTLE_SECS,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use tracing::warn;

use crate::dto::{projector_state_dto, PROJECTOR_STATE_SELECT_COLS};
use crate::store::{CatalogReadStore, StoreError};
use crate::writer_runtime::CatalogWriteStore;

const PROJECTOR_STATE_PREFIXED_COLS: &str = "\
    p.projector, p.session_id, p.desired_revision, p.completed_revision, p.claimed_revision, \
    p.claim_token, p.worker_id, p.claim_expires_at, p.status, p.failure_count, \
    p.last_error_code, p.last_error_message, p.retry_at, p.commit_seq, p.updated_at";

pub struct ShadowEnvelopeRow {
    pub envelope_id: String,
    pub session_id: String,
    pub provider: String,
    pub source_epoch: String,
    pub range_start: i64,
    pub outcome: String,
    pub detail: Option<String>,
    pub normalizer_revision: String,
    pub elapsed_us: Option<i64>,
}

struct EligibleRow {
    session_id: String,
    desired_revision: i64,
    status: String,
    failure_count: i64,
    worker_id: Option<String>,
    search_completed_revision: Option<i64>,
    walk_activity_at: Option<String>,
}

fn check_claim_replay(
    conn: &Connection,
    projector: &str,
    worker_id: &str,
    claim_token: &str,
) -> Result<Option<Value>, StoreError> {
    let sql = format!(
        "SELECT {PROJECTOR_STATE_SELECT_COLS} \
         FROM projector_state INDEXED BY ix_projector_state_claim_token \
         WHERE claim_token = ?1 AND projector = ?2 \
         ORDER BY session_id"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let rows = stmt
        .query_map(params![claim_token, projector], |row| {
            let wid: Option<String> = row.get("worker_id")?;
            let cseq: i64 = row.get("commit_seq")?;
            let dto = projector_state_dto(row)?;
            Ok((wid, cseq, dto))
        })
        .map_err(|e| StoreError::Sqlite(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;

    if !rows.is_empty() {
        if rows.iter().any(|(wid, _, _)| wid.as_deref() != Some(worker_id)) {
            let cseq = CatalogWriteStore::current_commit_seq(conn)?;
            return Ok(Some(json!({
                "claim_conflict": true,
                "commit_seq": cseq.to_string(),
            })));
        }
        let first_cseq = rows[0].1;
        let claimed: Vec<Value> = rows.into_iter().map(|(_, _, dto)| dto).collect();
        return Ok(Some(json!({
            "claimed": claimed,
            "exact_replay": true,
            "commit_seq": first_cseq.to_string(),
        })));
    }

    // Two point lookups (not OR) so SQLite uses the token indexes.
    for col in ["last_completion_token", "last_failure_token"] {
        let q = format!(
            "SELECT commit_seq FROM projector_state WHERE projector = ?1 AND {col} = ?2 LIMIT 1"
        );
        let found: Option<i64> = conn
            .query_row(&q, params![projector, claim_token], |r| r.get(0))
            .optional()
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        if let Some(cseq) = found {
            return Ok(Some(json!({
                "claimed": [],
                "exact_replay": true,
                "commit_seq": cseq.to_string(),
            })));
        }
    }

    Ok(None)
}

fn query_has_eligible_row(
    conn: &Connection,
    projector: &str,
    embedding_projector_id: &str,
    now_str: &str,
) -> Result<bool, StoreError> {
    if projector == embedding_projector_id {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM projector_state p \
                 INNER JOIN projector_state search_state \
                   ON search_state.projector = 'search-v2' \
                  AND search_state.session_id = p.session_id \
                  AND search_state.completed_revision > p.completed_revision \
                 WHERE p.projector = ?1 \
                   AND p.desired_revision > p.completed_revision \
                   AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
                   AND (p.retry_at IS NULL OR p.retry_at <= ?2) \
                   AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = p.session_id) \
                 LIMIT 1",
                params![projector, now_str],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        return Ok(exists.is_some());
    }

    let tombstone_clause = if projector != "search-v2" {
        " AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = p.session_id)"
    } else {
        ""
    };
    let sql = format!(
        "SELECT 1 FROM projector_state p \
         WHERE p.projector = ?1 \
           AND p.desired_revision > p.completed_revision \
           AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
           AND (p.retry_at IS NULL OR p.retry_at <= ?2){tombstone_clause} \
         LIMIT 1"
    );
    let exists: Option<i64> = conn
        .query_row(&sql, params![projector, now_str], |r| r.get(0))
        .optional()
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
    Ok(exists.is_some())
}

impl CatalogReadStore {
    /// Read-only idle-poll fast path for `projector.state.claim.v2`.
    /// Returns `Some(result)` when the claim is a replay or there are no eligible rows,
    /// avoiding SQLite's single-writer lane entirely.
    pub fn claim_projector_lag_preflight(
        &self,
        projector: &str,
        worker_id: &str,
        claim_token: &str,
        now: DateTime<Utc>,
        embedding_projector_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Option<Value>, StoreError> {
        let now_str = format_sqlite_naive_utc(now);
        self.with_snapshot(deadline_mono_ns, |conn| {
            if let Some(replay) = check_claim_replay(conn, projector, worker_id, claim_token)? {
                return Ok(Some(replay));
            }
            if !query_has_eligible_row(conn, projector, embedding_projector_id, &now_str)? {
                let cseq = CatalogWriteStore::current_commit_seq(conn)?;
                return Ok(Some(json!({
                    "claimed": [],
                    "exact_replay": false,
                    "commit_seq": cseq.to_string(),
                })));
            }
            Ok(None)
        })
    }
}

impl CatalogWriteStore {
    pub fn advance_projector_state(
        &mut self,
        projector: &str,
        session_id: &str,
        desired_revision: i64,
        _observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let deletion_rev: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            if let Some(del_rev) = deletion_rev {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "session_deleted": true,
                    "deletion_revision": del_rev.to_string(),
                    "commit_seq": cseq.to_string(),
                }));
            }

            let select_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS} FROM projector_state \
                 WHERE projector = ?1 AND session_id = ?2"
            );
            let existing: Option<(i64, String, i64, Value)> = conn
                .query_row(&select_sql, params![projector, session_id], |row| {
                    Ok((
                        row.get::<_, i64>("desired_revision")?,
                        row.get::<_, String>("status")?,
                        row.get::<_, i64>("commit_seq")?,
                        projector_state_dto(row)?,
                    ))
                })
                .optional()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            if let Some((cur_desired, _, cur_cseq, dto)) = &existing {
                if *cur_desired >= desired_revision {
                    return Ok(json!({
                        "changed": false,
                        "state": dto,
                        "commit_seq": cur_cseq.to_string(),
                    }));
                }
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let ts = format_sqlite_naive_utc(commit_time);

            match existing {
                None => {
                    conn.execute(
                        "INSERT INTO projector_state (\
                            projector, session_id, desired_revision, desired_at, \
                            completed_revision, status, failure_count, commit_seq, \
                            created_at, updated_at\
                         ) VALUES (?1, ?2, ?3, ?4, 0, 'idle', 0, ?5, ?4, ?4)",
                        params![projector, session_id, desired_revision, ts, commit_seq],
                    )
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                }
                Some((_, status, _, _)) => {
                    if status == "failed" || status == "quarantined" {
                        conn.execute(
                            "UPDATE projector_state \
                             SET desired_revision = ?1, desired_at = ?2, commit_seq = ?3, updated_at = ?2, \
                                 status = 'idle', failure_count = 0, last_error_code = NULL, \
                                 last_error_message = NULL, retry_at = NULL \
                             WHERE projector = ?4 AND session_id = ?5",
                            params![desired_revision, ts, commit_seq, projector, session_id],
                        )
                        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                    } else {
                        conn.execute(
                            "UPDATE projector_state \
                             SET desired_revision = ?1, desired_at = ?2, commit_seq = ?3, updated_at = ?2 \
                             WHERE projector = ?4 AND session_id = ?5",
                            params![desired_revision, ts, commit_seq, projector, session_id],
                        )
                        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                    }
                }
            }

            let updated = conn
                .query_row(&select_sql, params![projector, session_id], projector_state_dto)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            Ok(json!({
                "changed": true,
                "state": updated,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn claim_projector_lag(
        &mut self,
        projector: &str,
        worker_id: &str,
        claim_token: &str,
        now: DateTime<Utc>,
        lease_seconds: i64,
        limit: i64,
    ) -> Result<Value, StoreError> {
        let now_str = format_sqlite_naive_utc(now);
        let embedding_id = self.embedding_projector_id.clone();
        let newest_first = projector == "search-v2" && self.search_claim_turn % 2 == 1;
        let mut walk_floor = self.search_walk_floor.clone();
        let mut walk_started = self.search_walk_started;
        let mut advance_turn = false;

        let result = self.with_write_tx(|conn| {
            if let Some(replay) = check_claim_replay(conn, projector, worker_id, claim_token)? {
                return Ok(replay);
            }

            let eligible = select_eligible_rows(
                conn,
                projector,
                &embedding_id,
                &now_str,
                limit,
                newest_first,
                &mut walk_floor,
                &mut walk_started,
            )?;

            if projector == "search-v2" && !eligible.is_empty() {
                advance_turn = true;
            }

            if eligible.is_empty() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claimed": [],
                    "exact_replay": false,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let expires_at = now + ChronoDuration::seconds(lease_seconds);
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let expires_ts = format_sqlite_naive_utc(expires_at);

            for row in &eligible {
                let claimed_revision = match row.search_completed_revision {
                    Some(sc) if sc > 0 => sc.min(row.desired_revision),
                    _ => row.desired_revision,
                };
                if row.status == "claimed" {
                    let next_failures = row.failure_count + 1;
                    let prev_worker = row.worker_id.as_deref().unwrap_or("None");
                    let msg = format!("a pass held by {prev_worker} did not finish inside its lease");
                    warn!(
                        projector = projector,
                        session = %row.session_id,
                        previous_worker = prev_worker,
                        failures = next_failures,
                        "Reclaiming expired projector lease"
                    );
                    conn.execute(
                        "UPDATE projector_state \
                         SET claimed_revision = ?1, claim_token = ?2, worker_id = ?3, \
                             claim_expires_at = ?4, status = 'claimed', retry_at = NULL, \
                             commit_seq = ?5, updated_at = ?6, \
                             failure_count = ?7, last_error_code = 'claim_lease_expired', \
                             last_error_message = ?8 \
                         WHERE projector = ?9 AND session_id = ?10",
                        params![
                            claimed_revision,
                            claim_token,
                            worker_id,
                            expires_ts,
                            commit_seq,
                            commit_ts,
                            next_failures,
                            msg,
                            projector,
                            row.session_id,
                        ],
                    )
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                } else {
                    conn.execute(
                        "UPDATE projector_state \
                         SET claimed_revision = ?1, claim_token = ?2, worker_id = ?3, \
                             claim_expires_at = ?4, status = 'claimed', retry_at = NULL, \
                             commit_seq = ?5, updated_at = ?6 \
                         WHERE projector = ?7 AND session_id = ?8",
                        params![
                            claimed_revision,
                            claim_token,
                            worker_id,
                            expires_ts,
                            commit_seq,
                            commit_ts,
                            projector,
                            row.session_id,
                        ],
                    )
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                }
            }

            let fetch_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS} \
                 FROM projector_state INDEXED BY ix_projector_state_claim_token \
                 WHERE claim_token = ?1 AND projector = ?2 \
                 ORDER BY session_id"
            );
            let mut stmt = conn
                .prepare(&fetch_sql)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            let mut by_session: HashMap<String, Value> = stmt
                .query_map(params![claim_token, projector], |r| {
                    Ok((r.get::<_, String>("session_id")?, projector_state_dto(r)?))
                })
                .map_err(|e| StoreError::Sqlite(e.to_string()))?
                .collect::<Result<HashMap<_, _>, _>>()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let mut claimed = Vec::with_capacity(eligible.len());
            for row in &eligible {
                if let Some(dto) = by_session.remove(&row.session_id) {
                    claimed.push(dto);
                }
            }

            Ok(json!({
                "claimed": claimed,
                "exact_replay": false,
                "commit_seq": commit_seq.to_string(),
            }))
        })?;

        self.search_walk_floor = walk_floor;
        self.search_walk_started = walk_started;
        if advance_turn {
            self.search_claim_turn += 1;
        }
        Ok(result)
    }

    pub fn complete_projector_claim(
        &mut self,
        projector: &str,
        session_id: &str,
        claim_token: &str,
        completed_revision: i64,
        completed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let select_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS}, last_completion_token \
                 FROM projector_state WHERE projector = ?1 AND session_id = ?2"
            );
            let existing = conn
                .query_row(&select_sql, params![projector, session_id], |row| {
                    Ok((
                        row.get::<_, i64>("desired_revision")?,
                        row.get::<_, i64>("completed_revision")?,
                        row.get::<_, Option<i64>>("claimed_revision")?,
                        row.get::<_, Option<String>>("claim_token")?,
                        row.get::<_, Option<String>>("last_completion_token")?,
                        row.get::<_, i64>("commit_seq")?,
                        projector_state_dto(row)?,
                    ))
                })
                .optional()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let Some((
                desired_rev,
                cur_completed_rev,
                claimed_rev,
                cur_claim_token,
                last_completion_token,
                cur_cseq,
                dto,
            )) = existing
            else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claim_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            };

            if last_completion_token.as_deref() == Some(claim_token)
                && cur_completed_rev >= completed_revision
            {
                return Ok(json!({
                    "changed": false,
                    "exact_replay": true,
                    "state": dto,
                    "commit_seq": cur_cseq.to_string(),
                }));
            }

            if cur_claim_token.as_deref() != Some(claim_token)
                || claimed_rev != Some(completed_revision)
                || completed_revision > desired_rev
            {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claim_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let retry_at: Option<String> = if projector == "search-v2" {
                Some(format_sqlite_naive_utc(
                    completed_at + ChronoDuration::seconds(SEARCH_REPROJECT_SETTLE_SECS),
                ))
            } else {
                None
            };

            conn.execute(
                "UPDATE projector_state \
                 SET completed_revision = ?1, claimed_revision = NULL, claim_token = NULL, \
                     worker_id = NULL, claim_expires_at = NULL, status = 'idle', \
                     failure_count = 0, last_error_code = NULL, last_error_message = NULL, \
                     retry_at = ?2, last_completion_token = ?3, commit_seq = ?4, updated_at = ?5 \
                 WHERE projector = ?6 AND session_id = ?7",
                params![
                    completed_revision,
                    retry_at,
                    claim_token,
                    commit_seq,
                    commit_ts,
                    projector,
                    session_id,
                ],
            )
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let dto_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS} FROM projector_state \
                 WHERE projector = ?1 AND session_id = ?2"
            );
            let updated = conn
                .query_row(&dto_sql, params![projector, session_id], projector_state_dto)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            Ok(json!({
                "changed": true,
                "exact_replay": false,
                "state": updated,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fail_projector_claim(
        &mut self,
        projector: &str,
        session_id: &str,
        claim_token: &str,
        error_code: &str,
        error_message: Option<&str>,
        _failed_at: DateTime<Utc>,
        retry_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let select_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS}, last_failure_token \
                 FROM projector_state WHERE projector = ?1 AND session_id = ?2"
            );
            let existing = conn
                .query_row(&select_sql, params![projector, session_id], |row| {
                    Ok((
                        row.get::<_, Option<i64>>("claimed_revision")?,
                        row.get::<_, Option<String>>("claim_token")?,
                        row.get::<_, Option<String>>("last_failure_token")?,
                        row.get::<_, i64>("failure_count")?,
                        row.get::<_, i64>("commit_seq")?,
                        projector_state_dto(row)?,
                    ))
                })
                .optional()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let Some((
                claimed_rev,
                cur_claim_token,
                last_failure_token,
                failure_count,
                cur_cseq,
                dto,
            )) = existing
            else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claim_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            };

            if last_failure_token.as_deref() == Some(claim_token) {
                return Ok(json!({
                    "changed": false,
                    "exact_replay": true,
                    "state": dto,
                    "commit_seq": cur_cseq.to_string(),
                }));
            }

            if cur_claim_token.as_deref() != Some(claim_token) || claimed_rev.is_none() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "claim_conflict": true,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let commit_time = Utc::now();
            let commit_seq = Self::advance_commit_seq(conn, commit_time)?;
            let commit_ts = format_sqlite_naive_utc(commit_time);
            let effective_retry = if is_permanent_projector_error(error_code) {
                commit_time + ChronoDuration::seconds(PERMANENT_FAILURE_RETRY_SECS)
            } else {
                retry_at
            };
            let retry_ts = format_sqlite_naive_utc(effective_retry);

            conn.execute(
                "UPDATE projector_state \
                 SET claimed_revision = NULL, claim_token = NULL, worker_id = NULL, \
                     claim_expires_at = NULL, status = 'failed', failure_count = ?1, \
                     last_error_code = ?2, last_error_message = ?3, retry_at = ?4, \
                     last_failure_token = ?5, commit_seq = ?6, updated_at = ?7 \
                 WHERE projector = ?8 AND session_id = ?9",
                params![
                    failure_count + 1,
                    error_code,
                    error_message,
                    retry_ts,
                    claim_token,
                    commit_seq,
                    commit_ts,
                    projector,
                    session_id,
                ],
            )
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let dto_sql = format!(
                "SELECT {PROJECTOR_STATE_SELECT_COLS} FROM projector_state \
                 WHERE projector = ?1 AND session_id = ?2"
            );
            let updated = conn
                .query_row(&dto_sql, params![projector, session_id], projector_state_dto)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            Ok(json!({
                "changed": true,
                "exact_replay": false,
                "state": updated,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn requeue_projector_states(
        &mut self,
        projector: &str,
        session_ids: &[String],
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let mut sorted_ids = session_ids.to_vec();
        sorted_ids.sort();
        let embedding_id = self.embedding_projector_id.clone();

        self.with_write_tx(|conn| {
            let placeholders: String = (0..sorted_ids.len())
                .map(|i| format!("?{}", i + 2))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT session_id, completed_revision, desired_revision, claimed_revision, \
                        status, failure_count, last_error_code, last_error_message, retry_at \
                 FROM projector_state \
                 WHERE projector = ?1 AND session_id IN ({placeholders})"
            );

            let mut bind_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(sorted_ids.len() + 1);
            bind_vals.push(&projector);
            for sid in &sorted_ids {
                bind_vals.push(sid);
            }

            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            let rows: HashMap<String, (i64, i64, Option<i64>, String, i64, Option<String>, Option<String>, Option<String>)> = stmt
                .query_map(rusqlite::params_from_iter(bind_vals), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        (
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, Option<i64>>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, i64>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, Option<String>>(7)?,
                            r.get::<_, Option<String>>(8)?,
                        ),
                    ))
                })
                .map_err(|e| StoreError::Sqlite(e.to_string()))?
                .collect::<Result<HashMap<_, _>, _>>()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let missing: Vec<String> = sorted_ids
                .iter()
                .filter(|sid| !rows.contains_key(*sid))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "changed": false,
                    "requeued_session_ids": [],
                    "missing_session_ids": missing,
                    "commit_seq": cseq.to_string(),
                }));
            }

            let snapshot_rev = Self::current_commit_seq(conn)?;
            let changed: Vec<String> = sorted_ids
                .iter()
                .filter(|sid| {
                    let (comp, des, claimed, status, fail_cnt, err_code, err_msg, retry_at) =
                        &rows[*sid];
                    *comp != 0
                        || *des < snapshot_rev
                        || claimed.is_some()
                        || status != "idle"
                        || *fail_cnt != 0
                        || err_code.is_some()
                        || err_msg.is_some()
                        || retry_at.is_some()
                })
                .cloned()
                .collect();

            if changed.is_empty() {
                return Ok(json!({
                    "changed": false,
                    "requeued_session_ids": [],
                    "missing_session_ids": [],
                    "commit_seq": snapshot_rev.to_string(),
                }));
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let ts = format_sqlite_naive_utc(observed_at);

            let ch_placeholders: String = (0..changed.len())
                .map(|i| format!("?{}", i + 4))
                .collect::<Vec<_>>()
                .join(", ");
            let upd_sql = format!(
                "UPDATE projector_state \
                 SET desired_revision = MAX(desired_revision, ?1), desired_at = ?2, \
                     completed_revision = 0, claimed_revision = NULL, claim_token = NULL, \
                     worker_id = NULL, claim_expires_at = NULL, status = 'idle', \
                     failure_count = 0, last_error_code = NULL, last_error_message = NULL, \
                     retry_at = NULL, last_completion_token = NULL, last_failure_token = NULL, \
                     commit_seq = ?1, updated_at = ?2 \
                 WHERE projector = ?3 AND session_id IN ({ch_placeholders})"
            );
            let mut upd_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(changed.len() + 3);
            upd_vals.push(&commit_seq);
            upd_vals.push(&ts);
            upd_vals.push(&projector);
            for sid in &changed {
                upd_vals.push(sid);
            }
            conn.execute(&upd_sql, rusqlite::params_from_iter(upd_vals))
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            if projector == "search-v2" {
                let emb_sql = format!(
                    "UPDATE projector_state \
                     SET desired_revision = MAX(desired_revision, ?1), desired_at = ?2, \
                         commit_seq = ?1, updated_at = ?2 \
                     WHERE projector = ?3 AND session_id IN ({ch_placeholders})"
                );
                let mut emb_vals: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(changed.len() + 3);
                emb_vals.push(&commit_seq);
                emb_vals.push(&ts);
                emb_vals.push(&embedding_id);
                for sid in &changed {
                    emb_vals.push(sid);
                }
                conn.execute(&emb_sql, rusqlite::params_from_iter(emb_vals))
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            }

            Ok(json!({
                "changed": true,
                "requeued_session_ids": changed,
                "missing_session_ids": [],
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn bind_projector_store(
        &mut self,
        projector: &str,
        store_id: &str,
        schema_generation: &str,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        self.with_write_tx(|conn| {
            let existing: Option<(String, String)> = conn
                .query_row(
                    "SELECT store_id, schema_generation FROM projector_store_bindings WHERE projector = ?1",
                    [projector],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            if let Some((cur_sid, cur_gen)) = &existing {
                if cur_sid == store_id && cur_gen == schema_generation {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "changed": false,
                        "invalidated_states": 0,
                        "store_id": store_id,
                        "schema_generation": schema_generation,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let ts = format_sqlite_naive_utc(observed_at);

            let invalidated = conn
                .execute(
                    "UPDATE projector_state \
                     SET completed_revision = 0, claimed_revision = NULL, claim_token = NULL, \
                         worker_id = NULL, claim_expires_at = NULL, status = 'idle', \
                         failure_count = 0, last_error_code = NULL, last_error_message = NULL, \
                         retry_at = NULL, last_completion_token = NULL, last_failure_token = NULL, \
                         commit_seq = ?1, updated_at = ?2 \
                     WHERE projector = ?3",
                    params![commit_seq, ts, projector],
                )
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            if existing.is_none() {
                conn.execute(
                    "INSERT INTO projector_store_bindings \
                     (projector, store_id, schema_generation, commit_seq, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                    params![projector, store_id, schema_generation, commit_seq, ts],
                )
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            } else {
                conn.execute(
                    "UPDATE projector_store_bindings \
                     SET store_id = ?1, schema_generation = ?2, commit_seq = ?3, updated_at = ?4 \
                     WHERE projector = ?5",
                    params![store_id, schema_generation, commit_seq, ts, projector],
                )
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            }

            Ok(json!({
                "changed": true,
                "invalidated_states": invalidated as i64,
                "store_id": store_id,
                "schema_generation": schema_generation,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn record_render_shadow(&mut self, rows: &[ShadowEnvelopeRow]) -> Result<Value, StoreError> {
        if rows.is_empty() {
            return Ok(json!({ "recorded": 0 }));
        }
        let now_ts = format_sqlite_naive_utc(Utc::now());
        self.with_write_tx(|conn| {
            let unique_sids: Vec<String> = rows
                .iter()
                .map(|r| r.session_id.clone())
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();

            let mut deleted: HashSet<String> = HashSet::new();
            for chunk in unique_sids.chunks(500) {
                let placeholders: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 1))
                    .collect::<Vec<_>>()
                    .join(", ");
                let q = format!(
                    "SELECT session_id FROM session_tombstones WHERE session_id IN ({placeholders})"
                );
                let mut stmt = conn
                    .prepare(&q)
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                let found = stmt
                    .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                        r.get::<_, String>(0)
                    })
                    .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                for sid in found {
                    deleted.insert(sid.map_err(|e| StoreError::Sqlite(e.to_string()))?);
                }
            }

            let mut stmt = conn
                .prepare_cached(
                    "INSERT INTO render_shadow_envelopes (\
                        envelope_id, session_id, provider, source_epoch, range_start, \
                        outcome, detail, normalizer_revision, elapsed_us, checked_at\
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                     ON CONFLICT(envelope_id) DO UPDATE SET \
                        outcome = excluded.outcome, \
                        detail = excluded.detail, \
                        normalizer_revision = excluded.normalizer_revision, \
                        elapsed_us = excluded.elapsed_us, \
                        checked_at = excluded.checked_at",
                )
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            let mut recorded: i64 = 0;
            for item in rows {
                if deleted.contains(&item.session_id) {
                    continue;
                }
                let detail_trunc: Option<String> = item
                    .detail
                    .as_ref()
                    .map(|d| d.chars().take(4_000).collect());
                stmt.execute(params![
                    item.envelope_id,
                    item.session_id,
                    item.provider,
                    item.source_epoch,
                    item.range_start,
                    item.outcome,
                    detail_trunc,
                    item.normalizer_revision,
                    item.elapsed_us,
                    now_ts,
                ])
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
                recorded += 1;
            }
            Ok(json!({ "recorded": recorded }))
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn select_eligible_rows(
    conn: &Connection,
    projector: &str,
    embedding_projector_id: &str,
    now_str: &str,
    row_limit: i64,
    newest_first: bool,
    walk_floor: &mut Option<String>,
    walk_started: &mut Option<Instant>,
) -> Result<Vec<EligibleRow>, StoreError> {
    if projector == embedding_projector_id {
        let mut stmt = conn
            .prepare(
                "SELECT p.session_id, p.desired_revision, p.status, p.failure_count, p.worker_id, \
                        search_state.completed_revision AS search_completed_revision \
                 FROM projector_state p \
                 INNER JOIN projector_state search_state \
                   ON search_state.projector = 'search-v2' \
                  AND search_state.session_id = p.session_id \
                  AND search_state.completed_revision > p.completed_revision \
                 WHERE p.projector = ?1 \
                   AND p.desired_revision > p.completed_revision \
                   AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
                   AND (p.retry_at IS NULL OR p.retry_at <= ?2) \
                   AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = p.session_id) \
                 ORDER BY p.updated_at ASC, p.session_id ASC \
                 LIMIT ?3",
            )
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        let rows = stmt
            .query_map(params![projector, now_str, row_limit], |r| {
                Ok(EligibleRow {
                    session_id: r.get(0)?,
                    desired_revision: r.get(1)?,
                    status: r.get(2)?,
                    failure_count: r.get(3)?,
                    worker_id: r.get(4)?,
                    search_completed_revision: r.get(5)?,
                    walk_activity_at: None,
                })
            })
            .map_err(|e| StoreError::Sqlite(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        return Ok(rows);
    }

    let tombstone_clause = if projector != "search-v2" {
        " AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = p.session_id)"
    } else {
        ""
    };

    if newest_first {
        let backlog_sql = format!(
            "SELECT COUNT(*) FROM (\
                SELECT p.session_id FROM projector_state p \
                WHERE p.projector = ?1 \
                  AND p.desired_revision > p.completed_revision \
                  AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
                  AND (p.retry_at IS NULL OR p.retry_at <= ?2){tombstone_clause} \
                LIMIT ?3\
            )"
        );
        let backlog: i64 = conn
            .query_row(
                &backlog_sql,
                params![projector, now_str, SEARCH_CLAIM_WALK_BACKLOG],
                |r| r.get(0),
            )
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;

        if backlog >= SEARCH_CLAIM_WALK_BACKLOG {
            let expired = match *walk_started {
                None => true,
                Some(t) => t.elapsed().as_secs_f64() >= SEARCH_CLAIM_WALK_RESTART_SECS,
            };
            if expired {
                *walk_floor = None;
                *walk_started = Some(Instant::now());
            }
            let walk_sql = format!(
                "SELECT {PROJECTOR_STATE_PREFIXED_COLS}, s.last_activity_at AS walk_activity_at \
                 FROM sessions AS s CROSS JOIN projector_state AS p \
                   ON p.projector = 'search-v2' AND p.session_id = s.session_id \
                 WHERE p.desired_revision > p.completed_revision \
                   AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?1) \
                   AND (p.retry_at IS NULL OR p.retry_at <= ?1) \
                   AND (?2 IS NULL OR s.last_activity_at <= ?2) \
                 ORDER BY s.last_activity_at DESC \
                 LIMIT ?3"
            );
            let mut stmt = conn
                .prepare(&walk_sql)
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;
            let rows = stmt
                .query_map(params![now_str, walk_floor.as_deref(), row_limit], |r| {
                    Ok(EligibleRow {
                        session_id: r.get("session_id")?,
                        desired_revision: r.get("desired_revision")?,
                        status: r.get("status")?,
                        failure_count: r.get("failure_count")?,
                        worker_id: r.get("worker_id")?,
                        search_completed_revision: None,
                        walk_activity_at: r.get("walk_activity_at")?,
                    })
                })
                .map_err(|e| StoreError::Sqlite(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| StoreError::Sqlite(e.to_string()))?;

            if (rows.len() as i64) < row_limit {
                *walk_started = None;
            } else if let Some(first) = rows.first() {
                *walk_floor = first.walk_activity_at.clone();
            }
            return Ok(rows);
        }

        let sql = format!(
            "SELECT p.session_id, p.desired_revision, p.status, p.failure_count, p.worker_id \
             FROM projector_state p \
             LEFT JOIN sessions s ON s.session_id = p.session_id \
             WHERE p.projector = ?1 \
               AND p.desired_revision > p.completed_revision \
               AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
               AND (p.retry_at IS NULL OR p.retry_at <= ?2){tombstone_clause} \
             ORDER BY s.last_activity_at DESC, p.updated_at ASC, p.session_id ASC \
             LIMIT ?3"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        let rows = stmt
            .query_map(params![projector, now_str, row_limit], |r| {
                Ok(EligibleRow {
                    session_id: r.get(0)?,
                    desired_revision: r.get(1)?,
                    status: r.get(2)?,
                    failure_count: r.get(3)?,
                    worker_id: r.get(4)?,
                    search_completed_revision: None,
                    walk_activity_at: None,
                })
            })
            .map_err(|e| StoreError::Sqlite(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| StoreError::Sqlite(e.to_string()))?;
        return Ok(rows);
    }

    let sql = format!(
        "SELECT p.session_id, p.desired_revision, p.status, p.failure_count, p.worker_id \
         FROM projector_state p \
         WHERE p.projector = ?1 \
           AND p.desired_revision > p.completed_revision \
           AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= ?2) \
           AND (p.retry_at IS NULL OR p.retry_at <= ?2){tombstone_clause} \
         ORDER BY p.updated_at ASC, p.session_id ASC \
         LIMIT ?3"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let rows = stmt
        .query_map(params![projector, now_str, row_limit], |r| {
            Ok(EligibleRow {
                session_id: r.get(0)?,
                desired_revision: r.get(1)?,
                status: r.get(2)?,
                failure_count: r.get(3)?,
                worker_id: r.get(4)?,
                search_completed_revision: None,
                walk_activity_at: None,
            })
        })
        .map_err(|e| StoreError::Sqlite(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| StoreError::Sqlite(e.to_string()))?;
    Ok(rows)
}
