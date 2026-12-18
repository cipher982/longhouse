//! SQLite connection factories, schema initialization, embedding carry-over,
//! and deadline-aware `progress_handler` guards.

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use longhouse_core::catalog_rpc::monotonic_ns_now;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const SCHEMA_VERSION: i64 = 1;
// Bumping the generation discards `search.db` and the projector re-indexes from
// render objects; embeddings are carried over by content hash so a bump does not
// recompute vectors.
//
// v7 is one narrow, time-keyed index. Measured on a 7.7M-event store: the
// previous layout spent 7.07 GB (about 914 bytes per event) on metadata and
// indexes, mostly per-session strings repeated on every row, a 64-char hash
// key and a second metadata+FTS copy of the last 91 days. That copy existed
// only because insertion-order ids were not time order. With the rowid equal to
// `order_time_us << 11 | tie`, one newest-first walk serves every window (a
// window is a rowid range), and the same data is 1.1 GB of metadata. Text
// stays only in render objects; this store holds references plus FTS postings.
//
// Rejected FTS5 options, each measured: `detail=none|column` (the query
// compiler emits phrases, which then error), `columnsize=0` (incompatible with
// `contentless_delete`), `prefix=` (+129% size), mmap (capped at 2 GB of a 14
// GB file, device reads did not change). Tool output stays fully indexed at
// the 8 KB cap in `budget.rs`.
pub const SCHEMA_GENERATION: &str = "searchd-v7-narrow-time-keyed";
pub const WAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
/// Per-reader page cache. The old 2 MB default made a search read 15-52% more
/// bytes than a 64 MB cache does (real `search` on SQLite 3.51).
pub const READ_CACHE_KIB: i64 = 64 * 1024;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS search_meta (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    schema_version INTEGER NOT NULL,
    schema_generation TEXT NOT NULL,
    store_id TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    fts_analyzed_pages INTEGER
);
CREATE TABLE IF NOT EXISTS sessions (
    sid INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL UNIQUE,
    generation_id TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    desired_revision INTEGER NOT NULL,
    indexed_through INTEGER NOT NULL,
    object_count INTEGER NOT NULL,
    object_set_hash TEXT NOT NULL,
    event_count INTEGER NOT NULL,
    user_messages INTEGER NOT NULL,
    assistant_messages INTEGER NOT NULL,
    tool_calls INTEGER NOT NULL,
    is_sidechain INTEGER NOT NULL,
    hidden_from_default_timeline INTEGER,
    test_scope_visible INTEGER NOT NULL DEFAULT 0,
    user_hidden_from_timeline INTEGER NOT NULL DEFAULT 0,
    source_commit_seq INTEGER NOT NULL DEFAULT 0,
    tombstoned INTEGER NOT NULL DEFAULT 0,
    project TEXT,
    provider TEXT NOT NULL,
    environment TEXT NOT NULL,
    origin_kind TEXT,
    cwd TEXT,
    git_repo TEXT,
    started_at TEXT NOT NULL,
    published_at TEXT NOT NULL,
    device_id TEXT
);
CREATE INDEX IF NOT EXISTS ix_sessions_owner_revision
    ON sessions(owner_id, indexed_through, session_id);
-- Coverage accompanies every search. Keep provider order and the time range
-- together so neither query has to fetch the full session rows.
CREATE INDEX IF NOT EXISTS ix_sessions_coverage
    ON sessions(owner_id, provider, started_at);
CREATE TABLE IF NOT EXISTS objects (
    oid INTEGER PRIMARY KEY,
    object_id TEXT NOT NULL UNIQUE,
    sid INTEGER NOT NULL,
    generation_id TEXT NOT NULL,
    machine_id TEXT NOT NULL,
    opaque_source_id TEXT NOT NULL,
    source_epoch TEXT NOT NULL,
    event_count INTEGER NOT NULL,
    projection_hash TEXT NOT NULL,
    indexed_at TEXT NOT NULL,
    user_messages INTEGER,
    assistant_messages INTEGER,
    tool_calls INTEGER,
    is_sidechain INTEGER,
    added_revision INTEGER NOT NULL,
    removed_revision INTEGER
);
CREATE INDEX IF NOT EXISTS ix_objects_session ON objects(sid, object_id);
CREATE TABLE IF NOT EXISTS events (
    key INTEGER PRIMARY KEY,
    sid INTEGER NOT NULL,
    oid INTEGER NOT NULL,
    record_ordinal INTEGER NOT NULL,
    source_position INTEGER NOT NULL,
    event_subordinal INTEGER NOT NULL,
    role TEXT NOT NULL,
    interaction_kind TEXT NOT NULL DEFAULT 'provider_system',
    title_eligible INTEGER NOT NULL DEFAULT 0,
    tool_name TEXT,
    branch_kind TEXT,
    event_id TEXT NOT NULL,
    UNIQUE(oid, record_ordinal)
);
CREATE INDEX IF NOT EXISTS ix_events_session ON events(sid, key);
CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
    content_text,
    tool_output_text,
    content='',
    contentless_delete=1,
    tokenize='unicode61 remove_diacritics 2'
);
CREATE TABLE IF NOT EXISTS episode_embeddings (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    owner_id TEXT NOT NULL,
    generation_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    episode_ordinal INTEGER NOT NULL,
    event_index_start INTEGER,
    event_index_end INTEGER,
    start_order_time_us INTEGER,
    model TEXT NOT NULL,
    dims INTEGER NOT NULL,
    content_hash TEXT NOT NULL,
    embedding BLOB NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(session_id, episode_ordinal, model)
);
CREATE INDEX IF NOT EXISTS ix_episode_embeddings_session
    ON episode_embeddings(session_id);
CREATE TABLE IF NOT EXISTS embedding_publications (
    session_id TEXT NOT NULL,
    model TEXT NOT NULL,
    dims INTEGER NOT NULL,
    generation_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    expected_episode_count INTEGER NOT NULL,
    completed_at TEXT NOT NULL,
    PRIMARY KEY(session_id, model)
);
CREATE INDEX IF NOT EXISTS ix_embedding_publications_space
    ON embedding_publications(model, dims, generation_id, revision);
"#;

pub fn open_writer_database(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(anyhow!("searchd database path must not be a symlink"));
    }

    let mut corrupt = false;
    let header_corrupt = match fs::File::open(path) {
        Ok(mut f) => {
            use std::io::Read;
            let mut magic = [0u8; 16];
            match f.read(&mut magic) {
                Ok(0) => false,
                Ok(n) => n < 16 || &magic != b"SQLite format 3\0",
                Err(_) => true,
            }
        }
        Err(_) => false,
    };
    let incompatible = if header_corrupt {
        corrupt = true;
        true
    } else {
        match connect_writer(path) {
            Ok(conn) => {
                let inc = existing_store_is_incompatible(&conn);
                drop(conn);
                inc
            }
            Err(_) => {
                corrupt = true;
                true
            }
        }
    };

    let mut previous: Option<PathBuf> = None;
    if incompatible {
        if !corrupt {
            previous = set_aside_previous_store(path);
        }
        discard_derived_store(path);
    }

    let conn = connect_writer(path)?;
    initialize_schema(&conn)?;
    if let Some(prev) = previous {
        let _ = carry_over_embeddings(&conn, &prev);
        discard_derived_store(&prev);
    }
    Ok(conn)
}

pub fn open_reader_database(path: &Path) -> Result<Connection> {
    if path
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(anyhow!("searchd database path must not be a symlink"));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("open reader {}", path.display()))?;
    conn.execute_batch(&format!(
        "PRAGMA query_only=ON; PRAGMA busy_timeout=5000; PRAGMA cache_size=-{READ_CACHE_KIB};"
    ))?;
    Ok(conn)
}

fn connect_writer(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("open writer {}", path.display()))?;
    conn.execute_batch(&format!(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=5000;
         PRAGMA journal_size_limit={WAL_SIZE_LIMIT_BYTES};
         PRAGMA analysis_limit=400;"
    ))?;
    Ok(conn)
}

fn existing_store_is_incompatible(conn: &Connection) -> bool {
    let Ok(mut stmt) = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'",
    ) else {
        return true;
    };
    let tables: HashSet<String> = match stmt.query_map([], |r| r.get::<_, String>(0)) {
        Ok(rows) => rows.filter_map(Result::ok).collect(),
        Err(_) => return true,
    };
    if tables.is_empty() {
        return false;
    }
    if !tables.contains("search_meta") {
        return true;
    }
    let row: rusqlite::Result<(i64, String, String)> = conn.query_row(
        "SELECT schema_version, schema_generation, store_id FROM search_meta WHERE singleton = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    );
    match row {
        Ok((ver, gen, sid)) => {
            ver != SCHEMA_VERSION || gen != SCHEMA_GENERATION || Uuid::parse_str(&sid).is_err()
        }
        Err(_) => true,
    }
}

fn set_aside_previous_store(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy();
    let prev = path.with_file_name(format!("{name}.previous"));
    discard_derived_store(&prev);
    if fs::rename(path, &prev).is_err() {
        discard_derived_store(&prev);
        return None;
    }
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    if wal.exists() {
        let prev_wal = PathBuf::from(format!("{}-wal", prev.display()));
        let _ = fs::rename(&wal, &prev_wal);
    }
    Some(prev)
}

fn discard_derived_store(path: &Path) {
    let _ = fs::remove_file(path);
    let _ = fs::remove_file(format!("{}-wal", path.display()));
    let _ = fs::remove_file(format!("{}-shm", path.display()));
}

fn initialize_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(SCHEMA_SQL)?;
    let existing: rusqlite::Result<(i64, String)> = conn.query_row(
        "SELECT schema_version, schema_generation FROM search_meta WHERE singleton = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    );
    match existing {
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            let now = Utc::now().to_rfc3339();
            conn.execute(
                "INSERT INTO search_meta(singleton, schema_version, schema_generation, store_id, updated_at)
                 VALUES (1, ?1, ?2, ?3, ?4)",
                rusqlite::params![SCHEMA_VERSION, SCHEMA_GENERATION, Uuid::new_v4().to_string(), now],
            )?;
        }
        Ok((ver, gen)) if ver == SCHEMA_VERSION && gen == SCHEMA_GENERATION => {}
        Ok(_) => {
            return Err(anyhow!(
                "incompatible derived search store survived rebuild"
            ))
        }
        Err(err) => return Err(err.into()),
    }
    Ok(())
}

fn carry_over_embeddings(conn: &Connection, previous: &Path) -> Result<usize> {
    conn.execute(
        "ATTACH DATABASE ?1 AS previous",
        [previous.to_string_lossy().as_ref()],
    )?;
    let res = (|| -> Result<usize> {
        let mut old_cols = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA previous.table_info(episode_embeddings)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows.flatten() {
                old_cols.insert(col);
            }
        }
        let mut new_cols = Vec::new();
        let mut required = HashSet::new();
        {
            let mut stmt = conn.prepare("PRAGMA main.table_info(episode_embeddings)")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })?;
            for item in rows.flatten() {
                if item.1 != 0 && item.2.is_none() && item.3 == 0 {
                    required.insert(item.0.clone());
                }
                new_cols.push(item.0);
            }
        }
        if old_cols.is_empty()
            || !required.is_subset(&old_cols)
            || !old_cols.contains("start_order_time_us")
        {
            return Ok(0);
        }
        let shared: Vec<String> = new_cols
            .into_iter()
            .filter(|c| c != "id" && old_cols.contains(c))
            .collect();
        let cols_sql = shared.join(", ");
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let sql = format!(
            "INSERT OR IGNORE INTO main.episode_embeddings ({cols_sql})
             SELECT {cols_sql} FROM previous.episode_embeddings WHERE start_order_time_us IS NOT NULL"
        );
        match conn.execute(&sql, []) {
            Ok(n) => {
                conn.execute_batch("COMMIT")?;
                Ok(n)
            }
            Err(err) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(err.into())
            }
        }
    })();
    let _ = conn.execute("DETACH DATABASE previous", []);
    res
}

/// Install a `sqlite3_progress_handler` that aborts a query once `CLOCK_MONOTONIC`
/// exceeds `deadline_mono_ns`. Cleared automatically on drop.
pub struct DeadlineGuard<'a> {
    conn: &'a Connection,
}

impl<'a> DeadlineGuard<'a> {
    pub fn arm(conn: &'a Connection, deadline_mono_ns: u64) -> Self {
        let _ = conn.progress_handler(10_000, Some(move || monotonic_ns_now() > deadline_mono_ns));
        Self { conn }
    }
}

impl Drop for DeadlineGuard<'_> {
    fn drop(&mut self) {
        let _ = self.conn.progress_handler(0, None::<fn() -> bool>);
    }
}
