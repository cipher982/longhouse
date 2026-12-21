//! Imperative SQLite read-only shell for `longhouse-catalogd --reader`.
//!
//! Opens `longhouse-live.db` strictly read-only (`SQLITE_OPEN_READ_ONLY`,
//! `PRAGMA query_only = ON`, never creates/migrates/checkpoints). Every
//! multi-query read runs inside an explicit `BEGIN` ... `ROLLBACK` snapshot
//! with a `CLOCK_MONOTONIC` SQLite progress handler enforcing request deadlines.

use chrono::{DateTime, Duration, Utc};
use longhouse_catalog_core::health::{
    compute_churn_health, compute_telemetry_summary, compute_unserved_render_health, ChurnDayRow,
    ChurnSourceRow, StuckProjectorRow, TelemetryCounters, UnservedRenderRow,
    UNSERVED_RENDER_AFTER_SECS,
};
use longhouse_catalog_core::paging::{
    page_rebuild_rows, select_rebuild_render_rows, slice_render_object_ids,
    RebuildRenderCandidateRow, MAX_REBUILD_PAGE_ROWS, REBUILD_INPUT_SECTIONS,
};
use longhouse_catalog_core::schema_fence::ObservedCatalogMeta;
use longhouse_catalog_core::time::{
    encode_sqlite_datetime, format_python_utc_iso, format_sqlite_naive_utc, parse_sqlite_utc,
};
use longhouse_catalog_core::title::{
    project_title_candidates, TitleCandidateRow, LIVE_CONSOLE_TITLE_WINDOW_SECS,
};
use longhouse_catalog_core::validation::RawManifestCursor;
use longhouse_core::catalog_rpc::monotonic_ns_now;
use rusqlite::{params, params_from_iter, Connection, OpenFlags, OptionalExtension, ToSql};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;
use uuid::Uuid;

use crate::dto::{
    raw_object_manifest_dto, render_generation_dto, render_object_manifest_dto,
    storage_session_dto, RAW_OBJECT_SELECT_COLS, RENDER_GENERATION_SELECT_COLS,
    RENDER_OBJECT_SELECT_COLS, STORAGE_SESSION_SELECT_COLS,
};
use crate::store_title_dep::title_origin_exclusion_sql;

const PROGRESS_HANDLER_INSTRUCTIONS: i32 = 10_000;
const SHADOW_SESSION_COOLDOWN_SECS: i64 = 30 * 60;
const SHADOW_CANDIDATE_FULL_RESYNC_SECS: f64 = 3600.0;
const SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS: i64 = 250;
const SHADOW_CANDIDATE_WATERMARK_OVERLAP_SECS: i64 = 5;

#[derive(Debug, Clone)]
pub enum StoreError {
    DeadlineExceeded,
    Busy(String),
    Sqlite(String),
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        match &err {
            rusqlite::Error::SqliteFailure(ffi, _) => {
                if ffi.code == rusqlite::ErrorCode::OperationInterrupted {
                    return StoreError::DeadlineExceeded;
                }
                if ffi.code == rusqlite::ErrorCode::DatabaseBusy
                    || ffi.code == rusqlite::ErrorCode::DatabaseLocked
                {
                    return StoreError::Busy(err.to_string());
                }
                StoreError::Sqlite(err.to_string())
            }
            _ => StoreError::Sqlite(err.to_string()),
        }
    }
}

struct ShadowCandidateCache {
    revision: Option<String>,
    pending: HashMap<String, (String, i64)>,
    watermark_updated_at: Option<DateTime<Utc>>,
    last_full_scan_monotonic: Instant,
    session_count_at_scan: i64,
}

const MAX_CONCURRENT_READ_CONNS: usize = 32;
const MAX_IDLE_READ_CONNS: usize = 16;

struct ReadPoolState {
    idle: Vec<Connection>,
    active: usize,
}

pub struct CatalogReadStore {
    db_path: PathBuf,
    pool: Mutex<ReadPoolState>,
    pool_cv: std::sync::Condvar,
    shadow_cache: Mutex<Option<ShadowCandidateCache>>,
    pub(crate) input_anchors: Mutex<crate::store_input_anchors::InputAnchorCache>,
}

impl CatalogReadStore {
    pub fn open_readonly(db_path: PathBuf) -> Result<Self, StoreError> {
        if !db_path.exists() {
            return Err(StoreError::Sqlite(format!(
                "catalog database {} does not exist",
                db_path.display()
            )));
        }
        let conn = Self::new_readonly_connection(&db_path)?;
        Ok(Self {
            db_path,
            pool: Mutex::new(ReadPoolState {
                idle: vec![conn],
                active: 0,
            }),
            pool_cv: std::sync::Condvar::new(),
            shadow_cache: Mutex::new(None),
            input_anchors: Mutex::default(),
        })
    }

    fn new_readonly_connection(db_path: &Path) -> Result<Connection, StoreError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        // No cache_size or mmap_size here on purpose: a 64 MB cache saved about
        // 0.5 ms per session read and nothing on the timeline, and mmap is
        // capped at 2 GiB by SQLITE_MAX_MMAP_SIZE and showed no gain.
        let conn = Connection::open_with_flags(db_path, flags)?;
        conn.execute_batch(
            "PRAGMA query_only = ON;\
             PRAGMA busy_timeout = 5000;\
             PRAGMA temp_store = MEMORY;",
        )?;
        Ok(conn)
    }

    fn checkout(&self, deadline_mono_ns: Option<u128>) -> Result<Connection, StoreError> {
        let mut guard = self
            .pool
            .lock()
            .map_err(|_| StoreError::Sqlite("read pool mutex poisoned".to_string()))?;
        loop {
            if let Some(conn) = guard.idle.pop() {
                guard.active += 1;
                return Ok(conn);
            }
            if guard.active < MAX_CONCURRENT_READ_CONNS {
                guard.active += 1;
                drop(guard);
                match Self::new_readonly_connection(&self.db_path) {
                    Ok(conn) => return Ok(conn),
                    Err(e) => {
                        if let Ok(mut g) = self.pool.lock() {
                            g.active = g.active.saturating_sub(1);
                            self.pool_cv.notify_one();
                        }
                        return Err(e);
                    }
                }
            }
            if let Some(deadline) = deadline_mono_ns {
                let now = u128::from(monotonic_ns_now());
                if now >= deadline {
                    return Err(StoreError::DeadlineExceeded);
                }
                let wait_ns = (deadline - now).min(50_000_000) as u64;
                let (g, _) = self
                    .pool_cv
                    .wait_timeout(guard, std::time::Duration::from_nanos(wait_ns))
                    .map_err(|_| StoreError::Sqlite("read pool condvar poisoned".to_string()))?;
                guard = g;
            } else {
                guard = self
                    .pool_cv
                    .wait(guard)
                    .map_err(|_| StoreError::Sqlite("read pool condvar poisoned".to_string()))?;
            }
        }
    }

    fn checkin(&self, conn: Connection) {
        if let Ok(mut guard) = self.pool.lock() {
            guard.active = guard.active.saturating_sub(1);
            if guard.idle.len() < MAX_IDLE_READ_CONNS {
                guard.idle.push(conn);
            }
            self.pool_cv.notify_one();
        }
    }

    /// Release excess idle SQLite connections and trim page-cache memory when idle.
    pub fn shrink_memory(&self) {
        if let Ok(mut guard) = self.pool.lock() {
            guard.idle.truncate(1);
            for conn in &guard.idle {
                let _ = conn.execute_batch("PRAGMA shrink_memory;");
            }
        }
    }

    /// Execute a read closure inside an explicit `BEGIN` ... `ROLLBACK` snapshot
    /// with a `CLOCK_MONOTONIC` progress handler enforcing `deadline_mono_ns`.
    ///
    /// Callers that retry send their whole budget as the deadline, not each short
    /// attempt's: otherwise slow reads are cut on every retry. An interrupted or
    /// expired read answers `deadline_exceeded` (retryable).
    pub fn with_snapshot<T, F>(&self, deadline_mono_ns: Option<u128>, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        if let Some(deadline) = deadline_mono_ns {
            if u128::from(monotonic_ns_now()) >= deadline {
                return Err(StoreError::DeadlineExceeded);
            }
        }
        let conn = self.checkout(deadline_mono_ns)?;
        if let Some(deadline) = deadline_mono_ns {
            let _ = conn.progress_handler(
                PROGRESS_HANDLER_INSTRUCTIONS,
                Some(move || u128::from(monotonic_ns_now()) >= deadline),
            );
        }
        let begin_res = conn.execute_batch("BEGIN");
        let began = begin_res.is_ok();
        let result = match begin_res {
            Ok(()) => f(&conn),
            Err(err) => Err(StoreError::from(err)),
        };
        // Clear the progress handler BEFORE ROLLBACK so an expired deadline
        // cannot interrupt ROLLBACK and poison the pooled connection.
        if deadline_mono_ns.is_some() {
            let _ = conn.progress_handler(0, None::<fn() -> bool>);
        }
        let rollback_ok = if began {
            conn.execute_batch("ROLLBACK").is_ok()
        } else {
            true
        };
        if rollback_ok {
            self.checkin(conn);
        }
        result
    }

    /// Observe `PRAGMA user_version` and `catalog_meta` for schema-fence checks.
    pub fn read_fence_meta(&self) -> Result<ObservedCatalogMeta, StoreError> {
        // Open a fresh connection or run on pooled connection — using pooled snapshot
        // reads fresh WAL state without touching the file write-side.
        self.with_snapshot(None, |conn| {
            let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            let (catalog_id, meta_schema_version): (String, i64) = conn.query_row(
                "SELECT catalog_id, schema_version FROM catalog_meta WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            Ok(ObservedCatalogMeta {
                user_version,
                meta_schema_version,
                catalog_id,
            })
        })
    }

    pub(crate) fn current_commit_seq(conn: &Connection) -> Result<i64, StoreError> {
        let seq: i64 = conn.query_row(
            "SELECT commit_seq FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        Ok(seq)
    }

    // -------------------------------------------------------------------------
    // 1. session.input.queued.list.v2
    // -------------------------------------------------------------------------
    pub fn list_queued_input_sessions(
        &self,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let cutoff = format_sqlite_naive_utc(Utc::now() - Duration::seconds(90));
        self.with_snapshot(deadline, |conn| {
            let effective_limit = limit.max(1);
            let mut stmt = conn.prepare_cached(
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
                 LIMIT ?1",
            )?;
            let mut session_ids: Vec<String> = Vec::new();
            let rows = stmt.query_map([effective_limit], |row| row.get::<_, String>(0))?;
            for row in rows {
                let raw = row?;
                if let Ok(parsed) = Uuid::parse_str(&raw) {
                    session_ids.push(parsed.hyphenated().to_string());
                }
            }
            let stale_delivering_count: i64 = conn.query_row(
                "SELECT COUNT(*) \
                 FROM live_session_input_receipts r \
                 WHERE r.status = 'delivering' \
                   AND r.updated_at < ?1 \
                   AND r.id NOT IN ( \
                       SELECT ct.receipt_id \
                       FROM live_console_turns ct \
                       WHERE ct.state IN ('starting', 'active', 'draining') \
                         AND ct.receipt_id IS NOT NULL \
                   )",
                [&cutoff],
                |row| row.get(0),
            )?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "session_ids": session_ids,
                "stale_delivering_count": stale_delivering_count,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 2. storage.session.rebuild_inputs.v2
    // -------------------------------------------------------------------------
    pub fn read_render_rebuild_inputs(
        &self,
        session_id: &str,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let session_opt: Option<(String, Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT provider, owner_id, current_render_generation \
                     FROM sessions WHERE session_id = ?1",
                    [session_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((provider, owner_id, current_render_generation)) = session_opt else {
                return Ok(json!({ "found": false }));
            };

            let mut stmt = conn.prepare_cached(
                "SELECT source_epoch, opened_at \
                 FROM source_epochs \
                 WHERE source_epoch IN ( \
                     SELECT DISTINCT source_epoch \
                     FROM raw_objects \
                     WHERE session_id = ?1 AND retired_at IS NULL \
                 )",
            )?;
            let mut epoch_opened_at = Map::new();
            let rows = stmt.query_map([session_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (epoch, opened_at) = row?;
                let iso = encode_sqlite_datetime(Some(&opened_at)).unwrap_or(opened_at);
                epoch_opened_at.insert(epoch, Value::String(iso));
            }

            Ok(json!({
                "found": true,
                "provider": provider,
                "owner_id": owner_id,
                "current_render_generation": current_render_generation,
                "epoch_opened_at": epoch_opened_at,
                "sections": REBUILD_INPUT_SECTIONS,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 3. storage.session.rebuild_inputs.page.v2
    // -------------------------------------------------------------------------
    pub fn read_render_rebuild_page(
        &self,
        session_id: &str,
        section: &str,
        after: Option<&Value>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let clamped_limit = (limit.clamp(1, MAX_REBUILD_PAGE_ROWS as i64)) as usize;
        let fetch_limit = (clamped_limit + 1) as i64;
        self.with_snapshot(deadline, |conn| match section {
            "raw_objects" => {
                let mut rows: Vec<Value> = Vec::new();
                if let Some(after_val) = after {
                    let cursor = value_as_cursor_string(after_val);
                    let mut stmt = conn.prepare_cached(
                        "SELECT envelope_id, tenant_id, provider, machine_id, opaque_source_id, \
                                source_epoch, range_kind, provenance_kind, range_start, range_end, \
                                object_path, object_hash \
                         FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL AND envelope_id > ?2 \
                         ORDER BY envelope_id ASC LIMIT ?3",
                    )?;
                    let mapped = stmt.query_map(params![session_id, cursor, fetch_limit], map_rebuild_raw_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT envelope_id, tenant_id, provider, machine_id, opaque_source_id, \
                                source_epoch, range_kind, provenance_kind, range_start, range_end, \
                                object_path, object_hash \
                         FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL \
                         ORDER BY envelope_id ASC LIMIT ?2",
                    )?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], map_rebuild_raw_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                }
                Ok(page_rebuild_rows(rows, |r| r["envelope_id"].clone(), clamped_limit))
            }
            "facts" => {
                let mut rows: Vec<Value> = Vec::new();
                if let Some(after_val) = after {
                    let cursor = value_as_cursor_i64(after_val)?;
                    let mut stmt = conn.prepare_cached(
                        "SELECT id, kind, at, source_epoch, source_position, payload_json \
                         FROM session_provider_facts \
                         WHERE session_id = ?1 AND id > ?2 \
                         ORDER BY id ASC LIMIT ?3",
                    )?;
                    let mapped = stmt.query_map(params![session_id, cursor, fetch_limit], map_rebuild_fact_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT id, kind, at, source_epoch, source_position, payload_json \
                         FROM session_provider_facts \
                         WHERE session_id = ?1 \
                         ORDER BY id ASC LIMIT ?2",
                    )?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], map_rebuild_fact_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                }
                Ok(page_rebuild_rows(rows, |r| r["id"].clone(), clamped_limit))
            }
            "render_objects" => {
                let current_gen: Option<String> = conn
                    .query_row(
                        "SELECT current_render_generation FROM sessions WHERE session_id = ?1",
                        [session_id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten();

                let mut candidate_rows: Vec<RebuildRenderCandidateRow> = Vec::new();
                if let Some(after_val) = after {
                    let cursor = value_as_cursor_string(after_val);
                    let mut stmt = conn.prepare_cached(
                        "SELECT r.source_envelope_id, r.object_path, r.object_hash, r.event_count, \
                                r.render_source, COALESCE(r.object_parser_revision, g.parser_revision) AS parser_revision, \
                                g.generation_id, g.commit_seq \
                         FROM render_objects r \
                         JOIN render_generations g ON g.generation_id = r.generation_id \
                         WHERE r.session_id = ?1 AND r.retired_at IS NULL \
                           AND r.source_envelope_id IN ( \
                               SELECT DISTINCT r2.source_envelope_id \
                               FROM render_objects r2 \
                               WHERE r2.session_id = ?1 AND r2.retired_at IS NULL AND r2.source_envelope_id > ?2 \
                               ORDER BY r2.source_envelope_id ASC LIMIT ?3 \
                           )",
                    )?;
                    let mapped = stmt.query_map(params![session_id, cursor, fetch_limit], map_rebuild_render_candidate)?;
                    for item in mapped {
                        candidate_rows.push(item?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT r.source_envelope_id, r.object_path, r.object_hash, r.event_count, \
                                r.render_source, COALESCE(r.object_parser_revision, g.parser_revision) AS parser_revision, \
                                g.generation_id, g.commit_seq \
                         FROM render_objects r \
                         JOIN render_generations g ON g.generation_id = r.generation_id \
                         WHERE r.session_id = ?1 AND r.retired_at IS NULL \
                           AND r.source_envelope_id IN ( \
                               SELECT DISTINCT r2.source_envelope_id \
                               FROM render_objects r2 \
                               WHERE r2.session_id = ?1 AND r2.retired_at IS NULL \
                               ORDER BY r2.source_envelope_id ASC LIMIT ?2 \
                           )",
                    )?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], map_rebuild_render_candidate)?;
                    for item in mapped {
                        candidate_rows.push(item?);
                    }
                }
                let selected = select_rebuild_render_rows(candidate_rows, current_gen.as_deref());
                Ok(page_rebuild_rows(
                    selected,
                    |r| r["source_envelope_id"].clone(),
                    clamped_limit,
                ))
            }
            "media" => {
                let mut rows: Vec<Value> = Vec::new();
                if let Some(after_val) = after {
                    let cursor = value_as_cursor_i64(after_val)?;
                    let mut stmt = conn.prepare_cached(
                        "SELECT refs.id, refs.envelope_id, refs.media_hash, refs.ref_key, m.object_path, m.state \
                         FROM session_media_refs refs \
                         JOIN media_objects m ON m.media_hash = refs.media_hash \
                         WHERE refs.session_id = ?1 AND refs.retired_at IS NULL AND refs.id > ?2 \
                         ORDER BY refs.id ASC LIMIT ?3",
                    )?;
                    let mapped = stmt.query_map(params![session_id, cursor, fetch_limit], map_rebuild_media_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT refs.id, refs.envelope_id, refs.media_hash, refs.ref_key, m.object_path, m.state \
                         FROM session_media_refs refs \
                         JOIN media_objects m ON m.media_hash = refs.media_hash \
                         WHERE refs.session_id = ?1 AND refs.retired_at IS NULL \
                         ORDER BY refs.id ASC LIMIT ?2",
                    )?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], map_rebuild_media_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                }
                Ok(page_rebuild_rows(rows, |r| r["id"].clone(), clamped_limit))
            }
            "checked" => {
                let mut rows: Vec<Value> = Vec::new();
                if let Some(after_val) = after {
                    let cursor = value_as_cursor_string(after_val);
                    let mut stmt = conn.prepare_cached(
                        "SELECT envelope_id, outcome, normalizer_revision \
                         FROM render_shadow_envelopes \
                         WHERE session_id = ?1 AND envelope_id > ?2 \
                         ORDER BY envelope_id ASC LIMIT ?3",
                    )?;
                    let mapped = stmt.query_map(params![session_id, cursor, fetch_limit], map_rebuild_checked_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                } else {
                    let mut stmt = conn.prepare_cached(
                        "SELECT envelope_id, outcome, normalizer_revision \
                         FROM render_shadow_envelopes \
                         WHERE session_id = ?1 \
                         ORDER BY envelope_id ASC LIMIT ?2",
                    )?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], map_rebuild_checked_row)?;
                    for item in mapped {
                        rows.push(item?);
                    }
                }
                Ok(page_rebuild_rows(rows, |r| r["envelope_id"].clone(), clamped_limit))
            }
            other => Err(StoreError::Sqlite(format!(
                "unknown rebuild input section {other:?}"
            ))),
        })
    }

    // -------------------------------------------------------------------------
    // 4. render.shadow.candidates.v2
    // -------------------------------------------------------------------------
    pub fn list_render_shadow_candidates(
        &self,
        limit: i64,
        revision: Option<&str>,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now_utc = Utc::now();
        let now_mono = Instant::now();
        let cooldown_cutoff =
            format_sqlite_naive_utc(now_utc - Duration::seconds(SHADOW_SESSION_COOLDOWN_SECS));
        let has_revision: i64 = if revision.is_some() { 1 } else { 0 };
        let rev_str = revision.unwrap_or("");

        // Acquire cache lock around the decision + update (fast in-memory; SQLite
        // query runs inside snapshot).
        let mut cache_guard = self.shadow_cache.lock().unwrap_or_else(|e| e.into_inner());
        let needs_full_scan = match cache_guard.as_ref() {
            None => true,
            Some(c) => {
                c.revision.as_deref() != revision
                    || c.session_count_at_scan < SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS
                    || now_mono
                        .duration_since(c.last_full_scan_monotonic)
                        .as_secs_f64()
                        >= SHADOW_CANDIDATE_FULL_RESYNC_SECS
                    || c.watermark_updated_at.is_none()
            }
        };

        // An envelope the shadow will check again: never checked, an error,
        // or checked under another normalizer revision. Older workers also
        // recorded revision_skew with no detail for successful empty renders
        // they never committed. Retry those even on the same revision.
        // Listing an envelope the shadow skips would never start a
        // cooldown, so the session would be swept on every pass for
        // nothing. A revision change rechecks a host-rendered provider's
        // envelopes the host could not render, not every other provider's.
        let unanswered_sql = "( \
            s.envelope_id IS NULL \
            OR s.outcome = 'error' \
            OR (s.outcome = 'revision_skew' AND s.detail IS NULL) \
            OR (?1 = 1 AND s.normalizer_revision != ?2 \
                AND (s.outcome IN ('match', 'mismatch', 'revision_skew', 'host_rendered') \
                     OR (s.outcome IN ('no_witness', 'raw_only') \
                         AND s.provider IN ('antigravity', 'claude', 'codex', 'omp', 'pi')))) \
        )";

        let recent_ids: HashSet<String> = self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT session_id FROM render_shadow_envelopes WHERE checked_at > ?1",
            )?;
            let mut set = HashSet::new();
            let rows = stmt.query_map([&cooldown_cutoff], |row| row.get::<_, String>(0))?;
            for row in rows {
                set.insert(row?);
            }

            if needs_full_scan {
                let session_count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
                if session_count < SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS {
                    // Small DB: direct full scan, no cache (matches Python).
                    let sql = format!(
                        "SELECT r.session_id, r.provider, MAX(r.commit_seq) AS newest \
                         FROM raw_objects r \
                         LEFT OUTER JOIN render_shadow_envelopes s ON s.envelope_id = r.envelope_id \
                         WHERE r.retired_at IS NULL AND {unanswered_sql} \
                         GROUP BY r.session_id, r.provider \
                         ORDER BY MAX(r.commit_seq) DESC"
                    );
                    let mut q = conn.prepare(&sql)?;
                    let mapped = q.query_map(params![has_revision, rev_str], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        ))
                    })?;
                    let mut pending = HashMap::new();
                    for item in mapped {
                        let (sid, prov, seq) = item?;
                        pending.insert(sid, (prov, seq));
                    }
                    // Store transiently in a None-cached result path by populating a temp cache
                    // that we clear right after returning.
                    *cache_guard = Some(ShadowCandidateCache {
                        revision: revision.map(|s| s.to_string()),
                        pending,
                        watermark_updated_at: None,
                        last_full_scan_monotonic: now_mono,
                        session_count_at_scan: session_count,
                    });
                    return Ok(set);
                }

                let max_updated_raw: Option<String> =
                    conn.query_row("SELECT MAX(updated_at) FROM sessions", [], |r| r.get(0))?;
                let max_updated = max_updated_raw.as_deref().and_then(parse_sqlite_utc);
                let sql = format!(
                    "SELECT r.session_id, r.provider, MAX(r.commit_seq) AS newest \
                     FROM raw_objects r \
                     LEFT OUTER JOIN render_shadow_envelopes s ON s.envelope_id = r.envelope_id \
                     WHERE r.retired_at IS NULL AND {unanswered_sql} \
                     GROUP BY r.session_id, r.provider"
                );
                let mut q = conn.prepare(&sql)?;
                let mapped = q.query_map(params![has_revision, rev_str], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    ))
                })?;
                let mut pending = HashMap::new();
                for item in mapped {
                    let (sid, prov, seq) = item?;
                    pending.insert(sid, (prov, seq));
                }
                *cache_guard = Some(ShadowCandidateCache {
                    revision: revision.map(|s| s.to_string()),
                    pending,
                    watermark_updated_at: max_updated,
                    last_full_scan_monotonic: now_mono,
                    session_count_at_scan: session_count,
                });
                return Ok(set);
            }

            // Incremental update
            let cache = cache_guard.as_mut().expect("cache present");
            let watermark = cache.watermark_updated_at.expect("watermark present");
            let since = format_sqlite_naive_utc(
                watermark - Duration::seconds(SHADOW_CANDIDATE_WATERMARK_OVERLAP_SECS),
            );
            let mut updated_stmt = conn.prepare_cached(
                "SELECT session_id, updated_at FROM sessions WHERE updated_at >= ?1",
            )?;
            let mut recheck_ids: HashSet<String> = HashSet::new();
            let updated_rows = updated_stmt.query_map([&since], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for item in updated_rows {
                let (sid, upd) = item?;
                recheck_ids.insert(sid);
                if let Some(dt) = upd.as_deref().and_then(parse_sqlite_utc) {
                    if cache.watermark_updated_at.map_or(true, |w| dt > w) {
                        cache.watermark_updated_at = Some(dt);
                    }
                }
            }

            let mut eligible_pending: Vec<(String, i64)> = cache
                .pending
                .iter()
                .filter(|(sid, _)| !set.contains(*sid))
                .map(|(sid, (_, seq))| (sid.clone(), *seq))
                .collect();
            eligible_pending.sort_by(|a, b| b.1.cmp(&a.1));
            let top_k = ((limit as usize) * 4).max(16);
            for (sid, _) in eligible_pending.into_iter().take(top_k) {
                recheck_ids.insert(sid);
            }

            if !recheck_ids.is_empty() {
                let id_list: Vec<String> = recheck_ids.iter().cloned().collect();
                let placeholders: Vec<String> = (0..id_list.len())
                    .map(|idx| format!("?{}", idx + 3))
                    .collect();
                let sql = format!(
                    "SELECT r.session_id, r.provider, MAX(r.commit_seq) AS newest \
                     FROM raw_objects r \
                     LEFT OUTER JOIN render_shadow_envelopes s ON s.envelope_id = r.envelope_id \
                     WHERE r.session_id IN ({}) AND r.retired_at IS NULL AND {unanswered_sql} \
                     GROUP BY r.session_id, r.provider",
                    placeholders.join(", ")
                );
                let mut bind_params: Vec<&dyn ToSql> = Vec::with_capacity(2 + id_list.len());
                bind_params.push(&has_revision);
                bind_params.push(&rev_str);
                for id in &id_list {
                    bind_params.push(id);
                }
                let mut q = conn.prepare(&sql)?;
                let mut still_pending: HashMap<String, (String, i64)> = HashMap::new();
                let mapped = q.query_map(params_from_iter(bind_params), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    ))
                })?;
                for item in mapped {
                    let (sid, prov, seq) = item?;
                    still_pending.insert(sid, (prov, seq));
                }
                for sid in &id_list {
                    if let Some(entry) = still_pending.remove(sid) {
                        cache.pending.insert(sid.clone(), entry);
                    } else {
                        cache.pending.remove(sid);
                    }
                }
            }
            Ok(set)
        })?;

        let cache = cache_guard.as_ref().expect("cache populated");
        let mut eligible: Vec<(&str, &str, i64)> = cache
            .pending
            .iter()
            .filter(|(sid, _)| !recent_ids.contains(*sid))
            .map(|(sid, (prov, seq))| (sid.as_str(), prov.as_str(), *seq))
            .collect();
        eligible.sort_by(|a, b| b.2.cmp(&a.2));
        let sessions: Vec<Value> = eligible
            .into_iter()
            .take(limit.max(0) as usize)
            .map(|(sid, prov, _)| json!({ "session_id": sid, "provider": prov }))
            .collect();

        if cache.session_count_at_scan < SHADOW_CANDIDATE_INCREMENTAL_MIN_SESSIONS {
            *cache_guard = None;
        }
        Ok(json!({ "sessions": sessions }))
    }

    // -------------------------------------------------------------------------
    // 5. render.shadow.summary.v2
    // -------------------------------------------------------------------------
    pub fn render_shadow_summary(
        &self,
        sample: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let mut counts_stmt = conn.prepare_cached(
                "SELECT s.provider, s.outcome, COUNT(*), COUNT(DISTINCT s.session_id) \
                 FROM render_shadow_envelopes s \
                 WHERE s.envelope_id IN (SELECT envelope_id FROM raw_objects WHERE retired_at IS NULL) \
                 GROUP BY s.provider, s.outcome \
                 ORDER BY s.provider ASC, s.outcome ASC",
            )?;
            let counts: Vec<Value> = counts_stmt
                .query_map([], |row| {
                    Ok(json!({
                        "provider": row.get::<_, String>(0)?,
                        "outcome": row.get::<_, String>(1)?,
                        "envelopes": row.get::<_, i64>(2)?,
                        "sessions": row.get::<_, i64>(3)?,
                    }))
                })?
                .collect::<Result<_, _>>()?;

            let mut elapsed_stmt = conn.prepare_cached(
                "SELECT s.provider, MAX(s.elapsed_us), AVG(s.elapsed_us) \
                 FROM render_shadow_envelopes s \
                 WHERE s.envelope_id IN (SELECT envelope_id FROM raw_objects WHERE retired_at IS NULL) \
                 GROUP BY s.provider",
            )?;
            let elapsed_us: Vec<Value> = elapsed_stmt
                .query_map([], |row| {
                    let max_us: Option<i64> = row.get(1)?;
                    let avg_us: Option<f64> = row.get(2)?;
                    Ok(json!({
                        "provider": row.get::<_, String>(0)?,
                        "max": max_us.unwrap_or(0),
                        "mean": avg_us.map(|v| v as i64).unwrap_or(0),
                    }))
                })?
                .collect::<Result<_, _>>()?;

            let mut samples_stmt = conn.prepare_cached(
                "SELECT s.envelope_id, s.session_id, s.provider, s.source_epoch, s.range_start, \
                        s.outcome, s.detail, s.normalizer_revision, s.elapsed_us, s.checked_at \
                 FROM render_shadow_envelopes s \
                 WHERE s.envelope_id IN (SELECT envelope_id FROM raw_objects WHERE retired_at IS NULL) \
                   AND s.outcome IN ('mismatch', 'revision_skew', 'media_missing', 'error') \
                 ORDER BY s.checked_at DESC \
                 LIMIT ?1",
            )?;
            let samples: Vec<Value> = samples_stmt
                .query_map([sample], |row| {
                    let checked_at: Option<String> = row.get(9)?;
                    Ok(json!({
                        "envelope_id": row.get::<_, String>(0)?,
                        "session_id": row.get::<_, String>(1)?,
                        "provider": row.get::<_, String>(2)?,
                        "source_epoch": row.get::<_, String>(3)?,
                        "range_start": row.get::<_, i64>(4)?,
                        "outcome": row.get::<_, String>(5)?,
                        "detail": row.get::<_, Option<String>>(6)?,
                        "normalizer_revision": row.get::<_, String>(7)?,
                        "elapsed_us": row.get::<_, Option<i64>>(8)?,
                        "checked_at": encode_sqlite_datetime(checked_at.as_deref()),
                    }))
                })?
                .collect::<Result<_, _>>()?;

            Ok(json!({
                "counts": counts,
                "elapsed_us": elapsed_us,
                "samples": samples,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 6. storage.session.projector.read.v2 (scope="session")
    // -------------------------------------------------------------------------
    pub fn read_storage_session_for_projector(
        &self,
        session_id: &str,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()?;
            let sql =
                format!("SELECT {STORAGE_SESSION_SELECT_COLS} FROM sessions WHERE session_id = ?1");
            let session_map: Option<Map<String, Value>> = conn
                .query_row(&sql, [session_id], storage_session_dto)
                .optional()?;
            let found = session_map.is_some() && deleted.is_none();
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": found,
                "deleted": deleted.is_some(),
                "deletion_revision": deleted.map(|d| d.to_string()),
                "session": if found { session_map.map(Value::Object) } else { None },
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 7. storage.session.title.candidates.v2
    // -------------------------------------------------------------------------
    // Two candidate sources. Transcript sessions with a user message are
    // titled from that first message. A fresh root Console session is also
    // titled from its accepted first prompt (catalogd's durable user-turn
    // receipt) before any transcript arrives; the first transcript commit then
    // copies that title into the sessions row. The prompt seeds the title only
    // and never changes transcript counts: transcript ingest stays the source of
    // truth for continuations, forks and subagents.
    pub fn list_storage_title_candidates(
        &self,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let now_utc = Utc::now();
        let observed_at_iso = format_python_utc_iso(now_utc);
        let observed_at_sql = format_sqlite_naive_utc(now_utc);
        let live_prompt_cutoff = format_sqlite_naive_utc(
            now_utc - Duration::seconds(LIVE_CONSOLE_TITLE_WINDOW_SECS),
        );
        let session_exclusion = title_origin_exclusion_sql(
            "s",
            "machine_id",
            Some("COALESCE(s.is_subagent, 0) = 1"),
        );
        let console_exclusion = title_origin_exclusion_sql("c", "device_id", None);
        let candidate_sql = format!(
            "SELECT session_id, title_source_text, first_user_message_preview, \
                    provider, project, git_branch, machine_id, title_attempt_count \
             FROM ( \
                 SELECT s.session_id AS session_id, \
                        s.title_source_text AS title_source_text, \
                        s.first_user_message_preview AS first_user_message_preview, \
                        s.provider AS provider, \
                        s.project AS project, \
                        s.git_branch AS git_branch, \
                        s.machine_id AS machine_id, \
                        s.title_attempt_count AS title_attempt_count, \
                        COALESCE(s.title_retry_at, s.created_at) AS due_at, \
                        s.last_activity_at AS order_activity \
                 FROM sessions s \
                 WHERE s.user_messages > 0 \
                   AND (s.provider != 'claude' OR s.semantic_projection_version >= 1) \
                   AND ( \
                       s.anchor_title IS NULL \
                       OR s.anchor_title = '' \
                       OR s.anchor_title_source = 'provider' \
                       OR s.anchor_title LIKE '<｜%' \
                       OR s.anchor_title LIKE '<|%' \
                   ) \
                   AND s.first_user_message_preview IS NOT NULL \
                   AND LENGTH(TRIM(s.first_user_message_preview)) > 0 \
                   AND INSTR(s.first_user_message_preview, '_RESUME_SEED_') = 0 \
                   AND LOWER(COALESCE(s.project, '')) NOT IN ('longhouse-bench') \
                   AND (s.title_last_error IS NULL OR s.title_last_error != 'no_meaningful_user_text') \
                   AND NOT {session_exclusion} \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM live_session_threads t \
                       WHERE t.session_id = s.session_id \
                         AND t.is_primary = 1 \
                         AND t.branch_kind IN ('subagent', 'continuation') \
                   ) \
                   AND (s.title_retry_at IS NULL OR s.title_retry_at <= ?1) \
                   AND ( \
                       s.title_attempt_count < 5 \
                       OR s.title_dependency_incident_id IS NOT NULL \
                       OR LOWER(COALESCE(s.title_last_error, '')) IN ('empty_model_response') \
                   ) \
                 UNION ALL \
                 SELECT c.session_id AS session_id, \
                        p.prompt_text AS title_source_text, \
                        substr(p.prompt_text, 1, 384) AS first_user_message_preview, \
                        c.provider AS provider, \
                        c.project AS project, \
                        c.git_branch AS git_branch, \
                        c.device_id AS machine_id, \
                        0 AS title_attempt_count, \
                        COALESCE(c.title_retry_at, p.prompt_created_at) AS due_at, \
                        COALESCE(c.last_activity_at, p.prompt_created_at) AS order_activity \
                 FROM live_session_catalog c \
                 JOIN live_session_threads t \
                   ON t.session_id = c.session_id AND t.is_primary = 1 \
                 JOIN ( \
                     SELECT session_id, prompt_text, prompt_created_at FROM ( \
                         SELECT ct.session_id AS session_id, \
                                r.text AS prompt_text, \
                                r.created_at AS prompt_created_at, \
                                ROW_NUMBER() OVER ( \
                                    PARTITION BY ct.session_id \
                                    ORDER BY ct.created_at ASC, ct.id ASC \
                                ) AS rn \
                         FROM live_console_turns ct \
                         JOIN live_session_input_receipts r ON r.id = ct.receipt_id \
                         WHERE COALESCE(ct.origin, 'user') = 'user' \
                           AND length(trim(r.text)) > 0 \
                     ) WHERE rn = 1 \
                 ) p ON p.session_id = c.session_id \
                 WHERE NOT EXISTS ( \
                       SELECT 1 FROM sessions s2 WHERE s2.session_id = c.session_id \
                   ) \
                   AND COALESCE(c.origin_kind, '') = 'console' \
                   AND COALESCE(c.hidden_from_default_timeline, 0) = 0 \
                   AND COALESCE(t.branch_kind, 'root') = 'root' \
                   AND LOWER(COALESCE(c.project, '')) NOT IN ('longhouse-bench') \
                   AND ( \
                       c.anchor_title IS NULL \
                       OR c.anchor_title = '' \
                       OR c.anchor_title_source = 'provider' \
                       OR c.anchor_title LIKE '<｜%' \
                       OR c.anchor_title LIKE '<|%' \
                   ) \
                   AND INSTR(p.prompt_text, '_RESUME_SEED_') = 0 \
                   AND ( \
                       c.title_last_error IS NULL \
                       OR LOWER(c.title_last_error) != 'no_meaningful_user_text' \
                   ) \
                   AND NOT {console_exclusion} \
                   AND p.prompt_created_at IS NOT NULL \
                   AND p.prompt_created_at >= ?3 \
                   AND (c.title_retry_at IS NULL OR c.title_retry_at <= ?1) \
             ) \
             ORDER BY due_at ASC, order_activity ASC, session_id ASC \
             LIMIT ?2"
        );
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(&candidate_sql).map_err(StoreError::from)?;
            let rows: Vec<TitleCandidateRow> = stmt
                .query_map(
                    params![observed_at_sql, limit, live_prompt_cutoff],
                    |row| {
                        Ok(TitleCandidateRow {
                            session_id: row.get(0)?,
                            title_source_text: row.get(1)?,
                            first_user_message_preview: row.get(2)?,
                            provider: row.get(3)?,
                            project: row.get(4)?,
                            git_branch: row.get(5)?,
                            machine_id: row.get(6)?,
                            title_attempt_count: row.get::<_, Option<i64>>(7)?.unwrap_or(0),
                        })
                    },
                )?
                .collect::<Result<_, _>>()?;
            Ok(json!({
                "sessions": project_title_candidates(rows),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 8. storage.telemetry.summary.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_telemetry_summary(
        &self,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let counters = conn.query_row(
                "SELECT raw_count, raw_bytes, raw_source_bytes, \
                        render_count, render_bytes, media_count, media_bytes, \
                        search_projector_rows, search_projector_lagging, \
                        search_projector_failed, search_projector_claimed \
                 FROM storage_telemetry_counters WHERE singleton = 1",
                [],
                |row| {
                    Ok(TelemetryCounters {
                        raw_count: row.get(0)?,
                        raw_bytes: row.get(1)?,
                        raw_source_bytes: row.get(2)?,
                        render_count: row.get(3)?,
                        render_bytes: row.get(4)?,
                        media_count: row.get(5)?,
                        media_bytes: row.get(6)?,
                        search_projector_rows: row.get(7)?,
                        search_projector_lagging: row.get(8)?,
                        search_projector_failed: row.get(9)?,
                        search_projector_claimed: row.get(10)?,
                    })
                },
            )?;
            let mut stuck_stmt = conn.prepare_cached(
                "SELECT projector, status, COUNT(*) AS rows, MIN(updated_at) AS oldest_updated_at \
                 FROM projector_state \
                 WHERE status IN ('failed', 'quarantined') \
                 GROUP BY projector, status \
                 ORDER BY projector ASC",
            )?;
            let stuck: Vec<StuckProjectorRow> = stuck_stmt
                .query_map([], |row| {
                    let oldest: Option<String> = row.get(3)?;
                    Ok(StuckProjectorRow {
                        projector: row.get(0)?,
                        status: row.get(1)?,
                        rows: row.get(2)?,
                        oldest_updated_at: encode_sqlite_datetime(oldest.as_deref()),
                    })
                })?
                .collect::<Result<_, _>>()?;
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(compute_telemetry_summary(
                &counters,
                &stuck,
                commit_seq,
                &observed_at_iso,
            ))
        })
    }

    // -------------------------------------------------------------------------
    // 9. storage.session.projector.raw_manifest.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_session_raw_manifest(
        &self,
        session_id: &str,
        owner_id: &str,
        after_cursor: Option<&RawManifestCursor>,
        limit: i64,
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
            let sess_sql = format!(
                "SELECT {STORAGE_SESSION_SELECT_COLS} FROM sessions WHERE session_id = ?1 AND owner_id = ?2"
            );
            let session_map: Option<Map<String, Value>> = conn
                .query_row(&sess_sql, params![session_id, owner_id], storage_session_dto)
                .optional()?;

            let mut objects: Vec<Value> = Vec::new();
            if deleted.is_none() && session_map.is_some() {
                let fetch_limit = limit + 1;
                if let Some(cur) = after_cursor {
                    let raw_sql = format!(
                        "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL \
                           AND (machine_id, provider, opaque_source_id, source_epoch, range_start, envelope_id) \
                               > (?2, ?3, ?4, ?5, ?6, ?7) \
                         ORDER BY machine_id ASC, provider ASC, opaque_source_id ASC, \
                                  source_epoch ASC, range_start ASC, envelope_id ASC \
                         LIMIT ?8"
                    );
                    let mut stmt = conn.prepare(&raw_sql)?;
                    let mapped = stmt.query_map(
                        params![
                            session_id,
                            cur.machine_id,
                            cur.provider,
                            cur.opaque_source_id,
                            cur.source_epoch,
                            cur.range_start,
                            cur.envelope_id,
                            fetch_limit
                        ],
                        raw_object_manifest_dto,
                    )?;
                    for item in mapped {
                        objects.push(item?);
                    }
                } else {
                    let raw_sql = format!(
                        "SELECT {RAW_OBJECT_SELECT_COLS} FROM raw_objects \
                         WHERE session_id = ?1 AND retired_at IS NULL \
                         ORDER BY machine_id ASC, provider ASC, opaque_source_id ASC, \
                                  source_epoch ASC, range_start ASC, envelope_id ASC \
                         LIMIT ?2"
                    );
                    let mut stmt = conn.prepare(&raw_sql)?;
                    let mapped = stmt.query_map(params![session_id, fetch_limit], raw_object_manifest_dto)?;
                    for item in mapped {
                        objects.push(item?);
                    }
                }
            }
            let objects_truncated = objects.len() > limit as usize;
            objects.truncate(limit as usize);
            let found = session_map.is_some() && deleted.is_none();
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "found": found,
                "deleted": deleted.is_some(),
                "deletion_revision": deleted.map(|d| d.to_string()),
                "session": if found { session_map.map(Value::Object) } else { None },
                "objects": objects,
                "objects_truncated": objects_truncated,
                "commit_seq": commit_seq.to_string(),
                "observed_at": observed_at_iso,
            }))
        })
    }

    // -------------------------------------------------------------------------
    // Shared helper: _render_snapshot_header
    // -------------------------------------------------------------------------
    fn render_snapshot_header(
        conn: &Connection,
        session_id: &str,
        generation_id: Option<&str>,
        snapshot_revision: i64,
    ) -> Result<(Map<String, Value>, Option<String>), StoreError> {
        let deleted: Option<i64> = conn
            .query_row(
                "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        let sess_sql =
            format!("SELECT {STORAGE_SESSION_SELECT_COLS} FROM sessions WHERE session_id = ?1");
        let session_map: Option<Map<String, Value>> = conn
            .query_row(&sess_sql, [session_id], storage_session_dto)
            .optional()?;

        let canonical_device_id: Option<String> = conn
            .query_row(
                "SELECT device_id FROM live_session_catalog WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let primary_branch_kind: Option<String> = conn
            .query_row(
                "SELECT branch_kind FROM live_session_threads WHERE session_id = ?1 AND is_primary = 1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();

        let current_generation: Option<String> = session_map
            .as_ref()
            .and_then(|m| m.get("current_render_generation"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let selected_generation: Option<String> = match generation_id {
            Some(g) => Some(g.to_string()),
            None => current_generation.clone(),
        };

        let generation_dto: Option<Value> = match selected_generation.as_deref() {
            Some(sel) => {
                let gen_sql = format!(
                    "SELECT {RENDER_GENERATION_SELECT_COLS} FROM render_generations \
                     WHERE generation_id = ?1 AND session_id = ?2"
                );
                conn.query_row(&gen_sql, params![sel, session_id], render_generation_dto)
                    .optional()?
            }
            None => None,
        };

        let active_gen = if deleted.is_none() && session_map.is_some() && generation_dto.is_some() {
            selected_generation.clone()
        } else {
            None
        };

        let retired = session_map
            .as_ref()
            .and_then(|m| m.get("render_state"))
            .and_then(|v| v.as_str())
            == Some("retired");

        let mut session_out = if deleted.is_none() { session_map } else { None };
        if let Some(ref mut map) = session_out {
            let device_id = match canonical_device_id {
                Some(dev) => Value::String(dev),
                None => map.get("machine_id").cloned().unwrap_or(Value::Null),
            };
            map.insert("device_id".into(), device_id);
            map.insert(
                "primary_thread_is_worker_only".into(),
                Value::Bool(primary_branch_kind.as_deref() == Some("subagent")),
            );
        }

        let mut header = Map::new();
        header.insert("found".into(), json!(session_out.is_some()));
        header.insert("deleted".into(), json!(deleted.is_some()));
        header.insert("retired".into(), json!(retired));
        header.insert(
            "deletion_revision".into(),
            json!(deleted.map(|d| d.to_string())),
        );
        header.insert(
            "snapshot_revision".into(),
            json!(snapshot_revision.to_string()),
        );
        header.insert("current_generation_id".into(), json!(current_generation));
        header.insert("generation_id".into(), json!(selected_generation));
        header.insert("generation".into(), json!(generation_dto));
        header.insert(
            "session".into(),
            session_out.map(Value::Object).unwrap_or(Value::Null),
        );
        Ok((header, active_gen))
    }

    // -------------------------------------------------------------------------
    // 10. storage.session.render_objects.list.v2
    // -------------------------------------------------------------------------
    pub fn list_storage_session_render_objects(
        &self,
        session_id: &str,
        generation_id: Option<&str>,
        snapshot_revision: i64,
        after_object_id: Option<&str>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let (mut header, active_gen) =
                Self::render_snapshot_header(conn, session_id, generation_id, snapshot_revision)?;
            let mut snapshot_object_count: i64 = 0;
            let mut snapshot_event_count: i64 = 0;
            let mut objects: Vec<Value> = Vec::new();
            if let Some(sel_gen) = active_gen {
                let (cnt, evs): (i64, i64) = conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(event_count), 0) \
                     FROM render_objects \
                     WHERE session_id = ?1 AND generation_id = ?2 \
                       AND commit_seq <= ?3 \
                       AND (retirement_revision IS NULL OR retirement_revision > ?3)",
                    params![session_id, sel_gen, snapshot_revision],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                snapshot_object_count = cnt;
                snapshot_event_count = evs;

                let fetch_limit = limit + 1;
                if let Some(after_id) = after_object_id {
                    let sql = format!(
                        "SELECT {RENDER_OBJECT_SELECT_COLS} FROM render_objects \
                         WHERE session_id = ?1 AND generation_id = ?2 \
                           AND commit_seq <= ?3 \
                           AND (retirement_revision IS NULL OR retirement_revision > ?3) \
                           AND object_id > ?4 \
                         ORDER BY object_id ASC LIMIT ?5"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    let mapped = stmt.query_map(
                        params![
                            session_id,
                            sel_gen,
                            snapshot_revision,
                            after_id,
                            fetch_limit
                        ],
                        render_object_manifest_dto,
                    )?;
                    for item in mapped {
                        objects.push(item?);
                    }
                } else {
                    let sql = format!(
                        "SELECT {RENDER_OBJECT_SELECT_COLS} FROM render_objects \
                         WHERE session_id = ?1 AND generation_id = ?2 \
                           AND commit_seq <= ?3 \
                           AND (retirement_revision IS NULL OR retirement_revision > ?3) \
                         ORDER BY object_id ASC LIMIT ?4"
                    );
                    let mut stmt = conn.prepare(&sql)?;
                    let mapped = stmt.query_map(
                        params![session_id, sel_gen, snapshot_revision, fetch_limit],
                        render_object_manifest_dto,
                    )?;
                    for item in mapped {
                        objects.push(item?);
                    }
                }
            }
            let has_more = objects.len() > limit as usize;
            objects.truncate(limit as usize);
            let commit_seq = Self::current_commit_seq(conn)?;
            header.insert("snapshot_object_count".into(), json!(snapshot_object_count));
            header.insert("snapshot_event_count".into(), json!(snapshot_event_count));
            header.insert("objects".into(), Value::Array(objects));
            header.insert("has_more".into(), json!(has_more));
            header.insert("commit_seq".into(), json!(commit_seq.to_string()));
            header.insert("observed_at".into(), json!(observed_at_iso));
            Ok(Value::Object(header))
        })
    }

    // -------------------------------------------------------------------------
    // 11. storage.session.render_objects.ids.v2
    // -------------------------------------------------------------------------
    pub fn list_storage_session_render_object_ids(
        &self,
        session_id: &str,
        generation_id: Option<&str>,
        snapshot_revision: i64,
        after_object_id: Option<&str>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let (mut header, active_gen) =
                Self::render_snapshot_header(conn, session_id, generation_id, snapshot_revision)?;
            let mut snapshot: Vec<(String, i64)> = Vec::new();
            if let Some(sel_gen) = active_gen {
                let mut stmt = conn.prepare_cached(
                    "SELECT object_id, event_count \
                     FROM render_objects \
                     WHERE session_id = ?1 AND generation_id = ?2 \
                       AND commit_seq <= ?3 \
                       AND (retirement_revision IS NULL OR retirement_revision > ?3) \
                     ORDER BY object_id ASC",
                )?;
                let mapped = stmt
                    .query_map(params![session_id, sel_gen, snapshot_revision], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    })?;
                for item in mapped {
                    snapshot.push(item?);
                }
            }
            let page = slice_render_object_ids(&snapshot, after_object_id, limit as usize);
            let commit_seq = Self::current_commit_seq(conn)?;
            header.insert(
                "snapshot_object_count".into(),
                json!(page.snapshot_object_count),
            );
            header.insert(
                "snapshot_event_count".into(),
                json!(page.snapshot_event_count),
            );
            header.insert("object_ids".into(), json!(page.object_ids));
            header.insert("has_more".into(), json!(page.has_more));
            header.insert("commit_seq".into(), json!(commit_seq.to_string()));
            header.insert("observed_at".into(), json!(observed_at_iso));
            Ok(Value::Object(header))
        })
    }

    // -------------------------------------------------------------------------
    // 12. storage.session.render_objects.read.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_session_render_objects(
        &self,
        session_id: &str,
        generation_id: &str,
        snapshot_revision: i64,
        object_ids: &[String],
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        let observed_at_iso = format_python_utc_iso(Utc::now());
        self.with_snapshot(deadline, |conn| {
            let (mut header, active_gen) = Self::render_snapshot_header(
                conn,
                session_id,
                Some(generation_id),
                snapshot_revision,
            )?;
            let mut objects: Vec<Value> = Vec::new();
            if let Some(sel_gen) = active_gen {
                if !object_ids.is_empty() {
                    let mut deduped: Vec<&String> = object_ids.iter().collect();
                    deduped.sort();
                    deduped.dedup();
                    let placeholders: Vec<String> = (0..deduped.len())
                        .map(|idx| format!("?{}", idx + 4))
                        .collect();
                    let sql = format!(
                        "SELECT {RENDER_OBJECT_SELECT_COLS} FROM render_objects \
                         WHERE session_id = ?1 AND generation_id = ?2 \
                           AND commit_seq <= ?3 \
                           AND (retirement_revision IS NULL OR retirement_revision > ?3) \
                           AND object_id IN ({}) \
                         ORDER BY object_id ASC",
                        placeholders.join(", ")
                    );
                    let mut bind_params: Vec<&dyn ToSql> = Vec::with_capacity(3 + deduped.len());
                    bind_params.push(&session_id);
                    bind_params.push(&sel_gen);
                    bind_params.push(&snapshot_revision);
                    for id in &deduped {
                        bind_params.push(*id);
                    }
                    let mut stmt = conn.prepare(&sql)?;
                    let mapped =
                        stmt.query_map(params_from_iter(bind_params), render_object_manifest_dto)?;
                    for item in mapped {
                        objects.push(item?);
                    }
                }
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            header.insert("objects".into(), Value::Array(objects));
            header.insert("commit_seq".into(), json!(commit_seq.to_string()));
            header.insert("observed_at".into(), json!(observed_at_iso));
            Ok(Value::Object(header))
        })
    }

    // -------------------------------------------------------------------------
    // 13. storage.session.purge_manifest.v2
    // -------------------------------------------------------------------------
    pub(crate) fn resolve_session_owner_id(
        conn: &Connection,
        session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let live_owner: Option<String> = conn
            .query_row(
                "SELECT owner_id FROM live_sessions WHERE session_id = ?1",
                [session_id],
                |row| match row.get_ref(0)? {
                    rusqlite::types::ValueRef::Integer(i) => Ok(Some(i.to_string())),
                    rusqlite::types::ValueRef::Text(t) => {
                        let s = String::from_utf8_lossy(t).trim().to_string();
                        Ok((!s.is_empty()).then_some(s))
                    }
                    _ => Ok(None),
                },
            )
            .optional()?
            .flatten();
        if live_owner.is_some() {
            return Ok(live_owner);
        }
        let storage_owner: Option<String> = conn
            .query_row(
                "SELECT owner_id FROM sessions WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if storage_owner.is_some() {
            return Ok(storage_owner);
        }

        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT owner_id FROM live_session_launch_attempts \
             WHERE session_id = ?1 AND owner_id IS NOT NULL",
        )?;
        let launch_owners: Vec<String> = stmt
            .query_map([session_id], |row| {
                // owner_id may be stored as integer or text
                let val: rusqlite::types::Value = row.get(0)?;
                Ok(match val {
                    rusqlite::types::Value::Integer(n) => n.to_string(),
                    rusqlite::types::Value::Text(s) => s,
                    _ => String::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        if launch_owners.len() == 1 {
            return Ok(Some(launch_owners[0].clone()));
        }

        let catalog_origin: Option<String> = conn
            .query_row(
                "SELECT origin_kind FROM live_session_catalog WHERE session_id = ?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if catalog_origin.as_deref() != Some("console") {
            return Ok(None);
        }
        let key = format!("console_session_create.v1:{session_id}");
        let outbox_owner: Option<rusqlite::types::Value> = conn
            .query_row(
                "SELECT json_extract(payload_json, '$.session.owner_id') \
                 FROM live_archive_outbox WHERE idempotency_key = ?1",
                [&key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match outbox_owner {
            Some(rusqlite::types::Value::Integer(n)) => Some(n.to_string()),
            Some(rusqlite::types::Value::Text(s)) => Some(s),
            _ => None,
        })
    }

    pub fn read_session_purge_manifest(
        &self,
        session_id: &str,
        after_cursor: Option<(&str, &str)>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let session_row: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT tenant_id, owner_id FROM sessions WHERE session_id = ?1",
                    [session_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let owner_id = match &session_row {
                Some((_, oid)) => oid.clone(),
                None => Self::resolve_session_owner_id(conn, session_id)?,
            };
            let deleted: Option<i64> = conn
                .query_row(
                    "SELECT deletion_revision FROM session_tombstones WHERE session_id = ?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()?;

            let mut rows: Vec<Value> = Vec::new();
            if session_row.is_some() {
                let mut remaining = limit + 1;
                for kind in ["media", "raw", "render"] {
                    if remaining <= 0 {
                        break;
                    }
                    if let Some((after_kind, _)) = after_cursor {
                        if kind < after_kind {
                            continue;
                        }
                    }
                    let cursor = match after_cursor {
                        Some((after_kind, after_key)) if kind == after_kind => Some(after_key),
                        _ => None,
                    };
                    match kind {
                        "media" => {
                            let found: Vec<(String, Option<String>, Option<i64>, Option<String>)> =
                                if let Some(cur) = cursor {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT refs.media_hash, m.object_path, m.byte_size, m.state \
                                         FROM session_media_refs refs \
                                         LEFT OUTER JOIN media_objects m ON m.media_hash = refs.media_hash \
                                         WHERE refs.session_id = ?1 AND refs.media_hash > ?2 \
                                         GROUP BY refs.media_hash \
                                         ORDER BY refs.media_hash ASC LIMIT ?3",
                                    )?;
                                    let out = stmt.query_map(params![session_id, cur, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                } else {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT refs.media_hash, m.object_path, m.byte_size, m.state \
                                         FROM session_media_refs refs \
                                         LEFT OUTER JOIN media_objects m ON m.media_hash = refs.media_hash \
                                         WHERE refs.session_id = ?1 \
                                         GROUP BY refs.media_hash \
                                         ORDER BY refs.media_hash ASC LIMIT ?2",
                                    )?;
                                    let out = stmt.query_map(params![session_id, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                };
                            let mut shared_stmt = conn.prepare_cached(
                                "SELECT id FROM session_media_refs \
                                 WHERE media_hash = ?1 AND session_id != ?2 AND state = 'active' LIMIT 1",
                            )?;
                            for (media_hash, object_path, byte_size, state) in found {
                                let shared = shared_stmt
                                    .query_row(params![&media_hash, session_id], |r| r.get::<_, i64>(0))
                                    .optional()?
                                    .is_some();
                                let non_empty_path = object_path.filter(|s| !s.is_empty());
                                let non_empty_state = state.filter(|s| !s.is_empty());
                                rows.push(json!({
                                    "kind": "media",
                                    "key": media_hash,
                                    "object_path": non_empty_path,
                                    "object_hash": media_hash,
                                    "byte_size": byte_size.unwrap_or(0),
                                    "shared": shared,
                                    "state": non_empty_state,
                                }));
                            }
                        }
                        "raw" => {
                            let found: Vec<(String, String, String, Option<i64>)> =
                                if let Some(cur) = cursor {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT envelope_id, object_path, object_hash, compressed_size \
                                         FROM raw_objects \
                                         WHERE session_id = ?1 AND envelope_id > ?2 \
                                         ORDER BY envelope_id ASC LIMIT ?3",
                                    )?;
                                    let out = stmt.query_map(params![session_id, cur, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                } else {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT envelope_id, object_path, object_hash, compressed_size \
                                         FROM raw_objects \
                                         WHERE session_id = ?1 \
                                         ORDER BY envelope_id ASC LIMIT ?2",
                                    )?;
                                    let out = stmt.query_map(params![session_id, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                };
                            for (envelope_id, object_path, object_hash, compressed_size) in found {
                                rows.push(json!({
                                    "kind": "raw",
                                    "key": envelope_id,
                                    "object_path": object_path,
                                    "object_hash": object_hash,
                                    "byte_size": compressed_size.unwrap_or(0),
                                    "shared": false,
                                    "state": Value::Null,
                                }));
                            }
                        }
                        _ => {
                            let found: Vec<(String, String, String, Option<i64>)> =
                                if let Some(cur) = cursor {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT object_id, object_path, object_hash, compressed_size \
                                         FROM render_objects \
                                         WHERE session_id = ?1 AND object_id > ?2 \
                                         ORDER BY object_id ASC LIMIT ?3",
                                    )?;
                                    let out = stmt.query_map(params![session_id, cur, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                } else {
                                    let mut stmt = conn.prepare_cached(
                                        "SELECT object_id, object_path, object_hash, compressed_size \
                                         FROM render_objects \
                                         WHERE session_id = ?1 \
                                         ORDER BY object_id ASC LIMIT ?2",
                                    )?;
                                    let out = stmt.query_map(params![session_id, remaining], |row| {
                                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                                    })?
                                    .collect::<Result<_, _>>()?;
                                    out
                                };
                            for (object_id, object_path, object_hash, compressed_size) in found {
                                rows.push(json!({
                                    "kind": "render",
                                    "key": object_id,
                                    "object_path": object_path,
                                    "object_hash": object_hash,
                                    "byte_size": compressed_size.unwrap_or(0),
                                    "shared": false,
                                    "state": Value::Null,
                                }));
                            }
                        }
                    }
                    remaining = (limit + 1) - (rows.len() as i64);
                }
            }
            let has_more = rows.len() > limit as usize;
            rows.truncate(limit as usize);
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "session_found": session_row.is_some() || owner_id.is_some(),
                "owner_id": owner_id,
                "tenant_id": session_row.as_ref().map(|(tid, _)| tid.as_str()),
                "deleted": deleted.is_some(),
                "objects": rows,
                "has_more": has_more,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 14. storage.session.owned.list.v2
    // -------------------------------------------------------------------------
    pub fn list_owned_sessions(
        &self,
        owner_id: &str,
        after_session_id: Option<&str>,
        limit: i64,
        deadline: Option<u128>,
    ) -> Result<Value, StoreError> {
        self.with_snapshot(deadline, |conn| {
            let fetch_limit = limit + 1;
            let mut found: Vec<(String, String, String)> = if let Some(after) = after_session_id {
                let mut stmt = conn.prepare_cached(
                    "SELECT session_id, tenant_id, owner_id \
                     FROM sessions \
                     WHERE owner_id = ?1 AND session_id > ?2 \
                     ORDER BY session_id ASC LIMIT ?3",
                )?;
                let out = stmt
                    .query_map(params![owner_id, after, fetch_limit], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?
                    .collect::<Result<_, _>>()?;
                out
            } else {
                let mut stmt = conn.prepare_cached(
                    "SELECT session_id, tenant_id, owner_id \
                     FROM sessions \
                     WHERE owner_id = ?1 \
                     ORDER BY session_id ASC LIMIT ?2",
                )?;
                let out = stmt
                    .query_map(params![owner_id, fetch_limit], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                    })?
                    .collect::<Result<_, _>>()?;
                out
            };
            let has_more = found.len() > limit as usize;
            found.truncate(limit as usize);
            let mut tomb_stmt = conn.prepare_cached(
                "SELECT session_id FROM session_tombstones WHERE session_id = ?1",
            )?;
            let mut sessions: Vec<Value> = Vec::with_capacity(found.len());
            for (sid, tid, oid) in found {
                let deleted = tomb_stmt
                    .query_row([&sid], |r| r.get::<_, String>(0))
                    .optional()?
                    .is_some();
                sessions.push(json!({
                    "session_id": sid,
                    "tenant_id": tid,
                    "owner_id": oid,
                    "deleted": deleted,
                }));
            }
            let commit_seq = Self::current_commit_seq(conn)?;
            Ok(json!({
                "sessions": sessions,
                "has_more": has_more,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    // -------------------------------------------------------------------------
    // 15. storage.render.unserved.health.v2
    // -------------------------------------------------------------------------
    pub fn read_unserved_render_health(&self, deadline: Option<u128>) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let cutoff =
            format_sqlite_naive_utc(observed_at - Duration::seconds(UNSERVED_RENDER_AFTER_SECS));
        self.with_snapshot(deadline, |conn| {
            let mut stmt = conn.prepare_cached(
                "SELECT o.session_id, COUNT(*) AS objects, SUM(o.event_count) AS events, MIN(o.created_at) AS oldest \
                 FROM render_generations g \
                 JOIN render_objects o ON o.generation_id = g.generation_id \
                 JOIN sessions s ON s.session_id = g.session_id \
                 WHERE g.state = 'pending' \
                   AND o.retired_at IS NULL \
                   AND o.event_count > 0 \
                   AND o.created_at < ?1 \
                   AND NOT EXISTS ( \
                       SELECT 1 FROM render_objects served \
                       WHERE served.generation_id = s.current_render_generation \
                         AND served.source_envelope_id = o.source_envelope_id \
                         AND served.retired_at IS NULL \
                   ) \
                 GROUP BY o.session_id \
                 ORDER BY MIN(o.created_at) ASC",
            )?;
            let rows: Vec<UnservedRenderRow> = stmt
                .query_map([&cutoff], |row| {
                    let oldest_raw: Option<String> = row.get(3)?;
                    let oldest_age_seconds = oldest_raw
                        .as_deref()
                        .and_then(parse_sqlite_utc)
                        .map(|dt| (observed_at - dt).num_seconds())
                        .unwrap_or(0);
                    Ok(UnservedRenderRow {
                        session_id: row.get(0)?,
                        objects: row.get(1)?,
                        events: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                        oldest_age_seconds,
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(compute_unserved_render_health(&rows))
        })
    }

    // -------------------------------------------------------------------------
    // 16. storage.churn.health.v2
    // -------------------------------------------------------------------------
    pub fn read_storage_churn_health(&self, deadline: Option<u128>) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let hour_ago = format_sqlite_naive_utc(observed_at - Duration::hours(1));
        let day_ago = format_sqlite_naive_utc(observed_at - Duration::days(1));
        self.with_snapshot(deadline, |conn| {
            let mut per_source_stmt = conn.prepare_cached(
                "SELECT machine_id, provider, opaque_source_id, COUNT(*) AS replacements \
                 FROM source_epochs \
                 WHERE close_reason = 'replaced' AND closed_at >= ?1 \
                 GROUP BY machine_id, provider, opaque_source_id \
                 ORDER BY COUNT(*) DESC",
            )?;
            let per_source: Vec<ChurnSourceRow> = per_source_stmt
                .query_map([&hour_ago], |row| {
                    Ok(ChurnSourceRow {
                        machine_id: row.get(0)?,
                        provider: row.get(1)?,
                        opaque_source_id: row.get(2)?,
                        replacements: row.get(3)?,
                    })
                })?
                .collect::<Result<_, _>>()?;

            let mut day_stmt = conn.prepare_cached(
                "SELECT e.provider, COUNT(DISTINCT e.source_epoch) AS replacements, \
                        COALESCE(SUM(r.compressed_size), 0) AS retired_raw_bytes \
                 FROM source_epochs e \
                 LEFT OUTER JOIN raw_objects r ON r.source_epoch = e.source_epoch \
                 WHERE e.close_reason = 'replaced' AND e.closed_at >= ?1 \
                 GROUP BY e.provider",
            )?;
            let day_rows: Vec<ChurnDayRow> = day_stmt
                .query_map([&day_ago], |row| {
                    Ok(ChurnDayRow {
                        provider: row.get(0)?,
                        replacements: row.get(1)?,
                        retired_raw_bytes: row.get(2)?,
                    })
                })?
                .collect::<Result<_, _>>()?;

            Ok(compute_churn_health(&per_source, &day_rows))
        })
    }
}

fn value_as_cursor_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn value_as_cursor_i64(value: &Value) -> Result<i64, StoreError> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| StoreError::Sqlite("invalid integer cursor".into())),
        Value::String(s) => s
            .parse::<i64>()
            .map_err(|_| StoreError::Sqlite("invalid integer cursor".into())),
        _ => Err(StoreError::Sqlite("invalid integer cursor".into())),
    }
}

fn map_rebuild_raw_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let range_start = crate::dto::read_int_or_decimal_text(row, "range_start")?;
    let range_end = crate::dto::read_int_or_decimal_text(row, "range_end")?;
    Ok(json!({
        "envelope_id": row.get::<_, String>(0)?,
        "tenant_id": row.get::<_, String>(1)?,
        "provider": row.get::<_, String>(2)?,
        "machine_id": row.get::<_, String>(3)?,
        "opaque_source_id": row.get::<_, String>(4)?,
        "source_epoch": row.get::<_, String>(5)?,
        "range_kind": row.get::<_, String>(6)?,
        "provenance_kind": row.get::<_, String>(7)?,
        "range_start": range_start,
        "range_end": range_end,
        "object_path": row.get::<_, String>(10)?,
        "object_hash": row.get::<_, String>(11)?,
    }))
}

fn map_rebuild_fact_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let at_raw: String = row.get(2)?;
    let payload_raw: String = row.get(5)?;
    let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
    Ok(json!({
        "id": row.get::<_, i64>(0)?,
        "kind": row.get::<_, String>(1)?,
        "at": encode_sqlite_datetime(Some(&at_raw)).unwrap_or(at_raw),
        "source_epoch": row.get::<_, String>(3)?,
        "source_position": row.get::<_, i64>(4)?,
        "payload": payload,
    }))
}

fn map_rebuild_render_candidate(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RebuildRenderCandidateRow> {
    Ok(RebuildRenderCandidateRow {
        source_envelope_id: row.get(0)?,
        object_path: row.get(1)?,
        object_hash: row.get(2)?,
        event_count: row.get(3)?,
        render_source: row.get(4)?,
        parser_revision: row.get(5)?,
        generation_id: row.get(6)?,
        commit_seq: row.get(7)?,
    })
}

fn map_rebuild_media_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": row.get::<_, i64>(0)?,
        "envelope_id": row.get::<_, Option<String>>(1)?,
        "media_hash": row.get::<_, String>(2)?,
        "ref_key": row.get::<_, String>(3)?,
        "object_path": row.get::<_, Option<String>>(4)?,
        "state": row.get::<_, String>(5)?,
    }))
}

fn map_rebuild_checked_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "envelope_id": row.get::<_, String>(0)?,
        "outcome": row.get::<_, String>(1)?,
        "revision": row.get::<_, String>(2)?,
    }))
}

// Keep BTreeMap import used if needed in future write-lane expansion
#[allow(dead_code)]
fn _keep_btreemap() -> BTreeMap<String, String> {
    BTreeMap::new()
}
