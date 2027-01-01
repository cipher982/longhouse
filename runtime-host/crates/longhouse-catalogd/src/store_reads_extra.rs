//! Additional pure read methods on `CatalogReadStore` (Phase 2b Cut 2: methods 28-37).

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::time::{
    device_token_expired, encode_sqlite_datetime, format_python_utc_iso, format_sqlite_naive_utc,
    parse_sqlite_utc,
};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

use crate::dto::{
    projector_state_dto, raw_object_manifest_dto, PROJECTOR_STATE_SELECT_COLS,
    RAW_OBJECT_SELECT_COLS,
};
use crate::store::{CatalogReadStore, StoreError};

const DEVICE_TOKEN_LIMIT_PER_OWNER: i64 = 1_000;
pub(crate) const MACHINE_ENROLLMENT_LIMIT: i64 = 1_000;
const PROJECTOR_STUCK_FAILURES: i64 = 10;

impl CatalogReadStore {
    // -------------------------------------------------------------------------
    // 28. auth.device.list.v2
    // -------------------------------------------------------------------------
    pub fn list_devices(
        &self,
        owner_id: i64,
        include_revoked: bool,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now_utc = Utc::now();
        self.with_snapshot(deadline, |conn| {
            let commit_seq = Self::current_commit_seq(conn)?;
            let fetch_limit = DEVICE_TOKEN_LIMIT_PER_OWNER + 1;
            let sql = if include_revoked {
                "SELECT id, device_id, created_at, last_used_at, revoked_at \
                 FROM device_tokens \
                 WHERE owner_id = ?1 \
                 ORDER BY created_at DESC, id ASC \
                 LIMIT ?2"
            } else {
                "SELECT id, device_id, created_at, last_used_at, revoked_at \
                 FROM device_tokens \
                 WHERE owner_id = ?1 AND revoked_at IS NULL \
                 ORDER BY created_at DESC, id ASC \
                 LIMIT ?2"
            };
            let mut stmt = conn.prepare_cached(sql)?;
            let rows: Vec<(
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            )> = stmt
                .query_map(params![owner_id, fetch_limit], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })?
                .collect::<Result<_, _>>()?;
            if (rows.len() as i64) > DEVICE_TOKEN_LIMIT_PER_OWNER {
                return Ok(json!({
                    "commit_seq": commit_seq.to_string(),
                    "tokens": [],
                    "total": 0,
                    "limit_exceeded": true,
                }));
            }
            let total = rows.len();
            let tokens: Vec<Value> = rows
                .into_iter()
                .map(|(id, device_id, created_raw, last_used_raw, revoked_raw)| {
                    let created_dt = created_raw.as_deref().and_then(parse_sqlite_utc);
                    let last_used_dt = last_used_raw.as_deref().and_then(parse_sqlite_utc);
                    let is_valid = revoked_raw.is_none()
                        && !device_token_expired(created_dt, last_used_dt, now_utc);
                    json!({
                        "id": id,
                        "device_id": device_id,
                        "created_at": encode_sqlite_datetime(created_raw.as_deref()),
                        "last_used_at": encode_sqlite_datetime(last_used_raw.as_deref()),
                        "revoked_at": encode_sqlite_datetime(revoked_raw.as_deref()),
                        "is_valid": is_valid,
                    })
                })
                .collect();
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "tokens": tokens,
                "total": total,
                "limit_exceeded": false,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 30. machine.sleeps.read.v2
    // -------------------------------------------------------------------------
    pub fn read_machine_sleeps(
        &self,
        owner_id: i64,
        device_id: &str,
        since: DateTime<Utc>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let since_sql = format_sqlite_naive_utc(since);
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT slept_at, woke_at FROM machine_sleeps \
                 WHERE owner_id = ?1 AND device_id = ?2 AND woke_at >= ?3 \
                 ORDER BY slept_at DESC LIMIT ?4",
            )?;
            let mut rows: Vec<(Option<String>, Option<String>)> = stmt
                .query_map(params![owner_id, device_id, &since_sql, limit], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            rows.reverse();
            let sleeps: Vec<Value> = rows
                .into_iter()
                .map(|(slept, woke)| {
                    json!({
                        "slept_at": encode_sqlite_datetime(slept.as_deref()),
                        "woke_at": encode_sqlite_datetime(woke.as_deref()),
                    })
                })
                .collect();
            Ok(json!({ "sleeps": sleeps }))
        })
    }

    /// The builds the owner's phones said they were running, newest report
    /// first. The app registers again whenever its build changes. Push tokens
    /// stay in the table.
    pub fn list_app_installs(
        &self,
        owner_id: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT push_environment, app_build_id, last_seen_at \
                 FROM apns_device_registrations \
                 WHERE owner_id = ?1 AND platform = 'ios' AND revoked_at IS NULL \
                 ORDER BY last_seen_at DESC LIMIT 20",
            )?;
            let installs = stmt
                .query_map(params![owner_id], |row| {
                    let environment: String = row.get(0)?;
                    let last_seen: Option<String> = row.get(2)?;
                    Ok(json!({
                        // Apple gives TestFlight and App Store builds the production
                        // push service, and a build installed from Xcode the sandbox.
                        "delivery": if environment == "production" { "testflight" } else { "direct" },
                        "app_build_id": row.get::<_, Option<String>>(1)?,
                        "last_seen_at": encode_sqlite_datetime(last_seen.as_deref()),
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({ "installs": installs }))
        })
    }

    // -------------------------------------------------------------------------
    // 31. machine.enrollment.list.v2
    // -------------------------------------------------------------------------
    pub fn list_machine_enrollments(
        &self,
        owner_id: i64,
        include_tokenless: bool,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let fetch_limit = MACHINE_ENROLLMENT_LIMIT + 1;
            let devices = if include_tokenless {
                "SELECT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL \
                 UNION SELECT device_id FROM live_heartbeat_stamps"
            } else {
                "SELECT DISTINCT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL"
            };
            let sql = format!(
                "SELECT device_id, last_report_at FROM ( \
                     SELECT d.device_id, \
                            (SELECT MAX(h.received_at) FROM live_heartbeat_stamps h WHERE h.device_id = d.device_id) AS last_report_at, \
                            EXISTS (SELECT 1 FROM machine_presence p WHERE p.device_id = d.device_id) AS linked \
                     FROM ({devices}) d \
                 ) WHERE linked OR last_report_at IS NOT NULL \
                 ORDER BY device_id ASC LIMIT ?2"
            );
            let mut stmt = conn.prepare_cached(&sql)?;
            let rows: Vec<(Option<String>, Option<String>)> = stmt
                .query_map(params![owner_id, fetch_limit], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            if (rows.len() as i64) > MACHINE_ENROLLMENT_LIMIT {
                return Ok(json!({
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": observed_at_iso,
                    "enrollments": [],
                    "total": 0,
                    "limit_exceeded": true,
                }));
            }
            let device_ids: Vec<String> = rows.iter().filter_map(|(dev, _)| dev.clone()).collect();
            let links = crate::store_machine_link::machine_links(conn, &device_ids)?;
            let enrollments: Vec<Value> = rows
                .into_iter()
                .filter_map(|(dev, seen)| {
                    let dev = dev.filter(|s| !s.is_empty())?;
                    let link = links.get(&dev);
                    // A connected machine is seen now; one that left was last
                    // seen when its connection closed.
                    let last_seen_at = match link {
                        Some(link) if link["connected"] == true => json!(observed_at_iso),
                        Some(link) => link["changed_at"].clone(),
                        None => json!(encode_sqlite_datetime(seen.as_deref())),
                    };
                    Some(json!({
                        "device_id": dev,
                        "last_seen_at": last_seen_at,
                        "link": link,
                    }))
                })
                .collect();
            let total = enrollments.len();
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
                "enrollments": enrollments,
                "total": total,
                "limit_exceeded": false,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // launch.recent.list.v2
    // -------------------------------------------------------------------------
    /// The sessions a person started on the owner's machines, newest first:
    /// the evidence behind every new-session default. Hidden rows (automation,
    /// tests, subagents) say nothing about what the owner would pick. `model`
    /// and `effort` are what the session is set to, so a model corrected right
    /// after the start counts as the choice.
    pub fn list_recent_launches(
        &self,
        owner_id: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        // Over a month at 12 starts a day; the read took 3 ms on a catalog of 32k sessions.
        const RECENT_LAUNCHES: i64 = 500;
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT c.device_id, c.provider, c.started_at, \
                        CASE WHEN json_valid(t.provider_config_json) THEN json_extract(t.provider_config_json, '$.model') END, \
                        CASE WHEN json_valid(t.provider_config_json) THEN json_extract(t.provider_config_json, '$.effort') END \
                 FROM live_session_catalog c \
                 LEFT JOIN live_session_threads t ON t.session_id = c.session_id AND t.is_primary = 1 \
                 WHERE c.launch_actor IN ('user', 'human_ui', 'human_shell') \
                   AND c.hidden_from_default_timeline = 0 \
                   AND c.device_id IN (SELECT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL) \
                 ORDER BY c.started_at DESC LIMIT ?2",
            )?;
            let launches: Vec<Value> = stmt
                .query_map(params![owner_id, RECENT_LAUNCHES], |row| {
                    Ok(json!({
                        "device_id": row.get::<_, String>(0)?,
                        "provider": row.get::<_, String>(1)?,
                        "started_at": encode_sqlite_datetime(row.get::<_, Option<String>>(2)?.as_deref()),
                        "model": row.get::<_, Option<String>>(3)?,
                        "effort": row.get::<_, Option<String>>(4)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;
            Ok(json!({ "launches": launches }))
        })
    }

    // -------------------------------------------------------------------------
    // 32. projector.state.list_lag.v2
    // -------------------------------------------------------------------------
    pub fn list_projector_lag(
        &self,
        projector: &str,
        after_session_id: Option<&str>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let tomb_filter = if projector == "search-v2" {
                ""
            } else {
                " AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = projector_state.session_id)"
            };
            let states: Vec<Value> = if let Some(after) = after_session_id {
                let sql = format!(
                    "SELECT {PROJECTOR_STATE_SELECT_COLS} FROM projector_state \
                     WHERE projector = ?1 AND desired_revision > completed_revision{tomb_filter} \
                       AND session_id > ?2 \
                     ORDER BY session_id ASC LIMIT ?3"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![projector, after, limit], projector_state_dto)?
                    .collect::<Result<_, _>>()?;
                out
            } else {
                let sql = format!(
                    "SELECT {PROJECTOR_STATE_SELECT_COLS} FROM projector_state \
                     WHERE projector = ?1 AND desired_revision > completed_revision{tomb_filter} \
                     ORDER BY session_id ASC LIMIT ?2"
                );
                let mut stmt = conn.prepare(&sql)?;
                let out = stmt
                    .query_map(params![projector, limit], projector_state_dto)?
                    .collect::<Result<_, _>>()?;
                out
            };

            let agg_sql = format!(
                "SELECT COUNT(*), MIN(desired_revision) FROM projector_state \
                 WHERE projector = ?1 AND desired_revision > completed_revision{tomb_filter}"
            );
            let (lag_count, first_lag_revision): (i64, Option<i64>) =
                conn.query_row(&agg_sql, [projector], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let commit_seq = Self::current_commit_seq(conn)?;
            let indexed_through = match first_lag_revision {
                Some(rev) => (rev - 1).to_string(),
                None => commit_seq.to_string(),
            };
            Ok(json!({
                "states": states,
                "lag_count": lag_count,
                "indexed_through": indexed_through,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 33. projector.coverage.read.v2
    // -------------------------------------------------------------------------
    pub fn read_projector_coverage(
        &self,
        projector: &str,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let observed_at_iso = format_python_utc_iso(observed_at);
        self.with_snapshot(deadline, |conn| {
            let tomb_filter = if projector == "search-v2" {
                ""
            } else {
                " AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = projector_state.session_id)"
            };
            let agg_sql = format!(
                "SELECT COUNT(*), MIN(desired_revision), MIN(COALESCE(desired_at, created_at)) \
                 FROM projector_state \
                 WHERE projector = ?1 AND desired_revision > completed_revision{tomb_filter}"
            );
            let (lag_count, first_lag_revision, oldest_lag_raw): (i64, Option<i64>, Option<String>) =
                conn.query_row(&agg_sql, [projector], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;

            let stuck_sql = format!(
                "SELECT COUNT(*) FROM projector_state \
                 WHERE projector = ?1 AND desired_revision > completed_revision{tomb_filter} \
                   AND failure_count >= ?2"
            );
            let stuck_count: i64 =
                conn.query_row(&stuck_sql, params![projector, PROJECTOR_STUCK_FAILURES], |r| {
                    r.get(0)
                })?;

            let binding: Option<Value> = conn
                .query_row(
                    "SELECT store_id, schema_generation, commit_seq \
                     FROM projector_store_bindings WHERE projector = ?1",
                    [projector],
                    |row| {
                        let cseq: i64 = row.get(2)?;
                        Ok(json!({
                            "store_id": row.get::<_, String>(0)?,
                            "schema_generation": row.get::<_, String>(1)?,
                            "commit_seq": cseq.to_string(),
                        }))
                    },
                )
                .optional()?;

            let commit_seq = Self::current_commit_seq(conn)?;
            let indexed_through = match first_lag_revision {
                Some(rev) => (rev - 1).to_string(),
                None => commit_seq.to_string(),
            };
            let oldest_dt = oldest_lag_raw.as_deref().and_then(parse_sqlite_utc);
            let oldest_lag_seconds: Option<f64> = oldest_dt.map(|dt| {
                let secs = (observed_at - dt).num_microseconds().unwrap_or(0) as f64 / 1_000_000.0;
                secs.max(0.0)
            });

            Ok(json!({
                "projector": projector,
                "store_binding": binding,
                "lag_count": lag_count,
                "indexed_through": indexed_through,
                "oldest_lag_at": oldest_dt.map(format_python_utc_iso),
                "oldest_lag_seconds": oldest_lag_seconds,
                "stuck_count": stuck_count,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 34. session.active.list.v2
    // -------------------------------------------------------------------------
    pub fn list_active_session_ids(
        &self,
        limit: i64,
        days_back: i64,
        observed_at: DateTime<Utc>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let cutoff = format_sqlite_naive_utc(observed_at - Duration::days(days_back));
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT l.session_id \
                 FROM live_sessions l \
                 JOIN live_session_catalog c ON c.session_id = l.session_id \
                 WHERE l.state NOT IN ('missing', 'ended') \
                   AND c.user_hidden_from_timeline = 0 \
                   AND l.last_seen_at >= ?1 \
                 ORDER BY l.last_seen_at DESC, l.updated_at DESC, l.session_id DESC \
                 LIMIT ?2",
            )?;
            let session_ids: Vec<String> = stmt
                .query_map(params![&cutoff, limit], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "session_ids": session_ids,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 35. session.alias.resolve.v2
    // -------------------------------------------------------------------------
    pub fn resolve_session_alias(
        &self,
        provider_session_id: &str,
        owner_id: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        let owner_str = owner_id.to_string();
        self.with_snapshot(deadline, |conn| {
            let mut found_sid: Option<String> = conn
                .query_row(
                    "SELECT t.session_id \
                     FROM live_session_thread_aliases a \
                     JOIN live_session_threads t ON a.thread_id = t.id \
                     WHERE a.alias_kind = 'provider_session_id' \
                       AND a.alias_value = ?1 \
                       AND NOT EXISTS ( \
                           SELECT 1 FROM sessions s \
                           WHERE s.session_id = t.session_id \
                             AND (s.raw_state = 'retired' OR s.render_state = 'retired') \
                       ) \
                       AND ( \
                           EXISTS (SELECT 1 FROM live_sessions l WHERE l.session_id = t.session_id AND l.owner_id = ?2) \
                           OR EXISTS (SELECT 1 FROM sessions s WHERE s.session_id = t.session_id AND s.owner_id = ?2) \
                       ) \
                     ORDER BY a.last_seen_at DESC, a.id DESC \
                     LIMIT 1",
                    params![provider_session_id, &owner_str],
                    |row| row.get(0),
                )
                .optional()?;

            if found_sid.is_none() {
                let mut stmt = conn.prepare_cached(
                    "SELECT session_id FROM sessions \
                     WHERE provider_session_id = ?1 \
                       AND owner_id = ?2 \
                       AND NOT (raw_state = 'retired' OR render_state = 'retired') \
                     LIMIT 2",
                )?;
                let candidates: Vec<String> = stmt
                    .query_map(params![provider_session_id, &owner_str], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                if candidates.len() == 1 {
                    found_sid = Some(candidates[0].clone());
                }
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
                "found": found_sid.is_some(),
                "session_id": found_sid,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 36. storage.session.canary.lookup.v2
    // -------------------------------------------------------------------------
    pub fn lookup_storage_canary_session(
        &self,
        observed_at: DateTime<Utc>,
        max_age_seconds: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let cutoff = format_sqlite_naive_utc(observed_at - Duration::seconds(max_age_seconds));
        let observed_at_iso = format_python_utc_iso(observed_at);
        self.with_snapshot(deadline, |conn| {
            let row_opt = conn
                .query_row(
                    "SELECT s.session_id, s.provider, s.project, s.machine_id, s.environment, \
                            s.last_activity_at, s.origin_kind, s.hidden_from_default_timeline, \
                            l.last_seen_at, l.updated_at AS runtime_updated_at, l.state \
                     FROM sessions s \
                     JOIN live_sessions l ON l.session_id = s.session_id \
                     LEFT OUTER JOIN session_tombstones t ON t.session_id = s.session_id \
                     WHERE t.session_id IS NULL \
                       AND s.provider IN ('canary', 'cnary') \
                       AND l.provider IN ('canary', 'cnary') \
                       AND l.state NOT IN ('missing', 'ended') \
                       AND l.updated_at >= ?1 \
                     ORDER BY l.updated_at DESC, l.last_seen_at DESC, l.session_id DESC \
                     LIMIT 1",
                    [&cutoff],
                    |row| {
                        let last_activity: Option<String> = row.get(5)?;
                        let last_seen: Option<String> = row.get(8)?;
                        let runtime_upd: Option<String> = row.get(9)?;
                        Ok(json!({
                            "session_id": row.get::<_, String>(0)?,
                            "provider": row.get::<_, String>(1)?,
                            "project": row.get::<_, Option<String>>(2)?,
                            "machine_id": row.get::<_, String>(3)?,
                            "environment": row.get::<_, String>(4)?,
                            "origin_kind": row.get::<_, Option<String>>(6)?,
                            "hidden_from_default_timeline": row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                            "last_seen_at": encode_sqlite_datetime(last_seen.as_deref()),
                            "runtime_updated_at": encode_sqlite_datetime(runtime_upd.as_deref()),
                            "last_activity_at": encode_sqlite_datetime(last_activity.as_deref()),
                            "runtime_state": row.get::<_, String>(10)?,
                        }))
                    },
                )
                .optional()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            match row_opt {
                Some(Value::Object(mut map)) => {
                    map.insert("commit_seq".into(), json!(commit_seq.to_string()));
                    map.insert("observed_at".into(), json!(observed_at_iso));
                    map.insert("max_age_seconds".into(), json!(max_age_seconds));
                    Ok(Value::Object(map))
                }
                _ => Ok(json!({
                    "session_id": Value::Null,
                    "provider": Value::Null,
                    "project": Value::Null,
                    "machine_id": Value::Null,
                    "environment": Value::Null,
                    "origin_kind": Value::Null,
                    "hidden_from_default_timeline": Value::Null,
                    "last_seen_at": Value::Null,
                    "runtime_updated_at": Value::Null,
                    "last_activity_at": Value::Null,
                    "runtime_state": Value::Null,
                    "commit_seq": commit_seq.to_string(),
                    "observed_at": observed_at_iso,
                    "max_age_seconds": max_age_seconds,
                })),
            }
        })
    }

    // -------------------------------------------------------------------------
    // 37. storage.session.raw_neighborhood.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_session_raw_neighborhood(
        &self,
        session_id: &str,
        owner_id: &str,
        envelope_id: &str,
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
            let session_exists: bool = conn
                .query_row(
                    "SELECT session_id FROM sessions WHERE session_id = ?1 AND owner_id = ?2",
                    params![session_id, owner_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .is_some();

            let mut objects: Vec<Value> = Vec::new();
            let mut companion_found = false;
            if deleted.is_none() && session_exists {
                let cur_sql = format!(
                    "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                     WHERE session_id = ?1 AND envelope_id = ?2 AND retired_at IS NULL"
                );
                let cur_opt: Option<(Value, String, String, String, String, String, String)> = conn
                    .query_row(&cur_sql, params![session_id, envelope_id], |row| {
                        let dto = raw_object_manifest_dto(row)?;
                        let machine_id: String = row.get("machine_id")?;
                        let provider: String = row.get("provider")?;
                        let opaque_source_id: String = row.get("opaque_source_id")?;
                        let source_epoch: String = row.get("source_epoch")?;
                        let range_start_raw: String = row.get("range_start")?;
                        let env_id: String = row.get("envelope_id")?;
                        Ok((
                            dto,
                            machine_id,
                            provider,
                            opaque_source_id,
                            source_epoch,
                            range_start_raw,
                            env_id,
                        ))
                    })
                    .optional()?;
                if let Some((
                    cur_dto,
                    machine_id,
                    provider,
                    opaque_source_id,
                    source_epoch,
                    range_start_raw,
                    cur_env,
                )) = cur_opt
                {
                    companion_found = true;
                    let before_sql = format!(
                        "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                         WHERE session_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                           AND opaque_source_id = ?4 AND source_epoch = ?5 AND retired_at IS NULL \
                           AND (range_start, envelope_id) < (?6, ?7) \
                         ORDER BY range_start DESC, envelope_id DESC LIMIT 2"
                    );
                    let mut before_stmt = conn.prepare(&before_sql)?;
                    let mut before: Vec<Value> = before_stmt
                        .query_map(
                            params![
                                session_id,
                                &machine_id,
                                &provider,
                                &opaque_source_id,
                                &source_epoch,
                                &range_start_raw,
                                &cur_env
                            ],
                            raw_object_manifest_dto,
                        )?
                        .collect::<Result<_, _>>()?;
                    before.reverse();

                    let after_sql = format!(
                        "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                         WHERE session_id = ?1 AND machine_id = ?2 AND provider = ?3 \
                           AND opaque_source_id = ?4 AND source_epoch = ?5 AND retired_at IS NULL \
                           AND (range_start, envelope_id) > (?6, ?7) \
                         ORDER BY range_start ASC, envelope_id ASC LIMIT 2"
                    );
                    let mut after_stmt = conn.prepare(&after_sql)?;
                    let after: Vec<Value> = after_stmt
                        .query_map(
                            params![
                                session_id,
                                &machine_id,
                                &provider,
                                &opaque_source_id,
                                &source_epoch,
                                &range_start_raw,
                                &cur_env
                            ],
                            raw_object_manifest_dto,
                        )?
                        .collect::<Result<_, _>>()?;

                    objects.extend(before);
                    objects.push(cur_dto);
                    objects.extend(after);
                }
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": session_exists && deleted.is_none(),
                "deleted": deleted.is_some(),
                "deletion_revision": deleted.map(|d| d.to_string()),
                "companion_found": companion_found,
                "objects": objects,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    pub fn read_storage_health(
        &self,
        owner_id: &str,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline_mono_ns, |conn| {
            let (session_count, last_session_at, media_repair_refs): (i64, Option<String>, Option<i64>) =
                conn.query_row(
                    "SELECT COUNT(s.session_id), MAX(s.last_activity_at), \
                            SUM(CASE WHEN s.media_state != 'complete' THEN 1 ELSE 0 END) \
                     FROM sessions s \
                     WHERE s.owner_id = ?1 \
                       AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = s.session_id)",
                    [owner_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
            let last_heartbeat_at: Option<String> = conn
                .query_row(
                    "SELECT MAX(received_at) FROM live_heartbeat_stamps WHERE is_offline = 0",
                    [],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            // A partial generation can hide messages in either direction during a
            // parser change. Sample recent sessions, give the normal sweep five
            // minutes, then count sessions by provider. The timestamps are source
            // object creation times. The live semantic index can classify local
            // commands as non-turns even while the pending parser counts them
            // as messages. Require all those records to be accounted for.
            let mut stmt = conn.prepare(
                "WITH recent AS MATERIALIZED (
                    SELECT s.session_id, s.provider, s.current_render_generation
                    FROM sessions s INDEXED BY ix_sessions_last_activity_at
                    WHERE s.owner_id = ?1 AND s.raw_state = 'durable'
                      AND NOT EXISTS (SELECT 1 FROM session_tombstones t WHERE t.session_id = s.session_id)
                    ORDER BY s.last_activity_at DESC LIMIT 64
                 ), gaps AS (
                    SELECT s.session_id, MIN(o.created_at) AS first_missing, MAX(o.created_at) AS last_missing
                    FROM recent s CROSS JOIN render_generations g
                      ON g.session_id = s.session_id AND g.generation_id IS NOT s.current_render_generation
                    CROSS JOIN render_objects o ON o.generation_id = g.generation_id
                    WHERE o.retired_at IS NULL AND (o.user_messages > 0 OR o.assistant_messages > 0)
                      AND o.created_at < datetime('now', '-5 minutes')
                      AND NOT EXISTS (
                        SELECT 1 FROM render_objects live
                        WHERE live.generation_id = s.current_render_generation
                          AND live.source_envelope_id = o.source_envelope_id AND live.retired_at IS NULL
                          AND (live.user_messages > 0 OR live.assistant_messages > 0
                               OR (g.state = 'superseded' AND live.event_count > 0)
                               OR (o.assistant_messages = 0 AND live.event_count = o.event_count
                                   AND json_array_length(live.user_turns) >= o.user_messages))
                      )
                      AND EXISTS (
                        SELECT 1 FROM raw_objects r WHERE r.envelope_id = o.source_envelope_id
                          AND r.retired_at IS NULL AND r.provenance_kind = 'native'
                      )
                    GROUP BY s.session_id
                 )
                 SELECT s.provider, COUNT(*), COUNT(g.session_id), MIN(first_missing), MAX(last_missing)
                 FROM recent s LEFT JOIN gaps g ON g.session_id = s.session_id GROUP BY s.provider"
            )?;
            let mut rows = stmt.query([owner_id])?;
            let mut observed = 0_i64;
            let mut anomalies = Vec::new();
            while let Some(row) = rows.next()? {
                observed += row.get::<_, i64>(1)?;
                let count: i64 = row.get(2)?;
                if count > 0 {
                    anomalies.push(json!({
                        "provider": row.get::<_, String>(0)?,
                        "kind": "missing_served_messages",
                        "count": count,
                        "first_seen_at": encode_sqlite_datetime(row.get::<_, Option<String>>(3)?.as_deref()),
                        "last_seen_at": encode_sqlite_datetime(row.get::<_, Option<String>>(4)?.as_deref()),
                    }));
                }
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "session_count": session_count,
                "fidelity_anomalies": anomalies,
                "fidelity_canary_observed": observed,
                "last_session_at": encode_sqlite_datetime(last_session_at.as_deref()),
                "last_heartbeat_at": encode_sqlite_datetime(last_heartbeat_at.as_deref()),
                "media_repair_refs": media_repair_refs.unwrap_or(0),
                "media_repair_bytes": 0,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    pub fn list_machine_heartbeats(
        &self,
        owner_id: i64,
        device_id: Option<&str>,
        recent_after: Option<DateTime<Utc>>,
        limit: i64,
        include_tokenless: bool,
        deadline_mono_ns: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        let recent_ts = recent_after.map(format_sqlite_naive_utc);
        let bounded_limit = limit.clamp(1, 100);
        // Note: SQL below always references `?4` (`LIMIT ?4`), so SQLite's parameter count is
        // always 4 even when `?2`/`?3` are omitted in the optional filter branches.
        self.with_snapshot(deadline_mono_ns, |conn| {
            let auth_cte = match (include_tokenless, device_id.is_some()) {
                (false, false) => {
                    "SELECT DISTINCT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL"
                }
                (false, true) => {
                    "SELECT DISTINCT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL AND device_id = ?2"
                }
                (true, false) => {
                    "SELECT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL \
                     UNION SELECT device_id FROM live_heartbeat_stamps"
                }
                (true, true) => {
                    "SELECT device_id FROM device_tokens WHERE owner_id = ?1 AND revoked_at IS NULL AND device_id = ?2 \
                     UNION SELECT device_id FROM live_heartbeat_stamps WHERE device_id = ?2"
                }
            };

            let recent_filter = if recent_ts.is_some() {
                " AND l.received_at >= ?3"
            } else {
                ""
            };

            let sql = format!(
                "WITH authorized_machine_devices AS ({auth_cte}) \
                 SELECT h.device_id, h.received_at, h.version, h.last_ship_at, \
                        h.last_ship_attempt_at, h.last_ship_result, h.last_ship_latency_ms, \
                        h.last_ship_http_status, h.spool_pending, h.spool_dead, \
                        h.parse_errors_1h, h.ship_attempts_1h, h.ship_successes_1h, \
                        h.ship_rate_limited_1h, h.ship_server_errors_1h, \
                        h.ship_payload_rejections_1h, h.ship_payload_too_large_1h, \
                        h.ship_retryable_client_errors_1h, h.ship_connect_errors_1h, \
                        h.ship_latency_p50_ms_1h, h.ship_latency_p95_ms_1h, \
                        h.disk_free_bytes, h.is_offline, h.raw_json \
                 FROM live_heartbeat_stamps h \
                 INNER JOIN authorized_machine_devices a ON h.device_id = a.device_id \
                 WHERE h.id = (\
                     SELECT MAX(l.id) FROM live_heartbeat_stamps l \
                     WHERE l.device_id = a.device_id{recent_filter}\
                 ) \
                 ORDER BY h.received_at DESC, h.device_id ASC \
                 LIMIT ?4"
            );

            let mut stmt = conn.prepare(&sql)?;
            let heartbeats: Vec<Value> = stmt
                .query_map(
                    params![owner_id, device_id, recent_ts.as_deref(), bounded_limit],
                    |r| {
                        let received_at: Option<String> = r.get("received_at")?;
                        let last_ship_at: Option<String> = r.get("last_ship_at")?;
                        let last_ship_attempt_at: Option<String> = r.get("last_ship_attempt_at")?;
                        let raw_json: Option<String> = r.get("raw_json")?;
                        let projected_raw =
                            longhouse_catalog_core::health::project_machine_health_raw_json(
                                raw_json.as_deref(),
                            );
                        Ok(json!({
                            "device_id": r.get::<_, String>("device_id")?,
                            "received_at": encode_sqlite_datetime(received_at.as_deref()),
                            "version": r.get::<_, Option<String>>("version")?,
                            "last_ship_at": encode_sqlite_datetime(last_ship_at.as_deref()),
                            "last_ship_attempt_at": encode_sqlite_datetime(last_ship_attempt_at.as_deref()),
                            "last_ship_result": r.get::<_, Option<String>>("last_ship_result")?,
                            "last_ship_latency_ms": r.get::<_, Option<i64>>("last_ship_latency_ms")?,
                            "last_ship_http_status": r.get::<_, Option<i64>>("last_ship_http_status")?,
                            "spool_pending": r.get::<_, i64>("spool_pending")?,
                            "spool_dead": r.get::<_, i64>("spool_dead")?,
                            "parse_errors_1h": r.get::<_, i64>("parse_errors_1h")?,
                            "ship_attempts_1h": r.get::<_, i64>("ship_attempts_1h")?,
                            "ship_successes_1h": r.get::<_, i64>("ship_successes_1h")?,
                            "ship_rate_limited_1h": r.get::<_, i64>("ship_rate_limited_1h")?,
                            "ship_server_errors_1h": r.get::<_, i64>("ship_server_errors_1h")?,
                            "ship_payload_rejections_1h": r.get::<_, i64>("ship_payload_rejections_1h")?,
                            "ship_payload_too_large_1h": r.get::<_, i64>("ship_payload_too_large_1h")?,
                            "ship_retryable_client_errors_1h": r.get::<_, i64>("ship_retryable_client_errors_1h")?,
                            "ship_connect_errors_1h": r.get::<_, i64>("ship_connect_errors_1h")?,
                            "ship_latency_p50_ms_1h": r.get::<_, Option<i64>>("ship_latency_p50_ms_1h")?,
                            "ship_latency_p95_ms_1h": r.get::<_, Option<i64>>("ship_latency_p95_ms_1h")?,
                            "disk_free_bytes": r.get::<_, i64>("disk_free_bytes")?,
                            "is_offline": r.get::<_, i64>("is_offline")?,
                            "raw_json": projected_raw,
                        }))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;

            let device_ids: Vec<String> = heartbeats
                .iter()
                .filter_map(|row| row["device_id"].as_str().map(str::to_string))
                .collect();
            let mut links = crate::store_machine_link::machine_links(conn, &device_ids)?;
            let mut heartbeats = heartbeats;
            for (row, device) in heartbeats.iter_mut().zip(&device_ids) {
                row["link"] = links.remove(device).unwrap_or(Value::Null);
            }

            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
                "heartbeats": heartbeats,
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    #[test]
    fn recent_launches_are_what_a_person_started_on_the_owners_machines() {
        let dir = std::env::temp_dir().join(format!("lh-launches-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("catalog.db");
        let conn = Connection::open(&db).unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "INSERT INTO device_tokens (id, owner_id, device_id, token_hash, revoked_at) VALUES
                ('a', 1, 'workbench', 'ha', NULL), ('b', 1, 'gone', 'hb', '2026-12-01'), ('c', 2, 'theirs', 'hc', NULL);",
        )
        .unwrap();
        // (id, machine, launch_actor, hidden, started_at, provider config)
        for (id, device, actor, hidden, started, config) in [
            ("phone", "workbench", Some("user"), 0, "2026-12-24 10:00:00", Some(r#"{"model":"gpt-6.3-astra","effort":"high"}"#)),
            ("terminal", "workbench", Some("human_shell"), 0, "2026-12-24 12:00:00", None),
            ("damaged", "workbench", Some("user"), 0, "2026-12-24 09:00:00", Some("{not json")),
            ("job", "workbench", Some("automation"), 0, "2026-12-24 13:00:00", None),
            ("unknown", "workbench", None, 0, "2026-12-24 13:00:00", None),
            ("test", "workbench", Some("user"), 1, "2026-12-24 13:00:00", None),
            ("revoked", "gone", Some("user"), 0, "2026-12-24 13:00:00", None),
            ("stranger", "theirs", Some("user"), 0, "2026-12-24 13:00:00", None),
        ] {
            conn.execute(
                "INSERT INTO live_session_catalog (session_id, provider, environment, device_id, launch_actor, \
                 hidden_from_default_timeline, started_at) VALUES (?1, 'codex', 'production', ?2, ?3, ?4, ?5)",
                params![id, device, actor, hidden, started],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_session_threads (id, session_id, provider, is_primary, provider_config_json, \
                 created_at, updated_at) VALUES (?1, ?1, 'codex', 1, ?2, ?3, ?3)",
                params![id, config, started],
            )
            .unwrap();
        }
        drop(conn);

        let store = CatalogReadStore::open_readonly(db).unwrap();
        let out = store.list_recent_launches(1, None).unwrap();
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
        let rows = out["launches"].as_array().unwrap();
        let seen: Vec<_> = rows
            .iter()
            .map(|r| (r["started_at"].as_str().unwrap(), r["model"].as_str(), r["effort"].as_str()))
            .collect();
        assert_eq!(rows.len(), 3, "{seen:?}");
        assert!(seen[0].0.starts_with("2026-12-24T12") && seen[0].1.is_none());
        assert_eq!((seen[1].1, seen[1].2), (Some("gpt-6.3-astra"), Some("high")));
        assert!(seen[2].0.starts_with("2026-12-24T09") && seen[2].1.is_none());
    }
}
