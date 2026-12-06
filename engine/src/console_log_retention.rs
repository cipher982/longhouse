//! Compress the stdout logs of finished Console runs.
//!
//! A Console run's provider writes its RPC stream to
//! `<agent>/<provider>-console/<session>/<run>/stdout.(log|jsonl)`, and the
//! run's monitor tails that file by byte offset. Nothing caps it: OMP's
//! `message_update` events each repeat the whole message so far, so a long
//! run grows quadratically. On cinder in December 2026 the OMP logs from
//! September and October held 4.8 GB, one file 1.7 GB.
//!
//! The log cannot be capped while it is written (the provider holds the file
//! descriptor and the monitor's checkpoint is a byte offset into it), and it
//! is not deleted: it is Longhouse's only record of what the provider emitted
//! on that channel. Once a run is finished and closed, nothing reads it again,
//! so daily maintenance compresses it losslessly with zstd (about 70x on these
//! streams), verifies the round trip, and only then removes the plain file.
//!
//! Antigravity Console logs are excluded: the storage-v2 shipper reads them as
//! a transcript source.

use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};

/// Console roots whose run logs are only an RPC stream, never a source.
const COMPACTABLE_CONSOLE_DIRS: &[&str] = &[
    "omp-console",
    "claude-console",
    "codex-console",
    "pi-console",
    "cursor-console",
    "opencode-console",
];

const STDOUT_NAMES: &[&str] = &["stdout.log", "stdout.jsonl"];

/// Smaller logs are not worth a rewrite.
const MIN_COMPACT_BYTES: u64 = 1024 * 1024;

/// A finished run is left alone this long after its last write, so a log a
/// person may still be reading by hand stays plain.
pub const COMPACT_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConsoleLogCompaction {
    pub compacted_files: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub failed_files: usize,
}

/// Compress every eligible finished-run stdout log under `agent_dir`.
pub fn compact_finished_console_logs(
    agent_dir: &Path,
    claims: &crate::turn_claims::TurnClaimRegistry,
    now: SystemTime,
) -> ConsoleLogCompaction {
    let mut report = ConsoleLogCompaction::default();
    for console in COMPACTABLE_CONSOLE_DIRS {
        let Ok(sessions) = fs::read_dir(agent_dir.join(console)) else {
            continue;
        };
        for session in sessions.flatten() {
            let Ok(runs) = fs::read_dir(session.path()) else {
                continue;
            };
            for run in runs.flatten() {
                let run_dir = run.path();
                let Some(run_id) = run_dir.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if !run_is_finished(claims, run_id) {
                    continue;
                }
                for name in STDOUT_NAMES {
                    let log = run_dir.join(name);
                    let Ok(metadata) = fs::metadata(&log) else {
                        continue;
                    };
                    let quiet_for = metadata
                        .modified()
                        .ok()
                        .and_then(|modified| now.duration_since(modified).ok());
                    if !metadata.is_file()
                        || metadata.len() < MIN_COMPACT_BYTES
                        || quiet_for.map_or(true, |quiet| quiet < COMPACT_AFTER)
                    {
                        continue;
                    }
                    match compress_verified(&log) {
                        Ok(compressed_len) => {
                            report.compacted_files += 1;
                            report.bytes_before += metadata.len();
                            report.bytes_after += compressed_len;
                        }
                        Err(error) => {
                            report.failed_files += 1;
                            tracing::warn!(
                                path = %log.display(),
                                error = %format!("{error:#}"),
                                "Could not compress a finished Console run log; it is left as it was"
                            );
                        }
                    }
                }
            }
        }
    }
    report
}

/// A run nothing will read again: its claim is terminal (or failed) and its
/// invocation closed, or it has no claim and no monitor in this process.
fn run_is_finished(claims: &crate::turn_claims::TurnClaimRegistry, run_id: &str) -> bool {
    if uuid::Uuid::parse_str(run_id).is_err() || crate::turn_claims::monitor_is_active(run_id) {
        return false;
    }
    match claims.read(run_id) {
        Ok(claim) => {
            matches!(claim.state.as_str(), "terminal" | "failed")
                && matches!(claim.invocation_state.as_deref(), None | Some("closed"))
        }
        Err(_) => !claims.claim_exists(run_id),
    }
}

/// Write `<log>.zst`, prove it decodes to exactly the original bytes, make it
/// durable, and only then remove the original. Returns the compressed size.
fn compress_verified(log: &Path) -> Result<u64> {
    let compressed = with_suffix(log, ".zst");
    let temporary = with_suffix(log, ".zst.tmp");
    let original_digest = {
        let mut input = BufReader::new(fs::File::open(log)?);
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temporary)
            .with_context(|| format!("creating {}", temporary.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            output.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        let mut hashing = HashingReader::new(&mut input);
        let mut encoder = zstd::stream::write::Encoder::new(&mut output, 3)?;
        encoder.long_distance_matching(true)?;
        std::io::copy(&mut hashing, &mut encoder)?;
        encoder.finish()?;
        output.flush()?;
        output.sync_all()?;
        hashing.finish()
    };
    let decoded_digest = {
        let mut decoder = zstd::stream::read::Decoder::new(fs::File::open(&temporary)?)?;
        decoder.window_log_max(31)?;
        let mut hashing = HashingReader::new(&mut decoder);
        std::io::copy(&mut hashing, &mut std::io::sink())?;
        hashing.finish()
    };
    if decoded_digest != original_digest {
        let _ = fs::remove_file(&temporary);
        anyhow::bail!("compressed copy does not decode to the original bytes");
    }
    fs::rename(&temporary, &compressed)?;
    let parent = log.parent().context("run log has no directory")?;
    crate::outbox::sync_directory(parent)?;
    fs::remove_file(log)?;
    crate::outbox::sync_directory(parent)?;
    Ok(fs::metadata(&compressed)?.len())
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// A reader that hashes what passes through it: length and SHA-256.
struct HashingReader<'a, R: Read> {
    inner: &'a mut R,
    hasher: sha2::Sha256,
    len: u64,
}

impl<'a, R: Read> HashingReader<'a, R> {
    fn new(inner: &'a mut R) -> Self {
        Self {
            inner,
            hasher: <sha2::Sha256 as sha2::Digest>::new(),
            len: 0,
        }
    }

    fn finish(self) -> (u64, Vec<u8>) {
        (self.len, sha2::Digest::finalize(self.hasher).to_vec())
    }
}

impl<R: Read> Read for HashingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buf)?;
        sha2::Digest::update(&mut self.hasher, &buf[..read]);
        self.len += read as u64;
        Ok(read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_claim(root: &Path, run_id: &str, state: &str, invocation_state: Option<&str>) {
        fs::create_dir_all(root).unwrap();
        let claims = crate::turn_claims::TurnClaimRegistry::new(root.to_path_buf());
        claims
            .claim(
                run_id,
                &uuid::Uuid::new_v4().to_string(),
                &uuid::Uuid::new_v4().to_string(),
                None,
                None,
                "omp",
            )
            .unwrap();
        let path = root.join(format!("{run_id}.json"));
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["state"] = serde_json::json!(state);
        value["invocation_state"] = serde_json::json!(invocation_state);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    }

    fn quadratic_stream(lines: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut text = String::new();
        for n in 0..lines {
            text.push_str(&format!("token-{n} "));
            out.extend_from_slice(
                serde_json::to_string(&serde_json::json!({
                    "type": "message_update",
                    "message": {"content": [{"type": "text", "text": text}]},
                }))
                .unwrap()
                .as_bytes(),
            );
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn finished_runs_are_compressed_losslessly_and_live_ones_are_left_alone() {
        let agent = tempfile::tempdir().unwrap();
        let claims_root = agent.path().join("turn-claims");
        let claims = crate::turn_claims::TurnClaimRegistry::new(claims_root.clone());
        let session = uuid::Uuid::new_v4().to_string();
        let stream = quadratic_stream(1_200);
        assert!(stream.len() as u64 > MIN_COMPACT_BYTES);
        let run = |state: &str, invocation: Option<&str>, console: &str| {
            let run_id = uuid::Uuid::new_v4().to_string();
            write_claim(&claims_root, &run_id, state, invocation);
            let dir = agent.path().join(console).join(&session).join(&run_id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("stdout.log"), &stream).unwrap();
            dir
        };
        let finished = run("terminal", Some("closed"), "omp-console");
        let parked = run("terminal", Some("parked"), "omp-console");
        let spawned = run("spawned", None, "omp-console");
        let source = run("terminal", Some("closed"), "antigravity-console");

        // Too recent: nothing moves.
        let early = compact_finished_console_logs(agent.path(), &claims, SystemTime::now());
        assert_eq!(early.compacted_files, 0);

        let later = SystemTime::now() + COMPACT_AFTER + Duration::from_secs(60);
        let report = compact_finished_console_logs(agent.path(), &claims, later);
        assert_eq!(report.compacted_files, 1);
        assert_eq!(report.failed_files, 0);
        assert!(report.bytes_after * 20 < report.bytes_before, "{report:?}");

        assert!(!finished.join("stdout.log").exists());
        let mut decoded = Vec::new();
        zstd::stream::read::Decoder::new(fs::File::open(finished.join("stdout.log.zst")).unwrap())
            .unwrap()
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(
            decoded, stream,
            "the compressed log holds every original byte"
        );
        for kept in [&parked, &spawned, &source] {
            assert_eq!(fs::read(kept.join("stdout.log")).unwrap(), stream);
            assert!(!kept.join("stdout.log.zst").exists());
        }

        // A second pass has nothing left to do.
        let again = compact_finished_console_logs(agent.path(), &claims, later);
        assert_eq!(again.compacted_files, 0);
    }
}
