//! Select the current row for each session before decoding its payload.
//! The indexed subqueries rank rowids only. IN routes duplicates to a
//! single row and the caller restores the original order of session IDs.

use super::{encode_opt_dt, opt_trunc, row_bool_int, row_i64_or, row_opt_str, BRANCH_KIND_SQL};
use crate::store::StoreError;
use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::control::bounded_pause_projection;
use longhouse_catalog_core::heads::{CONTROL_LEASE_TTL_SECS, SESSION_CONNECTION_LIMIT};
use longhouse_catalog_core::time::parse_sqlite_utc;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;

const CURRENT_RUNTIME: &str =
    "SELECT runtime_key, session_id, thread_id, run_id, provider, device_id, phase,
           phase_source, active_tool, phase_started_at, execution_started_at,
           last_runtime_signal_at, last_progress_at, last_live_at, last_asserted_at,
           timeline_anchor_at, freshness_expires_at, terminal_state, terminal_reason,
           terminal_source, terminal_at, pending_interaction_id, pending_interaction_kind,
           pending_interaction_opened_at, pending_interaction_updated_at,
           pending_interaction_projection_json, pending_interaction_can_respond,
           runtime_version, updated_at
    FROM live_runtime_state
    WHERE rowid IN (
        SELECT (SELECT rowid FROM live_runtime_state
                WHERE session_id = req.value
                ORDER BY updated_at DESC, runtime_version DESC, runtime_key DESC LIMIT 1)
        FROM json_each(?1) req
    )";

pub(super) fn runtime_state(
    conn: &Connection,
    ids: &str,
    compact: bool,
) -> Result<HashMap<String, Value>, StoreError> {
    let mut stmt = conn.prepare_cached(CURRENT_RUNTIME)?;
    let rows = stmt.query_map([ids], |r| {
        let sid: String = r.get(1)?;
        let proj_raw = row_opt_str(r, 25)?;
        let bounded_proj = proj_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| bounded_pause_projection(&v, compact))
            .unwrap_or(Value::Null);
        let val = json!({
            "runtime_key": opt_trunc(row_opt_str(r, 0)?.as_deref(), 255),
            "session_id": sid,
            "thread_id": row_opt_str(r, 2)?,
            "run_id": row_opt_str(r, 3)?,
            "provider": opt_trunc(row_opt_str(r, 4)?.as_deref(), 64),
            "device_id": opt_trunc(row_opt_str(r, 5)?.as_deref(), 255),
            "phase": opt_trunc(row_opt_str(r, 6)?.as_deref(), 32),
            "phase_source": opt_trunc(row_opt_str(r, 7)?.as_deref(), 32),
            "active_tool": opt_trunc(row_opt_str(r, 8)?.as_deref(), 128),
            "phase_started_at": encode_opt_dt(row_opt_str(r, 9)?.as_deref()),
            "execution_started_at": encode_opt_dt(row_opt_str(r, 10)?.as_deref()),
            "last_runtime_signal_at": encode_opt_dt(row_opt_str(r, 11)?.as_deref()),
            "last_progress_at": encode_opt_dt(row_opt_str(r, 12)?.as_deref()),
            "last_live_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
            "last_asserted_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
            "timeline_anchor_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
            "freshness_expires_at": encode_opt_dt(row_opt_str(r, 16)?.as_deref()),
            "terminal_state": opt_trunc(row_opt_str(r, 17)?.as_deref(), 32),
            "terminal_reason": opt_trunc(row_opt_str(r, 18)?.as_deref(), 64),
            "terminal_source": opt_trunc(row_opt_str(r, 19)?.as_deref(), 64),
            "terminal_at": encode_opt_dt(row_opt_str(r, 20)?.as_deref()),
            "pending_interaction_id": opt_trunc(row_opt_str(r, 21)?.as_deref(), 255),
            "pending_interaction_kind": opt_trunc(row_opt_str(r, 22)?.as_deref(), 32),
            "pending_interaction_opened_at": encode_opt_dt(row_opt_str(r, 23)?.as_deref()),
            "pending_interaction_updated_at": encode_opt_dt(row_opt_str(r, 24)?.as_deref()),
            "pending_interaction_projection_json": bounded_proj,
            "pending_interaction_can_respond": row_i64_or(r, 26, 0)?,
            "runtime_version": row_i64_or(r, 27, 0)?,
            "updated_at": encode_opt_dt(row_opt_str(r, 28)?.as_deref()),
        });
        Ok((sid, val))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

const PENDING_INTERACTION: &str =
    "SELECT id, session_id, runtime_key, run_id, provider, request_key,
           provider_request_id, source, reply_transport, kind, status, can_respond,
           projection_json, response_payload_json, response_text, occurred_at,
           last_seen_at, resolved_at, expires_at
    FROM live_interaction_requests
    WHERE rowid IN (
        SELECT (SELECT rowid FROM live_interaction_requests
                WHERE session_id = req.value AND status = 'pending'
                  AND (expires_at IS NULL OR expires_at > ?2)
                ORDER BY last_seen_at DESC, occurred_at DESC, id DESC LIMIT 1)
        FROM json_each(?1) req
    )";

pub(super) fn pending_interactions(
    conn: &Connection,
    ids: &str,
    observed_at: &str,
) -> Result<HashMap<String, Value>, StoreError> {
    let mut stmt = conn.prepare_cached(PENDING_INTERACTION)?;
    let rows = stmt.query_map(params![ids, observed_at], |r| {
        let sid: String = r.get(1)?;
        let proj_raw = row_opt_str(r, 12)?;
        let proj = proj_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| bounded_pause_projection(&v, false))
            .unwrap_or(Value::Null);
        let resp_payload = row_opt_str(r, 13)?
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(|v| v.is_object())
            .unwrap_or(Value::Null);
        let val = json!({
            "id": r.get::<_, String>(0)?,
            "session_id": sid,
            "runtime_key": r.get::<_, String>(2)?,
            "run_id": row_opt_str(r, 3)?,
            "provider": r.get::<_, String>(4)?,
            "request_key": r.get::<_, String>(5)?,
            "provider_request_id": row_opt_str(r, 6)?,
            "source": row_opt_str(r, 7)?,
            "reply_transport": row_opt_str(r, 8)?,
            "kind": r.get::<_, String>(9)?,
            "status": r.get::<_, String>(10)?,
            "can_respond": row_bool_int(r, 11)?,
            "projection": proj,
            "response_payload": resp_payload,
            "response_text": row_opt_str(r, 14)?,
            "occurred_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
            "last_seen_at": encode_opt_dt(row_opt_str(r, 16)?.as_deref()),
            "resolved_at": encode_opt_dt(row_opt_str(r, 17)?.as_deref()),
            "expires_at": encode_opt_dt(row_opt_str(r, 18)?.as_deref()),
        });
        Ok((sid, val))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// A catalog pointer must belong to the requested session. Otherwise use
// the earliest thread marked primary, or the earliest thread of any kind.
pub(super) fn primary_threads(
    conn: &Connection,
    ids: &str,
) -> Result<HashMap<String, Value>, StoreError> {
    let sql = format!(
        "SELECT id, session_id, provider, device_id, cwd, provider_config_json,
           parent_thread_id, parent_session_id, parent_event_id, {BRANCH_KIND_SQL},
           origin_kind, hidden_from_default_timeline, is_primary, created_at, updated_at,
           config_updated_at
    FROM live_session_threads t
    WHERE t.rowid IN (
        SELECT COALESCE(
            (SELECT rowid FROM live_session_threads
             WHERE id = catalog.primary_thread_id AND session_id = req.value),
            (SELECT rowid FROM live_session_threads
             WHERE session_id = req.value
             ORDER BY (is_primary = 1) DESC, created_at, id LIMIT 1)
        )
        FROM json_each(?1) req
        LEFT JOIN live_session_catalog catalog ON catalog.session_id = req.value
    )"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt.query_map([ids], |r| {
        let sid: String = r.get(1)?;
        Ok((
            sid.clone(),
            json!({
                "id": r.get::<_, String>(0)?,
                "session_id": sid,
                "provider": row_opt_str(r, 2)?,
                "device_id": row_opt_str(r, 3)?,
                "cwd": row_opt_str(r, 4)?,
                "provider_config_json": row_opt_str(r, 5)?,
                "parent_thread_id": row_opt_str(r, 6)?,
                "parent_session_id": row_opt_str(r, 7)?,
                "parent_event_id": row_opt_str(r, 8)?,
                "branch_kind": row_opt_str(r, 9)?,
                "origin_kind": row_opt_str(r, 10)?,
                "hidden_from_default_timeline": row_i64_or(r, 11, 0)?,
                "is_primary": row_i64_or(r, 12, 0)?,
                "created_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                "updated_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                "config_updated_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
            }),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

const CURRENT_TURN: &str = "SELECT id, session_id, thread_id, run_id, state, origin, created_at, updated_at
    FROM live_console_turns
    WHERE rowid IN (
        SELECT (SELECT rowid FROM live_console_turns INDEXED BY ix_live_console_turns_outstanding
                WHERE session_id = req.value AND state IN ('queued', 'starting', 'active', 'draining')
                ORDER BY CASE state WHEN 'draining' THEN 1 WHEN 'active' THEN 2
                                    WHEN 'starting' THEN 3 ELSE 4 END,
                         created_at, id LIMIT 1)
        FROM json_each(?1) req
    )";

pub(super) fn console_turns(
    conn: &Connection,
    ids: &str,
) -> Result<HashMap<String, Value>, StoreError> {
    let mut stmt = conn.prepare_cached(CURRENT_TURN)?;
    let rows = stmt.query_map([ids], |r| {
        let sid: String = r.get(1)?;
        let st: String = r.get(4)?;
        Ok((
            sid.clone(),
            json!({
                "id": r.get::<_, String>(0)?,
                "session_id": sid,
                "thread_id": r.get::<_, String>(2)?,
                "run_id": row_opt_str(r, 3)?,
                "state": st,
                "origin": row_opt_str(r, 5)?,
                "created_at": encode_opt_dt(row_opt_str(r, 6)?.as_deref()),
                "updated_at": encode_opt_dt(row_opt_str(r, 7)?.as_deref()),
            }),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// The first Console turn since the owner last finished with the session: since
// Done, or since the newest terminal run. That turn is what put a Done or exited
// session back into Open.
const CONSOLE_OPENED: &str = "SELECT c.session_id, (
        SELECT t.created_at FROM live_console_turns t
        WHERE t.session_id = c.session_id AND t.created_at > MAX(
            COALESCE(c.done_at, ''),
            COALESCE((SELECT MAX(r.started_at) FROM live_session_threads th
                      JOIN live_session_runs r ON r.thread_id = th.id
                      WHERE th.session_id = c.session_id
                        AND COALESCE(r.launch_origin, '') != 'console_turn'), ''))
        ORDER BY t.created_at, t.id LIMIT 1)
    FROM live_session_catalog c
    WHERE c.session_id IN (SELECT value FROM json_each(?1))";

pub(super) fn console_opened_at(
    conn: &Connection,
    ids: &str,
) -> Result<HashMap<String, Value>, StoreError> {
    let mut stmt = conn.prepare_cached(CONSOLE_OPENED)?;
    let rows = stmt.query_map([ids], |r| {
        Ok((
            r.get::<_, String>(0)?,
            encode_opt_dt(row_opt_str(r, 1)?.as_deref()),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// The session projection exposes a single connection. Rank the narrow
// fields first and load the full payload only for the winner in this snapshot.
const _: () = assert!(SESSION_CONNECTION_LIMIT == 1);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct ConnectionRank {
    state: u8,
    capabilities: usize,
    health_micros: Option<i64>,
    id: i64,
}

pub(super) fn connections(
    conn: &Connection,
    run_ids: &[String],
    observed_at: DateTime<Utc>,
) -> Result<HashMap<String, Value>, StoreError> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(run_ids).map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let mut stmt = conn.prepare_cached(
        "SELECT run_id, id, state, last_health_at, can_send_input, can_interrupt,
                can_terminate, can_tail_output
         FROM live_session_connections WHERE run_id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([ids])?;
    let mut best = HashMap::<String, ConnectionRank>::new();
    let cutoff = observed_at - Duration::seconds(CONTROL_LEASE_TTL_SECS);
    while let Some(row) = rows.next()? {
        // Rank at the same microsecond precision as the returned timestamp.
        // Staleness affects priority only, never the reported state.
        let health_micros = row_opt_str(row, 3)?
            .as_deref()
            .and_then(parse_sqlite_utc)
            .map(|dt| dt.timestamp_micros());
        let fresh = health_micros
            .and_then(DateTime::<Utc>::from_timestamp_micros)
            .is_some_and(|dt| dt >= cutoff);
        let state = match row.get::<_, String>(2)?.as_str() {
            "attached" if fresh => 5,
            "degraded" if fresh => 4,
            "attached" | "degraded" | "detached" => 3,
            "released" => 2,
            "ended" => 1,
            _ => 0,
        };
        let mut capabilities = 0;
        for index in 4..=7 {
            capabilities += usize::from(row_bool_int(row, index)?);
        }
        let rank = ConnectionRank {
            state,
            capabilities,
            health_micros,
            id: row.get(1)?,
        };
        let run_id: String = row.get(0)?;
        if best.get(&run_id).is_none_or(|current| rank > *current) {
            best.insert(run_id, rank);
        }
    }
    if best.is_empty() {
        return Ok(HashMap::new());
    }

    let ids: Vec<_> = best.values().map(|rank| rank.id).collect();
    let ids = serde_json::to_string(&ids).map_err(|e| StoreError::Sqlite(e.to_string()))?;
    let mut stmt = conn.prepare_cached(
        "SELECT id, run_id, adapter_connection_id, lease_generation, control_plane,
                acquisition_kind, state, device_id, can_send_input, can_interrupt,
                can_terminate, can_tail_output, can_resume, acquired_at, released_at,
                last_health_at
         FROM live_session_connections WHERE id IN (SELECT value FROM json_each(?1))",
    )?;
    let rows = stmt.query_map([ids], |r| {
        let rid: String = r.get(1)?;
        Ok((
            rid.clone(),
            json!({
                "id": r.get::<_, i64>(0)?,
                "run_id": rid,
                "adapter_connection_id": row_opt_str(r, 2)?,
                "lease_generation": row_opt_str(r, 3)?,
                "control_plane": opt_trunc(row_opt_str(r, 4)?.as_deref(), 64),
                "acquisition_kind": opt_trunc(row_opt_str(r, 5)?.as_deref(), 32),
                "state": opt_trunc(row_opt_str(r, 6)?.as_deref(), 32),
                "device_id": opt_trunc(row_opt_str(r, 7)?.as_deref(), 255),
                "can_send_input": row_i64_or(r, 8, 0)?,
                "can_interrupt": row_i64_or(r, 9, 0)?,
                "can_terminate": row_i64_or(r, 10, 0)?,
                "can_tail_output": row_i64_or(r, 11, 0)?,
                "can_resume": row_i64_or(r, 12, 0)?,
                "acquired_at": encode_opt_dt(row_opt_str(r, 13)?.as_deref()),
                "released_at": encode_opt_dt(row_opt_str(r, 14)?.as_deref()),
                "last_health_at": encode_opt_dt(row_opt_str(r, 15)?.as_deref()),
            }),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::StatementStatus;

    fn catalog() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::schema::initialize_catalog_schema_on_conn(&conn).unwrap();
        conn
    }

    #[test]
    fn runtime_and_pending_requests_resolve_ties_after_filtering() {
        let conn = catalog();
        conn.execute_batch(
            r#"WITH states(key, sid, updated, version, terminal) AS (VALUES
                 ('old','s','2026-01-01',99,NULL),
                 ('z','s','2026-01-02',1,NULL),
                 ('b','s','2026-01-02',2,'completed'),
                 ('a','s','2026-01-02',2,NULL),
                 ('other','t','2026-01-03',3,NULL))
               INSERT INTO live_runtime_state
                 (runtime_key, session_id, provider, phase, phase_source, timeline_anchor_at,
                  updated_at, runtime_version, terminal_state, pending_interaction_projection_json)
               SELECT key,sid,'test','idle','test',updated,updated,version,terminal,
                      CASE WHEN sid='s' THEN '{"title":"pause"}' ELSE 'invalid' END FROM states;
               WITH requests(key, status, seen, occurred, expiry) AS (VALUES
                 ('new','resolved','2026-01-05','2026-01-05',NULL),
                 ('expired','pending','2026-01-04','2026-01-04','2026-01-06'),
                 ('old','pending','2026-01-02','2026-01-02',NULL),
                 ('z','pending','2026-01-03','2026-01-01',NULL),
                 ('b','pending','2026-01-03','2026-01-02','2026-01-07'),
                 ('a','pending','2026-01-03','2026-01-02',NULL))
               INSERT INTO live_interaction_requests
                 (id, session_id, runtime_key, provider, request_key, kind, status, projection_json,
                  response_payload_json, occurred_at, last_seen_at, expires_at)
               SELECT key,'s','b','test',key,'test',status,'{}','{"ok":true}',occurred,seen,expiry FROM requests;"#,
        ).unwrap();
        let ids = r#"["s","missing","t","s"]"#;
        let runtime = runtime_state(&conn, ids, true).unwrap();
        assert_eq!(runtime.len(), 2);
        assert_eq!(runtime["s"]["runtime_key"], "b");
        assert_eq!(runtime["s"]["terminal_state"], "completed");
        assert_eq!(
            runtime["s"]["pending_interaction_projection_json"]["title"],
            "pause"
        );
        assert!(runtime["t"]["pending_interaction_projection_json"].is_null());
        let pending = pending_interactions(&conn, ids, "2026-01-06").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending["s"]["id"], "b");
        assert_eq!(pending["s"]["response_payload"], json!({"ok":true}));
    }

    #[test]
    fn runtime_and_pending_seeks_do_not_walk_older_history() {
        let conn = catalog();
        let add_history = |n| {
            conn.execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{n})
                 INSERT INTO live_runtime_state
                   (runtime_key,session_id,provider,phase,phase_source,timeline_anchor_at,updated_at)
                 SELECT i,'s','test','idle','test','2026-01-01',
                        datetime('2026-01-01','-'||i||' seconds') FROM n WHERE i NOT IN
                    (SELECT CAST(runtime_key AS INTEGER) FROM live_runtime_state);
                 INSERT INTO live_interaction_requests
                   (id,session_id,runtime_key,provider,request_key,kind,status,projection_json,
                    occurred_at,last_seen_at)
                 SELECT runtime_key,'s',runtime_key,'test',runtime_key,'test','pending','{{}}',
                        updated_at,updated_at FROM live_runtime_state
                 WHERE runtime_key NOT IN (SELECT id FROM live_interaction_requests);"
            )).unwrap();
        };
        let steps = || {
            let ids = r#"["s"]"#;
            let mut runtime = conn.prepare(CURRENT_RUNTIME).unwrap();
            let mut pending = conn.prepare(PENDING_INTERACTION).unwrap();
            let key: String = runtime.query_row([ids], |r| r.get(0)).unwrap();
            let id: String = pending
                .query_row([ids, "2026-01-01"], |r| r.get(0))
                .unwrap();
            assert_eq!(key, "1");
            assert_eq!(id, "1");
            [
                runtime.get_status(StatementStatus::VmStep),
                pending.get_status(StatementStatus::VmStep),
            ]
        };
        add_history(5);
        let before = steps();
        add_history(500);
        assert_eq!(steps(), before);
    }

    #[test]
    fn primary_thread_prefers_a_scoped_pointer_then_flag_then_creation_order() {
        let conn = catalog();
        conn.execute_batch(
            "INSERT INTO live_session_catalog
               (session_id, provider, environment, started_at, primary_thread_id)
             VALUES ('s','test','production','2026-01-01','chosen'),
                    ('t','test','production','2026-01-01','chosen');
             WITH threads(id,sid,flag,created) AS (VALUES
                ('first','s',1,'2026-01-01'), ('chosen','s',0,'2026-01-02'),
                ('old','t',0,'2026-01-01'), ('b','t',1,'2026-01-02'), ('a','t',1,'2026-01-02'),
                ('later','u',0,'2026-01-02'), ('earlier','u',0,'2026-01-01'))
             INSERT INTO live_session_threads (id,session_id,provider,is_primary,created_at,updated_at)
             SELECT id,sid,'test',flag,created,created FROM threads;"
        ).unwrap();
        let threads = primary_threads(&conn, r#"["s","t","u"]"#).unwrap();
        assert_eq!(threads["s"]["id"], "chosen");
        assert_eq!(threads["t"]["id"], "a");
        assert_eq!(threads["u"]["id"], "earlier");
    }

    #[test]
    fn active_turn_uses_state_priority_then_fifo_and_skips_completed_history() {
        let conn = catalog();
        conn.execute_batch(
            "WITH turns(id,state,created) AS (VALUES
                ('q','queued','2026-01-01'), ('s','starting','2026-01-01'),
                ('a','active','2026-01-01'), ('z','draining','2026-01-02'),
                ('b','draining','2026-01-02'), ('d','draining','2026-01-03'))
             INSERT INTO live_console_turns
               (id,session_id,thread_id,receipt_id,state,provider,device_id,cwd,created_at,updated_at)
             SELECT id,'s',id,id,state,'test','dev','/',created,created FROM turns;"
        ).unwrap();
        let ids = r#"["s"]"#;
        let steps = || {
            let mut stmt = conn.prepare(CURRENT_TURN).unwrap();
            let id: String = stmt.query_row([ids], |r| r.get(0)).unwrap();
            assert_eq!(id, "b");
            stmt.get_status(StatementStatus::VmStep)
        };
        let before = steps();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
             INSERT INTO live_console_turns
               (id,session_id,thread_id,receipt_id,state,provider,device_id,cwd,created_at,updated_at)
             SELECT i,'s','t',i,'completed','test','dev','/','2025-01-01','2025-01-01' FROM n;"
        ).unwrap();
        assert_eq!(steps(), before);
        assert_eq!(console_turns(&conn, ids).unwrap()["s"]["state"], "draining");
    }

    #[test]
    fn connections_rank_freshness_capabilities_health_and_id_without_changing_state() {
        let conn = catalog();
        conn.execute_batch(
            "WITH candidates(id,run,state,send,health) AS (VALUES
                (1,'a','attached',1,'2026-01-01 00:00:00'),
                (2,'a','degraded',0,'2026-01-01 00:00:01'),
                (3,'b','attached',1,NULL),
                (4,'b','detached',0,'2026-01-01 00:00:01'),
                (5,'c','released',1,'2026-01-01 00:00:01'),
                (6,'c','released',1,'2026-01-01 00:00:01'),
                (7,'c','released',1,'2026-01-01 00:00:00'),
                (8,'d','attached',0,'2026-01-01 00:00:01'),
                (9,'d','degraded',1,'2026-01-01 00:00:02'))
             INSERT INTO live_session_connections
               (id,run_id,control_plane,acquisition_kind,state,can_send_input,last_health_at,acquired_at)
             SELECT id,run,id,'test',state,send,health,'2026-01-01' FROM candidates;"
        ).unwrap();
        let now = parse_sqlite_utc("2026-01-01 00:00:01").unwrap()
            + Duration::seconds(CONTROL_LEASE_TTL_SECS);
        let runs = ["a", "b", "c", "d", "missing"].map(str::to_owned);
        let selected = connections(&conn, &runs, now).unwrap();
        assert_eq!(selected.len(), 4);
        assert_eq!(selected["a"]["id"], 2);
        assert_eq!(selected["b"]["id"], 3);
        assert_eq!(selected["b"]["state"], "attached");
        assert_eq!(selected["c"]["id"], 6);
        assert_eq!(selected["d"]["id"], 8);
    }
}
