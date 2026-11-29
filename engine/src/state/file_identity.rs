//! Source-file identity for cursor safety.
//!
//! Transcript cursors are keyed by path for lookup, but path alone is not the
//! source epoch. A rotated or replaced file can reuse the same path with new
//! bytes, so offset cursors must remember the backing file identity too.

use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

const CURSOR_FINGERPRINT_WINDOW: u64 = 4096;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

/// A file's identity: its inode plus its birth time.
///
/// `st_dev` is not part of it. The kernel assigns it at mount time on macOS
/// (APFS) and on Linux btrfs subvolumes, so it changes across a reboot or a
/// container restart while the file stays the same. Keyed on it, every restart
/// of David's cube-ws workspace read every transcript as replaced and
/// re-uploaded it whole (433 of 1,096 source epochs, 2026-10-15..11-29). Inode
/// plus birth time survives a remount and still tells a recreated file that
/// reused an inode from the original. A filesystem with no birth time gives
/// the inode alone.
pub fn identity_from_metadata(metadata: &Metadata) -> Option<String> {
    #[cfg(unix)]
    {
        let birth_nanos = metadata
            .created()
            .ok()
            .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos());
        return Some(match birth_nanos {
            Some(birth_nanos) => format!("file-v1:{}:{birth_nanos}", metadata.ino()),
            None => format!("inode-v1:{}", metadata.ino()),
        });
    }

    #[cfg(not(unix))]
    {
        let modified = metadata.modified().ok()?;
        let modified_ms = modified
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .ok()?
            .as_millis();
        Some(format!("generic:{}:{}", metadata.len(), modified_ms))
    }
}

/// A file written this recently is not called unchanged, whatever its stamp
/// says. A coarse filesystem clock can give a second write inside the same tick
/// the same modification time, so a file still being written is read as it
/// always was until it has rested.
pub const AT_REST_AFTER: Duration = Duration::from_secs(2);

/// When a file last changed, in nanoseconds since the epoch, or `None` if it
/// was written too recently to vouch for (or in the future, a clock we cannot
/// reason about).
pub fn rested_modification_nanos(metadata: &Metadata) -> Option<u128> {
    let modified = metadata.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    if age < AT_REST_AFTER {
        return None;
    }
    Some(
        modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
}

/// A signature of a file's state from stat alone: identity, length and
/// modification time. `None` means "cannot vouch for it": it was written too
/// recently to trust. Taken before a file is read, a write that lands during
/// the read moves the stamp the next call sees.
pub fn rest_stamp(metadata: &Metadata) -> Option<String> {
    let modified = rested_modification_nanos(metadata)?;
    Some(format!(
        "{}:{}:{modified}",
        identity_from_metadata(metadata)?,
        metadata.len()
    ))
}

/// A signature of a SQLite database's on-disk state, taken from stat alone:
/// identity, length and modification time of the database and of its
/// write-ahead log.
///
/// The providers keep their stores in WAL mode, so a commit lands in `-wal` and
/// the main file moves only at a checkpoint; a change to either moves the
/// stamp. Reading the store read-only touches neither file. `None` means
/// "cannot vouch for it": the store is missing, unreadable, or was written too
/// recently to trust (`AT_REST_AFTER`).
pub fn wal_database_stamp(path: &Path) -> Option<String> {
    let main = path.metadata().ok()?;
    let main_stamp = rest_stamp(&main)?;
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal_part = match std::fs::metadata(&wal_path) {
        Ok(wal) => format!("{}:{}", wal.len(), rested_modification_nanos(&wal)?),
        Err(_) => "-".to_string(),
    };
    Some(format!("{main_stamp}:{wal_part}"))
}

/// Whether two persisted identities name the same backing file.
///
/// Stored rows may predate the current format: `unix:{st_dev}:{st_ino}` and
/// `macos-file-v1`/`macos-inode-v1`. For those, and whenever either side has no
/// birth time, the inode is the only evidence, and the source path or provider
/// scope plus the storage-v2 boundary fingerprint carry the rest of the
/// continuity proof where a cursor is adopted. Callers rewrite the current
/// identity as progress is persisted, so the inode-only match happens once.
/// When both sides have a birth time, it also has to match.
pub fn file_identities_match(stored: Option<&str>, current: Option<&str>) -> bool {
    let (Some(stored), Some(current)) = (stored, current) else {
        return false;
    };
    if stored == current {
        return true;
    }
    let (Some((stored_inode, stored_birth)), Some((current_inode, current_birth))) =
        (parse_identity(stored), parse_identity(current))
    else {
        return false;
    };
    stored_inode == current_inode
        && match (stored_birth, current_birth) {
            (Some(stored_birth), Some(current_birth)) => stored_birth == current_birth,
            _ => true,
        }
}

/// Return the strongest representation when two identities describe the same
/// backing file. A transient failure to read the birth time must not erase a
/// previously persisted birth-time proof; otherwise the current format wins,
/// which is how a legacy row is rewritten.
pub fn strongest_matching_file_identity<'a>(stored: &'a str, current: &'a str) -> Option<&'a str> {
    if !file_identities_match(Some(stored), Some(current)) {
        return None;
    }
    if file_identity_strength(stored) > file_identity_strength(current) {
        Some(stored)
    } else {
        Some(current)
    }
}

fn file_identity_strength(value: &str) -> u8 {
    match parse_identity(value) {
        Some((_, Some(_))) => 2,
        _ => 1,
    }
}

/// `(inode, birth)` from any identity format this engine has written.
fn parse_identity(value: &str) -> Option<(u64, Option<u128>)> {
    if let Some(rest) = value
        .strip_prefix("file-v1:")
        .or_else(|| value.strip_prefix("macos-file-v1:"))
    {
        let (inode, birth) = rest.split_once(':')?;
        return Some((inode.parse().ok()?, Some(birth.parse().ok()?)));
    }
    if let Some(inode) = value
        .strip_prefix("inode-v1:")
        .or_else(|| value.strip_prefix("macos-inode-v1:"))
    {
        return Some((inode.parse().ok()?, None));
    }
    let (_device, inode) = value.strip_prefix("unix:")?.split_once(':')?;
    Some((inode.parse().ok()?, None))
}

#[cfg(test)]
pub fn current_file_identity(path: &str) -> Option<String> {
    std::fs::metadata(Path::new(path))
        .ok()
        .and_then(|metadata| identity_from_metadata(&metadata))
}

/// Hash the bytes immediately before an acknowledged cursor.
///
/// Backing-file identity detects replacement, while this boundary proof also
/// detects truncate-and-regrow before storage-v2 adopts a legacy cursor.
pub fn cursor_fingerprint(path: &Path, offset: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    if file.metadata().ok()?.len() < offset {
        return None;
    }
    let start = offset.saturating_sub(CURSOR_FINGERPRINT_WINDOW);
    file.seek(SeekFrom::Start(start)).ok()?;
    let length = usize::try_from(offset - start).ok()?;
    let mut bytes = vec![0_u8; length];
    file.read_exact(&mut bytes).ok()?;
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(format!("sha256:{start}:{offset}:{hash}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn age(path: &Path, seconds: u64) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(seconds))
            .unwrap();
    }

    /// A stamp vouches for a file only once it has rested: a write inside the
    /// clock's resolution can leave the modification time exactly as it was.
    #[test]
    fn a_file_written_just_now_has_no_stamp_until_it_has_rested() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        std::fs::write(&path, "data").unwrap();
        assert_eq!(rest_stamp(&path.metadata().unwrap()), None);

        age(&path, 60);
        let stamp = rest_stamp(&path.metadata().unwrap()).expect("a rested file has a stamp");
        assert_eq!(rest_stamp(&path.metadata().unwrap()).as_ref(), Some(&stamp));

        // Longer, or written again, and it is a different file state.
        std::fs::write(&path, "more data").unwrap();
        age(&path, 30);
        assert_ne!(rest_stamp(&path.metadata().unwrap()), Some(stamp));

        // A modification time in the future is a clock nothing can reason about.
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(3600))
            .unwrap();
        assert_eq!(rest_stamp(&path.metadata().unwrap()), None);
    }

    #[test]
    fn a_database_stamp_needs_both_its_files_to_have_rested() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("opencode.db");
        let wal = dir.path().join("opencode.db-wal");
        std::fs::write(&db, "main").unwrap();
        age(&db, 60);
        let without_wal = wal_database_stamp(&db).expect("a database without a log has a stamp");

        // A commit landed in the log this instant: the main file being old
        // does not make the database's state a known one.
        std::fs::write(&wal, "frames").unwrap();
        assert_eq!(wal_database_stamp(&db), None);

        age(&wal, 60);
        let with_wal = wal_database_stamp(&db).expect("both files have rested");
        assert_ne!(with_wal, without_wal);

        // More frames appended: the log's length and time moved the stamp.
        std::fs::write(&wal, "frames and more").unwrap();
        age(&wal, 30);
        assert_ne!(wal_database_stamp(&db), Some(with_wal));
    }

    #[test]
    fn a_remount_that_changes_the_device_number_keeps_the_identity() {
        // Legacy rows carried st_dev, which a reboot or container restart
        // changes; the inode matches once and the row is rewritten.
        assert!(file_identities_match(
            Some("unix:70:12345"),
            Some("unix:28:12345")
        ));
        assert!(file_identities_match(
            Some("unix:70:12345"),
            Some("file-v1:12345:999")
        ));
        assert!(file_identities_match(
            Some("macos-file-v1:12345:999"),
            Some("file-v1:12345:999")
        ));
        assert!(!file_identities_match(
            Some("unix:70:12345"),
            Some("file-v1:54321:999")
        ));
    }

    #[test]
    fn birth_time_detects_inode_reuse() {
        assert!(!file_identities_match(
            Some("file-v1:12345:999"),
            Some("file-v1:12345:1000")
        ));
        assert!(!file_identities_match(
            Some("macos-file-v1:12345:999"),
            Some("file-v1:12345:1000")
        ));
        assert!(!file_identities_match(
            Some("garbage"),
            Some("file-v1:12345:999")
        ));
    }

    #[test]
    fn a_legacy_row_is_rewritten_and_a_birth_time_is_never_dropped() {
        assert_eq!(
            strongest_matching_file_identity("unix:70:12345", "file-v1:12345:999"),
            Some("file-v1:12345:999")
        );
        assert_eq!(
            strongest_matching_file_identity("macos-file-v1:12345:999", "file-v1:12345:999"),
            Some("file-v1:12345:999")
        );
        assert_eq!(
            strongest_matching_file_identity("file-v1:12345:999", "inode-v1:12345"),
            Some("file-v1:12345:999")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_real_file_has_a_stable_identity_and_a_new_file_does_not_share_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "a").unwrap();
        let first = identity_from_metadata(&path.metadata().unwrap()).unwrap();
        std::fs::write(&path, "ab").unwrap();
        assert_eq!(
            identity_from_metadata(&path.metadata().unwrap()).unwrap(),
            first
        );
        std::fs::remove_file(&path).unwrap();
        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(&path, "a").unwrap();
        let recreated = identity_from_metadata(&path.metadata().unwrap()).unwrap();
        if recreated.starts_with("file-v1:") {
            assert!(!file_identities_match(Some(&first), Some(&recreated)));
        }
    }
}
