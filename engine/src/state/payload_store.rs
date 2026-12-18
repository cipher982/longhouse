//! File storage for frozen payloads that exceed the bounded inline outbox.
//!
//! A storage-v2 write intent has to be immutable before it crosses the network:
//! the July 2026 incident showed that persisting only range metadata loses the
//! bytes a retry must resend. That invariant is not in question. What is in
//! question is where those bytes live — and for two years the answer was "as a
//! BLOB in the same SQLite file as the durability cursors", which is how the
//! agent database reached 831 MB with 626 MB of dead space, why a required
//! identity bind lost the write lock, and why reclaiming it needed a 25-minute
//! VACUUM that a restarting daemon never got around to running.
//!
//! Small text tails can share the SQLite commit with their metadata. Larger
//! payloads live here, with one authoritative representation per range.
//! A file is sealed under its
//! content hash, so a re-seal of the same bytes is the same file; a read
//! verifies that hash, so a truncated or replaced file is a typed error rather
//! than a silent empty ship; and a payload is only removed after the row that
//! referenced it is gone, which is the one ordering that cannot lose bytes.
//!
//! The agent's storage has four lifetimes with different owners and failure
//! tolerances, and they must not share one file's fate:
//!
//! - the metadata ledger (shipper SQLite, owned by the daemon only) holds only
//!   what cannot be re-derived or re-scanned;
//! - frozen payloads (this module) are sealed files beside the database;
//! - launch authority is a per-session claim file (`managed_source_claim.rs`):
//!   launchers write, the daemon projects;
//! - presentation rows live in the ledger but are disposable: losing them costs
//!   a re-scan, never a re-ship.
//!
//! Write order for a payload: seal the file, fsync file and directory, commit
//! the metadata row, POST, then commit the validated receipt and the cursor
//! advance in one transaction, then unlink. Byte-offset lanes can resync from
//! the host after a loss; ordinal lanes (Cursor) and the synthetic
//! `(hash -> position)` map cannot, so they must never be lost.
//!
//! Rejected on purpose, so nobody rebuilds them: a hash-chained append-only
//! ledger as delivery authority (it re-implements transaction recovery,
//! indexing, torn-tail handling and GC outside SQLite); out-of-order,
//! hash-addressed ingest (`accepted_through` contiguity is what lets render
//! objects, media refs and paged raw reads use ranges as coordinates); deleting
//! epochs, lineage, supersession or receipts (they model mutable provider
//! sources: rewrite, truncation, reset, parser revision); and treating
//! everything outside the lane table as derivable (ownership reservations, the
//! ordinal map, pending bytes, captured-but-unenveloped records and cold-resume
//! launch contracts cannot be recovered by re-scanning). Do not put payload
//! bytes back into SQLite or revive a routine online VACUUM: after payloads
//! moved out the file was 152 MB with 26 MB reclaimable, and a one-time rebuild
//! would have risked the unregenerable cursors for nothing.
//!
//! Absence never means acknowledged. A row whose file is missing is a fault the
//! caller must handle loudly — the only other explanation is a bug, because
//! nothing deletes a payload before its row.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// Directory holding sealed payloads, as a sibling of the database that
/// references them.
///
/// Beside the database, not under a global home: a test database and its
/// payloads then isolate together by construction, and a machine with a custom
/// `--db-path` keeps its outbox with its ledger rather than in a second place
/// that can drift.
const PAYLOAD_DIR: &str = "outbox-v2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedPayload {
    /// Path relative to the payload root, so a moved home does not break rows.
    pub relative_path: String,
    pub sha256: String,
    pub len: u64,
}

/// Where sealed payloads live for a given shipper database.
///
/// Named after the database, not just placed beside it: one directory can hold
/// several databases (`agent/` has held dev, demo and live files at once, and a
/// test suite puts many temporary ones in the same folder), and a shared payload
/// root would let one database's reconciliation sweep another's live payloads.
pub fn root_for_db(db_path: &Path) -> PathBuf {
    let parent = db_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = db_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("shipper");
    parent.join(format!("{stem}.{PAYLOAD_DIR}"))
}

/// The payload root of the connection that is reading or writing the row.
///
/// A connection without a path (`:memory:`) has nowhere to put a payload, and
/// every production and test path names a file; saying so beats inventing a
/// location.
pub fn root_for_connection(conn: &rusqlite::Connection) -> Result<PathBuf> {
    let path = conn
        .path()
        .context("the shipper database has no path, so frozen payloads have nowhere to live")?;
    Ok(root_for_db(Path::new(path)))
}

pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Write payload bytes under their content hash and return the reference.
///
/// Sealing the same bytes twice is idempotent: the file already exists and is
/// left alone. The write is a temporary file, fsynced, then renamed, so a
/// reader never sees a partial payload and a crash leaves either the old file or
/// the new one.
pub fn seal(root: &Path, bytes: &[u8]) -> Result<SealedPayload> {
    seal_with_extension(root, bytes, "zst")
}

/// Seal a Cursor raw record. Named for its kind, and addressed by the record's
/// own content hash — which is the hash the row already carries.
pub fn seal_record(root: &Path, bytes: &[u8]) -> Result<SealedPayload> {
    seal_with_extension(root, bytes, "rec")
}

/// The relative path a payload with this hash occupies, under this extension.
///
/// The hash *is* the identity: a caller that knows only the hash — a drained row,
/// a Cursor record — can find its payload without a stored path.
pub fn relative_path_for(sha256: &str, extension: &str) -> String {
    format!(
        "{}/{}.{}",
        &sha256[..2.min(sha256.len())],
        sha256,
        extension
    )
}

/// Distinguishes the temporary files of concurrent seals in this process.
static NEXT_TEMPORARY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Seal with an extension that names the payload kind.
pub fn seal_with_extension(root: &Path, bytes: &[u8], extension: &str) -> Result<SealedPayload> {
    let sha256 = hash_bytes(bytes);
    let relative_path = relative_path_for(&sha256, extension);
    let target = root.join(&relative_path);
    let sealed = SealedPayload {
        relative_path,
        sha256,
        len: bytes.len() as u64,
    };
    if target.exists() {
        return Ok(sealed);
    }
    let parent = target.parent().context("payload path has no parent")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("creating the payload directory {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).ok();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).ok();
    }

    // A temporary name of its own: sealing runs outside the writer lock and
    // many envelopes carry identical bytes, so a shared name let one sealer
    // rename the other's half-written file away (ENOENT on the second rename).
    // Two sealers of the same bytes both publish; the later rename replaces the
    // target with identical content. A failed seal removes its `.tmp` file; a
    // crash leaves one unreferenced, which the startup sweep removes like any
    // orphan.
    let temporary = target.with_extension(format!(
        "{extension}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .with_context(|| format!("writing the payload {}", temporary.display()))?;
    let published = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)
            .with_context(|| format!("writing the payload {}", temporary.display()))?;
        sync_payload(&file)
            .with_context(|| format!("syncing the payload {}", temporary.display()))?;
        #[cfg(test)]
        test_hooks::slow_sync();
        drop(file);
        #[cfg(test)]
        test_hooks::before_publish(&target);
        std::fs::rename(&temporary, &target)
            .with_context(|| format!("publishing the payload {}", target.display()))
    })();
    if let Err(error) = published {
        // A failed seal is retried under a new name; this one is never read.
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(test)]
    test_hooks::after_publish(&target);
    Ok(sealed)
}

/// A one-shot callback run on the sealing thread right after a payload file is
/// published, so a test can act exactly where the write and its `fsync` just
/// happened: probe whether SQLite's writer lock was held across them, or
/// delete the file the way a concurrent reclaim would.
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn FnOnce(&Path)>;

    thread_local! {
        static BEFORE_PUBLISH: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER_PUBLISH: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static SYNC_DELAY: std::cell::Cell<std::time::Duration> =
            const { std::cell::Cell::new(std::time::Duration::ZERO) };
    }

    /// Make every `fsync` on this thread take at least `delay`, the way a busy
    /// disk does during an import, so a test can see who waits on it.
    pub(crate) fn set_sync_delay(delay: std::time::Duration) {
        SYNC_DELAY.with(|slot| slot.set(delay));
    }

    pub(super) fn slow_sync() {
        let delay = SYNC_DELAY.with(std::cell::Cell::get);
        if !delay.is_zero() {
            std::thread::sleep(delay);
        }
    }

    /// Run once on this thread right before the written file is renamed into
    /// place, so a test can make publishing fail.
    pub(crate) fn set_before_publish(hook: impl FnOnce(&Path) + 'static) {
        BEFORE_PUBLISH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn before_publish(target: &Path) {
        if let Some(hook) = BEFORE_PUBLISH.with(|slot| slot.borrow_mut().take()) {
            hook(target);
        }
    }

    pub(crate) fn set_after_publish(hook: impl FnOnce(&Path) + 'static) {
        AFTER_PUBLISH.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(super) fn after_publish(target: &Path) {
        if let Some(hook) = AFTER_PUBLISH.with(|slot| slot.borrow_mut().take()) {
            hook(target);
        }
    }
}

/// Flush a payload to the OS before it is published. On macOS `sync_all` is
/// `F_FULLFSYNC`, a drive-cache flush that took 13% of the engine's busy
/// samples with six live sessions in the steady-state soak (one per prepared
/// envelope). The row that names this payload is committed with SQLite
/// `synchronous=NORMAL` and SQLite's default `fullfsync=OFF`, i.e. plain
/// `fsync`, so a full flush here bought no durability the row itself has.
/// Plain `fsync` keeps the payload exactly as durable as its row.
fn sync_payload(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        file.sync_all()
    }
}

/// Read a payload back, refusing anything that is not the bytes that were sealed.
pub fn read(root: &Path, relative_path: &str, expected_sha256: &str) -> Result<Vec<u8>> {
    let path = root.join(relative_path);
    let bytes = std::fs::read(&path).with_context(|| {
        format!(
            "reading the frozen payload {} — a row whose payload is missing must be re-prepared, \
             never shipped as empty bytes",
            path.display()
        )
    })?;
    let actual = hash_bytes(&bytes);
    anyhow::ensure!(
        actual == expected_sha256,
        "frozen payload {} does not match its recorded hash (recorded {expected_sha256}, found {actual})",
        path.display()
    );
    Ok(bytes)
}

/// Remove a payload after the row that referenced it is gone.
pub fn remove(root: &Path, relative_path: &str) -> Result<()> {
    let path = root.join(relative_path);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("removing the payload {}", path.display()))
        }
    }
}

/// Whether a referenced payload file is present.
///
/// Existence, not integrity: a corrupted payload is caught by `read`'s hash
/// check at ship time, which is where the bytes are actually needed.
pub fn exists(root: &Path, relative_path: &str) -> bool {
    root.join(relative_path).exists()
}

/// What a sweep found. Every field is evidence, not a count to ignore.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PayloadSweep {
    /// Files with no row: a crash between sealing and committing the row, or a
    /// row deleted without unlinking. Safe to delete.
    pub orphans_removed: usize,
    /// Rows whose payload file is missing. Never silent: these are the rows that
    /// cannot be shipped and must be re-prepared.
    pub missing_payloads: Vec<String>,
}

/// Reconcile the payload directory against the references rows hold.
///
/// Called at startup, before anything ships. The two failure shapes are not
/// symmetrical: an orphan file wastes space and is deleted, while a row without
/// its bytes is reported so the caller can re-prepare it from the source.
pub fn sweep(root: &Path, referenced: &[String]) -> Result<PayloadSweep> {
    let mut report = PayloadSweep::default();
    let referenced: std::collections::HashSet<&str> =
        referenced.iter().map(String::as_str).collect();

    if root.exists() {
        walk_payloads(root, "", &referenced, &mut report)?;
    }

    for reference in referenced {
        if !root.join(reference).exists() {
            report.missing_payloads.push(reference.to_string());
        }
    }
    Ok(report)
}

/// Delete every file under `dir` that no row references.
///
/// Recursive on purpose: payloads live in shards, and a kind directory (records,
/// media) adds a level. A two-level walk silently stopped seeing the deeper
/// files, which is how a live record's payload first looked like an orphan.
fn walk_payloads(
    dir: &Path,
    prefix: &str,
    referenced: &std::collections::HashSet<&str>,
    report: &mut PayloadSweep,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("reading the payload directory {}", dir.display()))?
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if path.is_dir() {
            walk_payloads(&path, &relative, referenced, report)?;
            continue;
        }
        if referenced.contains(relative.as_str()) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            report.orphans_removed += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A seal that fails after writing its temporary file removes it: only a
    /// crash leaves one for the startup sweep.
    #[test]
    fn a_failed_seal_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // A directory where the payload goes: the rename that publishes fails.
        test_hooks::set_before_publish(|target| std::fs::create_dir(target).unwrap());

        let error = seal(root, b"payload").expect_err("publishing over a directory fails");
        assert!(format!("{error:#}").contains("publishing the payload"));

        let shard = root.join(&relative_path_for(&hash_bytes(b"payload"), "rec")[..2]);
        let left: Vec<String> = std::fs::read_dir(shard)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    #[test]
    fn a_sealed_payload_reads_back_byte_identical() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bytes = vec![7u8; 4096];

        let sealed = seal(root, &bytes).expect("seal");

        assert_eq!(sealed.len, 4096);
        assert_eq!(
            read(root, &sealed.relative_path, &sealed.sha256).unwrap(),
            bytes
        );
    }

    #[test]
    fn sealing_the_same_bytes_twice_is_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let first = seal(root, b"payload").expect("seal");
        let second = seal(root, b"payload").expect("seal again");

        assert_eq!(first, second);
        let files: Vec<_> = std::fs::read_dir(root.join(&first.relative_path[..2]))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(files.len(), 1, "a re-seal must not leave a second copy");
    }

    /// Path jobs seal outside the writer lock, and many envelopes carry the
    /// same bytes (every envelope without media seals the 11-byte `[]`). Two
    /// sealers once shared one temporary name: the second one's rename found
    /// the file already moved, failed with ENOENT, and its live envelope was
    /// retried 5 s later on the repair lane (cube-ws, 2026-12-08 to 12-11: about
    /// a thousand live envelopes a day).
    #[test]
    fn concurrent_seals_of_the_same_bytes_all_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let threads = 8;
        let rounds = 200;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|index| {
                let root = root.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    for _ in 0..rounds {
                        barrier.wait();
                        // One thread reclaims the file between rounds, the way an
                        // acknowledgement does once no row references it.
                        if index == 0 {
                            let _ = remove(&root, &relative_path_for(&hash_bytes(b"[]"), "zst"));
                        }
                        barrier.wait();
                        seal(&root, b"[]").expect("a concurrent seal of the same bytes");
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("sealing thread");
        }
        let sealed = seal(&root, b"[]").expect("seal");
        assert_eq!(
            read(&root, &sealed.relative_path, &sealed.sha256).unwrap(),
            b"[]"
        );
        let leftovers: Vec<_> = std::fs::read_dir(root.join(&sealed.relative_path[..2]))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn a_replaced_payload_is_a_typed_error_not_empty_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sealed = seal(root, b"the real bytes").expect("seal");
        std::fs::write(root.join(&sealed.relative_path), b"different bytes").unwrap();

        let error = read(root, &sealed.relative_path, &sealed.sha256).unwrap_err();

        assert!(
            format!("{error:#}").contains("does not match its recorded hash"),
            "a corrupted payload must be reported: {error:#}"
        );
    }

    #[test]
    fn a_missing_payload_is_an_error_that_names_the_consequence() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let error = read(root, "ab/absent.zst", "0").unwrap_err();

        assert!(
            format!("{error:#}").contains("never shipped as empty bytes"),
            "the error must say what the caller may not do: {error:#}"
        );
    }

    #[test]
    fn a_sweep_deletes_orphans_and_reports_rows_without_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let kept = seal(root, b"referenced").expect("seal");
        let orphan = seal(root, b"orphaned").expect("seal");

        let report = sweep(root, std::slice::from_ref(&kept.relative_path)).expect("sweep");

        assert_eq!(report.orphans_removed, 1);
        assert!(report.missing_payloads.is_empty());
        assert!(root.join(&kept.relative_path).exists());
        assert!(!root.join(&orphan.relative_path).exists());
    }

    #[test]
    fn a_sweep_reports_a_row_whose_payload_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let sealed = seal(root, b"payload").expect("seal");
        remove(root, &sealed.relative_path).expect("remove");

        let report = sweep(root, std::slice::from_ref(&sealed.relative_path)).expect("sweep");

        assert_eq!(report.missing_payloads, vec![sealed.relative_path]);
    }
}
