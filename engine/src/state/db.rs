//! Shared SQLite connection for the Machine Agent's local state.
//!
//! Same DB as the Python shipper v2: `~/.longhouse/agent/longhouse-shipper.db`.
//! Forward/backward compatible — both Python and Rust can read/write.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::config;

/// Default DB filename (same as Python).
const DB_FILENAME: &str = "longhouse-shipper.db";

/// Resolve the configured DB path (or default) without touching the file.
///
/// # Tests may not resolve the default
///
/// Under `cfg(test)` passing `None` panics instead of returning the real
/// database path. Six tests in `state/source_epoch.rs` called `open_db(None)`
/// and spent months quietly writing into a developer's live 9.7GB shipper
/// database — a fake `codex` epoch was found sitting in it, first written in
/// July. That also made one of them fail, because state survived between runs,
/// and Linux CI never saw any of it since the default path does not exist
/// there.
///
/// A test that wants a database wants a temporary one. Making the wrong call
/// loud is cheaper than auditing for it again: the panic names the fix, and it
/// cannot reach a real machine because it compiles only into test binaries.
///
/// The stronger fix is to delete the hazard from the signature — `open_db(&Path)`
/// plus a separate `open_default_db()` — so the mistake is unrepresentable
/// rather than caught at runtime. That was considered and rejected here: it is
/// 136 call sites across 27 files, and the usual argument for it does not apply
/// to this crate. That argument is that `cfg(test)` misses integration tests,
/// which compile the library without it. This crate has no `[lib]` target —
/// only two `[[bin]]`s — and `engine/tests/*.rs` drive the built binaries
/// through `Command` rather than importing anything here, so no integration
/// test can reach this function at all. If a `[lib]` target is ever added, that
/// reasoning expires and the signature should change.
pub fn resolve_db_path(db_path: Option<&Path>) -> Result<PathBuf> {
    match db_path {
        Some(p) => Ok(p.to_path_buf()),
        None => {
            #[cfg(test)]
            panic!(
                "tests must not open the default shipper database — it is the real \
                 ~/.longhouse/agent/{DB_FILENAME}. Pass Some(temp_dir.join(\"state.db\")) instead."
            );
            #[cfg(not(test))]
            default_db_path()
        }
    }
}

/// Open a fresh connection to an *already-initialized* shipper DB.
///
/// Skips the schema bootstrap `open_db` runs at startup. Use this on the hot
/// path (per-job prepare/ship) once `open_db` has been called once for the
/// process lifetime. Only sets the per-connection PRAGMAs — `journal_mode=WAL`
/// is a database-level setting persisted to the file by the cold open.
pub fn open_connection(db_path: &Path) -> Result<Connection> {
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening SQLite DB: {}", db_path.display()))?;
    configure_fast_connection(&conn)?;
    Ok(conn)
}

/// Open an *existing* shipper DB without `SQLITE_OPEN_CREATE`.
///
/// Used by `ConnectionPool` so a deleted or replaced canonical DB path fails
/// loudly instead of creating an empty schema-less database file on disk.
pub fn open_existing_connection(db_path: &Path) -> Result<Connection> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .with_context(|| format!("opening existing SQLite DB: {}", db_path.display()))?;
    configure_fast_connection(&conn)?;
    Ok(conn)
}

fn configure_fast_connection(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=5000;
         PRAGMA cache_size=-4096;",
    )?;
    Ok(())
}
/// Which shipping lane a pooled connection is writing for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterLane {
    Live,
    Backlog,
}

/// How long a connection waits for SQLite's writer lock before failing.
const WRITER_WAIT: Duration = Duration::from_millis(5_000);
/// How often a live writer looks for the lock while it waits.
const LIVE_WRITER_POLL: Duration = Duration::from_millis(1);

/// Make a pooled connection wait for the writer the way its lane should.
///
/// SQLite has no queue for its one writer lock: a waiter sleeps and tries
/// again, and its default sleeps grow to 100 ms. Whoever tries the moment the
/// lock frees takes it, so during an import the sixteen backlog jobs kept
/// taking it back from a live job that was asleep. A live connection looks
/// every millisecond instead, so it takes the writer as soon as the current
/// (short) backlog transaction ends. Backlog keeps SQLite's default backoff.
/// Both give up after the same 5 s. Set on every lease: pooled connections
/// move between lanes.
pub fn set_writer_lane(conn: &Connection, lane: WriterLane) -> rusqlite::Result<()> {
    match lane {
        WriterLane::Live => conn.busy_handler(Some(wait_for_writer_live)),
        WriterLane::Backlog => conn.busy_timeout(WRITER_WAIT),
    }
}

fn wait_for_writer_live(attempts: i32) -> bool {
    let polls = WRITER_WAIT.as_millis() / LIVE_WRITER_POLL.as_millis();
    if u128::try_from(attempts).unwrap_or(u128::MAX) >= polls {
        return false;
    }
    std::thread::sleep(LIVE_WRITER_POLL);
    true
}

/// Whether an error chain is SQLite refusing the lock (`SQLITE_BUSY` or
/// `SQLITE_LOCKED`): contention that passes, not a fault in the source.
pub fn is_sqlite_lock_contention(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(ffi_err, _))
                if matches!(
                    ffi_err.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

/// Open a fresh connection to an already-initialized shipper DB with a custom busy timeout.
///
/// Skips the full schema bootstrap `open_db` runs at startup. Suitable for fast-path
/// client processes that only need to record state or query bindings without stalling.
pub fn open_client_connection(db_path: &Path, busy_timeout: Duration) -> Result<Connection> {
    let on_disk = !is_sqlite_keyword_path(db_path);
    if on_disk {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating DB directory: {}", parent.display()))?;
            #[cfg(unix)]
            restrict_agent_dir(parent);
        }
        #[cfg(unix)]
        restrict_db_files(db_path)?;
    }
    let conn = Connection::open(db_path)
        .with_context(|| format!("opening SQLite DB: {}", db_path.display()))?;
    conn.busy_timeout(busy_timeout)?;
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         PRAGMA synchronous=NORMAL;
         CREATE TABLE IF NOT EXISTS session_phase_state (
             session_id TEXT PRIMARY KEY,
             provider TEXT NOT NULL,
             phase TEXT NOT NULL,
             tool_name TEXT,
             source TEXT NOT NULL,
             observed_at TEXT NOT NULL,
             run_id TEXT,
             revision INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS session_binding (
             path TEXT PRIMARY KEY,
             session_id TEXT NOT NULL,
             provider TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             provider_session_id TEXT,
             state TEXT NOT NULL DEFAULT 'active',
             bound_at TEXT,
             last_seen_at TEXT
         );",
    )?;
    Ok(conn)
}

/// Open (or create) the shipper database with WAL mode and proper pragmas.
pub fn open_db(db_path: Option<&Path>) -> Result<Connection> {
    let path = resolve_db_path(db_path)?;
    // `:memory:` is a SQLite keyword, not a file. Creating it as one to set a
    // mode leaves a stray `:memory:` file in whatever directory the process
    // happened to be in, so the on-disk work is skipped for it entirely.
    let on_disk = !is_sqlite_keyword_path(&path);

    // Ensure parent directory exists
    if on_disk {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating DB directory: {}", parent.display()))?;
            #[cfg(unix)]
            restrict_agent_dir(parent);
        }

        #[cfg(unix)]
        restrict_db_files(&path)?;
    }

    let conn = Connection::open(&path)
        .with_context(|| format!("opening SQLite DB: {}", path.display()))?;

    // Pragmas matching Python shipper
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;
         PRAGMA synchronous=NORMAL;
         PRAGMA busy_timeout=5000;",
    )?;

    // Create tables
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS file_state (
            path TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            queued_offset INTEGER NOT NULL DEFAULT 0,
            acked_offset INTEGER NOT NULL DEFAULT 0,
            file_identity TEXT,
            acked_cursor_fingerprint TEXT,
            session_id TEXT,
            provider_session_id TEXT,
            last_updated TEXT NOT NULL
        );

        -- The v1 pointer spool is gone; storage-v2 ships from source epochs.
        DROP TABLE IF EXISTS spool_queue;

        CREATE TABLE IF NOT EXISTS session_binding (
            path TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            provider_session_id TEXT,
            state TEXT NOT NULL DEFAULT 'active',
            bound_at TEXT,
            last_seen_at TEXT
        );

        CREATE TABLE IF NOT EXISTS session_phase_state (
            session_id TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            phase TEXT NOT NULL,
            tool_name TEXT,
            source TEXT NOT NULL,
            observed_at TEXT NOT NULL,
            run_id TEXT,
            revision INTEGER NOT NULL DEFAULT 0
        );

        -- Both held a run binding derived from observation windows. Phase rows
        -- now carry the run their producer observed them in, so the timestamp
        -- join these existed for is gone; the tables are dropped rather than
        -- migrated because they are presentation state that rebuilds.
        DROP TABLE IF EXISTS session_run_binding;
        DROP TABLE IF EXISTS session_run_window;

        -- Sessions a Runtime Host answered 410 session_deleted for, scoped to
        -- that host and rechecked hourly, so the shipper passes their bytes
        -- over instead of offering each new turn to a host that refuses it
        -- (state::deleted_session). The first form of this table recorded a deletion for good and for
        -- any host; its rows are dropped and the next 410 records afresh.
        DROP TABLE IF EXISTS deleted_session;
        CREATE TABLE IF NOT EXISTS session_tombstone (
            session_id TEXT PRIMARY KEY,
            host_key TEXT NOT NULL,
            detail TEXT NOT NULL,
            deleted_at TEXT NOT NULL,
            checked_at TEXT NOT NULL
        );

        -- Source records too large to ship, each sent as a same-length
        -- stand-in instead (state::skipped_source_record). The shipper reads
        -- an epoch's rows to parse what the host holds; local health counts
        -- them so the skip is never silent.
        -- Transcript lines that are not UTF-8: shipped raw, shown as a
        -- notice, counted for local health (state::skipped_source_record).
        CREATE TABLE IF NOT EXISTS unreadable_source_line (
            source_epoch TEXT NOT NULL,
            range_start INTEGER NOT NULL,
            provider TEXT NOT NULL,
            source_path TEXT NOT NULL,
            seen_at TEXT NOT NULL,
            PRIMARY KEY (source_epoch, range_start)
        );

        CREATE TABLE IF NOT EXISTS skipped_source_record (
            source_epoch TEXT NOT NULL,
            range_start INTEGER NOT NULL,
            range_end INTEGER NOT NULL,
            provider TEXT NOT NULL,
            source_path TEXT NOT NULL,
            skipped_at TEXT NOT NULL,
            PRIMARY KEY (source_epoch, range_start)
        );

        CREATE TABLE IF NOT EXISTS preview_workspace (
            session_id TEXT PRIMARY KEY,
            cwd TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS preview_link (
            session_id TEXT NOT NULL,
            digest BLOB NOT NULL,
            PRIMARY KEY (session_id, digest)
        );

        CREATE TABLE IF NOT EXISTS session_title_state (
            session_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            first_user_message TEXT NOT NULL,
            source TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS unmanaged_process_binding_state (
            provider TEXT NOT NULL,
            provider_session_id TEXT NOT NULL,
            source_path TEXT,
            pid INTEGER NOT NULL,
            process_start_time TEXT NOT NULL,
            process_start_time_key TEXT NOT NULL,
            cwd TEXT,
            observed_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (provider, provider_session_id)
        );

        CREATE TABLE IF NOT EXISTS source_epoch_registry (
            source_epoch TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            opaque_source_id TEXT NOT NULL,
            file_incarnation TEXT NOT NULL,
            predecessor_epoch TEXT,
            start_reason TEXT NOT NULL,
            max_observed_len INTEGER NOT NULL,
            source_revision TEXT,
            bound_session_id TEXT,
            provider_session_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            ended_at TEXT,
            end_reason TEXT
        );

        -- Sidecar revisions a source has held, so a value it flips back to
        -- does not open another epoch (see source_epoch::sidecar_revision_seen).
        CREATE TABLE IF NOT EXISTS source_epoch_seen_revision (
            provider TEXT NOT NULL,
            opaque_source_id TEXT NOT NULL,
            source_revision TEXT NOT NULL,
            first_seen_at TEXT NOT NULL,
            PRIMARY KEY (provider, opaque_source_id, source_revision)
        ) WITHOUT ROWID;

        CREATE TABLE IF NOT EXISTS source_epoch_lane_state (
            source_epoch TEXT NOT NULL,
            lane TEXT NOT NULL,
            last_position INTEGER NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (source_epoch, lane),
            FOREIGN KEY (source_epoch) REFERENCES source_epoch_registry(source_epoch)
        );

        -- The bytes just before the end of the last prepared range, as a hash,
        -- so a source rewritten in place under the cursor is noticed
        -- (source_epoch::content_anchor_holds). Losing a row only skips one check.
        CREATE TABLE IF NOT EXISTS source_epoch_content_anchor (
            source_epoch TEXT PRIMARY KEY,
            position INTEGER NOT NULL,
            tail_len INTEGER NOT NULL,
            tail_sha256 TEXT NOT NULL
        );

        -- Keep the last acknowledged checkpoint when preparing another
        -- range. The original table stays writable by the rollback binary.
        CREATE TABLE IF NOT EXISTS source_epoch_previous_anchor (
            source_epoch TEXT PRIMARY KEY,
            position INTEGER NOT NULL,
            tail_len INTEGER NOT NULL,
            tail_sha256 TEXT NOT NULL,
            last_clock TEXT
        );

        CREATE TABLE IF NOT EXISTS pending_source_envelope (
            source_epoch TEXT PRIMARY KEY,
            source_path TEXT NOT NULL,
            range_start INTEGER NOT NULL,
            range_end INTEGER NOT NULL,
            envelope_id TEXT NOT NULL,
            request_body_zstd BLOB NOT NULL,
            media_objects_zstd BLOB NOT NULL,
            raw_bytes INTEGER NOT NULL,
            event_count INTEGER NOT NULL,
            has_reply_evidence INTEGER NOT NULL,
            has_more INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            attempt_count INTEGER NOT NULL DEFAULT 0,
            last_attempt_at TEXT,
            blocked_at TEXT,
            block_kind TEXT,
            block_detail TEXT,
            -- When this row should next be looked at. NOT NULL on purpose:
            -- classification may postpone work, never remove it from
            -- consideration. See the migration in this file for why.
            wake_at TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00',
            FOREIGN KEY (source_epoch) REFERENCES source_epoch_registry(source_epoch)
        );

        CREATE TABLE IF NOT EXISTS pending_source_envelope_supersession (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source_epoch TEXT NOT NULL,
            envelope_id TEXT NOT NULL,
            old_request_body_zstd BLOB NOT NULL,
            new_request_body_zstd BLOB NOT NULL,
            reason TEXT NOT NULL,
            proof_json TEXT NOT NULL DEFAULT '{}',
            created_at TEXT NOT NULL,
            FOREIGN KEY (source_epoch) REFERENCES source_epoch_registry(source_epoch)
        );

        CREATE TABLE IF NOT EXISTS cursor_store_root_state (
            conversation_uuid TEXT PRIMARY KEY,
            root_blob_id TEXT NOT NULL,
            message_blob_ids_json TEXT,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS cursor_store_raw_record (
            source_epoch TEXT NOT NULL,
            record_hash TEXT NOT NULL,
            source_position INTEGER NOT NULL,
            record_bytes BLOB NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (source_epoch, record_hash),
            UNIQUE (source_epoch, source_position),
            FOREIGN KEY (source_epoch) REFERENCES source_epoch_registry(source_epoch)
        );

        CREATE TABLE IF NOT EXISTS cursor_store_capture_cursor (
            source_epoch TEXT PRIMARY KEY,
            last_blob_id TEXT,
            updated_at TEXT NOT NULL,
            cycle_store_stamp TEXT,
            FOREIGN KEY (source_epoch) REFERENCES source_epoch_registry(source_epoch)
        );

        -- What the last complete pass over a Cursor store left behind, keyed by
        -- the path of the store: enough to say that it is unchanged and owes
        -- the host nothing, without opening it. Absent means read it.
        CREATE TABLE IF NOT EXISTS cursor_store_rest (
            store_path TEXT PRIMARY KEY,
            source_epoch TEXT NOT NULL,
            conversation_uuid TEXT NOT NULL,
            rest_key TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        -- The OpenCode counterpart: the rest key of the last walk over a
        -- database that found nothing to ship, so a restart does not walk an
        -- unchanged database again. A projection; absent means walk it.
        CREATE TABLE IF NOT EXISTS opencode_database_rest (
            db_path TEXT PRIMARY KEY,
            rest_key TEXT NOT NULL,
            wake_ms INTEGER,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS source_inventory (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            schema_version INTEGER NOT NULL,
            generation INTEGER NOT NULL,
            content_sha256 TEXT NOT NULL,
            observed_at TEXT NOT NULL,
            scan_duration_ms INTEGER NOT NULL,
            scan_error_count INTEGER NOT NULL,
            source_count INTEGER NOT NULL,
            source_bytes INTEGER NOT NULL,
            wal_bytes INTEGER NOT NULL,
            footprint_bytes INTEGER NOT NULL,
            providers_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS history_reconciliation (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            open_attempt_id INTEGER,
            open_inventory_generation INTEGER,
            open_content_sha256 TEXT,
            open_discovered_source_count INTEGER,
            open_scan_error_count INTEGER,
            open_started_at TEXT,
            sealed_attempt_id INTEGER,
            sealed_inventory_generation INTEGER,
            sealed_content_sha256 TEXT,
            sealed_at TEXT
        );

        -- A second copy of the machine's import scope (the file in the machine
        -- directory is the one people edit). It survives that file being
        -- deleted, which is what tells such a machine apart from one that
        -- shipped everything before scopes existed.
        CREATE TABLE IF NOT EXISTS import_scope_state (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            scope_json TEXT NOT NULL,
            recorded_at TEXT NOT NULL
        );

        -- The tenant and device this install's source lineage was shipped
        -- under (state/shipping_identity.rs).
        CREATE TABLE IF NOT EXISTS shipping_identity (
            singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
            tenant_id TEXT NOT NULL,
            machine_id TEXT NOT NULL,
            recorded_at TEXT NOT NULL
        );",
    )?;

    let file_state_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(file_state)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    // The clock the parse of the range ending at `position` ended on. The next
    // range's parse starts from it, so a record with no clock of its own that
    // opens an envelope sorts beside its neighbours, and the host, given the
    // same value in the capture witness, renders it identically.
    let anchor_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(source_epoch_content_anchor)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !anchor_columns.contains("last_clock") {
        conn.execute_batch("ALTER TABLE source_epoch_content_anchor ADD COLUMN last_clock TEXT;")?;
    }
    if !file_state_columns.contains("file_identity") {
        conn.execute_batch("ALTER TABLE file_state ADD COLUMN file_identity TEXT;")?;
    }

    // Phase rows carry the run the producer observed them in, so the status
    // projection attributes a phase by identity rather than by timestamp.
    // Presentation state: a NULL run_id is a row that predates the column or a
    // producer that could not name its run, and reads as unknown.
    let phase_state_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(session_phase_state)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !phase_state_columns.contains("run_id") {
        conn.execute_batch("ALTER TABLE session_phase_state ADD COLUMN run_id TEXT;")?;
    }
    if !file_state_columns.contains("acked_cursor_fingerprint") {
        conn.execute_batch("ALTER TABLE file_state ADD COLUMN acked_cursor_fingerprint TEXT;")?;
    }

    // A binding records which Longhouse session owns a transcript path. It does
    // not record which provider thread it was made for, and without that a
    // binding inherited from a managed parent is indistinguishable from one
    // written deliberately for a forked child. Longhouse-initiated forks record
    // the thread id they bound, so the shipper can tell "bound for this thread"
    // from "inherited by the file that happened to appear next".
    let session_binding_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(session_binding)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !session_binding_columns.contains("provider_session_id") {
        conn.execute_batch("ALTER TABLE session_binding ADD COLUMN provider_session_id TEXT;")?;
    }
    // A binding is the durable statement that a transcript path belongs to a
    // Longhouse session. It also has to say whether that ownership is still
    // live, because a session that exits still owes its unshipped records: the
    // replication debt outlives the owner. Without a state column the only
    // choices are to forget an exited owner (and lose its tail) or to treat it
    // as live forever.
    if !session_binding_columns.contains("state") {
        conn.execute_batch(
            "ALTER TABLE session_binding ADD COLUMN state TEXT NOT NULL DEFAULT 'active';",
        )?;
    }
    if !session_binding_columns.contains("bound_at") {
        conn.execute_batch("ALTER TABLE session_binding ADD COLUMN bound_at TEXT;")?;
    }
    if !session_binding_columns.contains("last_seen_at") {
        conn.execute_batch("ALTER TABLE session_binding ADD COLUMN last_seen_at TEXT;")?;
    }

    // Media objects move out of the database as files: the row keeps the
    // reference, the payload store keeps the bytes. `media_objects_len` is what
    // the outbox cap counts, so a file-backed row and a legacy blob row are
    // measured the same way.
    let pending_envelope_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(pending_source_envelope)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    for (column, ddl) in [
        ("media_objects_path", "TEXT"),
        ("media_objects_sha256", "TEXT"),
        ("media_objects_len", "INTEGER"),
        ("request_body_path", "TEXT"),
        ("request_body_sha256", "TEXT"),
        ("request_body_len", "INTEGER"),
    ] {
        if !pending_envelope_columns.contains(column) {
            conn.execute_batch(&format!(
                "ALTER TABLE pending_source_envelope ADD COLUMN {column} {ddl};"
            ))?;
        }
    }

    // Cursor raw records move to the payload store too. `record_bytes_len` is
    // what the drain and the accounting read, so a file-backed row and a legacy
    // blob row are measured the same way; existing rows are backfilled once from
    // the bytes they still hold.
    let raw_record_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(cursor_store_raw_record)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !raw_record_columns.contains("record_bytes_len") {
        conn.execute_batch(
            "ALTER TABLE cursor_store_raw_record ADD COLUMN record_bytes_len INTEGER;
             UPDATE cursor_store_raw_record SET record_bytes_len = length(record_bytes)
             WHERE record_bytes_len IS NULL;",
        )?;
    }

    // Which state of the Cursor store the blob walk's current cycle began
    // against, so a walk that reached the end of an unchanged store is not
    // repeated. Absent on existing rows: an unknown stamp walks again once.
    let capture_cursor_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(cursor_store_capture_cursor)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !capture_cursor_columns.contains("cycle_store_stamp") {
        conn.execute_batch(
            "ALTER TABLE cursor_store_capture_cursor ADD COLUMN cycle_store_stamp TEXT;",
        )?;
    }

    // Deletion migration, not a rewrite: `live_file_state` had no reader or
    // writer anywhere in the engine (only its own DDL), and its rows describe
    // v1 per-file offsets that `source_epoch_lane_state` owns now. Dropping it
    // here is what makes the removal real for databases created before
    // 2026-09-17 instead of only for fresh ones.
    conn.execute_batch("DROP TABLE IF EXISTS live_file_state;")?;

    let session_phase_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(session_phase_state)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !session_phase_columns.contains("revision") {
        // Existing ledgers start at zero. The first accepted write after the
        // upgrade allocates the first monotonic revision; timestamp ordering
        // remains the LWW truth coordinate.
        conn.execute_batch(
            "ALTER TABLE session_phase_state
             ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;",
        )?;
    }

    let unmanaged_binding_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(unmanaged_process_binding_state)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !unmanaged_binding_columns.contains("process_start_time_key") {
        conn.execute_batch(
            "ALTER TABLE unmanaged_process_binding_state
             ADD COLUMN process_start_time_key TEXT NOT NULL DEFAULT '';",
        )?;
    }

    let source_epoch_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(source_epoch_registry)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !source_epoch_columns.contains("source_revision") {
        conn.execute_batch("ALTER TABLE source_epoch_registry ADD COLUMN source_revision TEXT;")?;
    }
    if !source_epoch_columns.contains("bound_session_id") {
        conn.execute_batch("ALTER TABLE source_epoch_registry ADD COLUMN bound_session_id TEXT;")?;
    }
    if !source_epoch_columns.contains("provider_session_id") {
        conn.execute_batch(
            "ALTER TABLE source_epoch_registry ADD COLUMN provider_session_id TEXT;",
        )?;
    }

    let pending_envelope_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(pending_source_envelope)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !pending_envelope_columns.contains("blocked_at") {
        conn.execute_batch(
            "ALTER TABLE pending_source_envelope ADD COLUMN blocked_at TEXT;
             ALTER TABLE pending_source_envelope ADD COLUMN block_kind TEXT;
             ALTER TABLE pending_source_envelope ADD COLUMN block_detail TEXT;",
        )?;
    }
    if !pending_envelope_columns.contains("wake_at") {
        // When this row should next be looked at.
        //
        // Blocking a source used to remove it from consideration outright.
        // Removing that filter fixed the absorbing state and replaced it with
        // the opposite problem: every blocked row is now woken on every restart
        // and re-examined on every watcher tick, each costing a Runtime Host
        // manifest fetch. Unbounded re-examination is how "always schedulable"
        // becomes a load incident.
        //
        // `wake_at` is what lets classification *postpone* a row without ever
        // removing it. Existing rows default to the epoch so nothing is
        // stranded by the migration: an old row is due immediately, gets one
        // examination, and is then scheduled properly.
        conn.execute_batch(
            "ALTER TABLE pending_source_envelope
             ADD COLUMN wake_at TEXT NOT NULL DEFAULT '1970-01-01T00:00:00+00:00';",
        )?;
    }

    let supersession_columns: std::collections::HashSet<String> = conn
        .prepare("PRAGMA table_info(pending_source_envelope_supersession)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<_, _>>()?;
    if !supersession_columns.contains("proof_json") {
        conn.execute_batch(
            "ALTER TABLE pending_source_envelope_supersession
             ADD COLUMN proof_json TEXT NOT NULL DEFAULT '{}';",
        )?;
    }
    // Supersession rows are an audit trail, and each stored both exact request
    // bodies in full — roughly 2.4MB per row, 1.29GB across 539 rows on the
    // machine that motivated this, second only to the Cursor store. Nothing in
    // production reads them back; the only `SELECT`s are in tests.
    //
    // Digest and length keep what the audit actually needs: proof of which body
    // replaced which. The bodies themselves are cleared here, once, so the space
    // is recovered on databases that already grew.
    if !supersession_columns.contains("old_request_body_sha256") {
        conn.execute_batch(
            "ALTER TABLE pending_source_envelope_supersession
                 ADD COLUMN old_request_body_sha256 TEXT;
             ALTER TABLE pending_source_envelope_supersession
                 ADD COLUMN new_request_body_sha256 TEXT;
             ALTER TABLE pending_source_envelope_supersession
                 ADD COLUMN old_request_body_len INTEGER;
             ALTER TABLE pending_source_envelope_supersession
                 ADD COLUMN new_request_body_len INTEGER;",
        )?;
        // Backfill lengths before dropping the bytes. The digest cannot be
        // computed in SQLite, so historical rows keep a null hash rather than a
        // wrong one — length plus reason still identifies them, and inventing a
        // hash would be worse than admitting it was never recorded.
        conn.execute_batch(
            "UPDATE pending_source_envelope_supersession
                SET old_request_body_len = length(old_request_body_zstd),
                    new_request_body_len = length(new_request_body_zstd);
             UPDATE pending_source_envelope_supersession
                SET old_request_body_zstd = x'', new_request_body_zstd = x'';",
        )?;
    }

    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_session_phase_provider_observed
         ON session_phase_state(provider, observed_at DESC);

         CREATE INDEX IF NOT EXISTS idx_unmanaged_process_binding_observed
         ON unmanaged_process_binding_state(provider, observed_at DESC);

         CREATE UNIQUE INDEX IF NOT EXISTS idx_source_epoch_current
         ON source_epoch_registry(provider, opaque_source_id)
         WHERE ended_at IS NULL;

         -- Covering partial indexes for `query_epoch_progress()` so the periodic
         -- status projection aggregates active epochs without cold full-table reads.
         CREATE INDEX IF NOT EXISTS idx_source_epoch_active_progress
         ON source_epoch_registry(provider, source_epoch, max_observed_len)
         WHERE ended_at IS NULL;

         CREATE INDEX IF NOT EXISTS idx_source_epoch_lane_durable
         ON source_epoch_lane_state(source_epoch, last_position)
         WHERE lane = 'durable';

         CREATE INDEX IF NOT EXISTS idx_source_epoch_incarnation
         ON source_epoch_registry(provider, opaque_source_id, file_incarnation, created_at DESC);

         CREATE INDEX IF NOT EXISTS idx_pending_source_envelope_path
         ON pending_source_envelope(source_path, created_at);

         CREATE INDEX IF NOT EXISTS idx_pending_source_envelope_wake
         ON pending_source_envelope(wake_at, source_epoch);

         CREATE INDEX IF NOT EXISTS idx_pending_source_supersession_epoch
         ON pending_source_envelope_supersession(source_epoch, created_at);

         -- The Cursor drain asks, per drained hash, whether any epoch still holds
         -- live bytes for it. The primary key leads with source_epoch, so without
         -- this index every probe scanned the whole table. On cinder
         -- (2026-11-11: 850k rows, 128MB) one probe took ~40ms, a 128-record
         -- batch ~16s of a full core inside an IMMEDIATE transaction, every 30s.
         -- Partial on live rows only: ~70k entries, ~5MB, built in <0.1s.
         CREATE INDEX IF NOT EXISTS idx_cursor_store_raw_record_live_hash
         ON cursor_store_raw_record(record_hash)
         WHERE record_bytes_len > 0;",
    )?;

    tracing::debug!("Opened shipper DB: {}", path.display());
    Ok(conn)
}

/// Does this path name an in-memory database rather than a file on disk?
///
/// SQLite reads `:memory:` and the empty string as "no file". Everything the
/// private-mode work does — creating the file, chmodding it and its WAL
/// sidecars — is meaningless for those and would create real files named after
/// the keyword.
fn is_sqlite_keyword_path(path: &Path) -> bool {
    matches!(path.to_str(), Some(":memory:") | Some(""))
}

/// Tighten `~/.longhouse/agent` to 0700 when that is where this database lives.
///
/// Scoped to the agent directory on purpose. `open_db` is also called with
/// temporary paths whose parent is the shared system temp directory, and a
/// chmod 0700 on that would be a far worse bug than the one being fixed. A
/// directory Longhouse does not own keeps the mode its owner chose.
#[cfg(unix)]
fn restrict_agent_dir(parent: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let Ok(agent_dir) = config::get_agent_dir() else {
        return;
    };
    if parent != agent_dir {
        return;
    }
    if let Err(err) = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)) {
        tracing::warn!(
            "Could not restrict agent directory {}: {err}",
            parent.display()
        );
    }
}

/// Whether an error chain contains a fatal SQLite storage error indicating the
/// process's database handles are poisoned (corrupt b-tree, non-database file,
/// or WAL/SHM split-brain disk I/O error).
pub fn is_fatal_sqlite_storage_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(ffi_err, _))
                if matches!(
                    ffi_err.code,
                    rusqlite::ErrorCode::DatabaseCorrupt
                        | rusqlite::ErrorCode::NotADatabase
                        | rusqlite::ErrorCode::SystemIoFailure
                )
        )
    })
}

/// Create the database 0600, and tighten it plus its WAL sidecars on every open.
///
/// This spool re-derives the provider transcripts — verbatim prompts, tool
/// output, absolute workspace paths — that Claude Code keeps at 0600 in a 0700
/// directory. Creating the file before SQLite does is what makes the sidecars
/// private too: SQLite copies the database file's mode onto the `-wal` and
/// `-shm` files it derives. Databases an earlier build already created
/// world-readable are tightened here rather than left as they are.
#[cfg(unix)]
fn restrict_db_files(path: &Path) -> Result<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    // Only create the DB file when absent; never open and close an existing
    // SQLite DB file outside SQLite. On POSIX/Linux, closing *any* file
    // descriptor to an inode drops every fcntl advisory lock held by the entire
    // process on that inode — including SQLite's WAL SHARED lock on the main
    // `.db` file, which lets another process checkpoint and unlink `-wal`/`-shm`
    // out from under the live daemon.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(err).with_context(|| format!("creating SQLite DB: {}", path.display()));
        }
    }

    for suffix in ["", "-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        if !sidecar.exists() {
            continue;
        }
        std::fs::set_permissions(&sidecar, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("restricting SQLite DB file: {}", sidecar.display()))?;
    }
    Ok(())
}

/// Resolve the default DB path: `~/.longhouse/agent/longhouse-shipper.db`.
#[cfg(not(test))]
fn default_db_path() -> Result<PathBuf> {
    let path = config::get_agent_db_path()?;
    debug_assert_eq!(
        path.file_name().and_then(|value| value.to_str()),
        Some(DB_FILENAME)
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn open_db_drops_the_dead_live_file_state_table() {
        // The table had no reader anywhere in the engine. Fresh databases simply
        // never create it; existing ones lose it here, so "deleted" means the
        // storage is gone rather than only the code that wrote it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE live_file_state (
                 path TEXT PRIMARY KEY,
                 provider TEXT NOT NULL,
                 offset INTEGER NOT NULL DEFAULT 0,
                 updated_at TEXT NOT NULL
             );
             INSERT INTO live_file_state VALUES ('/tmp/a.jsonl', 'claude', 0, '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(conn);

        let conn = open_db(Some(&path)).unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'live_file_state'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "the dead table must not survive a cold open");
    }

    #[test]
    fn bundled_sqlite_excludes_the_wal_reset_corruption_window() {
        // SQLite's WAL-reset race is fixed in 3.51.3. The Machine Agent has
        // legitimate cross-process writers (the daemon plus managed Console
        // workers), so bundling an older library risks corrupting page 1 when
        // a writer and checkpoint reset the WAL concurrently.
        assert!(
            rusqlite::version_number() >= 3_051_003,
            "bundled SQLite {} is vulnerable to the WAL-reset race",
            rusqlite::version()
        );
    }

    #[test]
    fn test_open_in_memory() {
        // Use a temp file instead of :memory: to test real file behavior
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(tmp.path())).unwrap();

        // Tables should exist
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name = 'file_state'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    #[cfg(unix)]
    fn database_and_wal_sidecar_are_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILENAME);
        let conn = open_db(Some(&path)).unwrap();
        conn.execute(
            "INSERT INTO file_state (path, provider, last_updated) VALUES ('p', 'claude', 'now')",
            [],
        )
        .unwrap();
        drop(conn);

        assert_eq!(mode_of(&path), 0o600, "transcript spool must stay private");
        let wal = dir.path().join(format!("{DB_FILENAME}-wal"));
        if wal.exists() {
            assert_eq!(mode_of(&wal), 0o600, "WAL sidecar must stay private");
        }
    }

    #[test]
    fn in_memory_database_creates_no_file() {
        // Deliberately no `set_current_dir`: the process CWD is global state
        // and this binary's tests run in parallel. A relative `:memory:` file
        // would land in the CWD, so checking the CWD is both correct and safe.
        let stray = Path::new(":memory:");
        assert!(!stray.exists(), "a previous run already leaked `:memory:`");
        open_db(Some(stray)).unwrap();
        assert!(
            !stray.exists(),
            "`:memory:` is a SQLite keyword and must never become a file"
        );
    }

    #[test]
    #[cfg(unix)]
    fn world_readable_database_is_tightened_on_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DB_FILENAME);
        drop(open_db(Some(&path)).unwrap());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        drop(open_db(Some(&path)).unwrap());
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn test_wal_mode() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(tmp.path())).unwrap();

        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn every_connection_enforces_declared_foreign_keys() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(tmp.path())).unwrap();
        let enabled: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(enabled, 1);
        drop(conn);

        let conn = open_connection(tmp.path()).unwrap();
        let enabled: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .unwrap();
        assert_eq!(enabled, 1);
        assert!(
            conn.execute(
                "INSERT INTO cursor_store_capture_cursor
                 (source_epoch, last_blob_id, updated_at)
                 VALUES ('missing-parent', NULL, '2026-08-08T00:00:00Z')",
                [],
            )
            .is_err(),
            "a fresh connection must reject child evidence without its source epoch"
        );
    }

    #[test]
    fn pending_retry_plan_starts_from_due_envelopes() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = open_db(Some(tmp.path())).unwrap();

        let plan = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT epoch.provider, pending.source_path,
                        SUM(pending.raw_bytes), MIN(pending.created_at)
                 FROM pending_source_envelope AS pending
                 JOIN source_epoch_registry AS epoch
                   ON epoch.source_epoch = pending.source_epoch
                 WHERE pending.wake_at <= ?1
                 GROUP BY epoch.provider, pending.source_path
                 ORDER BY MIN(pending.created_at), epoch.provider, pending.source_path",
            )
            .unwrap()
            .query_map(["2026-08-08T00:00:00Z"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();

        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_pending_source_envelope_wake")),
            "pending retry plan must use the due-time index: {plan:?}"
        );
        assert!(
            plan.iter().all(|detail| !detail.contains("SCAN epoch")),
            "pending retry plan must not scan every source epoch: {plan:?}"
        );
    }

    #[test]
    fn test_open_db_adds_source_metadata_to_existing_epoch_registry() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE source_epoch_registry (
                source_epoch TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                opaque_source_id TEXT NOT NULL,
                file_incarnation TEXT NOT NULL,
                predecessor_epoch TEXT,
                start_reason TEXT NOT NULL,
                max_observed_len INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                ended_at TEXT,
                end_reason TEXT
            );",
        )
        .unwrap();
        drop(conn);

        let conn = open_db(Some(tmp.path())).unwrap();
        let columns: std::collections::HashSet<String> = conn
            .prepare("PRAGMA table_info(source_epoch_registry)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert!(columns.contains("source_revision"));
        assert!(columns.contains("bound_session_id"));
        assert!(columns.contains("provider_session_id"));
    }

    #[test]
    fn test_open_db_adds_revision_to_existing_phase_ledger() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let conn = Connection::open(tmp.path()).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_phase_state (
                session_id TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                phase TEXT NOT NULL,
                tool_name TEXT,
                source TEXT NOT NULL,
                observed_at TEXT NOT NULL
            );
            INSERT INTO session_phase_state
                (session_id, provider, phase, source, observed_at)
            VALUES ('s1', 'codex', 'thinking', 'codex_bridge', '2026-08-01T13:10:00Z');",
        )
        .unwrap();
        drop(conn);

        let conn = open_db(Some(tmp.path())).unwrap();
        let revision: i64 = conn
            .query_row(
                "SELECT revision FROM session_phase_state WHERE session_id = 's1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(revision, 0);
    }
}
