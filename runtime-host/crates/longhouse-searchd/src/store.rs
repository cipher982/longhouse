//! Imperative SQLite store executing `longhouse-searchd` read and write operations.
//!
//! Pure business rules (key packing, visibility predicates, FTS query compilation,
//! excerpt windowing, walk state machine, hashing, byte budgets) live in `longhouse-search-core`.

use crate::db::DeadlineGuard;
use crate::hydrate::RenderHydrator;
use anyhow::Result;
use chrono::Utc;
use longhouse_core::catalog_rpc::monotonic_ns_now;
use longhouse_search_core::budget::{
    bounded_worklog_content, fts_tool_text, truncate_utf8_with_recall_marker,
    EMBEDDING_SOURCE_PAGE_BYTES, WORKLOG_PAGE_BYTES, WORKLOG_SNAPSHOT_BYTES,
    WORKLOG_SNAPSHOT_LIMIT, WORKLOG_SNAPSHOT_TTL_SECONDS,
};
use longhouse_search_core::excerpt::query_excerpt;
use longhouse_search_core::fts_query::compile_fts_query;
use longhouse_search_core::fts_structure::{decode_fts_structure, FtsStructure};
use longhouse_search_core::key::{
    pack_event_key, window_key_bounds, FAST_KEY_TIE_BITS, FAST_KEY_TIE_LIMIT,
};
use longhouse_search_core::publish::{object_projection_hash, object_set_hash};
use longhouse_search_core::ranking::{merge_session_best, WalkState};
use longhouse_search_core::visibility::{
    is_fts_indexable_event, ELIGIBLE_USER_EVENT_SQL, SEARCHABLE_INTERACTION_SQL,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("{0}")]
    InvalidRequest(String),
    #[error("deadline exceeded")]
    DeadlineExceeded,
    #[error("record too large: {0}")]
    RecordTooLarge(String),
    #[error("worklog snapshot error ({code}): {message}")]
    WorklogSnapshot { code: &'static str, message: String },
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

impl StoreError {
    fn from_sqlite(err: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(ref f, _) = err {
            if f.code == rusqlite::ErrorCode::OperationInterrupted {
                return Self::DeadlineExceeded;
            }
        }
        Self::Sqlite(err)
    }
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[inline]
fn json_byte_len(v: &Value) -> usize {
    let mut c = ByteCounter(0);
    let _ = serde_json::to_writer(&mut c, v);
    c.0
}

struct WorklogSnapshot {
    owner_id: String,
    window_start_us: i64,
    window_end_us: i64,
    include_test: bool,
    sessions: Vec<(Value, usize)>,
    events: Option<Vec<(Value, usize)>>,
    total_session_bytes: usize,
    expires_at: Instant,
}

pub struct SearchStore {
    pub conn: Connection,
    pub hydrator: RenderHydrator,
    worklog_snapshots: HashMap<String, WorklogSnapshot>,
}

// Every join that touches `events` is a CROSS JOIN with `events` ahead of
// `objects`. SQLite's statistics say a session has about 3 membership rows, so a
// plain JOIN drove publish and worklog queries from the objects and
// rescanned the session's events once per object: the three largest sessions
// (23,688, 10,508 and 9,086 objects) took more than 60 s each that way and
// 0.01-0.07 s with events first, and one publication held the writer for 17
// minutes while every other publication and the FTS merge waited. For the same
// reason `search` pins `events_fts` first so the plan is the reverse-rowid walk.
const EVENT_IS_PUBLISHED: &str = "o.oid = e.oid AND o.generation_id = s.generation_id AND o.added_revision <= s.indexed_through AND (o.removed_revision IS NULL OR o.removed_revision > s.indexed_through)";

const COVERAGE_RANGE: &str = "SELECT COUNT(*), MIN(started_at), MAX(started_at)
    FROM sessions WHERE owner_id = ?1";
const COVERAGE_PROVIDERS: &str = "SELECT DISTINCT provider FROM sessions
    WHERE owner_id = ?1 AND provider IS NOT NULL ORDER BY provider";

impl SearchStore {
    pub fn new(conn: Connection, objects_root: PathBuf) -> Self {
        Self {
            conn,
            hydrator: RenderHydrator::new(objects_root),
            worklog_snapshots: HashMap::new(),
        }
    }

    /// Maintenance runs here and in the background merge task, never inside a
    /// request: no `VACUUM`, no forced checkpoint and no FTS `optimize` (one
    /// transaction rewrote the whole index in 126 s). Plain `PRAGMA optimize`
    /// only: a full `ANALYZE` of the FTS data tables ignores `analysis_limit`
    /// (they have no index), and doing it on the first publication after every
    /// start read 3.5 + 1.9 GB (18 s) and was the "8 GB publish read".
    pub fn startup_maintenance(&mut self) -> Result<(), StoreError> {
        let _ = self.conn.execute_batch("PRAGMA optimize;");
        Ok(())
    }

    /// Release unused SQLite page cache memory when idle.
    pub fn shrink_memory(&mut self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    pub fn prune_inactive_embedding_spaces(
        &mut self,
        active_model: &str,
    ) -> Result<(usize, usize), StoreError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<(usize, usize), rusqlite::Error> {
            let v = self.conn.execute(
                "DELETE FROM episode_embeddings WHERE model != ?1",
                params![active_model],
            )?;
            let p = self.conn.execute(
                "DELETE FROM embedding_publications WHERE model != ?1",
                params![active_model],
            )?;
            Ok((v, p))
        })();
        match res {
            Ok(pair) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(pair)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(StoreError::Sqlite(err))
            }
        }
    }

    pub fn ping(&self) -> Result<Value, StoreError> {
        let (schema_version, schema_generation, store_id): (i64, String, String) = self
            .conn
            .query_row(
                "SELECT schema_version, schema_generation, store_id FROM search_meta WHERE singleton = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(StoreError::from_sqlite)?;
        let published_sessions: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE generation_id != '' AND COALESCE(tombstoned, 0) = 0",
                [],
                |r| r.get(0),
            )
            .map_err(StoreError::from_sqlite)?;
        Ok(json!({
            "ready": true,
            "schema_version": schema_version,
            "schema_generation": schema_generation,
            "store_id": store_id,
            "published_sessions": published_sessions,
        }))
    }

    pub fn fts_structure(&self) -> Result<Option<FtsStructure>, StoreError> {
        let block: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT block FROM events_fts_data WHERE id = 10", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(StoreError::from_sqlite)?;
        Ok(block.and_then(|b| decode_fts_structure(&b).ok()))
    }

    pub fn merge_fts_step(&self, pages: i64, start: bool) -> Result<bool, StoreError> {
        let before = self.conn.total_changes();
        let arg = if start { -pages.abs() } else { pages.abs() };
        self.conn
            .execute(
                "INSERT INTO events_fts(events_fts, rank) VALUES('merge', ?1)",
                params![arg],
            )
            .map_err(StoreError::from_sqlite)?;
        let delta = self.conn.total_changes().saturating_sub(before);
        Ok(delta < 2)
    }

    pub fn search_coverage(&self, owner_id: &str) -> Result<Value, StoreError> {
        let (indexed_sessions, oldest, newest): (i64, Option<String>, Option<String>) = self
            .conn
            .query_row(
                COVERAGE_RANGE,
                params![owner_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(StoreError::from_sqlite)?;
        let mut stmt = self.conn.prepare_cached(COVERAGE_PROVIDERS)?;
        let providers: Vec<String> = stmt
            .query_map(params![owner_id], |r| r.get::<_, String>(0))
            .map_err(StoreError::from_sqlite)?
            .filter_map(Result::ok)
            .collect();
        Ok(json!({
            "indexed_sessions": indexed_sessions,
            "providers": providers,
            "oldest_session_at": oldest,
            "newest_session_at": newest,
        }))
    }

    pub fn reset_e2e_user_data(&mut self) -> Result<Value, StoreError> {
        self.worklog_snapshots.clear();
        self.conn.execute_batch(
            "BEGIN IMMEDIATE;
             DELETE FROM events_fts;
             DELETE FROM events;
             DELETE FROM objects;
             DELETE FROM episode_embeddings;
             DELETE FROM embedding_publications;
             DELETE FROM sessions;
             COMMIT;",
        )?;
        Ok(json!({"reset": true}))
    }

    // -------------------------------------------------------------------------
    // Indexing & Publication
    // -------------------------------------------------------------------------

    pub fn index_objects(&mut self, objects: &[Value]) -> Result<Value, StoreError> {
        let mut results = Vec::with_capacity(objects.len());
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        for obj in objects {
            match self.index_object_in_tx(obj) {
                Ok(r) => results.push(r),
                Err(err) => {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(err);
                }
            }
        }
        self.conn.execute_batch("COMMIT")?;
        Ok(json!({"results": results}))
    }

    pub fn index_object(&mut self, obj: &Value) -> Result<Value, StoreError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match self.index_object_in_tx(obj) {
            Ok(r) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(r)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    fn ensure_session_row(
        &self,
        session_id: &str,
        provider: &str,
        environment: &str,
    ) -> Result<i64, StoreError> {
        if let Some(sid) = self
            .conn
            .query_row(
                "SELECT sid FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            return Ok(sid);
        }
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "INSERT INTO sessions (
                session_id, generation_id, owner_id, desired_revision, indexed_through,
                object_count, object_set_hash, event_count, user_messages, assistant_messages,
                tool_calls, is_sidechain, provider, environment, started_at, published_at
            ) VALUES (?1, '', '', 0, 0, 0, '', 0, 0, 0, 0, 0, ?2, ?3, ?4, ?4)",
            params![session_id, provider, environment, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn allocate_fast_key(&self, order_time_us: i64) -> Result<i64, StoreError> {
        let mut us = order_time_us;
        loop {
            let lo = pack_event_key(us, 0);
            let hi = pack_event_key(us, FAST_KEY_TIE_LIMIT - 1);
            let max_key: Option<i64> = self
                .conn
                .prepare_cached("SELECT MAX(key) FROM events WHERE key >= ?1 AND key <= ?2")?
                .query_row(params![lo, hi], |r| r.get(0))?;
            match max_key {
                None => return Ok(lo),
                Some(k) if k < hi => return Ok(k + 1),
                Some(_) => us += 1,
            }
        }
    }

    fn index_object_in_tx(&mut self, obj: &Value) -> Result<Value, StoreError> {
        let map = obj
            .as_object()
            .ok_or_else(|| StoreError::InvalidRequest("object must be a JSON object".into()))?;
        let session_id = map["session_id"].as_str().unwrap_or("");
        let generation_id = map["generation_id"].as_str().unwrap_or("");
        let object_id = map["object_id"].as_str().unwrap_or("");
        let desired_revision: i64 = map["desired_revision"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| map["desired_revision"].as_i64())
            .unwrap_or(0);
        let provider = map["provider"].as_str().unwrap_or("");
        let machine_id = map["machine_id"].as_str().unwrap_or("");
        let environment = map["environment"].as_str().unwrap_or("");
        let opaque_source_id = map["opaque_source_id"].as_str().unwrap_or("");
        let source_epoch = map["source_epoch"].as_str().unwrap_or("");
        let records = map["records"]
            .as_array()
            .ok_or_else(|| StoreError::InvalidRequest("records must be a list".into()))?;

        let projection_hash = object_projection_hash(map);
        let sid = self.ensure_session_row(session_id, provider, environment)?;

        let existing: Option<(i64, String, String, String)> = self
            .conn
            .prepare_cached(
                "SELECT o.oid, o.generation_id, o.projection_hash, s.session_id
                 FROM objects o JOIN sessions s ON s.sid = o.sid
                 WHERE o.object_id = ?1",
            )?
            .query_row(params![object_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;

        if let Some((oid, ex_gen, ex_hash, ex_sid)) = existing {
            if ex_sid == session_id && ex_gen == generation_id && ex_hash == projection_hash {
                // Admit membership at desired_revision (exact replay)
                self.admit_member(oid, desired_revision)?;
                return Ok(json!({
                    "created": false,
                    "exact_replay": true,
                    "event_count": records.len(),
                }));
            }
            return Err(StoreError::InvalidRequest(
                "indexed object identity conflicts with existing derived rows".into(),
            ));
        }

        let now = Utc::now().to_rfc3339();
        let mut user_messages = 0i64;
        let mut assistant_messages = 0i64;
        let mut tool_calls = 0i64;
        let mut is_sidechain = 0i64;

        self.conn
            .prepare_cached(
                "INSERT INTO objects (
                    object_id, sid, generation_id, machine_id, opaque_source_id, source_epoch,
                    event_count, projection_hash, indexed_at,
                    user_messages, assistant_messages, tool_calls, is_sidechain,
                    added_revision, removed_revision
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, 0, 0, ?10, NULL)",
            )?
            .execute(params![
                object_id,
                sid,
                generation_id,
                machine_id,
                opaque_source_id,
                source_epoch,
                records.len() as i64,
                projection_hash,
                now,
                desired_revision,
            ])?;
        let oid = self.conn.last_insert_rowid();

        for rec in records {
            let r = rec
                .as_object()
                .ok_or_else(|| StoreError::InvalidRequest("record must be an object".into()))?;
            let event_id = r["event_id"].as_str().unwrap_or("");
            let record_ordinal = r["record_ordinal"].as_i64().unwrap_or(0);
            let order_time_us = r["order_time_us"].as_i64().unwrap_or(0);
            let source_position = r["source_position"].as_i64().unwrap_or(0);
            let event_subordinal = r["event_subordinal"].as_i64().unwrap_or(0);
            let role = r["role"].as_str().unwrap_or("system");
            let interaction_kind = r.get("interaction_kind").and_then(Value::as_str);
            let content_text = r.get("content_text").and_then(Value::as_str);
            let tool_name = r.get("tool_name").and_then(Value::as_str);
            let tool_input_text = r.get("tool_input_text").and_then(Value::as_str);
            let tool_output_text = r.get("tool_output_text").and_then(Value::as_str);
            let branch_kind = r.get("branch_kind").and_then(Value::as_str);

            let effective_kind = interaction_kind.unwrap_or("user_content");
            let title_eligible =
                role == "user" && is_fts_indexable_event(role, interaction_kind, true);

            if role == "user" && title_eligible {
                user_messages += 1;
            }
            if role == "assistant"
                && tool_name.is_none()
                && !matches!(branch_kind, Some("abandoned" | "reasoning"))
            {
                assistant_messages += 1;
            }
            if tool_name.is_some() {
                tool_calls += 1;
            }
            if let Some(bk) = branch_kind {
                if !matches!(bk, "root" | "primary" | "abandoned" | "reasoning") {
                    is_sidechain = 1;
                }
            }

            let key = self.allocate_fast_key(order_time_us)?;
            self.conn
                .prepare_cached(
                    "INSERT INTO events (
                        key, sid, oid, record_ordinal, source_position, event_subordinal,
                        role, interaction_kind, title_eligible, tool_name, branch_kind, event_id
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                )?
                .execute(params![
                    key,
                    sid,
                    oid,
                    record_ordinal,
                    source_position,
                    event_subordinal,
                    role,
                    effective_kind,
                    if title_eligible { 1i64 } else { 0i64 },
                    tool_name,
                    branch_kind,
                    event_id,
                ])?;

            if is_fts_indexable_event(role, interaction_kind, title_eligible) {
                let tool_text = fts_tool_text(tool_input_text, tool_output_text);
                if content_text.is_some() || tool_text.is_some() {
                    self.conn
                        .prepare_cached(
                            "INSERT INTO events_fts(rowid, content_text, tool_output_text)
                             VALUES (?1, ?2, ?3)",
                        )?
                        .execute(params![
                            key,
                            content_text.unwrap_or(""),
                            tool_text.as_deref().unwrap_or(""),
                        ])?;
                }
            }
        }

        self.conn
            .prepare_cached(
                "UPDATE objects
                 SET user_messages = ?1, assistant_messages = ?2, tool_calls = ?3, is_sidechain = ?4
                 WHERE oid = ?5",
            )?
            .execute(params![
                user_messages,
                assistant_messages,
                tool_calls,
                is_sidechain,
                oid,
            ])?;

        Ok(json!({
            "created": true,
            "exact_replay": false,
            "event_count": records.len(),
        }))
    }

    fn admit_member(&self, oid: i64, revision: i64) -> Result<(), StoreError> {
        self.conn
            .prepare_cached(
                "UPDATE objects
                 SET added_revision = MIN(added_revision, ?1),
                     removed_revision = CASE
                         WHEN removed_revision IS NOT NULL AND removed_revision <= ?1 THEN NULL
                         ELSE removed_revision
                     END
                 WHERE oid = ?2",
            )?
            .execute(params![revision, oid])?;
        Ok(())
    }

    pub fn reuse_indexed_objects(
        &mut self,
        session_id: &str,
        generation_id: &str,
        desired_revision: i64,
        object_ids: &[String],
        after_object_id: Option<&str>,
        through_end: bool,
    ) -> Result<Value, StoreError> {
        for pair in object_ids.windows(2) {
            if pair[0] >= pair[1] {
                return Err(StoreError::InvalidRequest(
                    "reuse object ids must be strictly ascending".into(),
                ));
            }
        }
        if let (Some(after), Some(first)) = (after_object_id, object_ids.first()) {
            if first.as_str() <= after {
                return Err(StoreError::InvalidRequest(
                    "reuse object ids must follow after_object_id".into(),
                ));
            }
        }

        let mut reused = Map::new();
        let mut missing: Vec<String> = Vec::new();
        let mut removed = 0usize;

        if !through_end && object_ids.is_empty() {
            return Ok(json!({
                "reused": reused,
                "missing": missing,
                "removed": removed,
            }));
        }

        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<Value, StoreError> {
            let sid: Option<i64> = self
                .conn
                .prepare_cached("SELECT sid FROM sessions WHERE session_id = ?1")?
                .query_row(params![session_id], |r| r.get(0))
                .optional()?;
            let Some(sid) = sid else {
                return Ok(json!({
                    "reused": reused,
                    "missing": object_ids,
                    "removed": 0,
                }));
            };

            let upper = if through_end {
                None
            } else {
                object_ids.last().map(String::as_str)
            };

            let mut members: HashMap<String, (i64, String, i64, Option<i64>, i64)> = HashMap::new();
            {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT o.oid, o.object_id, o.generation_id, o.added_revision, o.removed_revision, o.event_count
                     FROM objects o
                     WHERE o.sid = ?1
                       AND (?2 IS NULL OR o.object_id > ?2)
                       AND (?3 IS NULL OR o.object_id <= ?3)",
                )?;
                let rows = stmt.query_map(params![sid, after_object_id, upper], |r| {
                    Ok((
                        r.get::<_, String>(1)?,
                        (
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, i64>(5)?,
                        ),
                    ))
                })?;
                for row in rows {
                    let (oid_str, data) = row?;
                    members.insert(oid_str, data);
                }
            }

            for obj_id in object_ids {
                match members.remove(obj_id) {
                    Some((oid, gen_str, added, closed, event_count))
                        if gen_str == generation_id =>
                    {
                        if added > desired_revision || closed.is_some_and(|c| c <= desired_revision)
                        {
                            self.admit_member(oid, desired_revision)?;
                        }
                        reused.insert(obj_id.clone(), Value::from(event_count));
                    }
                    _ => missing.push(obj_id.clone()),
                }
            }

            // Retire unlisted members in range by setting removed_revision = desired_revision
            for (_obj_id, (oid, _gen, added, closed, _ec)) in members {
                if added <= desired_revision && closed.is_none_or(|c| c > desired_revision) {
                    self.conn
                        .prepare_cached("UPDATE objects SET removed_revision = ?1 WHERE oid = ?2")?
                        .execute(params![desired_revision, oid])?;
                    removed += 1;
                }
            }

            Ok(json!({
                "reused": reused,
                "missing": missing,
                "removed": removed,
            }))
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn publish_generation(&mut self, p: &Value) -> Result<Value, StoreError> {
        let session_id = p["session_id"].as_str().unwrap_or("");
        let generation_id = p["generation_id"].as_str().unwrap_or("");
        let owner_id = p["owner_id"].as_str().unwrap_or("");
        let desired_revision: i64 = p["desired_revision"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| p["desired_revision"].as_i64())
            .unwrap_or(0);
        let object_count = p["object_count"].as_i64().unwrap_or(0);
        let expected_hash = p["object_set_hash"].as_str().unwrap_or("");
        let event_count = p["event_count"].as_i64().unwrap_or(0);
        let device_id = p.get("device_id").and_then(Value::as_str);
        let project = p.get("project").and_then(Value::as_str);
        let provider = p["provider"].as_str().unwrap_or("");
        let environment = p["environment"].as_str().unwrap_or("");
        let cwd = p.get("cwd").and_then(Value::as_str);
        let git_repo = p.get("git_repo").and_then(Value::as_str);
        let started_at = p["started_at"].as_str().unwrap_or("");
        let hidden = p["hidden_from_default_timeline"].as_bool().unwrap_or(false);
        let test_scope = p
            .get("test_scope_visible")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let origin_kind = p.get("origin_kind").and_then(Value::as_str);
        let user_hidden = p
            .get("user_hidden_from_timeline")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let source_commit_seq = p
            .get("source_commit_seq")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tombstoned = p
            .get("tombstoned")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<(bool, Value), StoreError> {
            let sid = self.ensure_session_row(session_id, provider, environment)?;

            let prev_device: Option<String> = self
                .conn
                .prepare_cached("SELECT device_id FROM sessions WHERE sid = ?1")?
                .query_row(params![sid], |r| r.get(0))
                .optional()?
                .flatten();

            let mut obj_ids: Vec<String> = Vec::new();
            let mut sum_events = 0i64;
            let mut sum_user = 0i64;
            let mut sum_asst = 0i64;
            let mut sum_tools = 0i64;
            let mut any_sidechain = 0i64;
            {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT object_id, event_count, COALESCE(user_messages, 0),
                            COALESCE(assistant_messages, 0), COALESCE(tool_calls, 0),
                            COALESCE(is_sidechain, 0)
                     FROM objects
                     WHERE sid = ?1 AND generation_id = ?2
                       AND added_revision <= ?3
                       AND (removed_revision IS NULL OR removed_revision > ?3)",
                )?;
                let rows = stmt.query_map(params![sid, generation_id, desired_revision], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })?;
                for row in rows {
                    let (oid_str, ec, u, a, t, sc) = row?;
                    obj_ids.push(oid_str);
                    sum_events += ec;
                    sum_user += u;
                    sum_asst += a;
                    sum_tools += t;
                    any_sidechain = any_sidechain.max(sc);
                }
            }

            let actual_hash = object_set_hash(&obj_ids);
            if obj_ids.len() as i64 != object_count
                || actual_hash != expected_hash
                || sum_events != event_count
            {
                return Ok((
                    false,
                    json!({
                        "published": false,
                        "projection_lag": true,
                        "session_id": session_id,
                        "generation_id": generation_id,
                        "indexed_through": desired_revision.to_string(),
                        "expected_object_count": object_count,
                        "actual_object_count": obj_ids.len(),
                        "expected_object_set_hash": expected_hash,
                        "actual_object_set_hash": actual_hash,
                        "expected_event_count": event_count,
                        "actual_event_count": sum_events,
                    }),
                ));
            }

            let now = Utc::now().to_rfc3339();
            // Conditional source_commit_seq visibility ladder
            self.conn
                .prepare_cached(
                    "UPDATE sessions SET
                        generation_id = ?1,
                        owner_id = ?2,
                        desired_revision = ?3,
                        indexed_through = ?3,
                        object_count = ?4,
                        object_set_hash = ?5,
                        event_count = ?6,
                        user_messages = ?7,
                        assistant_messages = ?8,
                        tool_calls = ?9,
                        is_sidechain = ?10,
                        hidden_from_default_timeline = CASE WHEN ?17 >= source_commit_seq THEN ?11 ELSE hidden_from_default_timeline END,
                        test_scope_visible = CASE WHEN ?17 >= source_commit_seq THEN ?12 ELSE test_scope_visible END,
                        user_hidden_from_timeline = CASE WHEN ?17 >= source_commit_seq THEN ?13 ELSE user_hidden_from_timeline END,
                        tombstoned = CASE WHEN ?17 >= source_commit_seq THEN ?14 ELSE tombstoned END,
                        origin_kind = CASE WHEN ?17 >= source_commit_seq THEN ?15 ELSE origin_kind END,
                        source_commit_seq = MAX(source_commit_seq, ?17),
                        project = ?18,
                        provider = ?19,
                        environment = ?20,
                        cwd = ?21,
                        git_repo = ?22,
                        started_at = ?23,
                        published_at = ?24,
                        device_id = ?25
                     WHERE sid = ?16",
                )?
                .execute(params![
                    generation_id,
                    owner_id,
                    desired_revision,
                    object_count,
                    actual_hash,
                    event_count,
                    sum_user,
                    sum_asst,
                    sum_tools,
                    any_sidechain,
                    if hidden { 1i64 } else { 0i64 },
                    if test_scope { 1i64 } else { 0i64 },
                    if user_hidden { 1i64 } else { 0i64 },
                    if tombstoned { 1i64 } else { 0i64 },
                    origin_kind,
                    sid,
                    source_commit_seq,
                    project,
                    provider,
                    environment,
                    cwd,
                    git_repo,
                    started_at,
                    now,
                    device_id,
                ])?;

            // Drop departed objects & their events/FTS rows in the same transaction
            self.conn
                .prepare_cached(
                    "DELETE FROM events_fts WHERE rowid IN (
                        SELECT e.key FROM events e
                        JOIN objects o ON o.oid = e.oid
                        WHERE o.sid = ?1 AND (o.generation_id != ?2 OR (o.removed_revision IS NOT NULL AND o.removed_revision <= ?3))
                    )",
                )?
                .execute(params![sid, generation_id, desired_revision])?;
            self.conn
                .prepare_cached(
                    "DELETE FROM events WHERE oid IN (
                        SELECT oid FROM objects
                        WHERE sid = ?1 AND (generation_id != ?2 OR (removed_revision IS NOT NULL AND removed_revision <= ?3))
                    )",
                )?
                .execute(params![sid, generation_id, desired_revision])?;
            self.conn
                .prepare_cached(
                    "DELETE FROM objects
                     WHERE sid = ?1 AND (generation_id != ?2 OR (removed_revision IS NOT NULL AND removed_revision <= ?3))",
                )?
                .execute(params![sid, generation_id, desired_revision])?;

            let device_changed = prev_device.as_deref() != device_id;
            Ok((
                true,
                json!({
                    "published": true,
                    "projection_lag": false,
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "indexed_through": desired_revision.to_string(),
                    "object_count": object_count,
                    "event_count": event_count,
                    "device_identity_changed": device_changed,
                }),
            ))
        })();

        match res {
            Ok((true, v)) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Ok((false, v)) => {
                self.conn.execute_batch("ROLLBACK")?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Dense Embeddings Write / Hashes / Source
    // -------------------------------------------------------------------------

    pub fn write_episode_embeddings(
        &mut self,
        session_id: &str,
        owner_id: &str,
        generation_id: &str,
        revision: i64,
        model: &str,
        dims: usize,
        complete: bool,
        desired_ordinals: Option<&[i64]>,
        episodes: &[(i64, i64, i64, i64, String, Vec<u8>)],
        reused: &[(i64, i64, i64, i64, String)],
    ) -> Result<Value, StoreError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<Value, StoreError> {
            let pub_row: Option<(String, String, i64)> = self
                .conn
                .prepare_cached(
                    "SELECT owner_id, generation_id, indexed_through
                     FROM sessions
                     WHERE session_id = ?1 AND generation_id != '' AND COALESCE(tombstoned, 0) = 0",
                )?
                .query_row(params![session_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()?;
            let Some((pub_owner, pub_gen, pub_rev)) = pub_row else {
                return Err(StoreError::InvalidRequest(
                    "embedding session is not published".into(),
                ));
            };
            if pub_owner != owner_id || pub_gen != generation_id || pub_rev != revision {
                return Ok(json!({
                    "written": 0,
                    "reused": 0,
                    "skipped_stale": true,
                }));
            }

            // Single batch SELECT of existing (episode_ordinal -> (revision, content_hash))
            let mut existing: HashMap<i64, (i64, String)> = HashMap::new();
            {
                let mut stmt = self.conn.prepare_cached(
                    "SELECT episode_ordinal, revision, content_hash
                     FROM episode_embeddings
                     WHERE session_id = ?1 AND model = ?2",
                )?;
                let rows = stmt.query_map(params![session_id, model], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?;
                for r in rows.flatten() {
                    existing.insert(r.0, (r.1, r.2));
                }
            }

            let now = Utc::now().to_rfc3339();
            let mut written = 0usize;
            for (ord, ev_start, ev_end, start_us, hash, blob) in episodes {
                if let Some((ex_rev, _)) = existing.get(ord) {
                    if *ex_rev > revision {
                        continue;
                    }
                }
                self.conn
                    .prepare_cached(
                        "INSERT INTO episode_embeddings (
                            session_id, owner_id, generation_id, revision, episode_ordinal,
                            event_index_start, event_index_end, start_order_time_us,
                            model, dims, content_hash, embedding, updated_at
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                        ON CONFLICT(session_id, episode_ordinal, model) DO UPDATE SET
                            owner_id = excluded.owner_id,
                            generation_id = excluded.generation_id,
                            revision = excluded.revision,
                            event_index_start = excluded.event_index_start,
                            event_index_end = excluded.event_index_end,
                            start_order_time_us = excluded.start_order_time_us,
                            dims = excluded.dims,
                            content_hash = excluded.content_hash,
                            embedding = excluded.embedding,
                            updated_at = excluded.updated_at",
                    )?
                    .execute(params![
                        session_id,
                        owner_id,
                        generation_id,
                        revision,
                        ord,
                        ev_start,
                        ev_end,
                        start_us,
                        model,
                        dims as i64,
                        hash,
                        blob,
                        now,
                    ])?;
                written += 1;
            }

            let mut reused_count = 0usize;
            for (ord, ev_start, ev_end, start_us, hash) in reused {
                if let Some((ex_rev, ex_hash)) = existing.get(ord) {
                    if *ex_rev > revision || ex_hash != hash {
                        continue;
                    }
                    self.conn
                        .prepare_cached(
                            "UPDATE episode_embeddings
                             SET owner_id = ?1, generation_id = ?2, revision = ?3,
                                 event_index_start = ?4, event_index_end = ?5,
                                 start_order_time_us = ?6, updated_at = ?7
                             WHERE session_id = ?8 AND episode_ordinal = ?9 AND model = ?10",
                        )?
                        .execute(params![
                            owner_id,
                            generation_id,
                            revision,
                            ev_start,
                            ev_end,
                            start_us,
                            now,
                            session_id,
                            ord,
                            model,
                        ])?;
                    reused_count += 1;
                }
            }

            if complete {
                let desired = desired_ordinals.unwrap_or(&[]);
                let keep: HashSet<i64> = desired.iter().copied().collect();
                for &ex_ord in existing.keys() {
                    if !keep.contains(&ex_ord) {
                        self.conn
                            .prepare_cached(
                                "DELETE FROM episode_embeddings
                                 WHERE session_id = ?1 AND model = ?2 AND episode_ordinal = ?3",
                            )?
                            .execute(params![session_id, model, ex_ord])?;
                    }
                }
                self.conn
                    .prepare_cached(
                        "INSERT INTO embedding_publications (
                            session_id, model, dims, generation_id, revision,
                            expected_episode_count, completed_at
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                        ON CONFLICT(session_id, model) DO UPDATE SET
                            dims = excluded.dims,
                            generation_id = excluded.generation_id,
                            revision = excluded.revision,
                            expected_episode_count = excluded.expected_episode_count,
                            completed_at = excluded.completed_at",
                    )?
                    .execute(params![
                        session_id,
                        model,
                        dims as i64,
                        generation_id,
                        revision,
                        desired.len() as i64,
                        now,
                    ])?;
            }

            Ok(json!({
                "written": written,
                "reused": reused_count,
                "skipped_stale": false,
                "complete": complete,
            }))
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn read_episode_embedding_hashes(
        &self,
        session_id: &str,
        model: &str,
        dims: i64,
    ) -> Result<Value, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT episode_ordinal, content_hash
             FROM episode_embeddings
             WHERE session_id = ?1 AND model = ?2 AND dims = ?3
             ORDER BY episode_ordinal ASC",
        )?;
        let mut hashes = Map::new();
        let rows = stmt.query_map(params![session_id, model, dims], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (ord, h) = row?;
            hashes.insert(ord.to_string(), Value::String(h));
        }
        let published: Option<(String, i64)> = self
            .conn
            .prepare_cached(
                "SELECT generation_id, desired_revision
                 FROM sessions
                 WHERE session_id = ?1 AND generation_id != ''",
            )?
            .query_row(params![session_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(StoreError::from_sqlite)?;
        Ok(json!({
            "hashes": hashes,
            "published_generation_id": published.as_ref().map(|(g, _)| g.as_str()),
            "published_revision": published.as_ref().map(|(_, r)| r.to_string()),
        }))
    }

    pub fn read_embedding_source(
        &mut self,
        session_id: &str,
        expected_generation_id: Option<&str>,
        expected_revision: Option<i64>,
        after: Option<&(i64, String, String, String, String, i64, i64, i64)>,
        limit: usize,
        deadline_mono_ns: u64,
    ) -> Result<Value, StoreError> {
        let _guard = DeadlineGuard::arm(&self.conn, deadline_mono_ns);
        let sess: Option<(i64, String, i64, String, String, i64)> = self
            .conn
            .prepare_cached(
                "SELECT sid, generation_id, desired_revision, owner_id, provider, event_count
                 FROM sessions
                 WHERE session_id = ?1 AND generation_id != ''",
            )?
            .query_row(params![session_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()
            .map_err(StoreError::from_sqlite)?;
        let Some((sid, gen_id, rev, owner_id, provider, total_events)) = sess else {
            return Ok(json!({"found": false}));
        };
        if let Some(eg) = expected_generation_id {
            if eg != gen_id {
                return Err(StoreError::InvalidRequest(
                    "embedding source generation changed during pagination".into(),
                ));
            }
        }
        if let Some(er) = expected_revision {
            if er != rev {
                return Err(StoreError::InvalidRequest(
                    "embedding source revision changed during pagination".into(),
                ));
            }
        }

        let first_key = after.map(|a| pack_event_key(a.0, 0)).unwrap_or(i64::MIN);
        let sql = format!(
            "SELECT (e.key >> {FAST_KEY_TIE_BITS}) AS order_time_us,
                    o.machine_id, s.provider, o.opaque_source_id, o.source_epoch,
                    e.source_position, e.event_subordinal, e.record_ordinal,
                    e.role, o.object_id AS source_object_id, e.interaction_kind, e.tool_name
             FROM sessions s
             CROSS JOIN events e ON e.sid = s.sid
             CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
             WHERE s.sid = ?1 AND e.key >= ?2
             ORDER BY e.key ASC"
        );

        let want = limit + 1;
        let mut selected: Vec<Map<String, Value>> = Vec::with_capacity(want);
        {
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let mut rows_iter = stmt
                .query_map(params![sid, first_key], |r| {
                    let mut m = Map::new();
                    m.insert("order_time_us".into(), Value::from(r.get::<_, i64>(0)?));
                    m.insert("machine_id".into(), Value::from(r.get::<_, String>(1)?));
                    m.insert("provider".into(), Value::from(r.get::<_, String>(2)?));
                    m.insert(
                        "opaque_source_id".into(),
                        Value::from(r.get::<_, String>(3)?),
                    );
                    m.insert("source_epoch".into(), Value::from(r.get::<_, String>(4)?));
                    m.insert("source_position".into(), Value::from(r.get::<_, i64>(5)?));
                    m.insert("event_subordinal".into(), Value::from(r.get::<_, i64>(6)?));
                    m.insert("record_ordinal".into(), Value::from(r.get::<_, i64>(7)?));
                    m.insert("role".into(), Value::from(r.get::<_, String>(8)?));
                    m.insert(
                        "source_object_id".into(),
                        Value::from(r.get::<_, String>(9)?),
                    );
                    m.insert(
                        "interaction_kind".into(),
                        Value::from(r.get::<_, String>(10)?),
                    );
                    m.insert(
                        "tool_name".into(),
                        r.get::<_, Option<String>>(11)?
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                    Ok(m)
                })
                .map_err(StoreError::from_sqlite)?;

            let tie_key = |m: &Map<String, Value>| {
                (
                    m["machine_id"].as_str().unwrap_or("").to_string(),
                    m["provider"].as_str().unwrap_or("").to_string(),
                    m["opaque_source_id"].as_str().unwrap_or("").to_string(),
                    m["source_epoch"].as_str().unwrap_or("").to_string(),
                    m["source_position"].as_i64().unwrap_or(0),
                    m["event_subordinal"].as_i64().unwrap_or(0),
                    m["record_ordinal"].as_i64().unwrap_or(0),
                )
            };

            let settle = |mut group: Vec<Map<String, Value>>,
                          after: Option<&(i64, String, String, String, String, i64, i64, i64)>|
             -> Vec<Map<String, Value>> {
                group.sort_by_key(|m| tie_key(m));
                if let Some(a) = after {
                    let group_us = group[0]["order_time_us"].as_i64().unwrap_or(0);
                    if group_us == a.0 {
                        let a_tie = (
                            a.1.clone(),
                            a.2.clone(),
                            a.3.clone(),
                            a.4.clone(),
                            a.5,
                            a.6,
                            a.7,
                        );
                        group.retain(|m| tie_key(m) > a_tie);
                    }
                }
                group
            };

            let mut group: Vec<Map<String, Value>> = Vec::new();
            for r in &mut rows_iter {
                let row = r.map_err(StoreError::from_sqlite)?;
                let us = row["order_time_us"].as_i64().unwrap_or(0);
                if !group.is_empty() && group[0]["order_time_us"].as_i64().unwrap_or(0) != us {
                    selected.extend(settle(std::mem::take(&mut group), after));
                    if selected.len() >= want {
                        break;
                    }
                }
                group.push(row);
            }
            if !group.is_empty() && selected.len() < want {
                selected.extend(settle(group, after));
            }
            selected.truncate(want);
        }

        let total_selected = selected.len();
        let page_input: Vec<Map<String, Value>> = selected.into_iter().take(limit).collect();
        let hydration = self
            .hydrator
            .hydrate(page_input, EMBEDDING_SOURCE_PAGE_BYTES, None, false);

        let mut records: Vec<Value> = Vec::with_capacity(hydration.rows.len());
        let mut returned_rows: Vec<Map<String, Value>> = Vec::with_capacity(hydration.rows.len());
        let mut payload_bytes = 0usize;

        for row in hydration.rows {
            let record = json!({
                "timestamp": row["order_time_us"],
                "machine_id": row["machine_id"],
                "provider": row["provider"],
                "opaque_source_id": row["opaque_source_id"],
                "source_epoch": row["source_epoch"],
                "source_position": row["source_position"],
                "event_subordinal": row["event_subordinal"],
                "role": row["role"],
                "content_text": row.get("content_text").cloned().unwrap_or(Value::Null),
                "interaction_kind": row["interaction_kind"],
                "tool_name": row.get("tool_name").cloned().unwrap_or(Value::Null),
                "tool_output_text": row.get("tool_output_text").cloned().unwrap_or(Value::Null),
            });
            let record_bytes = 512 + json_byte_len(&record);
            if !records.is_empty() && payload_bytes + record_bytes > EMBEDDING_SOURCE_PAGE_BYTES {
                break;
            }
            records.push(record);
            returned_rows.push(row);
            payload_bytes += record_bytes;
        }

        if records.is_empty() && total_events > 0 && after.is_none() {
            return Err(StoreError::InvalidRequest(
                "published embedding source event count is inconsistent".into(),
            ));
        }

        let next_cursor = returned_rows.last().map(|last| {
            json!([
                last["order_time_us"],
                last["machine_id"],
                last["provider"],
                last["opaque_source_id"],
                last["source_epoch"],
                last["source_position"],
                last["event_subordinal"],
                last["record_ordinal"],
            ])
        });

        Ok(json!({
            "found": true,
            "generation_id": gen_id,
            "revision": rev.to_string(),
            "owner_id": owner_id,
            "provider": provider,
            "event_count": total_events,
            "records": records,
            "has_more": records.len() < total_selected || !hydration.complete,
            "next_cursor": next_cursor,
        }))
    }

    // -------------------------------------------------------------------------
    // Lexical FTS5 Search (pinned CROSS JOIN + chunked WalkState)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &mut self,
        owner_id: &str,
        device_id: Option<&str>,
        query: &str,
        project: Option<&str>,
        provider: Option<&str>,
        environment: Option<&str>,
        window_start_us: Option<i64>,
        window_end_us: Option<i64>,
        limit: usize,
        include_snippets: bool,
        include_origin_hidden: bool,
        include_test: bool,
        deadline_mono_ns: u64,
    ) -> Result<Value, StoreError> {
        let t_start = monotonic_ns_now();
        let compiled = compile_fts_query(query);
        if compiled.fts_expr.is_empty() {
            return Ok(json!({
                "results": [],
                "search_scope": "published",
                "ranking_scope": "exact",
                "candidates_examined": 0,
                "walk_stop": Value::Null,
                "query_token_count": 0,
                "compiled_token_count": 0,
                "hydration_complete": true,
                "timing": {"admit_ms": 0.0, "sql_ms": 0.0, "active_readers": 1, "queued_readers": 0},
            }));
        }

        let _guard = DeadlineGuard::arm(&self.conn, deadline_mono_ns);
        let (floor_low, ceil_high) = window_key_bounds(window_start_us, window_end_us);
        let remaining_ns = deadline_mono_ns.saturating_sub(t_start) as i64;
        let mut walk = WalkState::new(floor_low, ceil_high, remaining_ns);

        // Pinned CROSS JOIN order so SQLite 3.51 drives from events_fts reverse-rowid walk!
        let sql = format!(
            "WITH candidates AS (
                SELECT events_fts.rowid AS search_event_id, e.sid, bm25(events_fts) AS rank
                FROM events_fts
                CROSS JOIN events e ON e.key = events_fts.rowid
                CROSS JOIN sessions s ON s.sid = e.sid
                CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
                WHERE events_fts MATCH ?1 AND s.owner_id = ?2
                  AND (?3 IS NULL OR COALESCE(s.device_id, o.machine_id) = ?3)
                  AND (?4 = 1 OR COALESCE(s.hidden_from_default_timeline, 0) = 0
                       OR (?5 = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
                  AND COALESCE(s.user_hidden_from_timeline, 0) = 0
                  AND COALESCE(s.tombstoned, 0) = 0
                  AND (?6 IS NULL OR s.project = ?6)
                  AND (?7 IS NULL OR s.provider = ?7)
                  AND (?8 IS NULL OR s.environment = ?8)
                  AND {SEARCHABLE_INTERACTION_SQL}
                  AND events_fts.rowid >= ?9 AND events_fts.rowid < ?10
                ORDER BY events_fts.rowid DESC
                LIMIT ?11
            ), session_best AS (
                SELECT search_event_id, rank,
                       ROW_NUMBER() OVER (PARTITION BY sid ORDER BY rank ASC, search_event_id DESC) AS session_rank
                FROM candidates
            ), top AS (
                SELECT search_event_id, rank, (SELECT COUNT(*) FROM candidates) AS candidate_count,
                       (SELECT MIN(search_event_id) FROM candidates) AS walk_floor
                FROM session_best
                WHERE session_rank = 1
                ORDER BY rank ASC, search_event_id DESC
                LIMIT ?12
            )
            SELECT t.search_event_id, s.session_id, s.generation_id, o.object_id AS source_object_id,
                   e.record_ordinal, e.event_id, (e.key >> {FAST_KEY_TIE_BITS}) AS order_time_us,
                   COALESCE(s.device_id, o.machine_id) AS device_id,
                   e.role, e.tool_name,
                   s.project, s.provider, s.environment, s.cwd, s.git_repo, s.started_at,
                   s.user_messages, s.assistant_messages, s.tool_calls, s.is_sidechain,
                   s.origin_kind, s.indexed_through, s.event_count,
                   t.rank, t.candidate_count, t.walk_floor
            FROM top t
            JOIN events e ON e.key = t.search_event_id
            JOIN sessions s ON s.sid = e.sid
            JOIN objects o ON o.oid = e.oid
            ORDER BY t.rank ASC"
        );

        let mut best: HashMap<String, (f64, i64, Map<String, Value>)> = HashMap::new();
        let mut sql_ns: u64 = 0;

        loop {
            let chunk_limit = walk.next_chunk_limit();
            if chunk_limit == 0 {
                break;
            }
            let t_sql = monotonic_ns_now();
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let mut chunk_candidates = 0usize;
            let mut walk_floor: Option<i64> = None;

            let rows = stmt
                .query_map(
                    params![
                        &compiled.fts_expr,
                        owner_id,
                        device_id,
                        if include_origin_hidden { 1i64 } else { 0i64 },
                        if include_test { 1i64 } else { 0i64 },
                        project,
                        provider,
                        environment,
                        walk.floor_low,
                        walk.cursor_high,
                        chunk_limit as i64,
                        limit as i64,
                    ],
                    |r| {
                        let search_event_id: i64 = r.get(0)?;
                        let session_id: String = r.get(1)?;
                        let rank: f64 = r.get(23)?;
                        let cand_count: i64 = r.get(24)?;
                        let floor: Option<i64> = r.get(25)?;

                        let mut m = Map::new();
                        m.insert("search_event_id".into(), Value::from(search_event_id));
                        m.insert("session_id".into(), Value::from(session_id.clone()));
                        m.insert("generation_id".into(), Value::from(r.get::<_, String>(2)?));
                        m.insert(
                            "source_object_id".into(),
                            Value::from(r.get::<_, String>(3)?),
                        );
                        m.insert("record_ordinal".into(), Value::from(r.get::<_, i64>(4)?));
                        m.insert("event_id".into(), Value::from(r.get::<_, String>(5)?));
                        m.insert("order_time_us".into(), Value::from(r.get::<_, i64>(6)?));
                        m.insert(
                            "device_id".into(),
                            r.get::<_, Option<String>>(7)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert("role".into(), Value::from(r.get::<_, String>(8)?));
                        m.insert(
                            "tool_name".into(),
                            r.get::<_, Option<String>>(9)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert("content_snippet".into(), Value::Null);
                        m.insert("tool_output_snippet".into(), Value::Null);
                        m.insert(
                            "project".into(),
                            r.get::<_, Option<String>>(10)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert("provider".into(), Value::from(r.get::<_, String>(11)?));
                        m.insert("environment".into(), Value::from(r.get::<_, String>(12)?));
                        m.insert(
                            "cwd".into(),
                            r.get::<_, Option<String>>(13)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert(
                            "git_repo".into(),
                            r.get::<_, Option<String>>(14)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert("started_at".into(), Value::from(r.get::<_, String>(15)?));
                        m.insert("user_messages".into(), Value::from(r.get::<_, i64>(16)?));
                        m.insert(
                            "assistant_messages".into(),
                            Value::from(r.get::<_, i64>(17)?),
                        );
                        m.insert("tool_calls".into(), Value::from(r.get::<_, i64>(18)?));
                        m.insert(
                            "is_sidechain".into(),
                            Value::from(r.get::<_, i64>(19)? != 0),
                        );
                        m.insert(
                            "origin_kind".into(),
                            r.get::<_, Option<String>>(20)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert(
                            "indexed_through".into(),
                            Value::from(r.get::<_, i64>(21)?.to_string()),
                        );
                        m.insert("event_count".into(), Value::from(r.get::<_, i64>(22)?));
                        m.insert("rank".into(), Value::from(rank));
                        Ok((
                            session_id,
                            rank,
                            search_event_id,
                            cand_count as usize,
                            floor,
                            m,
                        ))
                    },
                )
                .map_err(StoreError::from_sqlite)?;

            for row in rows {
                let (sid_str, rank, ev_id, cand_count, floor, payload) =
                    row.map_err(StoreError::from_sqlite)?;
                chunk_candidates = cand_count;
                walk_floor = floor;
                merge_session_best(&mut best, sid_str, rank, ev_id, payload);
            }
            sql_ns += monotonic_ns_now().saturating_sub(t_sql);

            let elapsed_ns = monotonic_ns_now().saturating_sub(t_start) as i64;
            if !walk.absorb_chunk(chunk_candidates, chunk_limit, walk_floor, elapsed_ns) {
                break;
            }
        }

        let mut ranked: Vec<(f64, i64, Map<String, Value>)> = best.into_values().collect();
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        ranked.truncate(limit);
        let mut results: Vec<Map<String, Value>> = ranked.into_iter().map(|(_, _, m)| m).collect();

        let mut hydration_complete = true;
        if include_snippets && !results.is_empty() {
            let hydrated = self.hydrator.hydrate(results, 1usize << 50, None, false);
            hydration_complete = hydrated.complete;
            let mut excerpt_bytes = 0usize;
            results = hydrated
                .rows
                .into_iter()
                .map(|mut r| {
                    let mut content_snip = r
                        .get("content_text")
                        .and_then(Value::as_str)
                        .and_then(|s| query_excerpt(s, query, 24));
                    let mut tool_snip = r
                        .get("tool_output_text")
                        .and_then(Value::as_str)
                        .and_then(|s| query_excerpt(s, query, 24))
                        .or_else(|| {
                            r.get("tool_input_text")
                                .and_then(Value::as_str)
                                .and_then(|s| query_excerpt(s, query, 24))
                        });
                    let sz = content_snip.as_ref().map_or(0, String::len)
                        + tool_snip.as_ref().map_or(0, String::len);
                    if excerpt_bytes + sz > 4 * 1024 * 1024 {
                        content_snip = None;
                        tool_snip = None;
                        hydration_complete = false;
                    } else {
                        excerpt_bytes += sz;
                    }
                    r.remove("content_text");
                    r.remove("tool_input_text");
                    r.remove("tool_output_text");
                    r.insert(
                        "content_snippet".into(),
                        content_snip.map(Value::String).unwrap_or(Value::Null),
                    );
                    r.insert(
                        "tool_output_snippet".into(),
                        tool_snip.map(Value::String).unwrap_or(Value::Null),
                    );
                    r
                })
                .collect();
        }

        let walk_stop_val = if walk.walk_stop == "exhausted" {
            Value::Null
        } else {
            Value::String(walk.walk_stop.to_string())
        };
        Ok(json!({
            "results": results,
            "search_scope": "published",
            "ranking_scope": walk.ranking_scope(),
            "candidates_examined": walk.examined,
            "walk_stop": walk_stop_val,
            "query_token_count": compiled.query_token_count,
            "compiled_token_count": compiled.compiled_token_count,
            "hydration_complete": hydration_complete,
            "timing": {
                "admit_ms": 0.0,
                "sql_ms": (sql_ns as f64) / 1_000_000.0,
                "active_readers": 1,
                "queued_readers": 0,
            },
        }))
    }

    // -------------------------------------------------------------------------
    // Recall Context
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn recall_context(
        &mut self,
        owner_id: &str,
        session_id: &str,
        generation_id: &str,
        search_event_id: Option<i64>,
        start_order_time_us: Option<i64>,
        before_turns: usize,
        after_turns: usize,
        max_content_bytes: usize,
        preview_query: Option<&str>,
        deadline_mono_ns: u64,
    ) -> Result<Value, StoreError> {
        let _guard = DeadlineGuard::arm(&self.conn, deadline_mono_ns);
        // A lexical card previews the matching record itself, including tool hits.
        // Only the final ranked lexical hits pay for an object read. Expansion
        // and semantic hits still use the ordinary conversation window below.
        if let (Some(key), Some(query), 0, 0) =
            (search_event_id, preview_query, before_turns, after_turns)
        {
            let sql = format!(
                "SELECT o.object_id, e.record_ordinal, e.role, e.tool_name, s.event_count
                 FROM events e
                 CROSS JOIN sessions s ON s.sid = e.sid
                 CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
                 WHERE e.key = ?1 AND s.session_id = ?2 AND s.generation_id = ?3 AND s.owner_id = ?4
                   AND {SEARCHABLE_INTERACTION_SQL}"
            );
            let hit = self
                .conn
                .prepare_cached(&sql)?
                .query_row(params![key, session_id, generation_id, owner_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, usize>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                })
                .optional()
                .map_err(StoreError::from_sqlite)?;
            let Some((object, ordinal, role, tool_name, total)) = hit else {
                return Ok(
                    json!({"evidence_status":"unavailable","evidence_reason":"hit_not_published","context":[]}),
                );
            };
            let snippet = self.hydrator.recall_preview(&object, ordinal, query);
            return Ok(json!({
                "anchor_event_id": key,
                "total_events": total,
                "context": [{"search_event_id": key, "content_text": snippet, "role": role, "tool_name": tool_name}],
                "evidence_status": if snippet.is_some() { "complete" } else { "unavailable" },
                "evidence_reason": if snippet.is_some() { None } else { Some("search_evidence_unavailable") }
            }));
        }
        let clean_pred = format!("e.role IN ('user', 'assistant') AND e.tool_name IS NULL AND {SEARCHABLE_INTERACTION_SQL}");

        let target: Option<(i64, i64, i64)> = if let Some(ev_id) = search_event_id {
            let sql = format!(
                "WITH hit AS (
                    SELECT e.sid, e.key, s.generation_id, s.event_count, s.indexed_through
                    FROM events e
                    CROSS JOIN sessions s ON s.sid = e.sid
                    CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
                    WHERE e.key = ?1 AND s.session_id = ?2 AND s.generation_id = ?3 AND s.owner_id = ?4
                )
                SELECT e.key, (e.key >> {FAST_KEY_TIE_BITS}), hit.event_count
                FROM hit
                CROSS JOIN events e ON e.sid = hit.sid AND e.key >= hit.key
                CROSS JOIN objects o ON o.oid = e.oid AND o.generation_id = hit.generation_id
                   AND o.added_revision <= hit.indexed_through
                   AND (o.removed_revision IS NULL OR o.removed_revision > hit.indexed_through)
                WHERE {clean_pred}
                ORDER BY e.key ASC
                LIMIT 1"
            );
            self.conn
                .prepare_cached(&sql)?
                .query_row(params![ev_id, session_id, generation_id, owner_id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .optional()
                .map_err(StoreError::from_sqlite)?
        } else {
            let start_key = pack_event_key(start_order_time_us.unwrap_or(0), 0);
            let sql = format!(
                "SELECT e.key, (e.key >> {FAST_KEY_TIE_BITS}), s.event_count
                 FROM sessions s
                 CROSS JOIN events e ON e.sid = s.sid
                 CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
                 WHERE s.session_id = ?1 AND s.generation_id = ?2 AND s.owner_id = ?3
                   AND e.key >= ?4
                   AND {clean_pred}
                 ORDER BY e.key ASC
                 LIMIT 1"
            );
            self.conn
                .prepare_cached(&sql)?
                .query_row(
                    params![session_id, generation_id, owner_id, start_key],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(StoreError::from_sqlite)?
        };

        let Some((anchor_key, _anchor_time_us, event_count)) = target else {
            return Ok(json!({
                "evidence_status": "unavailable",
                "evidence_reason": "hit_not_published",
                "context": [],
                "total_events": 0,
                "timing": {
                    "admit_ms": 0.0,
                    "sql_ms": 0.0,
                    "active_readers": 1,
                    "queued_readers": 0,
                },
            }));
        };

        let before_sql = format!(
            "SELECT e.key, e.event_id, o.object_id, e.record_ordinal,
                    (e.key >> {FAST_KEY_TIE_BITS}), e.role, e.tool_name
             FROM sessions s
             CROSS JOIN events e ON e.sid = s.sid
             CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
             WHERE s.session_id = ?1 AND s.generation_id = ?2 AND s.owner_id = ?3
               AND {clean_pred} AND e.key <= ?4
             ORDER BY e.key DESC
             LIMIT ?5"
        );
        let after_sql = format!(
            "SELECT e.key, e.event_id, o.object_id, e.record_ordinal,
                    (e.key >> {FAST_KEY_TIE_BITS}), e.role, e.tool_name
             FROM sessions s
             CROSS JOIN events e ON e.sid = s.sid
             CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
             WHERE s.session_id = ?1 AND s.generation_id = ?2 AND s.owner_id = ?3
               AND {clean_pred} AND e.key > ?4
             ORDER BY e.key ASC
             LIMIT ?5"
        );

        let fetch_rows = |sql: &str, lim: usize| -> Result<Vec<Map<String, Value>>, StoreError> {
            let mut stmt = self.conn.prepare_cached(sql)?;
            let mut out = Vec::new();
            let rows = stmt
                .query_map(
                    params![session_id, generation_id, owner_id, anchor_key, lim as i64],
                    |r| {
                        let mut m = Map::new();
                        m.insert("search_event_id".into(), Value::from(r.get::<_, i64>(0)?));
                        m.insert("event_id".into(), Value::from(r.get::<_, String>(1)?));
                        m.insert(
                            "source_object_id".into(),
                            Value::from(r.get::<_, String>(2)?),
                        );
                        m.insert("record_ordinal".into(), Value::from(r.get::<_, i64>(3)?));
                        m.insert("order_time_us".into(), Value::from(r.get::<_, i64>(4)?));
                        m.insert("role".into(), Value::from(r.get::<_, String>(5)?));
                        m.insert(
                            "tool_name".into(),
                            r.get::<_, Option<String>>(6)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        Ok(m)
                    },
                )
                .map_err(StoreError::from_sqlite)?;
            for r in rows {
                out.push(r.map_err(StoreError::from_sqlite)?);
            }
            Ok(out)
        };

        let mut before = fetch_rows(&before_sql, before_turns + 1)?;
        before.reverse();
        let after = fetch_rows(&after_sql, after_turns)?;
        before.extend(after);

        let hydrated =
            self.hydrator
                .hydrate(before, 2 * 1024 * 1024, Some(max_content_bytes), false);
        let mut turns = Vec::new();
        let mut any_truncated = false;
        let mut anchor_seen = false;

        for row in hydrated.rows {
            let Some(content) = row.get("content_text").and_then(Value::as_str) else {
                continue;
            };
            let (returned, truncated, full_bytes) = if let Some(orig_full) =
                row.get("content_text_full_bytes").and_then(Value::as_u64)
            {
                if (orig_full as usize) > content.len() {
                    let (r, _, _) = truncate_utf8_with_recall_marker(content, max_content_bytes);
                    (r, true, orig_full as usize)
                } else {
                    truncate_utf8_with_recall_marker(content, max_content_bytes)
                }
            } else {
                truncate_utf8_with_recall_marker(content, max_content_bytes)
            };
            let mut item = Map::new();
            for k in [
                "search_event_id",
                "event_id",
                "source_object_id",
                "record_ordinal",
                "order_time_us",
                "role",
                "tool_name",
            ] {
                if let Some(v) = row.get(k) {
                    item.insert(k.into(), v.clone());
                }
            }
            if item.get("search_event_id").and_then(Value::as_i64) == Some(anchor_key) {
                anchor_seen = true;
            }
            item.insert("content_text".into(), Value::String(returned));
            if truncated {
                item.insert("content_text_truncated".into(), Value::Bool(true));
                item.insert("content_text_full_bytes".into(), Value::from(full_bytes));
                any_truncated = true;
            }
            turns.push(Value::Object(item));
        }

        if !anchor_seen {
            return Ok(json!({
                "evidence_status": "unavailable",
                "evidence_reason": "anchor_not_expandable",
                "context": [],
                "total_events": event_count,
                "timing": {
                    "admit_ms": 0.0,
                    "sql_ms": 0.0,
                    "active_readers": 1,
                    "queued_readers": 0,
                },
            }));
        }
        let partial = any_truncated || !hydrated.complete;
        Ok(json!({
            "evidence_status": if partial { "partial" } else { "complete" },
            "evidence_reason": if partial { Value::String("evidence_byte_budget_applied".into()) } else { Value::Null },
            "anchor_event_id": anchor_key,
            "context": turns,
            "total_events": event_count,
            "timing": {
                "admit_ms": 0.0,
                "sql_ms": 0.0,
                "active_readers": 1,
                "queued_readers": 0,
            },
        }))
    }

    // -------------------------------------------------------------------------
    // Worklog Day & Snapshot (single-pass byte counting -> 5-10x faster than Python)
    // -------------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn worklog_day(
        &mut self,
        owner_id: &str,
        window_start_us: i64,
        window_end_us: i64,
        include_test: bool,
        section: &str,
        snapshot_id: Option<&str>,
        offset: usize,
        limit: usize,
        deadline_mono_ns: u64,
    ) -> Result<Value, StoreError> {
        let now = Instant::now();
        self.worklog_snapshots.retain(|_, s| s.expires_at > now);

        let snap_id = match snapshot_id {
            Some(id) => {
                let snap =
                    self.worklog_snapshots
                        .get(id)
                        .ok_or_else(|| StoreError::WorklogSnapshot {
                            code: "stale_snapshot",
                            message: "worklog snapshot expired or unknown".into(),
                        })?;
                if snap.owner_id != owner_id
                    || snap.window_start_us != window_start_us
                    || snap.window_end_us != window_end_us
                    || snap.include_test != include_test
                {
                    return Err(StoreError::WorklogSnapshot {
                        code: "invalid_snapshot",
                        message: "worklog snapshot does not match window".into(),
                    });
                }
                id.to_string()
            }
            None => {
                if self.worklog_snapshots.len() >= WORKLOG_SNAPSHOT_LIMIT {
                    return Err(StoreError::WorklogSnapshot {
                        code: "snapshot_capacity",
                        message: "worklog snapshot capacity reached".into(),
                    });
                }
                let snap = self.build_worklog_snapshot(
                    owner_id,
                    window_start_us,
                    window_end_us,
                    include_test,
                    deadline_mono_ns,
                )?;
                let id = Uuid::new_v4().to_string();
                self.worklog_snapshots.insert(id.clone(), snap);
                id
            }
        };

        if section == "events"
            && self
                .worklog_snapshots
                .get(&snap_id)
                .unwrap()
                .events
                .is_none()
        {
            let (own, ws, we, inc, used_bytes) = {
                let s = self.worklog_snapshots.get(&snap_id).unwrap();
                (
                    s.owner_id.clone(),
                    s.window_start_us,
                    s.window_end_us,
                    s.include_test,
                    s.total_session_bytes,
                )
            };
            let evs = self.load_worklog_events(&own, ws, we, inc, used_bytes, deadline_mono_ns)?;
            self.worklog_snapshots.get_mut(&snap_id).unwrap().events = Some(evs);
        }

        let snap = self.worklog_snapshots.get(&snap_id).unwrap();
        let list: &[(Value, usize)] = if section == "sessions" {
            &snap.sessions
        } else {
            snap.events.as_deref().unwrap_or(&[])
        };
        if offset > list.len() {
            return Err(StoreError::WorklogSnapshot {
                code: "invalid_snapshot",
                message: "worklog snapshot offset is invalid".into(),
            });
        }

        let mut page_items = Vec::new();
        let mut page_bytes = 0usize;
        for (item, item_bytes) in list.iter().skip(offset).take(limit) {
            if page_bytes + *item_bytes > WORKLOG_PAGE_BYTES {
                if page_items.is_empty() {
                    return Err(StoreError::RecordTooLarge(
                        "one normalized worklog record exceeds the RPC page budget".into(),
                    ));
                }
                break;
            }
            page_items.push(item.clone());
            page_bytes += *item_bytes;
        }
        let next_offset = offset + page_items.len();
        let has_more = next_offset < list.len();
        let total_events = snap.events.as_ref().map_or(0, Vec::len);

        Ok(json!({
            "snapshot_id": snap_id,
            "section": section,
            "items": page_items,
            "has_more": has_more,
            "next_offset": if has_more { Value::from(next_offset) } else { Value::Null },
            "page_bytes": page_bytes,
            "total_sessions": snap.sessions.len(),
            "total_events": total_events,
        }))
    }

    pub fn release_worklog_snapshot(&mut self, snapshot_id: &str, owner_id: &str) -> Value {
        let released = match self.worklog_snapshots.get(snapshot_id) {
            Some(s) if s.owner_id == owner_id => {
                self.worklog_snapshots.remove(snapshot_id);
                true
            }
            _ => false,
        };
        json!({"released": released})
    }

    fn build_worklog_snapshot(
        &mut self,
        owner_id: &str,
        window_start_us: i64,
        window_end_us: i64,
        include_test: bool,
        deadline_mono_ns: u64,
    ) -> Result<WorklogSnapshot, StoreError> {
        let _guard = DeadlineGuard::arm(&self.conn, deadline_mono_ns);
        let low_key = pack_event_key(window_start_us, 0);
        let high_key = pack_event_key(window_end_us, 0);

        let worklog_msg_sql = format!(
            "e.role IN ('user', 'assistant') AND {SEARCHABLE_INTERACTION_SQL} AND (e.role != 'user' OR {ELIGIBLE_USER_EVENT_SQL})"
        );
        let sessions_sql = format!(
            "SELECT s.session_id, s.provider, s.project, s.environment, s.device_id,
                    s.cwd, s.git_repo, s.started_at, s.origin_kind,
                    s.user_messages, s.assistant_messages, s.tool_calls, s.is_sidechain,
                    s.indexed_through,
                    MIN(e.key >> {FAST_KEY_TIE_BITS}) AS first_event_us,
                    MAX(e.key >> {FAST_KEY_TIE_BITS}) AS last_event_us,
                    MIN(CASE WHEN {worklog_msg_sql} THEN e.key >> {FAST_KEY_TIE_BITS} ELSE NULL END) AS first_message_us,
                    SUM(CASE WHEN {worklog_msg_sql} THEN 1 ELSE 0 END) AS message_count,
                    COUNT(*) AS day_event_count,
                    SUM(CASE WHEN e.role = 'user' AND {ELIGIBLE_USER_EVENT_SQL} THEN 1 ELSE 0 END) AS window_user_messages
             FROM events e
             CROSS JOIN sessions s ON s.sid = e.sid
             CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
             WHERE e.key >= ?1 AND e.key < ?2
               AND s.owner_id = ?3
               AND (?4 = 1 OR s.environment NOT IN ('test', 'e2e'))
               AND (COALESCE(s.hidden_from_default_timeline, 0) = 0 OR (?4 = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
               AND COALESCE(s.user_hidden_from_timeline, 0) = 0
               AND COALESCE(s.tombstoned, 0) = 0
             GROUP BY s.sid
             ORDER BY COALESCE(first_message_us, first_event_us) ASC, s.started_at ASC, s.session_id ASC"
        );

        let mut sessions = Vec::new();
        let mut total_bytes = 0usize;
        {
            let mut stmt = self.conn.prepare_cached(&sessions_sql)?;
            let rows = stmt
                .query_map(
                    params![
                        low_key,
                        high_key,
                        owner_id,
                        if include_test { 1i64 } else { 0i64 }
                    ],
                    |r| {
                        let first_event_us = r.get::<_, i64>(14)?;
                        let last_event_us = r.get::<_, i64>(15)?;
                        let first_message_us = r.get::<_, Option<i64>>(16)?;
                        let first_order_us = first_message_us.unwrap_or(first_event_us);
                        let day_event_count = r.get::<_, i64>(18)?;
                        Ok(json!({
                            "session_id": r.get::<_, String>(0)?,
                            "provider": r.get::<_, String>(1)?,
                            "project": r.get::<_, Option<String>>(2)?,
                            "environment": r.get::<_, String>(3)?,
                            "device_id": r.get::<_, Option<String>>(4)?,
                            "cwd": r.get::<_, Option<String>>(5)?,
                            "git_repo": r.get::<_, Option<String>>(6)?,
                            "started_at": r.get::<_, String>(7)?,
                            "origin_kind": r.get::<_, Option<String>>(8)?,
                            "user_messages": r.get::<_, i64>(9)?,
                            "assistant_messages": r.get::<_, i64>(10)?,
                            "tool_calls": r.get::<_, i64>(11)?,
                            "is_sidechain": r.get::<_, i64>(12)? != 0,
                            "indexed_through": r.get::<_, i64>(13)?.to_string(),
                            "first_event_us": first_event_us,
                            "last_event_us": last_event_us,
                            "first_message_us": first_message_us,
                            "message_count": r.get::<_, i64>(17)?,
                            "day_event_count": day_event_count,
                            "first_order_us": first_order_us,
                            "last_order_us": last_event_us,
                            "window_event_count": day_event_count,
                            "window_user_messages": r.get::<_, i64>(19)?,
                        }))
                    },
                )
                .map_err(StoreError::from_sqlite)?;
            for row in rows {
                let v = row.map_err(StoreError::from_sqlite)?;
                let sz = json_byte_len(&v);
                total_bytes += sz;
                sessions.push((v, sz));
            }
        }

        Ok(WorklogSnapshot {
            owner_id: owner_id.to_string(),
            window_start_us,
            window_end_us,
            include_test,
            sessions,
            events: None,
            total_session_bytes: total_bytes,
            expires_at: Instant::now()
                + std::time::Duration::from_secs_f64(WORKLOG_SNAPSHOT_TTL_SECONDS),
        })
    }

    fn load_worklog_events(
        &mut self,
        owner_id: &str,
        window_start_us: i64,
        window_end_us: i64,
        include_test: bool,
        mut total_bytes: usize,
        deadline_mono_ns: u64,
    ) -> Result<Vec<(Value, usize)>, StoreError> {
        let _guard = DeadlineGuard::arm(&self.conn, deadline_mono_ns);
        let low_key = pack_event_key(window_start_us, 0);
        let high_key = pack_event_key(window_end_us, 0);
        let events_sql = format!(
            "SELECT e.key, s.session_id, o.object_id, e.record_ordinal, e.event_id,
                    (e.key >> {FAST_KEY_TIE_BITS}) AS order_time_us,
                    e.role, e.tool_name, e.interaction_kind
             FROM events e
             CROSS JOIN sessions s ON s.sid = e.sid
             CROSS JOIN objects o ON {EVENT_IS_PUBLISHED}
             WHERE e.key >= ?1 AND e.key < ?2
               AND s.owner_id = ?3
               AND (COALESCE(s.hidden_from_default_timeline, 0) = 0 OR (?4 = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
               AND COALESCE(s.user_hidden_from_timeline, 0) = 0
               AND COALESCE(s.tombstoned, 0) = 0
               AND {SEARCHABLE_INTERACTION_SQL}
             ORDER BY e.key ASC"
        );
        let mut raw_events = Vec::new();
        {
            let mut stmt = self.conn.prepare_cached(&events_sql)?;
            let rows = stmt
                .query_map(
                    params![
                        low_key,
                        high_key,
                        owner_id,
                        if include_test { 1i64 } else { 0i64 }
                    ],
                    |r| {
                        let mut m = Map::new();
                        m.insert("search_event_id".into(), Value::from(r.get::<_, i64>(0)?));
                        m.insert("session_id".into(), Value::from(r.get::<_, String>(1)?));
                        m.insert(
                            "source_object_id".into(),
                            Value::from(r.get::<_, String>(2)?),
                        );
                        m.insert("record_ordinal".into(), Value::from(r.get::<_, i64>(3)?));
                        m.insert("event_id".into(), Value::from(r.get::<_, String>(4)?));
                        m.insert("order_time_us".into(), Value::from(r.get::<_, i64>(5)?));
                        m.insert("role".into(), Value::from(r.get::<_, String>(6)?));
                        m.insert(
                            "tool_name".into(),
                            r.get::<_, Option<String>>(7)?
                                .map(Value::String)
                                .unwrap_or(Value::Null),
                        );
                        m.insert(
                            "interaction_kind".into(),
                            Value::from(r.get::<_, String>(8)?),
                        );
                        Ok(m)
                    },
                )
                .map_err(StoreError::from_sqlite)?;
            for row in rows {
                raw_events.push(row.map_err(StoreError::from_sqlite)?);
            }
        }

        let hydrated = self
            .hydrator
            .hydrate(raw_events, WORKLOG_SNAPSHOT_BYTES, None, false);
        let mut events = Vec::with_capacity(hydrated.rows.len());
        for mut row in hydrated.rows {
            if let Some(s) = row.get("content_text").and_then(Value::as_str) {
                let bounded = bounded_worklog_content(s);
                row.insert("content_text".into(), Value::String(bounded));
            }
            let v = Value::Object(row);
            let sz = json_byte_len(&v);
            if total_bytes + sz > WORKLOG_SNAPSHOT_BYTES {
                break;
            }
            total_bytes += sz;
            events.push((v, sz));
        }
        Ok(events)
    }

    // -------------------------------------------------------------------------
    // Session Visibility / Origin / Deletion
    // -------------------------------------------------------------------------

    pub fn reclassify_session_origin(
        &mut self,
        session_id: &str,
        origin_kind: &str,
        observed_at: Option<&str>,
        source_commit_seq: i64,
    ) -> Result<Value, StoreError> {
        let now = observed_at
            .map(str::to_string)
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<Value, rusqlite::Error> {
            let cur_seq: Option<i64> = self
                .conn
                .prepare_cached("SELECT source_commit_seq FROM sessions WHERE session_id = ?1")?
                .query_row(params![session_id], |r| r.get(0))
                .optional()?;
            let stale = cur_seq.is_some_and(|s| s > source_commit_seq);
            let mut rows_changed = 0usize;
            if !stale {
                rows_changed += self.conn.execute(
                    "UPDATE sessions
                     SET hidden_from_default_timeline = 1,
                         test_scope_visible = 0,
                         source_commit_seq = MAX(source_commit_seq, ?1)
                     WHERE session_id = ?2
                       AND source_commit_seq <= ?1
                       AND (COALESCE(hidden_from_default_timeline, 0) != 1
                            OR COALESCE(test_scope_visible, 0) != 0
                            OR source_commit_seq < ?1)",
                    params![source_commit_seq, session_id],
                )?;
            }
            rows_changed += self.conn.execute(
                "UPDATE sessions
                 SET origin_kind = ?1
                 WHERE session_id = ?2
                   AND source_commit_seq <= ?3
                   AND COALESCE(origin_kind, '') != ?1",
                params![origin_kind, session_id, source_commit_seq],
            )?;
            Ok(json!({
                "reclassified": !stale,
                "rows_changed": rows_changed,
                "stale_source_commit_seq": stale,
                "observed_at": now,
            }))
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(StoreError::Sqlite(err))
            }
        }
    }

    pub fn reconcile_session_visibility(
        &mut self,
        session_id: &str,
        system_hidden: bool,
        test_scope_visible: bool,
        user_hidden_from_timeline: bool,
        source_commit_seq: i64,
    ) -> Result<Value, StoreError> {
        let changed = self.conn.execute(
            "UPDATE sessions
             SET hidden_from_default_timeline = ?1,
                 test_scope_visible = ?2,
                 user_hidden_from_timeline = ?3,
                 source_commit_seq = MAX(source_commit_seq, ?4)
             WHERE session_id = ?5 AND ?4 >= source_commit_seq",
            params![
                if system_hidden { 1i64 } else { 0i64 },
                if test_scope_visible { 1i64 } else { 0i64 },
                if user_hidden_from_timeline {
                    1i64
                } else {
                    0i64
                },
                source_commit_seq,
                session_id,
            ],
        )?;
        Ok(json!({"session_id": session_id, "changed": changed > 0}))
    }

    pub fn delete_session(&mut self, session_id: &str) -> Result<Value, StoreError> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let res = (|| -> Result<bool, rusqlite::Error> {
            let sid: Option<i64> = self
                .conn
                .prepare_cached("SELECT sid FROM sessions WHERE session_id = ?1")?
                .query_row(params![session_id], |r| r.get(0))
                .optional()?;
            let Some(sid) = sid else {
                return Ok(false);
            };
            self.conn.execute(
                "DELETE FROM events_fts WHERE rowid IN (SELECT key FROM events WHERE sid = ?1)",
                params![sid],
            )?;
            self.conn
                .execute("DELETE FROM events WHERE sid = ?1", params![sid])?;
            self.conn
                .execute("DELETE FROM objects WHERE sid = ?1", params![sid])?;
            self.conn.execute(
                "DELETE FROM episode_embeddings WHERE session_id = ?1",
                params![session_id],
            )?;
            self.conn.execute(
                "DELETE FROM embedding_publications WHERE session_id = ?1",
                params![session_id],
            )?;
            let n = self
                .conn
                .execute("DELETE FROM sessions WHERE sid = ?1", params![sid])?;
            Ok(n > 0)
        })();
        match res {
            Ok(changed) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(json!({"session_id": session_id, "changed": changed}))
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(StoreError::Sqlite(err))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::open_writer_database;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    use std::sync::{Arc, Mutex};

    #[test]
    fn coverage_uses_only_the_owner_index_without_sorting() {
        let dir = std::env::temp_dir().join(format!("searchd-coverage-{}", uuid::Uuid::new_v4()));
        let db = dir.join("search.db");
        let conn = open_writer_database(&db).unwrap();
        for query in [COVERAGE_RANGE, COVERAGE_PROVIDERS] {
            let mut plan = conn.prepare(&format!("EXPLAIN QUERY PLAN {query}")).unwrap();
            let steps: Vec<String> = plan
                .query_map(["1"], |r| r.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                steps.iter().any(|s| s.contains("COVERING INDEX"))
                    && !steps.iter().any(|s| s.contains("TEMP B-TREE")),
                "{query}: {steps:?}"
            );
        }
        drop(conn);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The supervisor pings every 5 s (every 0.25 s while searchd boots) and both
    /// projectors ping to check their store binding, so ping must stay a constant-cost
    /// read. A `COUNT(*) FROM events` here cost about 250 ms per ping on a 9.1M-row
    /// store, the largest share of searchd's CPU after a restart.
    #[test]
    fn ping_reads_only_the_meta_row_and_the_sessions_table() {
        let dir = std::env::temp_dir().join(format!("searchd-ping-{}", uuid::Uuid::new_v4()));
        let store = SearchStore::new(
            open_writer_database(&dir.join("search.db")).expect("open"),
            dir.join("objects-v2"),
        );
        let tables: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&tables);
        store
            .conn
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = ctx.action {
                    seen.lock().unwrap().push(table_name.to_string());
                }
                Authorization::Allow
            }))
            .expect("authorizer");
        let ping = store.ping().expect("ping");
        store
            .conn
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .expect("clear authorizer");
        let mut read: Vec<String> = tables.lock().unwrap().clone();
        read.sort();
        read.dedup();
        assert_eq!(
            read,
            vec!["search_meta".to_string(), "sessions".to_string()]
        );
        assert_eq!(ping["published_sessions"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
