//! SQLite implementations for backup snapshots, device automation backfill,
//! session origin reclassification, visibility reconciliation, and control operation finish.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::format_sqlite_naive_utc;
use longhouse_catalog_core::validation::is_lower_sha256;
use rusqlite::{backup::Backup, params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

use crate::store::StoreError;
use crate::writer_runtime::CatalogWriteStore;

const MANIFEST_VERSION: i64 = 1;
const MANIFEST_NAME: &str = "restore-manifest.json";
const CATALOG_NAME: &str = "catalog.db";

#[derive(Debug)]
pub enum BackupError {
    Proof(String),
    Store(StoreError),
}

// Field order is part of the canonical object-set digest. Keep one sorted
// inventory and serialize it directly to the hasher and the manifest file.
#[derive(serde::Serialize)]
struct BackupObject {
    kind: &'static str,
    path: String,
    sha256: String,
    size: i64,
}

#[derive(serde::Serialize)]
struct RestoreManifest<'a> {
    catalog: Value,
    format: &'static str,
    object_set_sha256: &'a str,
    objects: &'a [BackupObject],
    version: i64,
}

fn object_set_digest(objects: &[BackupObject]) -> Result<String, BackupError> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(&mut hasher, objects)
        .map_err(|e| BackupError::Proof(format!("hash object set: {e}")))?;
    Ok(hex_lower(&hasher.finalize()))
}

fn sha256_file(path: &Path) -> Result<String, BackupError> {
    let mut file = File::open(path)
        .map_err(|e| BackupError::Proof(format!("failed to read {}: {e}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| BackupError::Proof(format!("failed to read {}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn fsync_dir(path: &Path) -> Result<(), BackupError> {
    let dir = File::open(path)
        .map_err(|e| BackupError::Proof(format!("failed to open dir {}: {e}", path.display())))?;
    dir.sync_all()
        .map_err(|e| BackupError::Proof(format!("failed to fsync dir {}: {e}", path.display())))
}

fn canonical_json_compact(val: &Value) -> String {
    match val {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, Value> =
                map.iter().map(|(k, v)| (k, sort_value_keys(v))).collect();
            serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".to_string())
        }
        other => {
            serde_json::to_string(&sort_value_keys(other)).unwrap_or_else(|_| "null".to_string())
        }
    }
}

fn sort_value_keys(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let mut out = serde_json::Map::new();
            for (k, v) in entries {
                out.insert(k.clone(), sort_value_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(sort_value_keys).collect()),
        other => other.clone(),
    }
}

fn safe_relative_path(value: &str) -> Result<PathBuf, BackupError> {
    if value.is_empty() {
        return Err(BackupError::Proof("object path is missing".into()));
    }
    let p = Path::new(value);
    if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(BackupError::Proof(format!(
            "object path is unsafe: {value}"
        )));
    }
    Ok(p.to_path_buf())
}

/// The offline packer reconstitutes and hashes every object before sealing
/// these databases. Re-hash each immutable file once per backup and check
/// membership against that exact index. Loose writes still take precedence.
fn packed_index(root: &Path, name: &str) -> Result<Connection, BackupError> {
    let dir = root.join("pack-v1");
    let path = dir.join(format!("{name}.db"));
    let proof: Value = serde_json::from_slice(
        &fs::read(dir.join("proof.json")).map_err(|e| BackupError::Proof(e.to_string()))?,
    )
    .map_err(|e| BackupError::Proof(e.to_string()))?;
    if dir.is_symlink() || path.is_symlink() || proof[name]["sha256"] != sha256_file(&path)? {
        return Err(BackupError::Proof("archive checksum mismatch".into()));
    }
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| BackupError::Proof(e.to_string()))
}

fn check_packed_object(
    indexes: &mut BTreeMap<&'static str, Connection>,
    root: &Path,
    kind: &str,
    key: &str,
    hash: &str,
    size: i64,
) -> Result<(), BackupError> {
    let name = if kind == "render" { "render" } else { "source" };
    let canonical = if kind == "media" {
        format!("media/v2/sha256/{}/{}/{hash}.bin", &hash[..2], &hash[2..4])
    } else {
        format!("{kind}/v2/{}/{hash}.zst", &hash[..2])
    };
    if key != canonical || !root.join("pack-v1").is_dir() {
        return Err(BackupError::Proof(format!(
            "required {kind} object is missing: {key}"
        )));
    }
    if !indexes.contains_key(name) {
        indexes.insert(name, packed_index(root, name)?);
    }
    let mut digest = [0u8; 32];
    for (i, byte) in digest.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hash[i * 2..i * 2 + 2], 16)
            .map_err(|e| BackupError::Proof(e.to_string()))?;
    }
    let found = indexes[name]
        .prepare_cached("SELECT 1 FROM files WHERE kind=? AND digest=? AND size=? LIMIT 1")
        .and_then(|mut query| query.exists(params![kind, digest.as_slice(), size]))
        .map_err(|e| BackupError::Proof(e.to_string()))?;
    if !found {
        return Err(BackupError::Proof(format!(
            "missing packed {kind} object: {key}"
        )));
    }
    Ok(())
}

/// Publish restore manifest after `create_catalog_snapshot` has frozen `catalog.db`.
pub fn publish_restore_point(snapshot: &Path, data_root: &Path) -> Result<Value, BackupError> {
    let output_dir = snapshot
        .parent()
        .ok_or_else(|| BackupError::Proof("snapshot path has no parent directory".into()))?;
    let manifest_path = output_dir.join(MANIFEST_NAME);

    let conn = Connection::open_with_flags(
        snapshot,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| BackupError::Proof(format!("failed to open snapshot: {e}")))?;

    let integrity: Option<String> = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .optional()
        .map_err(|e| BackupError::Proof(format!("integrity_check failed: {e}")))?;
    if integrity.as_deref() != Some("ok") {
        return Err(BackupError::Proof(format!(
            "catalog integrity check failed: {}",
            integrity.as_deref().unwrap_or("no result")
        )));
    }

    let meta = conn
        .query_row(
            "SELECT catalog_id, schema_version, commit_seq FROM catalog_meta WHERE singleton = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| BackupError::Proof(format!("failed to read catalog_meta: {e}")))?;
    let Some((catalog_id, schema_version, commit_seq)) = meta else {
        return Err(BackupError::Proof("catalog metadata is missing".into()));
    };

    let mut objects = Vec::new();
    for (kind, sql) in [
        (
            "raw",
            "SELECT object_path, object_hash, compressed_size \
                 FROM raw_objects AS raw \
                 WHERE raw.reclaimed_at IS NULL \
                   AND (raw.retired_at IS NULL OR NOT EXISTS ( \
                       SELECT 1 FROM session_tombstones AS t WHERE t.session_id = raw.session_id \
                   ))",
        ),
        (
            "render",
            "SELECT object_path, object_hash, compressed_size \
                 FROM render_objects WHERE retired_at IS NULL",
        ),
        (
            "media",
            "SELECT DISTINCT media.object_path, media.media_hash, media.byte_size \
                 FROM media_objects AS media \
                 JOIN session_media_refs AS ref ON ref.media_hash = media.media_hash \
                 WHERE ref.state = 'active' AND ref.retired_at IS NULL \
                   AND media.state = 'present' AND media.deleted_at IS NULL",
        ),
    ] {
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| BackupError::Proof(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(BackupObject {
                    kind,
                    path: r.get(0)?,
                    sha256: r.get(1)?,
                    size: r.get(2)?,
                })
            })
            .map_err(|e| BackupError::Proof(e.to_string()))?;
        for row in rows {
            objects.push(row.map_err(|e| BackupError::Proof(e.to_string()))?);
        }
    }
    drop(conn);
    objects.sort_unstable_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.kind.cmp(b.kind))
            .then_with(|| a.sha256.cmp(&b.sha256))
    });

    let mut indexes = BTreeMap::new();
    for BackupObject {
        kind,
        path: rel_str,
        sha256: expected_hash,
        size: expected_size,
    } in &objects
    {
        if !is_lower_sha256(expected_hash) {
            return Err(BackupError::Proof(
                "object sha256 is not lowercase SHA-256 hex".into(),
            ));
        }
        let rel = safe_relative_path(rel_str)?;
        let full = data_root.join(&rel);
        if !full
            .try_exists()
            .map_err(|e| BackupError::Proof(e.to_string()))?
        {
            check_packed_object(
                &mut indexes,
                data_root,
                kind,
                rel_str,
                expected_hash,
                *expected_size,
            )?;
        } else {
            let meta = fs::metadata(&full).map_err(|_| {
                BackupError::Proof(format!("required {kind} object is missing: {rel_str}"))
            })?;
            if !meta.is_file() {
                return Err(BackupError::Proof(format!(
                    "required {kind} object is missing: {rel_str}"
                )));
            }
            if meta.len() as i64 != *expected_size {
                return Err(BackupError::Proof(format!(
                    "required {kind} object size mismatch: {rel_str}"
                )));
            }
            let actual_hash = sha256_file(&full)?;
            if actual_hash != *expected_hash {
                return Err(BackupError::Proof(format!(
                    "required {kind} object hash mismatch: {rel_str}"
                )));
            }
        }
    }

    let object_set_sha256 = object_set_digest(&objects)?;
    let catalog_sha256 = sha256_file(snapshot)?;
    let catalog_size = fs::metadata(snapshot)
        .map_err(|e| BackupError::Proof(format!("stat snapshot: {e}")))?
        .len();

    let manifest = RestoreManifest {
        format: "longhouse-restore",
        version: MANIFEST_VERSION,
        catalog: sort_value_keys(&json!({
            "catalog_id": catalog_id,
            "schema_version": schema_version,
            "commit_seq": commit_seq.to_string(),
            "path": CATALOG_NAME,
            "sha256": catalog_sha256,
            "size": catalog_size,
        })),
        objects: &objects,
        object_set_sha256: &object_set_sha256,
    };

    let tmp_path = output_dir.join(format!(".{MANIFEST_NAME}.tmp-{}", std::process::id()));
    let write_res = (|| -> Result<(), BackupError> {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|e| BackupError::Proof(format!("create temp manifest: {e}")))?;
        use std::io::Write;
        let mut writer = std::io::BufWriter::new(&mut f);
        serde_json::to_writer_pretty(&mut writer, &manifest)
            .map_err(|e| BackupError::Proof(format!("encode manifest: {e}")))?;
        writer
            .write_all(b"\n")
            .and_then(|_| writer.flush())
            .map_err(|e| BackupError::Proof(format!("write temp manifest: {e}")))?;
        drop(writer);
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))
            .map_err(|e| BackupError::Proof(format!("chmod temp manifest: {e}")))?;
        f.sync_all()
            .map_err(|e| BackupError::Proof(format!("fsync temp manifest: {e}")))?;
        drop(f);
        fs::rename(&tmp_path, &manifest_path)
            .map_err(|e| BackupError::Proof(format!("rename manifest: {e}")))?;
        fsync_dir(output_dir)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        write_res?;
    }

    Ok(json!({
        "manifest_path": manifest_path.to_string_lossy().to_string(),
        "catalog_sha256": catalog_sha256,
        "schema_version": schema_version,
        "commit_seq": commit_seq.to_string(),
        "object_count": objects.len(),
        "object_set_sha256": object_set_sha256,
    }))
}

/// Take an online SQLite backup of the live catalog into `output_dir/catalog.db`.
pub fn create_catalog_snapshot(
    source: &Connection,
    output_dir: &Path,
    deadline_mono_ns: Option<u128>,
) -> Result<PathBuf, BackupError> {
    fs::create_dir_all(output_dir)
        .map_err(|e| BackupError::Proof(format!("create output_dir: {e}")))?;
    let _ = fs::set_permissions(output_dir, fs::Permissions::from_mode(0o700));
    let snapshot = output_dir.join(CATALOG_NAME);
    let manifest_path = output_dir.join(MANIFEST_NAME);
    if snapshot.exists() || manifest_path.exists() {
        return Err(BackupError::Proof(
            "restore-point output must not contain catalog.db or restore-manifest.json".into(),
        ));
    }

    let tmp = output_dir.join(format!(".catalog-snapshot-{}.db", Uuid::new_v4()));
    let res = (|| -> Result<(), BackupError> {
        let mut target = Connection::open(&tmp)
            .map_err(|e| BackupError::Proof(format!("open snapshot target: {e}")))?;
        {
            let backup = Backup::new(source, &mut target)
                .map_err(|e| BackupError::Proof(format!("init sqlite backup: {e}")))?;
            loop {
                if deadline_mono_ns.is_some_and(|d| {
                    u128::from(longhouse_core::catalog_rpc::monotonic_ns_now()) >= d
                }) {
                    return Err(BackupError::Store(StoreError::DeadlineExceeded));
                }
                match backup
                    .step(256)
                    .map_err(|e| BackupError::Proof(format!("sqlite backup failed: {e}")))?
                {
                    rusqlite::backup::StepResult::Done => break,
                    rusqlite::backup::StepResult::More => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    _ => return Err(BackupError::Proof("snapshot database busy".into())),
                }
            }
        }
        let _ = target.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        drop(target);
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))
            .map_err(|e| BackupError::Proof(format!("chmod snapshot: {e}")))?;
        let f = File::open(&tmp)
            .map_err(|e| BackupError::Proof(format!("open snapshot for fsync: {e}")))?;
        f.sync_all()
            .map_err(|e| BackupError::Proof(format!("fsync snapshot: {e}")))?;
        drop(f);
        fs::rename(&tmp, &snapshot)
            .map_err(|e| BackupError::Proof(format!("rename snapshot: {e}")))?;
        fsync_dir(output_dir)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        let tmp_s = tmp.to_string_lossy();
        let _ = fs::remove_file(format!("{tmp_s}-wal"));
        let _ = fs::remove_file(format!("{tmp_s}-shm"));
        let _ = fs::remove_file(format!("{tmp_s}-journal"));
        res?;
    }
    Ok(snapshot)
}

impl CatalogWriteStore {
    pub fn set_device_automation(
        &mut self,
        owner_id: i64,
        device_id: &str,
        automation: bool,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let owner_str = owner_id.to_string();
        let auto_int: i64 = if automation { 1 } else { 0 };
        self.with_write_tx(|conn| {
            let tokens = conn
                .execute(
                    "UPDATE device_tokens SET automation = ?1 \
                     WHERE owner_id = ?2 AND device_id = ?3 AND revoked_at IS NULL",
                    params![auto_int, owner_id, device_id],
                )
                .map_err(StoreError::from)?;
            if tokens == 0 {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "tokens_updated": 0,
                    "reclassified": [],
                    "sessions": [],
                    "commit_seq": cseq.to_string(),
                }));
            }
            if !automation {
                let cseq = Self::advance_commit_seq(conn, observed_at)?;
                return Ok(json!({
                    "found": true,
                    "tokens_updated": tokens,
                    "reclassified": [],
                    "sessions": [],
                    "commit_seq": cseq.to_string(),
                }));
            }

            let mut session_ids: Vec<String> = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT s.session_id FROM sessions s \
                         WHERE s.machine_id = ?1 AND s.owner_id = ?2 \
                           AND s.launch_actor IS NULL \
                           AND COALESCE(s.origin_kind, '') != 'console' \
                           AND s.session_id NOT IN (\
                               SELECT c.session_id FROM live_session_catalog c \
                               WHERE c.launch_actor IS NOT NULL \
                                  OR COALESCE(c.origin_kind, '') = 'console' \
                                  OR c.last_console_result_at IS NOT NULL\
                           )",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![device_id, owner_str], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    session_ids.push(r.map_err(StoreError::from)?);
                }
            }
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT c.session_id FROM live_session_catalog c \
                         WHERE c.device_id = ?1 \
                           AND c.launch_actor IS NULL \
                           AND COALESCE(c.origin_kind, '') != 'console' \
                           AND c.last_console_result_at IS NULL \
                           AND c.session_id IN (SELECT l.session_id FROM live_sessions l WHERE l.owner_id = ?2) \
                           AND c.session_id NOT IN (SELECT s.session_id FROM sessions s)",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![device_id, owner_str], |r| r.get::<_, String>(0))
                    .map_err(StoreError::from)?;
                for r in rows {
                    session_ids.push(r.map_err(StoreError::from)?);
                }
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            for chunk in session_ids.chunks(500) {
                let ph: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 3))
                    .collect::<Vec<_>>()
                    .join(", ");
                {
                    let q = format!(
                        "UPDATE sessions \
                         SET launch_actor = 'automation', hidden_from_default_timeline = 1, \
                             commit_seq = ?1, updated_at = ?2 \
                         WHERE session_id IN ({ph})"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 2);
                    binds.push(&commit_seq);
                    binds.push(&obs_ts);
                    for s in chunk {
                        binds.push(s);
                    }
                    conn.execute(&q, rusqlite::params_from_iter(binds))
                        .map_err(StoreError::from)?;
                }
                let ph2: String = (0..chunk.len())
                    .map(|i| format!("?{}", i + 2))
                    .collect::<Vec<_>>()
                    .join(", ");
                for table in ["live_session_catalog", "live_timeline_cards"] {
                    let q = format!(
                        "UPDATE {table} \
                         SET launch_actor = 'automation', hidden_from_default_timeline = 1, updated_at = ?1 \
                         WHERE session_id IN ({ph2}) AND launch_actor IS NULL"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
                    binds.push(&obs_ts);
                    for s in chunk {
                        binds.push(s);
                    }
                    conn.execute(&q, rusqlite::params_from_iter(binds))
                        .map_err(StoreError::from)?;
                }
                {
                    let q = format!(
                        "UPDATE live_session_threads \
                         SET hidden_from_default_timeline = 1, updated_at = ?1 \
                         WHERE session_id IN ({ph2}) AND is_primary = 1"
                    );
                    let mut binds: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(chunk.len() + 1);
                    binds.push(&obs_ts);
                    for s in chunk {
                        binds.push(s);
                    }
                    conn.execute(&q, rusqlite::params_from_iter(binds))
                        .map_err(StoreError::from)?;
                }
            }

            let mut mirror = Vec::new();
            {
                let mut stmt = conn
                    .prepare(
                        "SELECT session_id, user_hidden_from_timeline FROM sessions \
                         WHERE machine_id = ?1 AND owner_id = ?2 AND launch_actor = 'automation'",
                    )
                    .map_err(StoreError::from)?;
                let rows = stmt
                    .query_map(params![device_id, owner_str], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                        ))
                    })
                    .map_err(StoreError::from)?;
                for r in rows {
                    let (sid, uh) = r.map_err(StoreError::from)?;
                    mirror.push(json!({
                        "session_id": sid,
                        "user_hidden_from_timeline": uh,
                    }));
                }
            }

            Ok(json!({
                "found": true,
                "tokens_updated": tokens,
                "reclassified": session_ids,
                "sessions": mirror,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn reclassify_session_origin(
        &mut self,
        session_id: &str,
        origin_kind: &str,
        observed_at: DateTime<Utc>,
        subagent_parent_session_id: Option<&str>,
        subagent_run_id: Option<&str>,
    ) -> Result<Value, StoreError> {
        let normalized = origin_kind.trim().to_ascii_lowercase().replace('-', "_");
        if normalized != "hatch_automation" && normalized != "test_or_canary" {
            return Ok(json!({ "invalid_origin_kind": true }));
        }
        let session_key = Uuid::parse_str(session_id)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| session_id.trim().to_string());
        let parent_key = subagent_parent_session_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| Uuid::parse_str(s).ok().map(|u| u.to_string()))
            .filter(|p| p != &session_key);
        let run_key = subagent_run_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let expected_surface = if normalized == "hatch_automation" {
            "hatch"
        } else {
            "test"
        };
        let obs_ts = format_sqlite_naive_utc(observed_at);

        self.with_write_tx(|conn| {
            let storage_current = conn
                .query_row(
                    "SELECT owner_id, origin_kind, hidden_from_default_timeline, launch_actor, \
                            launch_surface, subagent_parent_session_id, subagent_run_id \
                     FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [&session_key],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(StoreError::from)?;

            let mut parent_conflict = false;
            let mut effective_parent: Option<String> = None;
            let mut effective_run: Option<String> = None;

            if let Some((
                cur_owner,
                cur_origin,
                cur_hidden,
                cur_actor,
                cur_surface,
                cur_parent,
                cur_run,
            )) = &storage_current
            {
                let existing_parent = cur_parent
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let existing_run = cur_run.as_deref().map(str::trim).filter(|s| !s.is_empty());
                if let Some(ref pk) = parent_key {
                    if let Some(ep) = existing_parent {
                        if ep != pk {
                            parent_conflict = true;
                        }
                    } else {
                        let parent_owner: Option<Option<String>> = conn
                            .query_row(
                                "SELECT owner_id FROM sessions WHERE session_id = ?1 LIMIT 1",
                                [pk],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(StoreError::from)?;
                        if let Some(po) = parent_owner {
                            if po == *cur_owner {
                                effective_parent = Some(pk.clone());
                            }
                        }
                    }
                }
                if let Some(ref rk) = run_key {
                    if existing_run.is_none() && !parent_conflict {
                        effective_run = Some(rk.clone());
                    }
                }
                let already_converged = cur_origin.as_deref() == Some(normalized.as_str())
                    && *cur_hidden == 1
                    && cur_actor.as_deref() == Some("automation")
                    && cur_surface.as_deref() == Some(expected_surface)
                    && effective_parent.is_none()
                    && effective_run.is_none();
                if already_converged {
                    let cseq = Self::current_commit_seq(conn)?;
                    return Ok(json!({
                        "reclassified": true,
                        "changed": false,
                        "conflict": parent_conflict,
                        "rows_changed": 0,
                        "commit_seq": cseq.to_string(),
                    }));
                }
            }

            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            let mut changed_rows: usize = 0;

            for table in ["live_session_catalog", "live_timeline_cards"] {
                let q = format!(
                    "UPDATE {table} \
                     SET origin_kind = ?1, hidden_from_default_timeline = 1, \
                         launch_actor = 'automation', launch_surface = ?2, updated_at = ?3 \
                     WHERE session_id = ?4"
                );
                changed_rows += conn
                    .execute(
                        &q,
                        params![normalized, expected_surface, obs_ts, session_key],
                    )
                    .map_err(StoreError::from)?;
            }

            changed_rows += conn
                .execute(
                    "UPDATE sessions \
                     SET origin_kind = ?1, hidden_from_default_timeline = 1, \
                         launch_actor = 'automation', launch_surface = ?2, \
                         commit_seq = ?3, updated_at = ?4, \
                         subagent_parent_session_id = COALESCE(?5, subagent_parent_session_id), \
                         is_subagent = CASE WHEN ?5 IS NOT NULL THEN 1 ELSE is_subagent END, \
                         subagent_run_id = COALESCE(?6, subagent_run_id) \
                     WHERE session_id = ?7",
                    params![
                        normalized,
                        expected_surface,
                        commit_seq,
                        obs_ts,
                        effective_parent,
                        effective_run,
                        session_key,
                    ],
                )
                .map_err(StoreError::from)?;

            changed_rows += conn
                .execute(
                    "UPDATE live_session_threads \
                     SET origin_kind = ?1, hidden_from_default_timeline = 1, updated_at = ?2 \
                     WHERE session_id = ?3",
                    params![normalized, obs_ts, session_key],
                )
                .map_err(StoreError::from)?;

            Ok(json!({
                "reclassified": changed_rows > 0,
                "changed": changed_rows > 0,
                "conflict": parent_conflict,
                "rows_changed": changed_rows,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn reconcile_session_visibility(
        &mut self,
        session_id: &str,
        system_hidden: bool,
        observed_at: DateTime<Utc>,
    ) -> Result<Value, StoreError> {
        let obs_ts = format_sqlite_naive_utc(observed_at);
        self.with_write_tx(|conn| {
            let states = conn
                .query_row(
                    "SELECT raw_state, render_state FROM sessions WHERE session_id = ?1 LIMIT 1",
                    [session_id],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()
                .map_err(StoreError::from)?;
            let retired = matches!(
                states,
                Some((ref r, ref ren))
                    if r.as_deref() == Some("retired") || ren.as_deref() == Some("retired")
            );
            let effective_hidden = system_hidden || retired;
            let target: i64 = if effective_hidden { 1 } else { 0 };

            let mut found = false;
            let mut changed_rows: usize = 0;
            for table in ["live_session_catalog", "live_timeline_cards", "sessions"] {
                let pq = format!("SELECT 1 FROM {table} WHERE session_id = ?1 LIMIT 1");
                if conn
                    .query_row(&pq, [session_id], |r| r.get::<_, i64>(0))
                    .optional()
                    .map_err(StoreError::from)?
                    .is_some()
                {
                    found = true;
                }
                let uq = format!(
                    "UPDATE {table} SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                     WHERE session_id = ?3 AND COALESCE(hidden_from_default_timeline, 0) != ?1"
                );
                changed_rows += conn
                    .execute(&uq, params![target, obs_ts, session_id])
                    .map_err(StoreError::from)?;
            }
            changed_rows += conn
                .execute(
                    "UPDATE live_session_threads SET hidden_from_default_timeline = ?1, updated_at = ?2 \
                     WHERE session_id = ?3 AND COALESCE(hidden_from_default_timeline, 0) != ?1",
                    params![target, obs_ts, session_id],
                )
                .map_err(StoreError::from)?;

            let commit_seq = if changed_rows > 0 {
                let cseq = Self::advance_commit_seq(conn, observed_at)?;
                conn.execute(
                    "UPDATE sessions SET commit_seq = ?1 WHERE session_id = ?2",
                    params![cseq, session_id],
                )
                .map_err(StoreError::from)?;
                cseq
            } else {
                Self::current_commit_seq(conn)?
            };

            Ok(json!({
                "found": found,
                "reconciled": found,
                "rows_changed": changed_rows,
                "system_hidden": effective_hidden,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    pub fn finish_control_operation(
        &mut self,
        operation_id: &str,
        status: &str,
        result: Option<&Value>,
        error: Option<&Value>,
    ) -> Result<Value, StoreError> {
        let observed_at = Utc::now();
        let obs_ts = format_sqlite_naive_utc(observed_at);
        let result_json = result.map(canonical_json_compact);
        let error_json = error.map(canonical_json_compact);
        self.with_write_tx(|conn| {
            let cur_status: Option<String> = conn
                .query_row(
                    "SELECT status FROM live_machine_control_operations WHERE id = ?1 LIMIT 1",
                    [operation_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(StoreError::from)?;
            let Some(st) = cur_status else {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": false,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            };
            let is_terminal = matches!(st.as_str(), "succeeded" | "failed" | "timed_out");
            if is_terminal {
                let cseq = Self::current_commit_seq(conn)?;
                return Ok(json!({
                    "found": true,
                    "changed": false,
                    "commit_seq": cseq.to_string(),
                }));
            }
            conn.execute(
                "UPDATE live_machine_control_operations \
                 SET status = ?1, result_json = ?2, error_json = ?3, \
                     finished_at = ?4, updated_at = ?4, expires_at = NULL \
                 WHERE id = ?5",
                params![status, result_json, error_json, obs_ts, operation_id],
            )
            .map_err(StoreError::from)?;
            let commit_seq = Self::advance_commit_seq(conn, observed_at)?;
            Ok(json!({
                "found": true,
                "changed": true,
                "commit_seq": commit_seq.to_string(),
            }))
        })
    }

    /// Clear browser-test product state while retaining catalog authority,
    /// dev users, and device tokens. Only exposed when `test:e2e` + `TESTING`
    /// is active.
    pub fn reset_e2e_user_data(&mut self) -> Result<Value, StoreError> {
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
                 ORDER BY name",
            )
            .map_err(StoreError::from)?;
        let table_names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(StoreError::from)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(StoreError::from)?;
        drop(stmt);

        self.conn
            .execute_batch("PRAGMA foreign_keys = OFF;")
            .map_err(StoreError::from)?;

        let result: Result<Vec<String>, StoreError> = (|| {
            self.conn
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(StoreError::from)?;
            let mut cleared = Vec::new();
            for name in &table_names {
                if matches!(name.as_str(), "catalog_meta" | "users" | "device_tokens") {
                    continue;
                }
                let escaped = name.replace('"', "\"\"");
                let sql = format!("DELETE FROM \"{escaped}\"");
                if let Err(err) = self.conn.execute(&sql, []) {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    return Err(StoreError::from(err));
                }
                cleared.push(name.clone());
            }
            if let Err(err) = self.conn.execute_batch("COMMIT") {
                if !self.conn.is_autocommit() {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                return Err(StoreError::from(err));
            }
            Ok(cleared)
        })();

        let fk_res = self
            .conn
            .execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(StoreError::from);
        let cleared = result?;
        fk_res?;

        self.search_claim_turn = 0;
        self.search_walk_floor = None;
        self.search_walk_started = None;

        Ok(json!({
            "reset": true,
            "tables_cleared": cleared,
        }))
    }
}

#[cfg(test)]
mod backup_tests {
    use super::*;

    #[test]
    fn streamed_inventory_matches_v1_canonical_json() {
        let objects = [
            BackupObject {
                kind: "media",
                path: "media/a".into(),
                sha256: "a".repeat(64),
                size: 0,
            },
            BackupObject {
                kind: "raw",
                path: "raw/b".into(),
                sha256: "b".repeat(64),
                size: 123,
            },
        ];
        for entries in [&objects[..0], &objects[..1], &objects[..]] {
            let original = Value::Array(
                entries
                    .iter()
                    .map(|o| {
                        json!({
                            "path": o.path, "kind": o.kind, "size": o.size, "sha256": o.sha256
                        })
                    })
                    .collect(),
            );
            let expected = hex_lower(&Sha256::digest(
                canonical_json_compact(&original).as_bytes(),
            ));
            assert_eq!(object_set_digest(entries).unwrap(), expected);
            assert_eq!(
                serde_json::to_vec_pretty(entries).unwrap(),
                serde_json::to_vec_pretty(&sort_value_keys(&original)).unwrap()
            );
        }
    }
}
