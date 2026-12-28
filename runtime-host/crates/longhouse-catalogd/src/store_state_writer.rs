//! Shared SQLite state writer for `live_session_state`, `live_session_connections`,
//! and `live_resume_contracts`.
//!
//! Mirrors `server/zerg/catalogd/state_writer.py` (`apply_state_from_facts`,
//! `_bind_control_evidence_identities`, `_apply_exact_run_terminal_evidence`,
//! `_apply_shadow_reducer`). Shared by `machine.heartbeat.apply.v2` and
//! `session.runtime.apply.v2`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::heads::canonical_value_json;
use longhouse_catalog_core::launch::{canonical_json_compact, provider_control_contract};
use longhouse_catalog_core::state_reducer::{
    materialize_activity_scalars, materialize_delegation_scalars, PreparedHeartbeatEvidence,
    ReducerFact, SERVED_HEARTBEAT_FACT_FAMILIES,
};
use longhouse_catalog_core::time::{format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::store::StoreError;

const MAX_SOURCE_CLIPS: usize = 8;
const MAX_DELEGATION_EDGES: usize = 128;

#[derive(Debug, Default, Clone)]
pub struct StateWriteResult {
    pub changed_sessions: BTreeSet<String>,
    pub activity_writes: i64,
    pub delegation_writes: i64,
    pub edge_writes: i64,
    pub control_writes: i64,
    pub continuation_writes: i64,
    pub continuation_coalesced: i64,
    pub runtime_meta_writes: i64,
    pub duplicates: i64,
    pub stale: i64,
    pub conflicts: i64,
}

impl StateWriteResult {
    pub fn changed_heads(&self) -> i64 {
        self.activity_writes
            + self.delegation_writes
            + self.edge_writes
            + self.control_writes
            + self.continuation_writes
            + self.runtime_meta_writes
    }
}

#[derive(Debug, Clone)]
pub struct PrefetchedConnRow {
    pub id: i64,
    pub run_id: String,
    pub control_plane: String,
    pub thread_session_id: String,
    pub provider: Option<String>,
    pub released_at: Option<String>,
    pub last_health_at: Option<String>,
    pub state: Option<String>,
    pub ended_at: Option<String>,
    pub adapter_connection_id: Option<String>,
    pub lease_generation: Option<String>,
    pub control_observed_at: Option<String>,
    pub control_valid_until: Option<String>,
    pub control_evidence_hash: Option<String>,
}

fn iso_z(dt: DateTime<Utc>) -> String {
    format_python_utc_iso(dt).replace("+00:00", "Z")
}

fn decode_json_map(raw: Option<&str>) -> BTreeMap<String, Value> {
    let Some(s) = raw.filter(|s| !s.is_empty()) else {
        return BTreeMap::new();
    };
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(m)) => m.into_iter().collect(),
        _ => BTreeMap::new(),
    }
}

fn encode_btree_json(map: &BTreeMap<String, Value>) -> String {
    let mut obj = Map::new();
    for (k, v) in map {
        obj.insert(k.clone(), v.clone());
    }
    canonical_json_compact(&Value::Object(obj))
}

fn latest_run_ids_for_sessions(
    conn: &Connection,
    session_ids: &[String],
) -> Result<HashMap<String, String>, StoreError> {
    if session_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ph = vec!["?"; session_ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, run_id FROM ( \
            SELECT t.session_id, r.id AS run_id, \
                   ROW_NUMBER() OVER (PARTITION BY t.session_id ORDER BY r.started_at DESC, r.id DESC) AS rn \
            FROM live_session_runs r \
            JOIN live_session_threads t ON t.id = r.thread_id \
            WHERE t.session_id IN ({ph}) AND t.branch_kind = 'root' AND t.is_primary = 1 \
         ) WHERE rn = 1"
    );
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let rows = stmt
        .query_map(params_from_iter(session_ids.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(StoreError::from)?;
    let mut out = HashMap::new();
    for r in rows {
        let (sid, rid) = r.map_err(StoreError::from)?;
        if !rid.is_empty() {
            out.insert(sid, rid);
        }
    }
    Ok(out)
}

fn apply_continuation_facts(
    conn: &Connection,
    facts: &[&ReducerFact],
    received_at: DateTime<Utc>,
    commit_seq: i64,
    result: &mut StateWriteResult,
) -> Result<(), StoreError> {
    if facts.is_empty() {
        return Ok(());
    }
    let session_ids: Vec<String> = facts
        .iter()
        .filter_map(|f| f.session_id.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if session_ids.is_empty() {
        return Ok(());
    }

    #[derive(Clone)]
    struct ResumeRow {
        contract_state: String,
        provider: Option<String>,
        provider_session_id: Option<String>,
        cwd: Option<String>,
        unavailable_reason: Option<String>,
        source: String,
        observed_at: Option<DateTime<Utc>>,
        valid_until: Option<DateTime<Utc>>,
        evidence_hash: String,
    }

    let ph = vec!["?"; session_ids.len()].join(",");
    let sql = format!(
        "SELECT session_id, contract_state, provider, provider_session_id, cwd, \
                unavailable_reason, source, observed_at, valid_until, evidence_hash \
         FROM live_resume_contracts WHERE session_id IN ({ph})"
    );
    let mut existing_by_session: HashMap<String, ResumeRow> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(session_ids.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    ResumeRow {
                        contract_state: r.get(1)?,
                        provider: r.get(2)?,
                        provider_session_id: r.get(3)?,
                        cwd: r.get(4)?,
                        unavailable_reason: r.get(5)?,
                        source: r.get(6)?,
                        observed_at: r
                            .get::<_, Option<String>>(7)?
                            .as_deref()
                            .and_then(parse_sqlite_utc),
                        valid_until: r
                            .get::<_, Option<String>>(8)?
                            .as_deref()
                            .and_then(parse_sqlite_utc),
                        evidence_hash: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    },
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, row) = r.map_err(StoreError::from)?;
            existing_by_session.insert(sid, row);
        }
    }

    let now_ts = format_sqlite_naive_utc(received_at);
    for fact in facts {
        let Some(session_id) = fact
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let obs_aware = fact.observed_at.or_else(|| {
            fact.value
                .get("observed_at")
                .and_then(Value::as_str)
                .and_then(parse_sqlite_utc)
        });
        let val_aware = fact.valid_until.or_else(|| {
            fact.value
                .get("valid_until")
                .and_then(Value::as_str)
                .and_then(parse_sqlite_utc)
        });
        let (Some(obs), Some(val_until)) = (obs_aware, val_aware) else {
            continue;
        };

        let val_str = |k: &str| {
            fact.value
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let cstate_raw = val_str("contract_state").unwrap_or_default();
        let prov_raw = val_str("provider");
        let psid_raw = val_str("provider_session_id");
        let cwd_raw = val_str("cwd");
        let unavail_raw = val_str("unavailable_reason");

        if let Some(ex) = existing_by_session.get(session_id) {
            if let Some(stored_obs) = ex.observed_at {
                if obs < stored_obs {
                    result.stale += 1;
                    continue;
                }
                if obs == stored_obs {
                    if ex.evidence_hash == fact.evidence_hash {
                        result.duplicates += 1;
                        continue;
                    }
                    result.conflicts += 1;
                    continue;
                }
                if let Some(stored_val) = ex.valid_until {
                    let window = stored_val - stored_obs;
                    if window > Duration::zero() && obs < stored_obs + (window / 2) {
                        let same_shape = ex.contract_state == cstate_raw
                            && ex.provider == prov_raw
                            && ex.provider_session_id == psid_raw
                            && ex.cwd == cwd_raw
                            && ex.unavailable_reason == unavail_raw
                            && ex.source == fact.source;
                        if same_shape {
                            result.continuation_coalesced += 1;
                            continue;
                        }
                    }
                }
            }
        }

        let trim_opt = |k: &str| {
            fact.value
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
        };
        let new_row = ResumeRow {
            contract_state: val_str("contract_state").unwrap_or_else(|| "invalid".to_string()),
            provider: trim_opt("provider"),
            provider_session_id: trim_opt("provider_session_id"),
            cwd: trim_opt("cwd"),
            unavailable_reason: trim_opt("unavailable_reason"),
            source: fact.source.clone(),
            observed_at: Some(obs),
            valid_until: Some(val_until),
            evidence_hash: fact.evidence_hash.clone(),
        };

        conn.execute(
            "INSERT INTO live_resume_contracts ( \
                session_id, contract_state, provider, provider_session_id, cwd, \
                unavailable_reason, source, observed_at, valid_until, evidence_hash, \
                updated_commit_seq, updated_at \
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT(session_id) DO UPDATE SET \
                contract_state = excluded.contract_state, \
                provider = excluded.provider, \
                provider_session_id = excluded.provider_session_id, \
                cwd = excluded.cwd, \
                unavailable_reason = excluded.unavailable_reason, \
                source = excluded.source, \
                observed_at = excluded.observed_at, \
                valid_until = excluded.valid_until, \
                evidence_hash = excluded.evidence_hash, \
                updated_commit_seq = excluded.updated_commit_seq, \
                updated_at = excluded.updated_at",
            params![
                session_id,
                new_row.contract_state,
                new_row.provider,
                new_row.provider_session_id,
                new_row.cwd,
                new_row.unavailable_reason,
                new_row.source,
                format_sqlite_naive_utc(obs),
                format_sqlite_naive_utc(val_until),
                new_row.evidence_hash,
                commit_seq,
                now_ts,
            ],
        )
        .map_err(StoreError::from)?;
        existing_by_session.insert(session_id.to_string(), new_row);
        result.continuation_writes += 1;
    }
    Ok(())
}

fn apply_control_facts(
    conn: &Connection,
    facts: &[&ReducerFact],
    result: &mut StateWriteResult,
    prefetched: Option<&HashMap<(String, String, String), PrefetchedConnRow>>,
) -> Result<(), StoreError> {
    if facts.is_empty() {
        return Ok(());
    }
    let mut parsed: Vec<(&ReducerFact, String, String, String, String)> = Vec::new();
    let mut adapter_ids: BTreeSet<String> = BTreeSet::new();
    for &fact in facts {
        let sid = fact
            .value
            .get("session_id")
            .and_then(Value::as_str)
            .or(fact.session_id.as_deref())
            .map(str::trim)
            .unwrap_or("");
        let rid = fact
            .value
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let cid = fact
            .value
            .get("connection_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let gen = fact
            .value
            .get("lease_generation")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if sid.is_empty() || rid.is_empty() || cid.is_empty() || gen.is_empty() {
            continue;
        }
        adapter_ids.insert(cid.to_string());
        parsed.push((fact, sid.to_string(), rid.to_string(), cid.to_string(), gen.to_string()));
    }
    if parsed.is_empty() {
        return Ok(());
    }

    let mut rows_by_coord: HashMap<(String, String, String), PrefetchedConnRow> =
        if let Some(pf) = prefetched {
            pf.clone()
        } else {
            let ids: Vec<String> = adapter_ids.into_iter().collect();
            let ph = vec!["?"; ids.len()].join(",");
            let sql = format!(
                "SELECT c.id, c.run_id, c.control_plane, t.session_id, r.provider, \
                        c.released_at, c.last_health_at, c.state, r.ended_at, \
                        c.adapter_connection_id, c.lease_generation, \
                        c.control_observed_at, c.control_valid_until, c.control_evidence_hash \
                 FROM live_session_connections c \
                 JOIN live_session_runs r ON r.id = c.run_id \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE c.adapter_connection_id IN ({ph}) AND c.released_at IS NULL"
            );
            let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
            let mapped = stmt
                .query_map(params_from_iter(ids.iter()), |r| {
                    Ok(PrefetchedConnRow {
                        id: r.get(0)?,
                        run_id: r.get(1)?,
                        control_plane: r.get(2)?,
                        thread_session_id: r.get(3)?,
                        provider: r.get(4)?,
                        released_at: r.get(5)?,
                        last_health_at: r.get(6)?,
                        state: r.get(7)?,
                        ended_at: r.get(8)?,
                        adapter_connection_id: r.get(9)?,
                        lease_generation: r.get(10)?,
                        control_observed_at: r.get(11)?,
                        control_valid_until: r.get(12)?,
                        control_evidence_hash: r.get(13)?,
                    })
                })
                .map_err(StoreError::from)?;
            let mut map = HashMap::new();
            for item in mapped {
                let row = item.map_err(StoreError::from)?;
                let coord = (
                    row.run_id.clone(),
                    row.adapter_connection_id.clone().unwrap_or_default(),
                    row.lease_generation.clone().unwrap_or_default(),
                );
                map.insert(coord, row);
            }
            map
        };

    for (fact, session_id, run_id, connection_id, generation) in parsed {
        let coord = (run_id, connection_id, generation);
        let Some(row) = rows_by_coord.get_mut(&coord) else {
            continue;
        };
        if row.thread_session_id != session_id
            || row.ended_at.is_some()
            || row.released_at.is_some()
        {
            continue;
        }
        let obs_aware = fact.observed_at.or_else(|| {
            fact.value
                .get("observed_at")
                .and_then(Value::as_str)
                .and_then(parse_sqlite_utc)
        });
        let ttl_ms = fact
            .value
            .get("lease_ttl_ms")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .filter(|&n| n > 0);
        let (Some(obs), Some(ttl)) = (obs_aware, ttl_ms) else {
            continue;
        };
        let state_str = fact
            .value
            .get("state")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let row_state = row
            .state
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let last_health = row.last_health_at.as_deref().and_then(parse_sqlite_utc);
        let mut anchor = obs;
        if let Some(lh) = last_health {
            if row_state == state_str
                && matches!(state_str.as_str(), "attached" | "degraded")
                && lh > anchor
            {
                anchor = lh;
            }
        }
        let valid_until_aware = anchor + Duration::milliseconds(ttl);
        if let Some(stored_obs) = row.control_observed_at.as_deref().and_then(parse_sqlite_utc) {
            if obs < stored_obs {
                result.stale += 1;
                continue;
            }
            if obs == stored_obs {
                if row.control_evidence_hash.as_deref() == Some(fact.evidence_hash.as_str()) {
                    let stored_valid = row
                        .control_valid_until
                        .as_deref()
                        .and_then(parse_sqlite_utc);
                    if stored_valid.is_none_or(|sv| valid_until_aware > sv) {
                        conn.execute(
                            "UPDATE live_session_connections SET control_valid_until = ?1 WHERE id = ?2",
                            params![format_sqlite_naive_utc(valid_until_aware), row.id],
                        )
                        .map_err(StoreError::from)?;
                    }
                    result.duplicates += 1;
                    continue;
                }
                result.conflicts += 1;
                continue;
            }
        }

        let term_attached: Option<i64> = match fact.value.get("terminal_attached") {
            Some(Value::Bool(true)) => Some(1),
            Some(Value::Bool(false)) => Some(0),
            _ => None,
        };
        let granted_ops_json = match fact.value.get("granted_operations") {
            Some(v @ Value::Array(_)) => canonical_json_compact(v),
            _ => "[]".to_string(),
        };
        let obs_ts = format_sqlite_naive_utc(obs);
        let val_ts = format_sqlite_naive_utc(valid_until_aware);
        conn.execute(
            "UPDATE live_session_connections \
             SET control_source = ?1, control_state = ?2, control_observed_at = ?3, \
                 control_lease_ttl_ms = ?4, control_terminal_attached = ?5, \
                 control_granted_ops_json = ?6, control_evidence_hash = ?7, \
                 control_valid_until = ?8 \
             WHERE id = ?9",
            params![
                fact.source,
                if state_str.is_empty() {
                    None
                } else {
                    Some(state_str.as_str())
                },
                obs_ts,
                ttl,
                term_attached,
                granted_ops_json,
                fact.evidence_hash,
                val_ts,
                row.id,
            ],
        )
        .map_err(StoreError::from)?;
        row.control_observed_at = Some(obs_ts);
        row.control_evidence_hash = Some(fact.evidence_hash.clone());
        result.control_writes += 1;
        result.changed_sessions.insert(session_id);
    }
    Ok(())
}

/// Mirrors `apply_state_from_facts` in `state_writer.py`.
pub fn apply_state_from_facts(
    conn: &Connection,
    facts: &[ReducerFact],
    received_at: DateTime<Utc>,
    commit_seq: i64,
    runtime_asserted_by_session: Option<&HashMap<String, DateTime<Utc>>>,
    prefetched_connections: Option<&HashMap<(String, String, String), PrefetchedConnRow>>,
) -> Result<StateWriteResult, StoreError> {
    let mut result = StateWriteResult::default();
    let received_naive = format_sqlite_naive_utc(received_at);
    let received_iso = iso_z(received_at);

    let mut continuation_facts: Vec<&ReducerFact> = Vec::new();
    let mut control_facts: Vec<&ReducerFact> = Vec::new();
    let mut session_facts: HashMap<String, Vec<&ReducerFact>> = HashMap::new();

    for fact in facts {
        match fact.family.as_str() {
            "continuation" => continuation_facts.push(fact),
            "control" => control_facts.push(fact),
            "activity" | "delegation" | "delegation_lifecycle" | "runtime_meta" => {
                if let Some(ref sid) = fact.session_id {
                    if !sid.is_empty() {
                        session_facts.entry(sid.clone()).or_default().push(fact);
                    }
                }
            }
            _ => {}
        }
    }

    apply_continuation_facts(conn, &continuation_facts, received_at, commit_seq, &mut result)?;
    apply_control_facts(conn, &control_facts, &mut result, prefetched_connections)?;

    let mut touched_set: BTreeSet<String> = session_facts.keys().cloned().collect();
    if let Some(ra) = runtime_asserted_by_session {
        touched_set.extend(ra.keys().cloned());
    }
    if touched_set.is_empty() {
        return Ok(result);
    }
    let touched_sessions: Vec<String> = touched_set.into_iter().collect();

    struct StoredState {
        activity_run_id: Option<String>,
        activity_kind: Option<String>,
        activity_raw_kind: Option<String>,
        activity_tool: Option<String>,
        activity_source: Option<String>,
        activity_observed_at: Option<String>,
        activity_received_at: Option<String>,
        activity_valid_until: Option<String>,
        activity_asserted_at: Option<String>,
        activity_sources_json: Option<String>,
        delegation_run_id: Option<String>,
        delegation_count: i64,
        delegation_valid_until: Option<String>,
        delegation_sources_json: Option<String>,
        delegation_edges_json: Option<String>,
        runtime_meta_json: Option<String>,
        runtime_meta_updated_at: Option<String>,
    }

    let ph = vec!["?"; touched_sessions.len()].join(",");
    let sql = format!(
        "SELECT session_id, activity_run_id, activity_kind, activity_raw_kind, activity_tool, \
                activity_source, activity_observed_at, activity_received_at, activity_valid_until, \
                activity_asserted_at, activity_sources_json, delegation_run_id, \
                COALESCE(delegation_count, 0), delegation_valid_until, delegation_sources_json, \
                delegation_edges_json, runtime_meta_json, runtime_meta_updated_at \
         FROM live_session_state WHERE session_id IN ({ph})"
    );
    let mut existing_states: HashMap<String, StoredState> = HashMap::new();
    {
        let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
        let rows = stmt
            .query_map(params_from_iter(touched_sessions.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    StoredState {
                        activity_run_id: r.get(1)?,
                        activity_kind: r.get(2)?,
                        activity_raw_kind: r.get(3)?,
                        activity_tool: r.get(4)?,
                        activity_source: r.get(5)?,
                        activity_observed_at: r.get(6)?,
                        activity_received_at: r.get(7)?,
                        activity_valid_until: r.get(8)?,
                        activity_asserted_at: r.get(9)?,
                        activity_sources_json: r.get(10)?,
                        delegation_run_id: r.get(11)?,
                        delegation_count: r.get(12)?,
                        delegation_valid_until: r.get(13)?,
                        delegation_sources_json: r.get(14)?,
                        delegation_edges_json: r.get(15)?,
                        runtime_meta_json: r.get(16)?,
                        runtime_meta_updated_at: r.get(17)?,
                    },
                ))
            })
            .map_err(StoreError::from)?;
        for r in rows {
            let (sid, st) = r.map_err(StoreError::from)?;
            existing_states.insert(sid, st);
        }
    }

    let latest_runs = latest_run_ids_for_sessions(conn, &touched_sessions)?;

    for session_id in &touched_sessions {
        let stored = existing_states.get(session_id);
        let latest_run_id = latest_runs.get(session_id).map(String::as_str);

        let mut activity_run_id = stored.and_then(|s| s.activity_run_id.clone());
        let mut activity_clips =
            decode_json_map(stored.and_then(|s| s.activity_sources_json.as_deref()));
        let mut activity_asserted_at = stored
            .and_then(|s| s.activity_asserted_at.as_deref())
            .and_then(parse_sqlite_utc);

        let mut delegation_run_id = stored.and_then(|s| s.delegation_run_id.clone());
        let mut delegation_clips =
            decode_json_map(stored.and_then(|s| s.delegation_sources_json.as_deref()));
        let mut delegation_edges =
            decode_json_map(stored.and_then(|s| s.delegation_edges_json.as_deref()));

        let mut runtime_meta_json = stored.and_then(|s| s.runtime_meta_json.clone());
        let mut runtime_meta_updated_at = stored
            .and_then(|s| s.runtime_meta_updated_at.as_deref())
            .and_then(parse_sqlite_utc);

        let mut dirty = false;
        let mut activity_dirty = false;
        let mut delegation_dirty = false;

        if let Some(incoming_asserted) =
            runtime_asserted_by_session.and_then(|m| m.get(session_id))
        {
            if activity_asserted_at.is_none_or(|cur| *incoming_asserted > cur) {
                activity_asserted_at = Some(*incoming_asserted);
                dirty = true;
            }
        }

        if let Some(sfacts) = session_facts.get(session_id) {
            for &fact in sfacts {
                let Some(obs_aware) = fact.observed_at.or_else(|| {
                    fact.value
                        .get("observed_at")
                        .and_then(Value::as_str)
                        .and_then(parse_sqlite_utc)
                }) else {
                    continue;
                };

                match fact.family.as_str() {
                    "activity" => {
                        let run_id = fact
                            .value
                            .get("run_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&fact.source_epoch)
                            .trim();
                        if run_id.is_empty() {
                            continue;
                        }
                        if latest_run_id.is_some_and(|lr| lr != run_id) {
                            continue;
                        }
                        if activity_run_id.as_deref() != Some(run_id) {
                            activity_run_id = Some(run_id.to_string());
                            activity_clips.clear();
                        }
                        if let Some(prev) = activity_clips.get(&fact.source).and_then(Value::as_object)
                        {
                            if let Some(prev_obs) = prev
                                .get("observed_at")
                                .and_then(Value::as_str)
                                .and_then(parse_sqlite_utc)
                            {
                                if obs_aware < prev_obs {
                                    result.stale += 1;
                                    continue;
                                }
                                if obs_aware == prev_obs {
                                    if prev.get("evidence_hash").and_then(Value::as_str)
                                        == Some(fact.evidence_hash.as_str())
                                    {
                                        result.duplicates += 1;
                                        continue;
                                    }
                                    result.conflicts += 1;
                                    continue;
                                }
                            }
                        }
                        let valid_until = fact
                            .valid_until
                            .or_else(|| {
                                fact.value
                                    .get("valid_until")
                                    .and_then(Value::as_str)
                                    .and_then(parse_sqlite_utc)
                            })
                            .unwrap_or(obs_aware);
                        let authority = fact
                            .value
                            .get("authority_class")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("provider_runtime");
                        let kind_val = fact.value.get("kind").cloned().unwrap_or(Value::Null);
                        let raw_kind_val = fact
                            .value
                            .get("raw_kind")
                            .filter(|v| !v.is_null() && v.as_str() != Some(""))
                            .cloned()
                            .unwrap_or_else(|| kind_val.clone());
                        activity_clips.insert(
                            fact.source.clone(),
                            json!({
                                "authority_class": authority,
                                "provider": fact.value.get("provider").cloned().unwrap_or(Value::Null),
                                "session_id": session_id,
                                "run_id": run_id,
                                "kind": kind_val,
                                "raw_kind": raw_kind_val,
                                "tool_name": fact.value.get("tool_name").cloned().unwrap_or(Value::Null),
                                "source": fact.source,
                                "observed_at": iso_z(obs_aware),
                                "valid_until": iso_z(valid_until),
                                "received_at": received_iso,
                                "evidence_hash": fact.evidence_hash,
                                "live_work": fact.value.get("live_work").cloned().unwrap_or(Value::Null),
                            }),
                        );
                        if activity_clips.len() > MAX_SOURCE_CLIPS {
                            let mut keyed: Vec<(i64, String)> = activity_clips
                                .iter()
                                .map(|(s, v)| {
                                    let ts = v
                                        .get("observed_at")
                                        .and_then(Value::as_str)
                                        .and_then(parse_sqlite_utc)
                                        .map(|d| d.timestamp_micros())
                                        .unwrap_or(i64::MIN);
                                    (ts, s.clone())
                                })
                                .collect();
                            keyed.sort();
                            let keep: HashSet<String> = keyed
                                .into_iter()
                                .rev()
                                .take(MAX_SOURCE_CLIPS)
                                .map(|(_, s)| s)
                                .collect();
                            activity_clips.retain(|k, _| keep.contains(k));
                        }
                        activity_dirty = true;
                        dirty = true;
                        result.activity_writes += 1;
                    }
                    "delegation" => {
                        let run_id = fact
                            .value
                            .get("run_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&fact.source_epoch)
                            .trim();
                        if run_id.is_empty() {
                            continue;
                        }
                        if latest_run_id.is_some_and(|lr| lr != run_id) {
                            continue;
                        }
                        if delegation_run_id.as_deref() != Some(run_id) {
                            delegation_run_id = Some(run_id.to_string());
                            delegation_clips.clear();
                            delegation_edges.clear();
                        }
                        if let Some(prev) =
                            delegation_clips.get(&fact.source).and_then(Value::as_object)
                        {
                            if prev.get("evidence_hash").and_then(Value::as_str)
                                == Some(fact.evidence_hash.as_str())
                            {
                                result.duplicates += 1;
                                continue;
                            }
                            if let Some(prev_obs) = prev
                                .get("observed_at")
                                .and_then(Value::as_str)
                                .and_then(parse_sqlite_utc)
                            {
                                if obs_aware < prev_obs {
                                    result.stale += 1;
                                    continue;
                                }
                                if obs_aware == prev_obs {
                                    result.conflicts += 1;
                                    continue;
                                }
                            }
                        }
                        let valid_until = fact
                            .valid_until
                            .or_else(|| {
                                fact.value
                                    .get("valid_until")
                                    .and_then(Value::as_str)
                                    .and_then(parse_sqlite_utc)
                            })
                            .unwrap_or(obs_aware);
                        let mut merged = fact.value.clone();
                        merged.insert("session_id".into(), json!(session_id));
                        merged.insert("run_id".into(), json!(run_id));
                        merged.insert("source".into(), json!(fact.source));
                        merged.insert("observed_at".into(), json!(iso_z(obs_aware)));
                        merged.insert("valid_until".into(), json!(iso_z(valid_until)));
                        merged.insert("received_at".into(), json!(received_iso));
                        merged.insert("evidence_hash".into(), json!(fact.evidence_hash));
                        delegation_clips.insert(fact.source.clone(), Value::Object(merged));
                        if delegation_clips.len() > MAX_SOURCE_CLIPS {
                            let mut keyed: Vec<(i64, String)> = delegation_clips
                                .iter()
                                .map(|(s, v)| {
                                    let ts = v
                                        .get("observed_at")
                                        .and_then(Value::as_str)
                                        .and_then(parse_sqlite_utc)
                                        .map(|d| d.timestamp_micros())
                                        .unwrap_or(i64::MIN);
                                    (ts, s.clone())
                                })
                                .collect();
                            keyed.sort();
                            let keep: HashSet<String> = keyed
                                .into_iter()
                                .rev()
                                .take(MAX_SOURCE_CLIPS)
                                .map(|(_, s)| s)
                                .collect();
                            delegation_clips.retain(|k, _| keep.contains(k));
                        }
                        delegation_dirty = true;
                        dirty = true;
                        result.delegation_writes += 1;
                    }
                    "delegation_lifecycle" => {
                        let run_id = fact
                            .value
                            .get("run_id")
                            .and_then(Value::as_str)
                            .unwrap_or(&fact.source_epoch)
                            .trim();
                        if run_id.is_empty() {
                            continue;
                        }
                        if latest_run_id.is_some_and(|lr| lr != run_id) {
                            continue;
                        }
                        if let Some(ref drid) = delegation_run_id {
                            if drid != run_id {
                                delegation_run_id = Some(run_id.to_string());
                                delegation_clips.clear();
                                delegation_edges.clear();
                            }
                        } else {
                            delegation_run_id = Some(run_id.to_string());
                        }
                        let agent_id = fact
                            .value
                            .get("item")
                            .and_then(Value::as_object)
                            .and_then(|m| m.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or(&fact.subject_key)
                            .trim();
                        if agent_id.is_empty() {
                            continue;
                        }
                        if let Some(prev) = delegation_edges.get(agent_id).and_then(Value::as_object)
                        {
                            if prev.get("evidence_hash").and_then(Value::as_str)
                                == Some(fact.evidence_hash.as_str())
                            {
                                result.duplicates += 1;
                                continue;
                            }
                            if let Some(prev_obs) = prev
                                .get("observed_at")
                                .and_then(Value::as_str)
                                .and_then(parse_sqlite_utc)
                            {
                                if obs_aware <= prev_obs {
                                    result.stale += 1;
                                    continue;
                                }
                            }
                        }
                        let mut merged = fact.value.clone();
                        merged.insert("session_id".into(), json!(session_id));
                        merged.insert("run_id".into(), json!(run_id));
                        merged.insert("source".into(), json!(fact.source));
                        merged.insert("subject_key".into(), json!(fact.subject_key));
                        merged.insert("observed_at".into(), json!(iso_z(obs_aware)));
                        merged.insert("received_at".into(), json!(received_iso));
                        merged.insert("evidence_hash".into(), json!(fact.evidence_hash));
                        delegation_edges.insert(agent_id.to_string(), Value::Object(merged));
                        if delegation_edges.len() > MAX_DELEGATION_EDGES {
                            let mut keyed: Vec<(i64, String)> = delegation_edges
                                .iter()
                                .map(|(k, v)| {
                                    let ts = v
                                        .get("observed_at")
                                        .and_then(Value::as_str)
                                        .and_then(parse_sqlite_utc)
                                        .map(|d| d.timestamp_micros())
                                        .unwrap_or(i64::MIN);
                                    (ts, k.clone())
                                })
                                .collect();
                            keyed.sort();
                            let keep: HashSet<String> = keyed
                                .into_iter()
                                .rev()
                                .take(MAX_DELEGATION_EDGES)
                                .map(|(_, k)| k)
                                .collect();
                            delegation_edges.retain(|k, _| keep.contains(k));
                        }
                        delegation_dirty = true;
                        dirty = true;
                        result.edge_writes += 1;
                    }
                    "runtime_meta" => {
                        let incoming_meta_json = fact
                            .value_json
                            .clone()
                            .unwrap_or_else(|| canonical_value_json(&Value::Object(fact.value.clone())));
                        if let Some(prev_at) = runtime_meta_updated_at {
                            if obs_aware < prev_at {
                                result.stale += 1;
                                continue;
                            }
                            if obs_aware == prev_at
                                && runtime_meta_json.as_deref() == Some(incoming_meta_json.as_str())
                            {
                                result.duplicates += 1;
                                continue;
                            }
                        }
                        runtime_meta_json = Some(incoming_meta_json);
                        runtime_meta_updated_at = Some(obs_aware);
                        dirty = true;
                        result.runtime_meta_writes += 1;
                    }
                    _ => {}
                }
            }
        }

        if !dirty {
            continue;
        }

        let (act_kind, act_raw_kind, act_tool, act_source, act_obs, act_recv, act_valid) =
            if activity_dirty || stored.is_none() {
                let s = materialize_activity_scalars(&activity_clips);
                (
                    s.kind,
                    s.raw_kind,
                    s.tool_name,
                    s.source,
                    s.observed_at.map(format_sqlite_naive_utc),
                    s.received_at.map(format_sqlite_naive_utc),
                    s.valid_until.map(format_sqlite_naive_utc),
                )
            } else {
                let st = stored.unwrap();
                (
                    st.activity_kind.clone(),
                    st.activity_raw_kind.clone(),
                    st.activity_tool.clone(),
                    st.activity_source.clone(),
                    st.activity_observed_at.clone(),
                    st.activity_received_at.clone(),
                    st.activity_valid_until.clone(),
                )
            };

        let (del_count, del_valid) = if delegation_dirty || stored.is_none() {
            let (c, v) = materialize_delegation_scalars(&delegation_clips);
            (c, v.map(format_sqlite_naive_utc))
        } else {
            let st = stored.unwrap();
            (st.delegation_count, st.delegation_valid_until.clone())
        };

        let act_sources_json = if activity_clips.is_empty() {
            None
        } else {
            Some(encode_btree_json(&activity_clips))
        };
        let del_sources_json = if delegation_clips.is_empty() {
            None
        } else {
            Some(encode_btree_json(&delegation_clips))
        };
        let del_edges_json = if delegation_edges.is_empty() {
            None
        } else {
            Some(encode_btree_json(&delegation_edges))
        };

        conn.execute(
            "INSERT INTO live_session_state ( \
                session_id, updated_commit_seq, updated_at, \
                activity_run_id, activity_kind, activity_raw_kind, activity_tool, \
                activity_source, activity_observed_at, activity_received_at, \
                activity_valid_until, activity_asserted_at, activity_sources_json, \
                delegation_run_id, delegation_count, delegation_valid_until, \
                delegation_sources_json, delegation_edges_json, \
                runtime_meta_json, runtime_meta_updated_at \
             ) VALUES ( \
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20 \
             ) ON CONFLICT(session_id) DO UPDATE SET \
                updated_commit_seq = excluded.updated_commit_seq, \
                updated_at = excluded.updated_at, \
                activity_run_id = excluded.activity_run_id, \
                activity_kind = excluded.activity_kind, \
                activity_raw_kind = excluded.activity_raw_kind, \
                activity_tool = excluded.activity_tool, \
                activity_source = excluded.activity_source, \
                activity_observed_at = excluded.activity_observed_at, \
                activity_received_at = excluded.activity_received_at, \
                activity_valid_until = excluded.activity_valid_until, \
                activity_asserted_at = excluded.activity_asserted_at, \
                activity_sources_json = excluded.activity_sources_json, \
                delegation_run_id = excluded.delegation_run_id, \
                delegation_count = excluded.delegation_count, \
                delegation_valid_until = excluded.delegation_valid_until, \
                delegation_sources_json = excluded.delegation_sources_json, \
                delegation_edges_json = excluded.delegation_edges_json, \
                runtime_meta_json = excluded.runtime_meta_json, \
                runtime_meta_updated_at = excluded.runtime_meta_updated_at",
            params![
                session_id,
                commit_seq,
                received_naive,
                activity_run_id,
                act_kind,
                act_raw_kind,
                act_tool,
                act_source,
                act_obs,
                act_recv,
                act_valid,
                activity_asserted_at.map(format_sqlite_naive_utc),
                act_sources_json,
                delegation_run_id,
                del_count,
                del_valid,
                del_sources_json,
                del_edges_json,
                runtime_meta_json,
                runtime_meta_updated_at.map(format_sqlite_naive_utc),
            ],
        )
        .map_err(StoreError::from)?;
        result.changed_sessions.insert(session_id.clone());
    }

    Ok(result)
}

fn load_coordinate_rows_by_run_ids(
    conn: &Connection,
    device_id: &str,
    run_ids: &[String],
) -> Result<HashMap<(String, String), PrefetchedConnRow>, StoreError> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ph = vec!["?"; run_ids.len()].join(",");
    let sql = format!(
        "SELECT c.id, c.run_id, c.control_plane, t.session_id, r.provider, \
                c.released_at, c.last_health_at, c.state, r.ended_at, \
                c.adapter_connection_id, c.lease_generation, \
                c.control_observed_at, c.control_valid_until, c.control_evidence_hash \
         FROM live_session_connections c \
         JOIN live_session_runs r ON r.id = c.run_id \
         JOIN live_session_threads t ON t.id = r.thread_id \
         WHERE c.device_id = ?1 AND c.run_id IN ({ph})"
    );
    let mut p: Vec<rusqlite::types::Value> = vec![device_id.to_string().into()];
    for rid in run_ids {
        p.push(rid.clone().into());
    }
    let mut stmt = conn.prepare(&sql).map_err(StoreError::from)?;
    let mapped = stmt
        .query_map(params_from_iter(p.iter()), |r| {
            Ok(PrefetchedConnRow {
                id: r.get(0)?,
                run_id: r.get(1)?,
                control_plane: r.get(2)?,
                thread_session_id: r.get(3)?,
                provider: r.get(4)?,
                released_at: r.get(5)?,
                last_health_at: r.get(6)?,
                state: r.get(7)?,
                ended_at: r.get(8)?,
                adapter_connection_id: r.get(9)?,
                lease_generation: r.get(10)?,
                control_observed_at: r.get(11)?,
                control_valid_until: r.get(12)?,
                control_evidence_hash: r.get(13)?,
            })
        })
        .map_err(StoreError::from)?;
    let mut out = HashMap::new();
    for item in mapped {
        let row = item.map_err(StoreError::from)?;
        out.insert((row.run_id.clone(), row.control_plane.clone()), row);
    }
    Ok(out)
}

pub fn bind_control_evidence_identities(
    conn: &Connection,
    facts: &[ReducerFact],
    device_id: &str,
) -> Result<(Value, HashMap<(String, String, String), PrefetchedConnRow>), StoreError> {
    let mut bound = 0i64;
    let mut matched = 0i64;
    let mut unbound = 0i64;
    let mut mismatched = 0i64;

    let mut incoming_generations: HashMap<(String, String, String, String), HashSet<(String, String)>> =
        HashMap::new();
    for fact in facts {
        if fact.family != "control" {
            continue;
        }
        let sid = fact.value.get("session_id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let rid = fact.value.get("run_id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let prov = fact
            .value
            .get("provider")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let cid = fact.value.get("connection_id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        let gen = fact.value.get("lease_generation").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !sid.is_empty() && !rid.is_empty() && !prov.is_empty() && !cid.is_empty() && !gen.is_empty() {
            if let Some(contract) = provider_control_contract(&prov) {
                incoming_generations
                    .entry((
                        sid.to_string(),
                        rid.to_string(),
                        prov,
                        contract.control_plane.to_string(),
                    ))
                    .or_default()
                    .insert((cid.to_string(), gen.to_string()));
            }
        }
    }

    let mut parsed: Vec<Option<(&ReducerFact, String, String, String, String, String, String)>> =
        Vec::new();
    let mut run_id_set: BTreeSet<String> = BTreeSet::new();
    for fact in facts {
        if fact.family != "control" {
            continue;
        }
        let parse_uuid = |k: &str| -> Option<String> {
            fact.value
                .get(k)
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .map(|u| u.hyphenated().to_string())
        };
        let (Some(acid), Some(lgen), Some(rid), Some(sid)) = (
            parse_uuid("connection_id"),
            parse_uuid("lease_generation"),
            parse_uuid("run_id"),
            parse_uuid("session_id"),
        ) else {
            parsed.push(None);
            continue;
        };
        let prov = fact
            .value
            .get("provider")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let Some(contract) = provider_control_contract(&prov) else {
            parsed.push(None);
            continue;
        };
        run_id_set.insert(rid.clone());
        parsed.push(Some((
            fact,
            acid,
            lgen,
            rid,
            sid,
            prov,
            contract.control_plane.to_string(),
        )));
    }

    let run_ids: Vec<String> = run_id_set.into_iter().collect();
    let mut coordinates = load_coordinate_rows_by_run_ids(conn, device_id, &run_ids)?;

    for item in parsed {
        let Some((fact, acid, lgen, rid, sid, prov, cplane)) = item else {
            unbound += 1;
            continue;
        };
        let row_opt = coordinates
            .get(&(rid.clone(), cplane.clone()))
            .filter(|r| r.thread_session_id == sid)
            .cloned();
        let Some(row) = row_opt else {
            unbound += 1;
            continue;
        };
        let row_prov = row
            .provider
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if row_prov != prov {
            mismatched += 1;
            continue;
        }
        let row_state = row
            .state
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if row.ended_at.is_some()
            || row.released_at.is_some()
            || matches!(row_state.as_str(), "released" | "ended")
        {
            mismatched += 1;
            continue;
        }
        let cur_adapter = row.adapter_connection_id.as_deref().unwrap_or("");
        let cur_gen = row.lease_generation.as_deref().unwrap_or("");
        if cur_adapter == acid && cur_gen == lgen {
            matched += 1;
            continue;
        }
        let safe_rebind = (prov == "pi" && cur_adapter != acid && cur_gen != lgen)
            || (prov == "omp" && cur_gen != lgen);
        if (!cur_adapter.is_empty() || !cur_gen.is_empty()) && !safe_rebind {
            mismatched += 1;
            continue;
        }
        let target = (sid.clone(), rid.clone(), prov.clone(), cplane.clone());
        if incoming_generations.get(&target).map_or(0, HashSet::len) != 1 {
            mismatched += 1;
            continue;
        }
        if !cur_adapter.is_empty() || !cur_gen.is_empty() {
            if cur_adapter.is_empty() || cur_gen.is_empty() {
                mismatched += 1;
                continue;
            }
            let old_obs = row.control_observed_at.as_deref().and_then(parse_sqlite_utc);
            let inc_obs = fact.observed_at;
            if old_obs.is_none() || inc_obs.is_none() || inc_obs <= old_obs {
                mismatched += 1;
                continue;
            }
        }
        let collision: Option<i64> = conn
            .query_row(
                "SELECT id FROM live_session_connections \
                 WHERE id != ?1 AND (adapter_connection_id = ?2 OR lease_generation = ?3) LIMIT 1",
                params![row.id, acid, lgen],
                |r| r.get(0),
            )
            .optional()
            .map_err(StoreError::from)?;
        if collision.is_some() {
            mismatched += 1;
            continue;
        }
        let updated = conn
            .execute(
                "UPDATE live_session_connections \
                 SET adapter_connection_id = ?1, lease_generation = ?2 \
                 WHERE id = ?3 \
                   AND adapter_connection_id IS ?4 \
                   AND lease_generation IS ?5",
                params![acid, lgen, row.id, row.adapter_connection_id, row.lease_generation],
            )
            .map_err(StoreError::from)?;
        if updated == 1 {
            let mut updated_row = row;
            updated_row.adapter_connection_id = Some(acid);
            updated_row.lease_generation = Some(lgen);
            coordinates.insert((rid, cplane), updated_row);
            bound += 1;
        } else {
            mismatched += 1;
        }
    }

    let mut by_coord = HashMap::new();
    for row in coordinates.into_values() {
        if row.released_at.is_none() {
            if let (Some(ref acid), Some(ref lgen)) =
                (&row.adapter_connection_id, &row.lease_generation)
            {
                if !acid.is_empty() && !lgen.is_empty() {
                    by_coord.insert((row.run_id.clone(), acid.clone(), lgen.clone()), row);
                }
            }
        }
    }

    Ok((
        json!({
            "bound": bound,
            "matched": matched,
            "unbound": unbound,
            "mismatched": mismatched,
        }),
        by_coord,
    ))
}

/// Ends a bound open run on exact terminal evidence. The evidence is process
/// truth from the Machine Agent (owned-child exit, or a complete PID plus start
/// identity snapshot it debounced): no elapsed timeout invents process death,
/// and a run that may be alive but cannot be inspected is not ended here. An
/// already ended run is left alone, so later teardown cannot overwrite a proven
/// terminal cause, and ended runs stay immutable (Resume makes a new run).
pub fn apply_exact_run_terminal_evidence(
    conn: &Connection,
    facts: &[ReducerFact],
) -> Result<Value, StoreError> {
    let mut ended = 0i64;
    let mut already_ended = 0i64;
    let mut unbound = 0i64;
    for fact in facts {
        if fact.family != "run" {
            continue;
        }
        let rid = fact.value.get("run_id").and_then(Value::as_str).unwrap_or("");
        let sid = fact.value.get("session_id").and_then(Value::as_str).unwrap_or("");
        let Some(ended_at) = fact.observed_at else {
            unbound += 1;
            continue;
        };
        if rid.is_empty() || sid.is_empty() {
            unbound += 1;
            continue;
        }
        let bound_row: Option<(Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT r.ended_at, r.started_at FROM live_session_runs r \
                 JOIN live_session_threads t ON t.id = r.thread_id \
                 WHERE r.id = ?1 AND t.session_id = ?2 LIMIT 1",
                params![rid, sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)?;
        let Some((ex_ended, ex_started)) = bound_row else {
            unbound += 1;
            continue;
        };
        if ex_ended.is_some() {
            already_ended += 1;
            continue;
        }
        let started = ex_started.as_deref().and_then(parse_sqlite_utc);
        let terminal_at = match started {
            Some(st) => ended_at.max(st),
            None => ended_at,
        };
        let term_ts = format_sqlite_naive_utc(terminal_at);
        let updated = conn
            .execute(
                "UPDATE live_session_runs SET ended_at = ?1, exit_status = 'process_gone' \
                 WHERE id = ?2 AND ended_at IS NULL",
                params![term_ts, rid],
            )
            .map_err(StoreError::from)?;
        if updated != 1 {
            already_ended += 1;
            continue;
        }
        conn.execute(
            "UPDATE live_session_connections \
             SET state = 'ended', released_at = ?1, last_health_at = ?1, \
                 can_send_input = 0, can_interrupt = 0, can_terminate = 0, \
                 can_tail_output = 0, can_resume = 0 \
             WHERE run_id = ?2 AND state IN ('attached', 'degraded', 'detached')",
            params![term_ts, rid],
        )
        .map_err(StoreError::from)?;
        ended += 1;
    }
    Ok(json!({
        "ended": ended,
        "already_ended": already_ended,
        "unbound": unbound,
    }))
}

pub fn apply_shadow_reducer(
    conn: &Connection,
    device_id: &str,
    evidence: &PreparedHeartbeatEvidence,
    received_at: DateTime<Utc>,
    commit_seq: i64,
) -> Result<Value, StoreError> {
    if evidence.error.is_some() {
        return Ok(json!({"status": "failed", "reason": "invalid_evidence"}));
    }
    if evidence.status != "ready" {
        return Ok(json!({"status": evidence.status}));
    }

    conn.execute_batch("SAVEPOINT shadow_reducer")
        .map_err(StoreError::from)?;
    let res = (|| -> Result<Value, StoreError> {
        let served_facts: Vec<ReducerFact> = evidence
            .facts
            .iter()
            .filter(|f| SERVED_HEARTBEAT_FACT_FAMILIES.contains(&f.family.as_str()))
            .cloned()
            .collect();
        let (identity_binding, prefetched_connections) =
            bind_control_evidence_identities(conn, &evidence.facts, device_id)?;
        let run_terminal = apply_exact_run_terminal_evidence(conn, &evidence.facts)?;
        let written = apply_state_from_facts(
            conn,
            &served_facts,
            received_at,
            commit_seq,
            None,
            Some(&prefetched_connections),
        )?;
        Ok(json!({
            "status": "applied",
            "changed_heads": written.changed_heads(),
            "changed_session_ids": written.changed_sessions.into_iter().collect::<Vec<_>>(),
            "duplicates": written.duplicates,
            "coalesced_renewals": written.continuation_coalesced,
            "stale": written.stale,
            "conflicts": written.conflicts,
            "identity_binding": identity_binding,
            "run_terminal": run_terminal,
        }))
    })();
    match res {
        Ok(val) => {
            conn.execute_batch("RELEASE SAVEPOINT shadow_reducer")
                .map_err(StoreError::from)?;
            Ok(val)
        }
        Err(err) => {
            let _ = conn
                .execute_batch("ROLLBACK TO SAVEPOINT shadow_reducer; RELEASE SAVEPOINT shadow_reducer");
            Err(err)
        }
    }
}
