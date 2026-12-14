//! Pure-Rust SQLite online snapshot creation, integrity/SHA-256 verification,
//! and atomic blank-root restore for `longhouse-catalogd`.
//!
//! Mirrors the core catalog snapshot and restore guarantees from
//! `server/zerg/catalogd/backup.py`.

use longhouse_catalog_core::schema_fence::{FenceVerdict, ObservedCatalogMeta, SchemaFenceState};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

use crate::store::StoreError;

pub const MANIFEST_VERSION: u32 = 1;
pub const MANIFEST_NAME: &str = "restore-manifest.json";
pub const CATALOG_NAME: &str = "catalog.db";

const BACKUP_PAGES_PER_STEP: i32 = 100;
const BACKUP_STEP_SLEEP: Duration = Duration::from_millis(25);
const HASH_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotReceipt {
    pub snapshot_path: PathBuf,
    pub sha256: String,
    pub byte_size: u64,
    pub catalog_id: String,
    pub schema_version: i64,
    pub commit_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreReceipt {
    pub target_path: PathBuf,
    pub sha256: String,
    pub byte_size: u64,
    pub catalog_id: String,
    pub schema_version: i64,
    pub commit_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequiredObjectRecord {
    pub kind: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

/// Compute lowercase hex SHA-256 and byte length of a file.
pub fn sha256_file(path: &Path) -> Result<(String, u64), StoreError> {
    let mut file = File::open(path).map_err(|err| {
        StoreError::Sqlite(format!("failed to open {} for hashing: {err}", path.display()))
    })?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|err| {
            StoreError::Sqlite(format!("failed to read {} for hashing: {err}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex_lower(&hasher.finalize()), total))
}

/// Create a standalone, verified SQLite snapshot of `source_db` at `dest_db`
/// using SQLite's online backup API, `PRAGMA quick_check`, schema-fence
/// verification, fsync, atomic rename, and SHA-256 verification.
pub fn create_sqlite_snapshot(
    source_db: &Path,
    dest_db: &Path,
) -> Result<SnapshotReceipt, StoreError> {
    if !source_db.is_file() {
        return Err(StoreError::Sqlite(format!(
            "source catalog database {} does not exist",
            source_db.display()
        )));
    }
    // Open read-write with `query_only = ON` so SQLite can cleanly attach to a
    // WAL-mode database even when no writer currently holds `-shm`, while still
    // prohibiting any SQL writes to the source.
    let source_conn = Connection::open_with_flags(
        source_db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    source_conn.execute_batch(
        "PRAGMA query_only = ON;
         PRAGMA busy_timeout = 30000;",
    )?;
    create_sqlite_snapshot_from_conn(&source_conn, dest_db)
}

/// Create a standalone, verified SQLite snapshot directly from an already-open
/// source connection (e.g. inside the single-writer thread).
pub fn create_sqlite_snapshot_from_conn(
    source_conn: &Connection,
    dest_db: &Path,
) -> Result<SnapshotReceipt, StoreError> {
    let dest_parent = dest_db.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| {
        StoreError::Sqlite(format!(
            "snapshot destination {} must have a parent directory",
            dest_db.display()
        ))
    })?;
    ensure_private_dir(dest_parent)?;

    let temp_path = dest_parent.join(format!(".catalog-snapshot-{}.db", Uuid::new_v4()));
    let mut temp_guard = TempFileGuard::new(temp_path.clone());

    let (catalog_id, schema_version, commit_seq) = {
        let mut target_conn = Connection::open_with_flags(
            &temp_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        {
            let backup = Backup::new(source_conn, &mut target_conn)?;
            backup.run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_STEP_SLEEP, None)?;
        }
        // Flush any WAL pages and switch snapshot to DELETE journal mode so the
        // resulting file is completely standalone with zero sidecar dependence.
        target_conn.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA journal_mode = DELETE;",
        )?;

        let quick_check: String =
            target_conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if quick_check != "ok" {
            return Err(StoreError::Sqlite(format!(
                "snapshot PRAGMA quick_check failed: {quick_check}"
            )));
        }
        verify_conn_schema_fence(&target_conn)?
    };

    remove_sqlite_sidecars(&temp_path)?;
    set_private_file_permissions(&temp_path)?;
    fsync_file(&temp_path)?;
    let (staged_sha256, staged_size) = sha256_file(&temp_path)?;

    // Re-read the staged file before moving it over dest_db so a transient I/O
    // discrepancy aborts cleanly without clobbering any prior destination.
    let (recheck_sha256, recheck_size) = sha256_file(&temp_path)?;
    if recheck_sha256 != staged_sha256 || recheck_size != staged_size {
        return Err(StoreError::Sqlite(format!(
            "snapshot SHA-256 verification failed while staging {}",
            dest_db.display()
        )));
    }

    fs::rename(&temp_path, dest_db).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to place snapshot {} -> {}: {err}",
            temp_path.display(),
            dest_db.display()
        ))
    })?;
    temp_guard.disarm();
    remove_sqlite_sidecars(dest_db)?;
    fsync_dir(dest_parent)?;

    Ok(SnapshotReceipt {
        snapshot_path: dest_db.to_path_buf(),
        sha256: staged_sha256,
        byte_size: staged_size,
        catalog_id,
        schema_version,
        commit_seq,
    })
}

/// Verify a standalone SQLite snapshot:
/// - rejects non-empty `-wal` / `-journal` sidecars
/// - verifies SHA-256 against `expected_sha256` when supplied
/// - opens read-only + `immutable=1`
/// - runs `PRAGMA integrity_check`
/// - verifies `SchemaFenceState` (`user_version`, `catalog_meta.schema_version`, UUID `catalog_id`)
pub fn verify_sqlite_snapshot(
    snapshot_db: &Path,
    expected_sha256: Option<&str>,
) -> Result<SnapshotReceipt, StoreError> {
    if !snapshot_db.is_file() {
        return Err(StoreError::Sqlite(format!(
            "catalog snapshot {} does not exist or is not a file",
            snapshot_db.display()
        )));
    }
    check_no_nonempty_sidecars(snapshot_db)?;

    let (actual_sha256, byte_size) = sha256_file(snapshot_db)?;
    if let Some(expected) = expected_sha256 {
        validate_canonical_sha256(expected, "expected snapshot sha256")?;
        if actual_sha256 != expected {
            return Err(StoreError::Sqlite(format!(
                "catalog snapshot SHA-256 mismatch: expected {expected}, got {actual_sha256}"
            )));
        }
    }

    let uri = sqlite_ro_immutable_uri(snapshot_db)?;
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;

    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(StoreError::Sqlite(format!(
            "catalog snapshot integrity_check failed: {integrity}"
        )));
    }
    let (catalog_id, schema_version, commit_seq) = verify_conn_schema_fence(&conn)?;

    Ok(SnapshotReceipt {
        snapshot_path: snapshot_db.to_path_buf(),
        sha256: actual_sha256,
        byte_size,
        catalog_id,
        schema_version,
        commit_seq,
    })
}

/// Verify a snapshot's integrity and schema fence, then atomically place it
/// into a blank target path (refusing to overwrite an existing DB or sidecars).
pub fn verify_and_restore_snapshot(
    snapshot_db: &Path,
    target_db: &Path,
) -> Result<RestoreReceipt, StoreError> {
    verify_and_restore_snapshot_inner(snapshot_db, target_db, None)
}

/// Same as `verify_and_restore_snapshot`, plus strict SHA-256 verification
/// against `expected_sha256` before touching `target_db`.
pub fn verify_and_restore_snapshot_with_sha256(
    snapshot_db: &Path,
    target_db: &Path,
    expected_sha256: &str,
) -> Result<RestoreReceipt, StoreError> {
    verify_and_restore_snapshot_inner(snapshot_db, target_db, Some(expected_sha256))
}

fn verify_and_restore_snapshot_inner(
    snapshot_db: &Path,
    target_db: &Path,
    expected_sha256: Option<&str>,
) -> Result<RestoreReceipt, StoreError> {
    // 1. Verify blank target before doing any writes.
    ensure_blank_target(target_db)?;

    // 2. Verify snapshot integrity, standalone status, optional SHA-256, and schema fence.
    let verified = verify_sqlite_snapshot(snapshot_db, expected_sha256)?;

    // 3. Stage copy in target parent directory, verify copied SHA-256, fsync, and atomically link.
    let target_parent = target_db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            StoreError::Sqlite(format!(
                "restore target {} must have a parent directory",
                target_db.display()
            ))
        })?;
    ensure_private_dir(target_parent)?;

    let temp_path = target_parent.join(format!(".catalog-restore-{}.db", Uuid::new_v4()));
    let temp_guard = TempFileGuard::new(temp_path.clone());

    fs::copy(snapshot_db, &temp_path).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to copy snapshot {} -> {}: {err}",
            snapshot_db.display(),
            temp_path.display()
        ))
    })?;
    set_private_file_permissions(&temp_path)?;
    fsync_file(&temp_path)?;

    let (copied_sha256, copied_size) = sha256_file(&temp_path)?;
    if copied_sha256 != verified.sha256 || copied_size != verified.byte_size {
        return Err(StoreError::Sqlite(format!(
            "restored snapshot SHA-256 mismatch while staging {}",
            target_db.display()
        )));
    }

    // Verify quick_check + schema fence on the staged copy BEFORE placing at target_db
    // so a failed verification never leaves a partial file blocking retries.
    let staged_uri = sqlite_ro_immutable_uri(&temp_path)?;
    let (catalog_id, schema_version, commit_seq) = {
        let conn = Connection::open_with_flags(
            &staged_uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let quick_check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        if quick_check != "ok" {
            return Err(StoreError::Sqlite(format!(
                "restored catalog PRAGMA quick_check failed: {quick_check}"
            )));
        }
        let meta = verify_conn_schema_fence(&conn)?;
        if meta.0 != verified.catalog_id || meta.2 != verified.commit_seq {
            return Err(StoreError::Sqlite(
                "restored catalog metadata drifted from verified snapshot".to_string(),
            ));
        }
        meta
    };

    // `hard_link` fails atomically with AlreadyExists if `target_db` appeared concurrently,
    // guaranteeing we never clobber an existing database.
    fs::hard_link(&temp_path, target_db).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to atomically place restored catalog at {}: {err}",
            target_db.display()
        ))
    })?;
    drop(temp_guard);
    if let Err(err) = fsync_dir(target_parent) {
        let _ = fs::remove_file(target_db);
        return Err(err);
    }

    Ok(RestoreReceipt {
        target_path: target_db.to_path_buf(),
        sha256: verified.sha256,
        byte_size: verified.byte_size,
        catalog_id,
        schema_version,
        commit_seq,
    })
}

/// Enumerate all required storage objects referenced by a catalog snapshot,
/// matching `server/zerg/catalogd/backup.py::_required_objects`.
pub fn list_required_objects(conn: &Connection) -> Result<Vec<RequiredObjectRecord>, StoreError> {
    let mut objects = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT object_path, object_hash, compressed_size \
             FROM raw_objects AS raw \
             WHERE raw.reclaimed_at IS NULL \
               AND (raw.retired_at IS NULL OR NOT EXISTS ( \
                   SELECT 1 FROM session_tombstones AS t WHERE t.session_id = raw.session_id \
               ))",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (path, sha256, size) = row?;
            objects.push(RequiredObjectRecord {
                kind: "raw".to_string(),
                path,
                sha256,
                size: non_negative_u64(size, "raw_objects.compressed_size")?,
            });
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT object_path, object_hash, compressed_size \
             FROM render_objects \
             WHERE retired_at IS NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (path, sha256, size) = row?;
            objects.push(RequiredObjectRecord {
                kind: "render".to_string(),
                path,
                sha256,
                size: non_negative_u64(size, "render_objects.compressed_size")?,
            });
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT media.object_path, media.media_hash, media.byte_size \
             FROM media_objects AS media \
             WHERE media.state = 'present' AND media.deleted_at IS NULL \
               AND EXISTS ( \
                   SELECT 1 FROM session_media_refs AS ref \
                   WHERE ref.media_hash = media.media_hash \
                     AND ref.state = 'active' AND ref.retired_at IS NULL \
               )",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (path, sha256, size) = row?;
            objects.push(RequiredObjectRecord {
                kind: "media".to_string(),
                path,
                sha256,
                size: non_negative_u64(size, "media_objects.byte_size")?,
            });
        }
    }
    objects.sort_by(|a, b| {
        (&a.path, &a.kind, &a.sha256).cmp(&(&b.path, &b.kind, &b.sha256))
    });
    Ok(objects)
}

fn verify_conn_schema_fence(conn: &Connection) -> Result<(String, i64, i64), StoreError> {
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let (catalog_id, meta_schema_version, commit_seq): (String, i64, i64) = conn.query_row(
        "SELECT catalog_id, schema_version, commit_seq FROM catalog_meta WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Uuid::parse_str(&catalog_id).map_err(|_| {
        StoreError::Sqlite(format!(
            "catalog_meta.catalog_id is not a valid UUID: {catalog_id}"
        ))
    })?;
    if commit_seq < 0 {
        return Err(StoreError::Sqlite(format!(
            "catalog_meta.commit_seq is negative: {commit_seq}"
        )));
    }
    let observed = ObservedCatalogMeta {
        user_version,
        meta_schema_version,
        catalog_id: catalog_id.clone(),
    };
    let fence = SchemaFenceState::default();
    match fence.evaluate(&observed) {
        FenceVerdict::Compatible => Ok((catalog_id, meta_schema_version, commit_seq)),
        FenceVerdict::SchemaMismatch { reason } => Err(StoreError::Sqlite(format!(
            "snapshot schema fence mismatch: {reason}"
        ))),
        FenceVerdict::CatalogIdentityChanged { expected, observed } => Err(StoreError::Sqlite(
            format!("snapshot catalog identity changed: {expected} -> {observed}"),
        )),
    }
}

fn ensure_blank_target(target_db: &Path) -> Result<(), StoreError> {
    if target_db.exists() {
        return Err(StoreError::Sqlite(format!(
            "restore target {} already exists; restore requires a blank target",
            target_db.display()
        )));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(target_db, suffix);
        if sidecar.exists() {
            return Err(StoreError::Sqlite(format!(
                "restore target sidecar {} already exists; restore requires a blank target",
                sidecar.display()
            )));
        }
    }
    Ok(())
}

fn check_no_nonempty_sidecars(snapshot_db: &Path) -> Result<(), StoreError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(snapshot_db, suffix);
        if let Ok(meta) = fs::metadata(&sidecar) {
            if meta.len() > 0 {
                return Err(StoreError::Sqlite(format!(
                    "staged catalog requires a standalone snapshot; non-empty sidecar exists: {}",
                    sidecar.display()
                )));
            }
        }
    }
    Ok(())
}

fn remove_sqlite_sidecars(db_path: &Path) -> Result<(), StoreError> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sidecar_path(db_path, suffix);
        match fs::remove_file(&sidecar) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(StoreError::Sqlite(format!(
                    "failed to remove sidecar {}: {err}",
                    sidecar.display()
                )));
            }
        }
    }
    Ok(())
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn sqlite_ro_immutable_uri(path: &Path) -> Result<String, StoreError> {
    let canonical = fs::canonicalize(path).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to resolve snapshot path {}: {err}",
            path.display()
        ))
    })?;
    let raw = canonical.to_str().ok_or_else(|| {
        StoreError::Sqlite(format!(
            "snapshot path {} is not valid UTF-8",
            canonical.display()
        ))
    })?;
    let mut encoded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    Ok(format!("file:{encoded}?mode=ro&immutable=1"))
}

fn validate_canonical_sha256(value: &str, field: &str) -> Result<(), StoreError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(StoreError::Sqlite(format!(
            "{field} is not lowercase SHA-256 hex"
        )));
    }
    Ok(())
}

fn non_negative_u64(val: i64, field: &str) -> Result<u64, StoreError> {
    u64::try_from(val)
        .map_err(|_| StoreError::Sqlite(format!("{field} is negative: {val}")))
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    let existed = dir.exists();
    fs::create_dir_all(dir).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to create directory {}: {err}",
            dir.display()
        ))
    })?;
    #[cfg(unix)]
    if !existed {
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn set_private_file_permissions(path: &Path) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|err| {
            StoreError::Sqlite(format!(
                "failed to chmod 0600 {}: {err}",
                path.display()
            ))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn fsync_file(path: &Path) -> Result<(), StoreError> {
    let file = File::open(path).map_err(|err| {
        StoreError::Sqlite(format!("failed to open {} for fsync: {err}", path.display()))
    })?;
    file.sync_all().map_err(|err| {
        StoreError::Sqlite(format!("failed to fsync {}: {err}", path.display()))
    })
}

fn fsync_dir(dir: &Path) -> Result<(), StoreError> {
    let file = File::open(dir).map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to open directory {} for fsync: {err}",
            dir.display()
        ))
    })?;
    file.sync_all().map_err(|err| {
        StoreError::Sqlite(format!(
            "failed to fsync directory {}: {err}",
            dir.display()
        ))
    })
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
            let _ = remove_sqlite_sidecars(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{initialize_catalog_schema, verify_schema_fence, CATALOG_SCHEMA_VERSION};
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom, Write};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "lh-{prefix}-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn seed_live_catalog(db_path: &Path) -> (String, Connection) {
        let init = initialize_catalog_schema(db_path).expect("init catalog");
        let conn = Connection::open(db_path).expect("open live catalog");
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             PRAGMA foreign_keys = ON;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO users (id, email, email_verified, is_active, role, context) \
             VALUES (1, 'owner@example.com', 1, 1, 'ADMIN', '{}')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (\
                session_id, tenant_id, owner_id, provider, environment, machine_id, \
                started_at, last_activity_at, user_messages, assistant_messages, tool_calls, \
                raw_state, render_state, media_state, commit_seq, created_at, updated_at\
             ) VALUES (\
                'sess-backup-1', 'default', '1', 'codex', 'local', 'cinder', \
                '2026-12-14 10:00:00.000000', '2026-12-14 10:05:00.000000', \
                3, 4, 2, 'durable', 'ready', 'complete', 7, \
                '2026-12-14 10:00:00.000000', '2026-12-14 10:05:00.000000'\
             )",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE catalog_meta SET commit_seq = 7 WHERE singleton = 1",
            [],
        )
        .unwrap();
        (init.catalog_id, conn)
    }

    #[test]
    fn snapshot_and_blank_root_restore_preserves_rows_and_catalog_id() {
        let dir = TempDirGuard::new("backup-roundtrip");
        let source_db = dir.path().join("live/longhouse-live.db");
        let snapshot_db = dir.path().join("snapshots/catalog.db");
        let restore_db = dir.path().join("blank-root/catalog.db");

        // Keep the WAL writer connection open (with wal_autocheckpoint = 0) to prove
        // the online backup captures uncheckpointed WAL commits safely.
        let (catalog_id, _writer_conn) = seed_live_catalog(&source_db);

        let snap = create_sqlite_snapshot(&source_db, &snapshot_db).expect("create snapshot");
        assert_eq!(snap.catalog_id, catalog_id);
        assert_eq!(snap.schema_version, CATALOG_SCHEMA_VERSION);
        assert_eq!(snap.commit_seq, 7);
        assert_eq!(snap.sha256.len(), 64);
        assert!(snap.byte_size > 0);
        assert!(!sidecar_path(&snapshot_db, "-wal").exists());

        let verified = verify_sqlite_snapshot(&snapshot_db, Some(&snap.sha256))
            .expect("verify snapshot with sha256");
        assert_eq!(verified, snap);

        let restored = verify_and_restore_snapshot(&snapshot_db, &restore_db)
            .expect("restore into blank root");
        assert_eq!(restored.catalog_id, catalog_id);
        assert_eq!(restored.commit_seq, 7);
        assert_eq!(restored.sha256, snap.sha256);
        assert_eq!(restored.byte_size, snap.byte_size);

        let conn = Connection::open(&restore_db).expect("open restored db");
        let mut fence = SchemaFenceState::default();
        let observed = verify_schema_fence(&conn, &mut fence).expect("restored passes fence");
        assert_eq!(observed.catalog_id, catalog_id);

        let email: String = conn
            .query_row("SELECT email FROM users WHERE id = 1", [], |r| r.get(0))
            .expect("restored user row");
        assert_eq!(email, "owner@example.com");

        let (provider, user_messages): (String, i64) = conn
            .query_row(
                "SELECT provider, user_messages FROM sessions WHERE session_id = 'sess-backup-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("restored session row");
        assert_eq!(provider, "codex");
        assert_eq!(user_messages, 3);
    }

    #[test]
    fn detects_tampered_corrupted_and_schema_drifted_snapshots() {
        let dir = TempDirGuard::new("backup-tamper");
        let source_db = dir.path().join("live/longhouse-live.db");
        let snapshot_db = dir.path().join("snapshots/catalog.db");
        let _ = seed_live_catalog(&source_db);

        let snap = create_sqlite_snapshot(&source_db, &snapshot_db).expect("create snapshot");

        // 1. Corrupt bytes inside the snapshot file (SQLite header magic).
        let corrupted = dir.path().join("snapshots/corrupted.db");
        fs::copy(&snapshot_db, &corrupted).unwrap();
        {
            let mut file = OpenOptions::new().write(true).open(&corrupted).unwrap();
            file.seek(SeekFrom::Start(0)).unwrap();
            file.write_all(b"CORRUPTED_HEADER").unwrap();
            file.sync_all().unwrap();
        }
        assert!(verify_sqlite_snapshot(&corrupted, Some(&snap.sha256)).is_err());
        let target_corrupted = dir.path().join("restore-corrupted/catalog.db");
        assert!(verify_and_restore_snapshot(&corrupted, &target_corrupted).is_err());
        assert!(
            !target_corrupted.exists(),
            "corrupted snapshot must never be placed at target"
        );

        // 2. Valid SQLite file, but tampered content -> SHA-256 verification fails.
        let tampered = dir.path().join("snapshots/tampered.db");
        fs::copy(&snapshot_db, &tampered).unwrap();
        {
            let conn = Connection::open(&tampered).unwrap();
            conn.execute("UPDATE catalog_meta SET commit_seq = 99 WHERE singleton = 1", [])
                .unwrap();
        }
        let target_tampered = dir.path().join("restore-tampered/catalog.db");
        assert!(
            verify_and_restore_snapshot_with_sha256(&tampered, &target_tampered, &snap.sha256)
                .is_err()
        );
        assert!(!target_tampered.exists());

        // 3. Schema-drifted snapshot (user_version mismatch) -> schema fence rejects restore.
        let drifted = dir.path().join("snapshots/drifted.db");
        fs::copy(&snapshot_db, &drifted).unwrap();
        {
            let conn = Connection::open(&drifted).unwrap();
            conn.execute_batch("PRAGMA user_version = 99;").unwrap();
        }
        let target_drifted = dir.path().join("restore-drifted/catalog.db");
        assert!(verify_and_restore_snapshot(&drifted, &target_drifted).is_err());
        assert!(!target_drifted.exists());

        // 4. Snapshot with non-empty -wal sidecar is rejected as non-standalone.
        let with_wal = dir.path().join("snapshots/with-wal.db");
        fs::copy(&snapshot_db, &with_wal).unwrap();
        fs::write(sidecar_path(&with_wal, "-wal"), b"nonempty").unwrap();
        assert!(verify_sqlite_snapshot(&with_wal, None).is_err());
    }

    #[test]
    fn refuses_restore_into_non_blank_target() {
        let dir = TempDirGuard::new("backup-nonblank");
        let source_db = dir.path().join("live/longhouse-live.db");
        let snapshot_db = dir.path().join("snapshots/catalog.db");
        let existing_target = dir.path().join("target/catalog.db");

        let _ = seed_live_catalog(&source_db);
        let _ = create_sqlite_snapshot(&source_db, &snapshot_db).expect("create snapshot");

        fs::create_dir_all(existing_target.parent().unwrap()).unwrap();
        fs::write(&existing_target, b"existing-sentinel").unwrap();

        let err = verify_and_restore_snapshot(&snapshot_db, &existing_target).unwrap_err();
        let msg = format!("{err:?}");
        assert!(msg.contains("already exists"), "unexpected error: {msg}");
        assert_eq!(fs::read(&existing_target).unwrap(), b"existing-sentinel");
    }
}
