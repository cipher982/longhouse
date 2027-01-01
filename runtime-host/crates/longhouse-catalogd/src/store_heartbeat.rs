//! Store implementation for Slice 2b-W8k-b2-a (`machine.heartbeat.apply.v2`).
//!
//! Mirrors `MachinesMixin.apply_machine_heartbeat` in `server/zerg/catalogd/store_mixins/machines.py`,
//! `upsert_live_control_leases` / `mark_missing_live_control_leases` in
//! `server/zerg/services/managed_control_state.py`, and
//! `upsert_live_sessions_from_managed_leases` / `mark_missing_live_sessions` in
//! `server/zerg/services/live_session_state.py`.

use std::collections::{BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::heads::VOUCH_SECS;
use longhouse_catalog_core::launch::{canonical_json_compact, provider_control_contract};
use longhouse_catalog_core::state_reducer::{
    heartbeat_request_sha256, lease_control_state, lease_evidence_signature,
    payload_for_live_lease, PreparedHeartbeatEvidence, DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS,
};
use longhouse_catalog_core::time::{format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::store::StoreError;
use crate::store_state_writer::apply_shadow_reducer;
use crate::writer_runtime::CatalogWriteStore;

const LIVE_ATTACHMENT_REFRESH_SECS: i64 = 5 * 60;
const DISABLE_MISSING_MANAGED_LEASE_DETACH_ENV: &str =
    "LONGHOUSE_DISABLE_MISSING_MANAGED_LEASE_DETACH";

#[derive(Debug, Clone)]
pub struct HeartbeatStampInput {
    pub device_id: String,
    pub received_at: DateTime<Utc>,
    pub version: Option<String>,
    pub last_ship_at: Option<DateTime<Utc>>,
    pub last_ship_attempt_at: Option<DateTime<Utc>>,
    pub last_ship_result: Option<String>,
    pub last_ship_latency_ms: Option<i64>,
    pub last_ship_http_status: Option<i64>,
    pub spool_pending: i64,
    pub spool_dead: i64,
    pub parse_errors_1h: i64,
    pub ship_attempts_1h: i64,
    pub ship_successes_1h: i64,
    pub ship_rate_limited_1h: i64,
    pub ship_server_errors_1h: i64,
    pub ship_payload_rejections_1h: i64,
    pub ship_payload_too_large_1h: i64,
    pub ship_retryable_client_errors_1h: i64,
    pub ship_connect_errors_1h: i64,
    pub ship_latency_p50_ms_1h: Option<i64>,
    pub ship_latency_p95_ms_1h: Option<i64>,
    pub disk_free_bytes: i64,
    pub is_offline: i64,
    pub raw_json: Option<String>,
    pub sessions_digest: Option<String>,
    pub sessions_sequence: Option<i64>,
}

impl HeartbeatStampInput {
    pub fn as_jsonable(&self) -> Value {
        json!({
            "device_id": self.device_id,
            "received_at": format_python_utc_iso(self.received_at),
            "version": self.version,
            "last_ship_at": self.last_ship_at.map(format_python_utc_iso),
            "last_ship_attempt_at": self.last_ship_attempt_at.map(format_python_utc_iso),
            "last_ship_result": self.last_ship_result,
            "last_ship_latency_ms": self.last_ship_latency_ms,
            "last_ship_http_status": self.last_ship_http_status,
            "spool_pending": self.spool_pending,
            "spool_dead": self.spool_dead,
            "parse_errors_1h": self.parse_errors_1h,
            "ship_attempts_1h": self.ship_attempts_1h,
            "ship_successes_1h": self.ship_successes_1h,
            "ship_rate_limited_1h": self.ship_rate_limited_1h,
            "ship_server_errors_1h": self.ship_server_errors_1h,
            "ship_payload_rejections_1h": self.ship_payload_rejections_1h,
            "ship_payload_too_large_1h": self.ship_payload_too_large_1h,
            "ship_retryable_client_errors_1h": self.ship_retryable_client_errors_1h,
            "ship_connect_errors_1h": self.ship_connect_errors_1h,
            "ship_latency_p50_ms_1h": self.ship_latency_p50_ms_1h,
            "ship_latency_p95_ms_1h": self.ship_latency_p95_ms_1h,
            "disk_free_bytes": self.disk_free_bytes,
            "is_offline": self.is_offline,
            "raw_json": self.raw_json,
            "sessions_digest": self.sessions_digest,
            "sessions_sequence": self.sessions_sequence,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ManagedLeaseInput {
    pub session_id: String,
    pub provider: String,
    pub machine_id: Option<String>,
    pub sequence: i64,
    pub state: String,
    pub bridge_status: Option<String>,
    pub thread_subscription_status: Option<String>,
    pub observed_at: Option<DateTime<Utc>>,
    pub lease_ttl_ms: i64,
}

impl ManagedLeaseInput {
    pub fn as_jsonable(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "provider": self.provider,
            "machine_id": self.machine_id,
            "sequence": self.sequence,
            "state": self.state,
            "bridge_status": self.bridge_status,
            "thread_subscription_status": self.thread_subscription_status,
            "observed_at": self.observed_at.map(format_python_utc_iso),
            "lease_ttl_ms": self.lease_ttl_ms,
        })
    }
}

enum AttachResult {
    Attached(bool), // true if connection row exists/was updated
    PermissionDenied,
    NoCatalogSession,
}

fn attach_live_catalog_control_for_heartbeat(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    device_id: &str,
    state: &str,
    external_name: Option<&str>,
    observed_at: DateTime<Utc>,
) -> Result<AttachResult, StoreError> {
    let primary_thread_id: Option<String> = conn
        .query_row(
            "SELECT primary_thread_id FROM live_session_catalog WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(StoreError::from)?
        .flatten();
    let Some(tid) = primary_thread_id.filter(|s| !s.is_empty()) else {
        return Ok(AttachResult::NoCatalogSession);
    };

    let open_run: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT id, host_id FROM live_session_runs \
             WHERE thread_id = ?1 AND ended_at IS NULL \
             ORDER BY started_at DESC, id DESC LIMIT 1",
            params![tid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;
    let Some((run_id, host_id)) = open_run else {
        return Ok(AttachResult::Attached(false));
    };

    if let Some(ref hid) = host_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if *hid != device_id {
            return Ok(AttachResult::PermissionDenied);
        }
    }

    let cplane = provider_control_contract(&provider.trim().to_ascii_lowercase())
        .map(|c| c.control_plane)
        .unwrap_or("managed_local");
    let obs_ts = format_sqlite_naive_utc(observed_at);
    let can_send = i64::from(matches!(state, "attached" | "degraded"));
    let can_interrupt = can_send;
    let can_terminate = can_send;

    let existing_conn: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT id, device_id FROM live_session_connections \
             WHERE run_id = ?1 AND control_plane = ?2 \
             ORDER BY id DESC LIMIT 1",
            params![run_id, cplane],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(StoreError::from)?;

    if let Some((cid, ex_dev)) = existing_conn {
        if let Some(ref ed) = ex_dev.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if *ed != device_id {
                return Ok(AttachResult::PermissionDenied);
            }
        }
        conn.execute(
            "UPDATE live_session_connections \
             SET state = ?1, device_id = ?2, external_name = COALESCE(?3, external_name), \
                 last_health_at = ?4, released_at = CASE WHEN ?1 IN ('attached', 'degraded') THEN NULL ELSE released_at END, \
                 can_send_input = ?5, can_interrupt = ?6, can_terminate = ?7 \
             WHERE id = ?8",
            params![
                state,
                device_id,
                external_name,
                obs_ts,
                can_send,
                can_interrupt,
                can_terminate,
                cid,
            ],
        )
        .map_err(StoreError::from)?;
    } else if matches!(state, "attached" | "degraded") {
        conn.execute(
            "INSERT INTO live_session_connections ( \
                run_id, control_plane, acquisition_kind, device_id, external_name, state, \
                can_send_input, can_interrupt, can_terminate, can_tail_output, can_resume, \
                acquired_at, last_health_at \
             ) VALUES (?1, ?2, 'heartbeat', ?3, ?4, ?5, ?6, ?7, ?8, 0, 0, ?9, ?9)",
            params![
                run_id,
                cplane,
                device_id,
                external_name,
                state,
                can_send,
                can_interrupt,
                can_terminate,
                obs_ts,
            ],
        )
        .map_err(StoreError::from)?;
    } else {
        return Ok(AttachResult::Attached(false));
    }
    Ok(AttachResult::Attached(true))
}

fn live_attachment_state_map(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, Option<DateTime<Utc>>>, StoreError> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let unique: Vec<String> = session_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ph = vec!["?"; unique.len()].join(",");
    let sql = format!(
        "SELECT t.session_id, r.id, c.last_health_at \
         FROM live_session_threads t \
         JOIN live_session_runs r ON r.thread_id = t.id \
         LEFT JOIN live_session_connections c ON c.run_id = r.id AND c.released_at IS NULL \
         WHERE t.session_id IN ({ph}) AND r.ended_at IS NULL"
    );
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params_from_iter(unique.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(StoreError::from)?;
    let mut out: HashMap<String, Option<DateTime<Utc>>> = HashMap::new();
    for r in rows {
        let (sid, lh_raw) = r.map_err(StoreError::from)?;
        let lh = lh_raw.as_deref().and_then(parse_sqlite_utc);
        match out.get(&sid) {
            None => {
                out.insert(sid, lh);
            }
            Some(cur) => {
                if let Some(new_lh) = lh {
                    if cur.is_none_or(|c| new_lh > c) {
                        out.insert(sid, Some(new_lh));
                    }
                }
            }
        }
    }
    Ok(out)
}

fn live_run_owner_map(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, String>, StoreError> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let unique: Vec<String> = session_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ph = vec!["?"; unique.len()].join(",");
    let sql = format!(
        "SELECT t.session_id, r.host_id \
         FROM live_session_threads t \
         JOIN live_session_runs r ON r.thread_id = t.id \
         WHERE t.session_id IN ({ph}) AND r.ended_at IS NULL"
    );
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params_from_iter(unique.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
        })
        .map_err(StoreError::from)?;
    let mut out = HashMap::new();
    for r in rows {
        let (sid, hid) = r.map_err(StoreError::from)?;
        if let Some(h) = hid.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            out.insert(sid, h.to_string());
        }
    }
    Ok(out)
}

fn upsert_live_control_leases(
    conn: &Connection,
    leases: &[ManagedLeaseInput],
    device_id: &str,
    received_at: DateTime<Utc>,
    attachment_state: &HashMap<String, Option<DateTime<Utc>>>,
    session_owners: &HashMap<String, String>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut touched: BTreeSet<String> = BTreeSet::new();
    if leases.is_empty() {
        return Ok(touched);
    }
    let norm_device = device_id.trim();
    let norm_device = if norm_device.is_empty() {
        device_id
    } else {
        norm_device
    };
    let seen_ts = format_sqlite_naive_utc(received_at);
    let refresh_floor = received_at - Duration::seconds(LIVE_ATTACHMENT_REFRESH_SECS);

    let session_keys: Vec<String> = leases
        .iter()
        .map(|l| l.session_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    struct ExistingLease {
        state: String,
        machine_id: Option<String>,
        payload_json: Option<String>,
    }

    let ph = vec!["?"; session_keys.len()].join(",");
    let sql = format!(
        "SELECT session_id, provider, state, machine_id, payload_json \
         FROM live_control_leases WHERE device_id = ?1 AND session_id IN ({ph})"
    );
    let mut p: Vec<rusqlite::types::Value> = vec![norm_device.to_string().into()];
    for sk in &session_keys {
        p.push(sk.clone().into());
    }
    let mut existing: HashMap<(String, String), ExistingLease> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(p.iter()), |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                    ExistingLease {
                        state: r.get(2)?,
                        machine_id: r.get(3)?,
                        payload_json: r.get(4)?,
                    },
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (k, v) = r.map_err(StoreError::from)?;
            existing.insert(k, v);
        }
    }

    let mut retained_session_keys: BTreeSet<String> = BTreeSet::new();

    for lease in leases {
        let provider = {
            let p = lease.provider.trim().to_ascii_lowercase();
            if p.is_empty() {
                "unknown".to_string()
            } else {
                p
            }
        };
        let lease_state = {
            let s = lease.state.trim().to_ascii_lowercase();
            if s.is_empty() {
                "unknown".to_string()
            } else {
                s
            }
        };
        let bridge_status = lease
            .bridge_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let thread_sub = lease
            .thread_subscription_status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (control_state, reason) =
            lease_control_state(&lease_state, bridge_status, thread_sub);
        let ttl_ms = if lease.lease_ttl_ms > 0 {
            lease.lease_ttl_ms
        } else {
            DEFAULT_MANAGED_CONTROL_LEASE_TTL_MS
        };
        let machine_id = lease
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let payload = payload_for_live_lease(
            bridge_status,
            thread_sub,
            lease.observed_at,
            control_state,
            reason,
            ttl_ms,
        );
        let sig = lease_evidence_signature(&lease_state, machine_id, &payload);
        let payload_json = canonical_json_compact(&payload);

        let ex = existing.get(&(lease.session_id.clone(), provider.clone()));
        let created = ex.is_none();
        let changed = match ex {
            None => true,
            Some(row) => {
                let row_state = {
                    let s = row.state.trim().to_ascii_lowercase();
                    if s.is_empty() {
                        "unknown".to_string()
                    } else {
                        s
                    }
                };
                let row_payload: Value = row
                    .payload_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                lease_evidence_signature(&row_state, row.machine_id.as_deref(), &row_payload) != sig
            }
        };

        if let Some(owner) = session_owners.get(&lease.session_id) {
            if owner != norm_device {
                if changed {
                    upsert_control_lease_row(
                        conn,
                        &lease.session_id,
                        &provider,
                        norm_device,
                        machine_id,
                        &lease_state,
                        lease.sequence,
                        &seen_ts,
                        &payload_json,
                    )?;
                } else {
                    retained_session_keys.insert(lease.session_id.clone());
                }
                continue;
            }
        }

        let refresh_attachment = changed
            || attachment_state
                .get(&lease.session_id)
                .is_some_and(|lh| lh.is_none_or(|dt| dt < refresh_floor));

        if !refresh_attachment && !created {
            retained_session_keys.insert(lease.session_id.clone());
            touched.insert(lease.session_id.clone());
            continue;
        }

        upsert_control_lease_row(
            conn,
            &lease.session_id,
            &provider,
            norm_device,
            machine_id,
            &lease_state,
            lease.sequence,
            &seen_ts,
            &payload_json,
        )?;

        let conn_state = match control_state {
            "online" => "attached",
            "degraded" => "degraded",
            _ => "detached",
        };
        match attach_live_catalog_control_for_heartbeat(
            conn,
            &lease.session_id,
            &provider,
            norm_device,
            conn_state,
            machine_id,
            received_at,
        )? {
            AttachResult::PermissionDenied => continue,
            AttachResult::Attached(has_conn) => {
                if has_conn && matches!(control_state, "online" | "degraded") {
                    conn.execute(
                        "UPDATE live_launch_readiness \
                         SET state = 'adopted', expires_at = NULL, updated_at = ?1 \
                         WHERE session_id = ?2 AND state IN ('pending', 'dispatched')",
                        params![seen_ts, lease.session_id],
                    )
                    .map_err(StoreError::from)?;
                }
            }
            AttachResult::NoCatalogSession => {}
        }
        touched.insert(lease.session_id.clone());
    }

    if !retained_session_keys.is_empty() {
        let keys: Vec<String> = retained_session_keys.into_iter().collect();
        let ph = vec!["?"; keys.len()].join(",");
        let mut p: Vec<rusqlite::types::Value> =
            vec![seen_ts.clone().into(), norm_device.to_string().into()];
        for k in &keys {
            p.push(k.clone().into());
        }
        conn.execute(
            &format!(
                "UPDATE live_control_leases SET heartbeat_at = ?1, updated_at = ?1 \
                 WHERE device_id = ?2 AND session_id IN ({ph})"
            ),
            params_from_iter(p.iter()),
        )
        .map_err(StoreError::from)?;
    }

    Ok(touched)
}

#[allow(clippy::too_many_arguments)]
fn upsert_control_lease_row(
    conn: &Connection,
    session_id: &str,
    provider: &str,
    device_id: &str,
    machine_id: Option<&str>,
    state: &str,
    sequence: i64,
    seen_ts: &str,
    payload_json: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO live_control_leases ( \
            session_id, provider, device_id, machine_id, state, sequence, \
            heartbeat_at, updated_at, payload_json \
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8) \
         ON CONFLICT(session_id, provider, device_id) DO UPDATE SET \
            machine_id = excluded.machine_id, \
            state = excluded.state, \
            sequence = excluded.sequence, \
            heartbeat_at = excluded.heartbeat_at, \
            updated_at = excluded.updated_at, \
            payload_json = excluded.payload_json",
        params![
            session_id,
            provider,
            device_id,
            machine_id,
            state,
            sequence,
            seen_ts,
            payload_json,
        ],
    )
    .map_err(StoreError::from)?;
    Ok(())
}

fn upsert_live_sessions_from_managed_leases(
    conn: &Connection,
    leases: &[&ManagedLeaseInput],
    device_id: &str,
    owner_id: Option<i64>,
    received_at: DateTime<Utc>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut touched: BTreeSet<String> = BTreeSet::new();
    if leases.is_empty() {
        return Ok(touched);
    }
    let norm_device = device_id.trim();
    let device_key = if norm_device.is_empty() {
        None
    } else {
        Some(norm_device.to_string())
    };
    let owner_str = owner_id.map(|o| o.to_string());
    let seen_ts = format_sqlite_naive_utc(received_at);

    let keys: Vec<String> = leases
        .iter()
        .map(|l| l.session_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ph = vec!["?"; keys.len()].join(",");
    let sql = format!(
        "SELECT session_id, provider, device_id, machine_id, state, owner_id \
         FROM live_sessions WHERE session_id IN ({ph})"
    );
    struct ExLive {
        provider: Option<String>,
        device_id: Option<String>,
        machine_id: Option<String>,
        state: Option<String>,
        owner_id: Option<String>,
    }
    let mut existing: HashMap<String, ExLive> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(keys.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ExLive {
                        provider: r.get(1)?,
                        device_id: r.get(2)?,
                        machine_id: r.get(3)?,
                        state: r.get(4)?,
                        owner_id: r.get(5)?,
                    },
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, row) = r.map_err(StoreError::from)?;
            existing.insert(sid, row);
        }
    }

    let mut advance_only: BTreeSet<String> = BTreeSet::new();
    for lease in leases {
        let provider = {
            let p = lease.provider.trim().to_ascii_lowercase();
            if p.is_empty() {
                "unknown".to_string()
            } else {
                p
            }
        };
        let state = {
            let s = lease.state.trim().to_ascii_lowercase();
            if s.is_empty() {
                "unknown".to_string()
            } else {
                s
            }
        };
        let machine_id = lease
            .machine_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        match existing.get(&lease.session_id) {
            None => {
                let started_ts =
                    format_sqlite_naive_utc(lease.observed_at.unwrap_or(received_at));
                conn.execute(
                    "INSERT INTO live_sessions ( \
                        session_id, provider, device_id, machine_id, state, owner_id, \
                        last_seen_at, updated_at, started_at \
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
                    params![
                        lease.session_id,
                        provider,
                        device_key,
                        machine_id,
                        state,
                        owner_str,
                        seen_ts,
                        started_ts,
                    ],
                )
                .map_err(StoreError::from)?;
                existing.insert(
                    lease.session_id.clone(),
                    ExLive {
                        provider: Some(provider),
                        device_id: device_key.clone(),
                        machine_id,
                        state: Some(state),
                        owner_id: owner_str.clone(),
                    },
                );
                touched.insert(lease.session_id.clone());
            }
            Some(row) => {
                let unchanged = row.provider.as_deref() == Some(provider.as_str())
                    && row.device_id == device_key
                    && row.machine_id == machine_id
                    && row.state.as_deref() == Some(state.as_str())
                    && (owner_str.is_none() || row.owner_id == owner_str);
                if unchanged {
                    advance_only.insert(lease.session_id.clone());
                } else {
                    let eff_owner = owner_str.clone().or_else(|| row.owner_id.clone());
                    conn.execute(
                        "UPDATE live_sessions \
                         SET provider = ?1, device_id = ?2, machine_id = ?3, state = ?4, \
                             owner_id = ?5, last_seen_at = ?6, updated_at = ?6 \
                         WHERE session_id = ?7",
                        params![
                            provider,
                            device_key,
                            machine_id,
                            state,
                            eff_owner,
                            seen_ts,
                            lease.session_id,
                        ],
                    )
                    .map_err(StoreError::from)?;
                }
                touched.insert(lease.session_id.clone());
            }
        }
    }

    if !advance_only.is_empty() {
        let ids: Vec<String> = advance_only.into_iter().collect();
        let ph = vec!["?"; ids.len()].join(",");
        let mut p: Vec<rusqlite::types::Value> = vec![seen_ts.into()];
        for id in &ids {
            p.push(id.clone().into());
        }
        conn.execute(
            &format!(
                "UPDATE live_sessions SET last_seen_at = ?1, updated_at = ?1 \
                 WHERE session_id IN ({ph})"
            ),
            params_from_iter(p.iter()),
        )
        .map_err(StoreError::from)?;
    }

    Ok(touched)
}

fn mark_missing_live_control_leases(
    conn: &Connection,
    leases: &[ManagedLeaseInput],
    device_id: &str,
    received_at: DateTime<Utc>,
) -> Result<BTreeSet<String>, StoreError> {
    if std::env::var(DISABLE_MISSING_MANAGED_LEASE_DETACH_ENV)
        .ok()
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "on"))
    {
        return Ok(BTreeSet::new());
    }
    let norm_device = device_id.trim();
    if norm_device.is_empty() {
        return Ok(BTreeSet::new());
    }
    let seen_sids: HashSet<&str> = leases.iter().map(|l| l.session_id.as_str()).collect();
    let seen_ts = format_sqlite_naive_utc(received_at);

    let mut stmt = conn
        .prepare_cached(
            "SELECT session_id, provider, machine_id, heartbeat_at, payload_json \
             FROM live_control_leases \
             WHERE device_id = ?1 \
               AND ( \
                   state IN ('attached', 'degraded') \
                   OR (state = 'missing' AND session_id IN ( \
                       SELECT session_id FROM live_sessions \
                       WHERE device_id = ?1 AND state NOT IN ('missing', 'ended') \
                   )) \
               )",
        )
        .map_err(StoreError::from)?;
    let rows: Vec<(String, String, Option<String>, Option<String>, Option<String>)> = stmt
        .query_map(params![norm_device], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(StoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::from)?;

    let mut touched: BTreeSet<String> = BTreeSet::new();
    for (sid, provider, machine_id, hb_at, payload_raw) in rows {
        if seen_sids.contains(sid.as_str()) {
            continue;
        }
        if let Some(last_seen) = hb_at.as_deref().and_then(parse_sqlite_utc) {
            if last_seen >= received_at {
                continue;
            }
        }
        let mut payload: serde_json::Map<String, Value> = payload_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        payload.insert("control_state".into(), json!("offline"));
        payload.insert("reason".into(), json!("missing_from_snapshot"));
        let payload_json = canonical_json_compact(&Value::Object(payload));

        conn.execute(
            "UPDATE live_control_leases \
             SET state = 'missing', heartbeat_at = ?1, payload_json = ?2 \
             WHERE session_id = ?3 AND provider = ?4 AND device_id = ?5",
            params![seen_ts, payload_json, sid, provider, norm_device],
        )
        .map_err(StoreError::from)?;

        if matches!(
            attach_live_catalog_control_for_heartbeat(
                conn,
                &sid,
                &provider,
                norm_device,
                "detached",
                machine_id.as_deref(),
                received_at,
            )?,
            AttachResult::PermissionDenied
        ) {
            continue;
        }
        touched.insert(sid);
    }
    Ok(touched)
}

fn mark_missing_live_sessions(
    conn: &Connection,
    missing_session_ids: &BTreeSet<String>,
    device_id: &str,
    received_at: DateTime<Utc>,
) -> Result<BTreeSet<String>, StoreError> {
    let norm_device = device_id.trim();
    if norm_device.is_empty() || missing_session_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let seen_ts = format_sqlite_naive_utc(received_at);
    let ids: Vec<String> = missing_session_ids.iter().cloned().collect();
    let ph = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, last_seen_at FROM live_sessions \
         WHERE device_id = ?1 AND session_id IN ({ph}) AND state NOT IN ('missing', 'ended')"
    );
    let mut p: Vec<rusqlite::types::Value> = vec![norm_device.to_string().into()];
    for id in &ids {
        p.push(id.clone().into());
    }
    let rows: Vec<(String, Option<String>)> = {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let out = stmt
            .query_map(params_from_iter(p.iter()), |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(StoreError::from)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)?;
        out
    };
    let mut touched = BTreeSet::new();
    for (sid, last_seen_raw) in rows {
        if let Some(ls) = last_seen_raw.as_deref().and_then(parse_sqlite_utc) {
            if ls >= received_at {
                continue;
            }
        }
        conn.execute(
            "UPDATE live_sessions SET state = 'missing', updated_at = ?1 WHERE session_id = ?2",
            params![seen_ts, sid],
        )
        .map_err(StoreError::from)?;
        touched.insert(sid);
    }
    Ok(touched)
}

/// The runs a machine says are running, each with the status it last sent.
pub struct VouchedSessions {
    /// Whether a run that is not listed is thereby withdrawn.
    pub complete: bool,
    /// `(session_id, run_id)`
    pub sessions: Vec<(String, String)>,
}

/// Records which of the machine's sessions it vouches for. Only a change is
/// written, apart from a renewal at half of `VOUCH_SECS`. A machine has a say
/// only over the runs it hosts, so a session that moved is its new host's.
fn apply_vouched_sessions(
    conn: &Connection,
    device_id: &str,
    vouched: &VouchedSessions,
    received_at: DateTime<Utc>,
    commit_seq: i64,
) -> Result<BTreeSet<String>, StoreError> {
    let now = format_sqlite_naive_utc(received_at);
    let since = |seconds| format_sqlite_naive_utc(received_at - Duration::seconds(seconds));
    let mut changed = BTreeSet::new();
    let mut vouch = conn.prepare_cached(
        "UPDATE live_session_state \
         SET activity_asserted_at = ?1, updated_commit_seq = ?2, updated_at = ?1 \
         WHERE session_id = ?3 AND activity_run_id = ?4 \
           AND (activity_asserted_at IS NULL OR activity_asserted_at < ?5) \
           AND EXISTS (SELECT 1 FROM live_session_runs WHERE id = ?4 AND host_id = ?6)",
    )?;
    for (session_id, run_id) in &vouched.sessions {
        let renewed_before = since(VOUCH_SECS / 2);
        if vouch.execute(params![
            now,
            commit_seq,
            session_id,
            run_id,
            renewed_before,
            device_id
        ])? > 0
        {
            changed.insert(session_id.clone());
        }
    }
    if !vouched.complete {
        return Ok(changed);
    }
    let standing: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT s.session_id, s.activity_run_id FROM live_session_state s \
             JOIN live_session_runs r ON r.id = s.activity_run_id \
             WHERE s.activity_asserted_at >= ?1 AND r.host_id = ?2",
        )?
        .query_map(params![since(VOUCH_SECS), device_id], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let listed: HashSet<&(String, String)> = vouched.sessions.iter().collect();
    for standing in standing.iter().filter(|run| !listed.contains(run)) {
        conn.execute(
            "UPDATE live_session_state \
             SET activity_asserted_at = NULL, updated_commit_seq = ?1, updated_at = ?2 \
             WHERE session_id = ?3",
            params![commit_seq, now, standing.0],
        )?;
        changed.insert(standing.0.clone());
    }
    Ok(changed)
}

impl CatalogWriteStore {
    pub fn apply_machine_heartbeat(
        &mut self,
        heartbeat: HeartbeatStampInput,
        managed_leases: Vec<ManagedLeaseInput>,
        managed_leases_present: bool,
        owner_id: Option<i64>,
        prepared_evidence: PreparedHeartbeatEvidence,
        vouched_sessions: Option<VouchedSessions>,
    ) -> Result<Value, StoreError> {
        let leases_jsonable: Vec<Value> = managed_leases.iter().map(|l| l.as_jsonable()).collect();
        let request_sha256 = heartbeat_request_sha256(
            &heartbeat.as_jsonable(),
            &leases_jsonable,
            managed_leases_present,
            owner_id,
        );
        let device_id = heartbeat.device_id.clone();
        let received_at = heartbeat.received_at;
        let received_ts = format_sqlite_naive_utc(received_at);

        self.with_write_tx(|conn| {
            // 1. Replay / idempotency lookup
            let replay: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT request_sha256, catalog_result_json \
                     FROM live_heartbeat_stamps \
                     WHERE device_id = ?1 AND received_at = ?2 \
                     ORDER BY id DESC LIMIT 1",
                    params![device_id, received_ts],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            if let Some((stored_sha, stored_result_json)) = replay {
                if stored_sha.as_deref() != Some(request_sha256.as_str()) {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "idempotency_conflict": true,
                        "commit_seq": cseq.to_string(),
                    }));
                }
                let mut stored: serde_json::Map<String, Value> = stored_result_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.as_object().cloned())
                    .ok_or_else(|| {
                        StoreError::Sqlite("heartbeat replay receipt is incomplete".to_string())
                    })?;
                stored.insert("exact_replay".into(), Value::Bool(true));
                return Ok(Value::Object(stored));
            }

            // 2. Previous sessions_digest
            let incoming_digest = heartbeat
                .sessions_digest
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let previous_sessions_digest: Option<String> =
                if managed_leases_present && incoming_digest.is_some() {
                    conn.query_row(
                        "SELECT sessions_digest FROM live_heartbeat_stamps \
                         WHERE device_id = ?1 ORDER BY received_at DESC, id DESC LIMIT 1",
                        params![device_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .map_err(StoreError::from)?
                    .flatten()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                } else {
                    None
                };

            // 3. Managed leases + live_sessions reconciliation
            let mut touched: BTreeSet<String> = BTreeSet::new();
            if !managed_leases.is_empty() {
                let lease_sids: Vec<String> =
                    managed_leases.iter().map(|l| l.session_id.clone()).collect();
                let att_state = live_attachment_state_map(conn, &lease_sids)?;
                let owners = live_run_owner_map(conn, &lease_sids)?;
                let accepted = upsert_live_control_leases(
                    conn,
                    &managed_leases,
                    &device_id,
                    received_at,
                    &att_state,
                    &owners,
                )?;
                let accepted_leases: Vec<&ManagedLeaseInput> = managed_leases
                    .iter()
                    .filter(|l| accepted.contains(&l.session_id))
                    .collect();
                touched.extend(accepted);
                touched.extend(upsert_live_sessions_from_managed_leases(
                    conn,
                    &accepted_leases,
                    &device_id,
                    owner_id,
                    received_at,
                )?);
            }
            if managed_leases_present {
                let missing =
                    mark_missing_live_control_leases(conn, &managed_leases, &device_id, received_at)?;
                touched.extend(missing.iter().cloned());
                touched.extend(mark_missing_live_sessions(
                    conn,
                    &missing,
                    &device_id,
                    received_at,
                )?);
            }

            // 4. Advance commit_seq & apply shadow reducer
            let commit_seq = Self::advance_commit_seq(conn, received_at)?;
            let shadow_reducer = apply_shadow_reducer(
                conn,
                &device_id,
                &prepared_evidence,
                received_at,
                commit_seq,
            )?;
            if let Some(vouched) = &vouched_sessions {
                touched.extend(apply_vouched_sessions(
                    conn,
                    &device_id,
                    vouched,
                    received_at,
                    commit_seq,
                )?);
            }

            let result = json!({
                "previous_sessions_digest": previous_sessions_digest,
                "commit_seq": commit_seq.to_string(),
                "touched_session_ids": touched.into_iter().collect::<Vec<_>>(),
                "exact_replay": false,
                "shadow_reducer": shadow_reducer,
                "shadow_parity": {"status": "disabled"},
            });
            let result_json = canonical_json_compact(&result);
            // Write the observation and its replay receipt in one insert.
            conn.execute(
                "INSERT INTO live_heartbeat_stamps ( \
                    device_id, received_at, version, last_ship_at, last_ship_attempt_at, \
                    last_ship_result, last_ship_latency_ms, last_ship_http_status, \
                    spool_pending, spool_dead, parse_errors_1h, ship_attempts_1h, \
                    ship_successes_1h, ship_rate_limited_1h, ship_server_errors_1h, \
                    ship_payload_rejections_1h, ship_payload_too_large_1h, \
                    ship_retryable_client_errors_1h, ship_connect_errors_1h, \
                    ship_latency_p50_ms_1h, ship_latency_p95_ms_1h, disk_free_bytes, \
                    is_offline, raw_json, sessions_digest, sessions_sequence, request_sha256, catalog_result_json \
                 ) VALUES ( \
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
                    ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28 \
                 )",
                params![
                    heartbeat.device_id,
                    received_ts,
                    heartbeat.version,
                    heartbeat.last_ship_at.map(format_sqlite_naive_utc),
                    heartbeat.last_ship_attempt_at.map(format_sqlite_naive_utc),
                    heartbeat.last_ship_result,
                    heartbeat.last_ship_latency_ms,
                    heartbeat.last_ship_http_status,
                    heartbeat.spool_pending,
                    heartbeat.spool_dead,
                    heartbeat.parse_errors_1h,
                    heartbeat.ship_attempts_1h,
                    heartbeat.ship_successes_1h,
                    heartbeat.ship_rate_limited_1h,
                    heartbeat.ship_server_errors_1h,
                    heartbeat.ship_payload_rejections_1h,
                    heartbeat.ship_payload_too_large_1h,
                    heartbeat.ship_retryable_client_errors_1h,
                    heartbeat.ship_connect_errors_1h,
                    heartbeat.ship_latency_p50_ms_1h,
                    heartbeat.ship_latency_p95_ms_1h,
                    heartbeat.disk_free_bytes,
                    heartbeat.is_offline,
                    heartbeat.raw_json,
                    heartbeat.sessions_digest,
                    heartbeat.sessions_sequence,
                    request_sha256,
                    result_json,
                ],
            )
            .map_err(StoreError::from)?;

            Ok(result)
        })
    }
}

#[cfg(test)]
mod vouched_tests {
    use super::*;

    #[test]
    fn a_machine_vouches_for_and_withdraws_only_the_runs_it_hosts() {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO live_session_runs (id, thread_id, provider, host_id, started_at)
             VALUES ('r1', 't1', 'omp', 'mac', '2026-12-28'), ('r2', 't2', 'omp', 'mac', '2026-12-28'),
                    ('r3', 't3', 'omp', 'server', '2026-12-28');
             INSERT INTO live_session_state (session_id, updated_at, activity_run_id)
             VALUES ('s1', '2026-12-28', 'r1'), ('s2', '2026-12-28', 'r2'), ('s3', '2026-12-28', 'r3');",
        )
        .unwrap();
        let start = parse_sqlite_utc("2026-12-28T10:00:00Z").unwrap();
        let report = |device: &str, minute: i64, complete: bool, runs: &[(&str, &str)]| {
            let vouched = VouchedSessions {
                complete,
                sessions: runs.iter().map(|(s, r)| (s.to_string(), r.to_string())).collect(),
            };
            let at = start + Duration::minutes(minute);
            let changed = apply_vouched_sessions(&conn, device, &vouched, at, 1).unwrap();
            changed.into_iter().collect::<Vec<_>>().join(" ")
        };
        let standing = || -> String {
            conn.prepare(
                "SELECT session_id FROM live_session_state \
                 WHERE activity_asserted_at IS NOT NULL ORDER BY session_id",
            )
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" ")
        };
        let (one, two, three) = (("s1", "r1"), ("s2", "r2"), ("s3", "r3"));

        assert_eq!(report("server", 0, true, &[three]), "s3");
        assert_eq!(report("mac", 0, true, &[one, two, three]), "s1 s2");
        assert_eq!(report("mac", 1, true, &[one, two]), "", "nothing changed");
        assert_eq!(report("mac", 6, true, &[one, two]), "s1 s2", "renewed");
        // A daemon that has just started has not checked everything yet.
        assert_eq!(report("mac", 7, false, &[one]), "");
        assert_eq!(standing(), "s1 s2 s3");
        assert_eq!(report("mac", 7, true, &[one]), "s2");
        assert_eq!(standing(), "s1 s3", "the other machine's session stands");
        // The host still holds the session's previous run.
        assert_eq!(report("mac", 7, true, &[("s1", "newer"), two]), "s1 s2");
        assert_eq!(standing(), "s2 s3");
    }
}
