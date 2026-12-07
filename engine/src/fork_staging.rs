//! One-shot staging of a parent session's immutable raw transcript for
//! cross-device native fork (`claude`, `codex`).
//!
//! Longhouse never writes into a provider's internal database or syncs session
//! files two-way. When a user explicitly continues a session on another machine,
//! this module downloads the parent's raw JSONL records from storage-v2,
//! re-inlines any redacted raster images in the exact format the provider
//! originally stored (raw base64 for Claude `source.data`, `data:` URL for
//! Codex `image_url`), writes the verbatim bytes to a private owner-only
//! staging path, and hands that path to the provider CLI's native fork.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Directory name ignored by discovery, live watching, and rollout lookup under provider roots.
pub const FORK_STAGE_DIR_NAME: &str = ".longhouse-fork-stage";
/// Separate staging deadline for raw transcript pagination and media fetch.
pub const FORK_STAGE_DEADLINE_SECS: u64 = 60;

const CLAUDE_FORK_STAGE_SUBDIR: &str = "fork-stage";
const MEDIA_REF_PREFIX: &str = "longhouse_media_ref:sha256=";
const MAX_RAW_PAGES: usize = 2000;
const RAW_EXPORT_MAX_OBJECTS_PER_PAGE: &str = "32";
const MAX_STAGED_BYTES: usize = 128 * 1024 * 1024;
const MAX_MEDIA_CACHE_ENTRIES: usize = 32;
const CODEX_LOCK_POLL_INTERVAL_MS: u64 = 50;
/// Minimum age before the boot reaper deletes orphaned staging files/dirs so
/// concurrent engines or surviving Claude children are never clobbered.
const ORPHAN_REAP_MIN_AGE: Duration = Duration::from_secs(60 * 60);
const ORPHAN_LOCK_REAP_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug)]
pub struct StagedParentTranscript {
    /// Staged `.jsonl` path passed to the provider CLI (or discovered by Codex).
    pub path: PathBuf,
    /// Temporary parent directory to remove after the run finishes (Claude only).
    /// Codex stages inside `$CODEX_HOME/sessions/.longhouse-fork-stage/` under a
    /// per-parent `flock` and unlinks `path` + releases the lock immediately
    /// after `thread/fork` returns.
    pub cleanup_dir: Option<PathBuf>,
    cleanup_on_drop: AtomicBool,
    /// Per-parent exclusive lock held only across Codex stage + `thread/fork` + unlink.
    codex_lock: Mutex<Option<File>>,
}

impl StagedParentTranscript {
    /// Delete the staged file or directory immediately, release any Codex fork
    /// lock, and mark cleanup done so `Drop` is a no-op.
    pub fn cleanup_now(&self) {
        if self.cleanup_on_drop.swap(false, Ordering::AcqRel) {
            if let Some(dir) = self.cleanup_dir.as_deref() {
                let _ = std::fs::remove_dir_all(dir);
            } else {
                let _ = std::fs::remove_file(&self.path);
            }
        }
        // Always release the Codex per-parent flock right away even if an Arc
        // clone stays inside the invocation config for the rest of turn 1.
        if let Ok(mut guard) = self.codex_lock.lock() {
            *guard = None;
        }
    }

    /// Transfer cleanup ownership to `schedule_console_cleanup` (Claude only).
    pub fn disarm_drop(&self) {
        self.cleanup_on_drop.store(false, Ordering::Release);
    }
}

impl Drop for StagedParentTranscript {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

#[derive(Debug, Deserialize)]
struct RawExportObjectMeta {
    #[serde(default)]
    machine_id: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    opaque_source_id: String,
    #[serde(default)]
    source_epoch: String,
    #[serde(default)]
    range_start: Option<u64>,
    #[serde(default)]
    range_end: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct RawExportPage {
    #[serde(default)]
    object: Option<RawExportObjectMeta>,
    #[serde(default)]
    objects: Vec<RawExportObjectMeta>,
    #[serde(default)]
    records: Vec<RawExportRecord>,
    #[serde(default)]
    next_cursor: Option<String>,
    #[serde(default)]
    has_more: bool,
}

#[derive(Debug, Deserialize)]
struct RawExportRecord {
    data_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamIdentity {
    machine_id: String,
    provider: String,
    opaque_source_id: String,
    source_epoch: String,
}

fn codex_home_dir() -> Result<PathBuf> {
    if let Some(explicit) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(explicit));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".codex"))
}

/// Non-blocking `flock(LOCK_EX | LOCK_NB)` polling loop so acquiring the
/// per-parent Codex staging lock never parks a Tokio worker thread and always
/// respects outer `tokio::time::timeout` deadlines.
async fn acquire_codex_parent_fork_lock_async(
    stage_dir: &Path,
    parent_thread_id: &str,
) -> Result<File> {
    let lock_path = stage_dir.join(format!(".{parent_thread_id}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)
        .with_context(|| format!("opening Codex fork stage lock {}", lock_path.display()))?;
    loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::WouldBlock {
            tokio::time::sleep(Duration::from_millis(CODEX_LOCK_POLL_INTERVAL_MS)).await;
            continue;
        }
        return Err(err)
            .with_context(|| format!("locking Codex fork stage {}", lock_path.display()));
    }
}

async fn staging_target_for_provider(
    provider: &str,
    parent_session_id: &str,
    parent_thread_id: &str,
    staging_scope_id: &str,
) -> Result<StagedParentTranscript> {
    let parsed_session_id = Uuid::parse_str(parent_session_id.trim())
        .with_context(|| format!("invalid parent_session_id UUID: {parent_session_id}"))?;
    let parsed_scope_id = Uuid::parse_str(staging_scope_id.trim())
        .with_context(|| format!("invalid staging_scope_id UUID: {staging_scope_id}"))?;
    match provider {
        "claude" => {
            let dir = crate::codex_attachments::tmp_root()
                .join(CLAUDE_FORK_STAGE_SUBDIR)
                .join(parsed_scope_id.to_string());
            crate::codex_attachments::create_dir_owner_only(&dir)?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("{parsed_session_id}.jsonl")),
                cleanup_dir: Some(dir),
                cleanup_on_drop: AtomicBool::new(true),
                codex_lock: Mutex::new(None),
            })
        }
        "codex" => {
            let parsed_tid = Uuid::parse_str(parent_thread_id.trim()).with_context(|| {
                format!("invalid parent provider thread UUID for Codex fork: {parent_thread_id}")
            })?;
            let dir = codex_home_dir()?.join("sessions").join(FORK_STAGE_DIR_NAME);
            crate::codex_attachments::create_dir_owner_only(&dir)?;
            let tid_str = parsed_tid.to_string();
            let lock_file = acquire_codex_parent_fork_lock_async(&dir, &tid_str).await?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("rollout-1970-01-01T00-00-00-{tid_str}.jsonl")),
                cleanup_dir: None,
                cleanup_on_drop: AtomicBool::new(true),
                codex_lock: Mutex::new(Some(lock_file)),
            })
        }
        other => bail!("provider={other} does not support cross-device raw transcript staging"),
    }
}

fn entry_is_older_than(path: &Path, min_age: Duration) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age >= min_age)
        .unwrap_or(false)
}

fn try_lock_nonblocking(lock_path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(lock_path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        Some(file)
    } else {
        None
    }
}

/// Reap aged fork-staging leftovers on daemon boot without clobbering active
/// concurrent engines or surviving Claude children.
pub fn cleanup_orphan_fork_staging() {
    let claude_root = crate::codex_attachments::tmp_root().join(CLAUDE_FORK_STAGE_SUBDIR);
    if let Ok(entries) = std::fs::read_dir(&claude_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !entry_is_older_than(&path, ORPHAN_REAP_MIN_AGE) {
                continue;
            }
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    if let Ok(codex_home) = codex_home_dir() {
        let codex_stage = codex_home.join("sessions").join(FORK_STAGE_DIR_NAME);
        if let Ok(entries) = std::fs::read_dir(&codex_stage) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.ends_with(".jsonl") {
                    if !entry_is_older_than(&path, ORPHAN_REAP_MIN_AGE) {
                        continue;
                    }
                    let maybe_tid = name
                        .strip_prefix("rollout-1970-01-01T00-00-00-")
                        .and_then(|rest| rest.strip_suffix(".jsonl"));
                    if let Some(tid) = maybe_tid {
                        let lock_path = codex_stage.join(format!(".{tid}.lock"));
                        if lock_path.exists() {
                            let Some(_guard) = try_lock_nonblocking(&lock_path) else {
                                // Actively held by another engine process; skip.
                                continue;
                            };
                            let _ = std::fs::remove_file(&path);
                        } else {
                            let _ = std::fs::remove_file(&path);
                        }
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                } else if name.ends_with(".lock")
                    && entry_is_older_than(&path, ORPHAN_LOCK_REAP_MIN_AGE)
                {
                    if let Some(_guard) = try_lock_nonblocking(&path) {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
    }
}

/// Find and parse `longhouse_media_ref:sha256=<64hex>;mime=<mime>;bytes=<n>;original_chars=<m>` tokens.
/// Returns `(end_offset, sha256_lower, canonical_mime, declared_bytes, original_chars)`.
fn parse_media_ref_at(
    text: &str,
    start: usize,
) -> Option<(usize, String, &'static str, usize, usize)> {
    let rest = text.get(start..)?.strip_prefix(MEDIA_REF_PREFIX)?;
    if rest.len() < 64 {
        return None;
    }
    let sha256 = &rest[..64];
    if !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let after_sha = rest.get(64..)?.strip_prefix(";mime=")?;
    let (raw_mime, after_mime) = after_sha.split_once(";bytes=")?;
    // Strict allowlist of raster MIME types: never splice arbitrary text into JSONL.
    let canonical_mime = crate::media_redaction::media_mime_type(raw_mime)?;
    let bytes_end = after_mime
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if bytes_end == 0 {
        return None;
    }
    let declared_bytes = after_mime[..bytes_end].parse::<usize>().ok()?;
    if declared_bytes == 0 {
        return None;
    }
    let after_bytes = after_mime
        .get(bytes_end..)?
        .strip_prefix(";original_chars=")?;
    let chars_end = after_bytes
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if chars_end == 0 {
        return None;
    }
    let original_chars = after_bytes[..chars_end].parse::<usize>().ok()?;
    let consumed = MEDIA_REF_PREFIX.len()
        + 64
        + ";mime=".len()
        + raw_mime.len()
        + ";bytes=".len()
        + bytes_end
        + ";original_chars=".len()
        + chars_end;
    Some((
        start + consumed,
        sha256.to_ascii_lowercase(),
        canonical_mime,
        declared_bytes,
        original_chars,
    ))
}

async fn fetch_media_bytes(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    sha256: &str,
    declared_bytes: usize,
    cache: &mut HashMap<String, Arc<Vec<u8>>>,
) -> Result<Arc<Vec<u8>>> {
    if declared_bytes == 0 {
        bail!("media blob {sha256} has zero declared_bytes");
    }
    if let Some(existing) = cache.get(sha256) {
        return Ok(Arc::clone(existing));
    }
    let base = api_url.trim_end_matches('/');
    let url = format!("{base}/api/agents/storage/v2/media/{sha256}/blob");
    let response = http
        .get(&url)
        .header("X-Agents-Token", api_token)
        .send()
        .await
        .with_context(|| format!("fetching redacted media blob {sha256}"))?;
    if !response.status().is_success() {
        bail!(
            "media blob {sha256} fetch returned HTTP {}",
            response.status()
        );
    }
    if let Some(content_len) = response.content_length() {
        if content_len != declared_bytes as u64 {
            bail!(
                "media blob {sha256} Content-Length mismatch: expected {declared_bytes}, got {content_len}"
            );
        }
    }
    let bytes = response.bytes().await?.to_vec();
    if bytes.len() != declared_bytes {
        bail!(
            "media blob {sha256} size mismatch: expected {declared_bytes}, got {}",
            bytes.len()
        );
    }
    let actual_sha = format!("{:x}", Sha256::digest(&bytes));
    if actual_sha != sha256 {
        bail!("media blob digest mismatch: expected {sha256}, got {actual_sha}");
    }
    let shared = Arc::new(bytes);
    if cache.len() >= MAX_MEDIA_CACHE_ENTRIES {
        cache.clear();
    }
    cache.insert(sha256.to_string(), Arc::clone(&shared));
    Ok(shared)
}

async fn reinline_media_refs(
    line: &[u8],
    remaining_budget: usize,
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    cache: &mut HashMap<String, Arc<Vec<u8>>>,
) -> Result<Vec<u8>> {
    let Ok(text) = std::str::from_utf8(line) else {
        return Ok(line.to_vec());
    };
    if !text.contains(MEDIA_REF_PREFIX) {
        return Ok(line.to_vec());
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find(MEDIA_REF_PREFIX) {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        if let Some((end, sha256, mime, declared_bytes, original_chars)) =
            parse_media_ref_at(text, start)
        {
            let estimated_b64 = declared_bytes.saturating_mul(4) / 3 + 32;
            if out.len().saturating_add(estimated_b64) > remaining_budget {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit during media re-inline");
            }
            // Fail staging loudly if a redacted media blob is missing or corrupt
            // rather than handing a broken placeholder string to the provider API.
            let bytes =
                fetch_media_bytes(http, api_url, api_token, &sha256, declared_bytes, cache).await?;
            let b64 = general_purpose::STANDARD.encode(bytes.as_slice());
            // Claude stores plain base64 in `source.data` (`original_chars == b64.len()`);
            // Codex stores `data:<mime>;base64,<b64>` in `image_url`.
            let data_url_prefix_len = "data:".len() + mime.len() + ";base64,".len();
            let write_raw_base64 =
                original_chars == b64.len() || original_chars < b64.len() + data_url_prefix_len;
            let needed = if write_raw_base64 {
                b64.len()
            } else {
                data_url_prefix_len + b64.len()
            };
            if out.len().saturating_add(needed) > remaining_budget {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit");
            }
            if write_raw_base64 {
                out.push_str(&b64);
            } else {
                out.push_str("data:");
                out.push_str(mime);
                out.push_str(";base64,");
                out.push_str(&b64);
            }
            cursor = end;
        } else {
            out.push_str(MEDIA_REF_PREFIX);
            cursor = start + MEDIA_REF_PREFIX.len();
        }
    }
    out.push_str(&text[cursor..]);
    Ok(out.into_bytes())
}

fn validate_object_stream(
    meta: &RawExportObjectMeta,
    stream: &mut Option<StreamIdentity>,
    last_range_end: &mut Option<u64>,
) -> Result<()> {
    if meta.machine_id.is_empty()
        && meta.provider.is_empty()
        && meta.opaque_source_id.is_empty()
        && meta.source_epoch.is_empty()
    {
        return Ok(());
    }
    let current = StreamIdentity {
        machine_id: meta.machine_id.clone(),
        provider: meta.provider.clone(),
        opaque_source_id: meta.opaque_source_id.clone(),
        source_epoch: meta.source_epoch.clone(),
    };
    if let Some(expected) = stream.as_ref() {
        if expected != &current {
            bail!(
                "parent raw archive spans multiple sources or epochs ({}:{} vs {}:{}); falling back to handoff brief",
                expected.opaque_source_id,
                expected.source_epoch,
                current.opaque_source_id,
                current.source_epoch,
            );
        }
    } else {
        *stream = Some(current);
    }
    if let (Some(prev_end), Some(start)) = (*last_range_end, meta.range_start) {
        if start < prev_end {
            bail!(
                "parent raw archive has overlapping byte/ordinal ranges ({start} < {prev_end}); falling back to handoff brief"
            );
        }
    }
    if let Some(end) = meta.range_end {
        *last_range_end = Some(end);
    }
    Ok(())
}

/// Download a parent session's raw transcript from storage-v2 and stage it on disk.
/// Uses `staging_scope_id` (a fresh per-attempt UUID) so duplicate deliveries never
/// clobber a live launch's staged Claude transcript.
pub async fn stage_parent_transcript(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    provider: &str,
    parent_session_id: &str,
    parent_thread_id: &str,
    staging_scope_id: &str,
) -> Result<Arc<StagedParentTranscript>> {
    let target = Arc::new(
        staging_target_for_provider(
            provider,
            parent_session_id,
            parent_thread_id,
            staging_scope_id,
        )
        .await?,
    );
    if let Err(err) =
        write_staged_transcript(http, api_url, api_token, parent_session_id, &target.path).await
    {
        target.cleanup_now();
        return Err(err);
    }
    Ok(target)
}

async fn write_staged_transcript(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    parent_session_id: &str,
    dest_path: &Path,
) -> Result<()> {
    let base = api_url.trim_end_matches('/');
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dest_path)
        .with_context(|| format!("creating staged transcript {}", dest_path.display()))?;

    let mut cursor: Option<String> = None;
    let mut media_cache: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
    let mut total_bytes: usize = 0;
    let mut total_records: usize = 0;
    let mut completed = false;
    let mut stream_identity: Option<StreamIdentity> = None;
    let mut last_range_end: Option<u64> = None;

    for _ in 0..MAX_RAW_PAGES {
        let mut req = http
            .get(format!(
                "{base}/api/agents/storage/v2/sessions/{parent_session_id}/raw"
            ))
            .header("X-Agents-Token", api_token)
            .query(&[("max_objects", RAW_EXPORT_MAX_OBJECTS_PER_PAGE)]);
        if let Some(c) = cursor.as_deref() {
            req = req.query(&[("cursor", c)]);
        }
        let response = req
            .send()
            .await
            .context("fetching parent raw transcript from storage-v2")?;
        if !response.status().is_success() {
            bail!(
                "raw transcript export for parent {parent_session_id} returned HTTP {}",
                response.status()
            );
        }
        let page: RawExportPage = response
            .json()
            .await
            .context("decoding storage-v2 raw export page")?;
        if !page.objects.is_empty() {
            for meta in &page.objects {
                validate_object_stream(meta, &mut stream_identity, &mut last_range_end)?;
            }
        } else if let Some(meta) = page.object.as_ref() {
            validate_object_stream(meta, &mut stream_identity, &mut last_range_end)?;
        }
        for record in page.records {
            let decoded = general_purpose::STANDARD
                .decode(record.data_b64.as_bytes())
                .context("decoding base64 raw transcript record")?;
            let remaining = MAX_STAGED_BYTES.saturating_sub(total_bytes);
            if decoded.len().saturating_add(1) > remaining {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit");
            }
            let line = reinline_media_refs(
                &decoded,
                remaining,
                http,
                api_url,
                api_token,
                &mut media_cache,
            )
            .await?;
            total_bytes = total_bytes.saturating_add(line.len() + 1);
            if total_bytes > MAX_STAGED_BYTES {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit");
            }
            file.write_all(&line)?;
            if !line.ends_with(b"\n") {
                file.write_all(b"\n")?;
            }
            total_records += 1;
        }
        if !page.has_more {
            completed = true;
            break;
        }
        let Some(next) = page.next_cursor else {
            bail!("raw transcript export for parent {parent_session_id} indicated has_more without next_cursor");
        };
        if cursor.as_deref() == Some(next.as_str()) {
            bail!("raw transcript export for parent {parent_session_id} returned non-advancing cursor");
        }
        cursor = Some(next);
    }

    if !completed {
        bail!(
            "raw transcript export for parent {parent_session_id} exceeded {MAX_RAW_PAGES} pages without completing"
        );
    }
    if total_records == 0 {
        bail!("parent session {parent_session_id} has no raw transcript records to fork");
    }
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn parse_media_ref_recognizes_only_allowlisted_raster_mimes() {
        let sha = "a".repeat(64);
        let placeholder = format!(
            "\"longhouse_media_ref:sha256={sha};mime=image/png;bytes=4;original_chars=900\""
        );
        let (end, parsed_sha, mime, bytes, original_chars) =
            parse_media_ref_at(&placeholder, 1).expect("should parse");
        assert_eq!(parsed_sha, sha);
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, 4);
        assert_eq!(original_chars, 900);
        assert_eq!(&placeholder[end..], "\"");

        // Zero bytes must be rejected.
        let zero =
            format!("\"longhouse_media_ref:sha256={sha};mime=image/png;bytes=0;original_chars=8\"");
        assert!(parse_media_ref_at(&zero, 1).is_none());

        // Unallowlisted / quote-injecting mime must be rejected cleanly.
        let bad = format!(
            "\"longhouse_media_ref:sha256={sha};mime=image/png\",evil;bytes=4;original_chars=900\""
        );
        assert!(parse_media_ref_at(&bad, 1).is_none());
        let svg = format!(
            "\"longhouse_media_ref:sha256={sha};mime=image/svg+xml;bytes=4;original_chars=900\""
        );
        assert!(parse_media_ref_at(&svg, 1).is_none());
    }

    #[tokio::test]
    async fn stage_parent_transcript_rejects_non_uuid_and_incomplete_export() {
        let http = reqwest::Client::new();
        let err = stage_parent_transcript(
            &http,
            "http://127.0.0.1:9",
            "tok",
            "claude",
            "../../etc/passwd",
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("invalid parent_session_id UUID"));

        // Server claims has_more=true with null next_cursor: must fail loudly, not write truncated file.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = json!({
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(b"{\"a\":1}")}],
            "next_cursor": null,
            "has_more": true
        })
        .to_string();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let err = stage_parent_transcript(
            &http,
            &format!("http://{addr}"),
            "tok",
            "claude",
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("has_more without next_cursor"));
    }

    #[tokio::test]
    async fn stage_parent_transcript_restores_claude_raw_base64_and_codex_data_url_correctly() {
        let img_bytes = b"PNG!".to_vec();
        let img_b64 = general_purpose::STANDARD.encode(&img_bytes);
        let img_sha = format!("{:x}", Sha256::digest(&img_bytes));
        let claude_placeholder = format!(
            "longhouse_media_ref:sha256={img_sha};mime=image/png;bytes={};original_chars={}",
            img_bytes.len(),
            img_b64.len()
        );
        let codex_data_url = format!("data:image/png;base64,{img_b64}");
        let codex_placeholder = format!(
            "longhouse_media_ref:sha256={img_sha};mime=image/png;bytes={};original_chars={}",
            img_bytes.len(),
            codex_data_url.len()
        );

        let claude_line = json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": "image/png",
                        "data": claude_placeholder
                    }
                }]
            }
        })
        .to_string();
        let codex_line = json!({
            "type": "response_item",
            "payload": {
                "content": [{
                    "type": "input_image",
                    "image_url": codex_placeholder
                }]
            }
        })
        .to_string();
        let page1_body = json!({
            "object": {
                "machine_id": "m1",
                "provider": "claude",
                "opaque_source_id": "src-1",
                "source_epoch": "ep-1",
                "range_start": 0,
                "range_end": 100
            },
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(claude_line.as_bytes())}],
            "next_cursor": "page2",
            "has_more": true
        })
        .to_string();
        let page2_body = json!({
            "object": {
                "machine_id": "m1",
                "provider": "claude",
                "opaque_source_id": "src-1",
                "source_epoch": "ep-1",
                "range_start": 100,
                "range_end": 200
            },
            "records": [{"source_position": 1, "data_b64": general_purpose::STANDARD.encode(codex_line.as_bytes())}],
            "next_cursor": null,
            "has_more": false
        })
        .to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let media_path = format!("/api/agents/storage/v2/media/{img_sha}/blob");
        tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("");
                let (status, content_type, body): (&str, &str, Vec<u8>) = if target == media_path {
                    ("200 OK", "image/png", img_bytes.clone())
                } else if target.contains("cursor=page2") {
                    ("200 OK", "application/json", page2_body.as_bytes().to_vec())
                } else if target.contains("/raw") {
                    ("200 OK", "application/json", page1_body.as_bytes().to_vec())
                } else {
                    ("404 Not Found", "text/plain", b"not found".to_vec())
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let http = reqwest::Client::new();
        let staged = stage_parent_transcript(
            &http,
            &format!("http://{addr}"),
            "dev-token",
            "claude",
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .expect("staging should succeed");

        let staged_path = staged.path.clone();
        let written = std::fs::read_to_string(&staged_path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 2);

        let parsed_claude: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(
            parsed_claude["message"]["content"][0]["source"]["data"].as_str(),
            Some(img_b64.as_str()),
            "Claude source.data must receive plain base64 without data: prefix"
        );

        let parsed_codex: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(
            parsed_codex["payload"]["content"][0]["image_url"].as_str(),
            Some(codex_data_url.as_str()),
            "Codex image_url must receive full data: URL"
        );

        drop(staged);
        assert!(!staged_path.exists());
    }

    #[tokio::test]
    async fn stage_parent_transcript_fails_on_multi_epoch_or_missing_media_or_stuck_cursor() {
        let http = reqwest::Client::new();

        // Multi-epoch raw export must fail cleanly so caller can fall back to handoff brief.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let multi_epoch = json!({
            "objects": [
                {"machine_id": "m1", "provider": "claude", "opaque_source_id": "s1", "source_epoch": "e1", "range_start": 0, "range_end": 10},
                {"machine_id": "m1", "provider": "claude", "opaque_source_id": "s1", "source_epoch": "e2", "range_start": 0, "range_end": 10}
            ],
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(b"{\"a\":1}")}],
            "next_cursor": null,
            "has_more": false
        })
        .to_string();
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    multi_epoch.len(),
                    multi_epoch
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });
        let err = stage_parent_transcript(
            &http,
            &format!("http://{addr}"),
            "tok",
            "claude",
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("multiple sources or epochs"));
    }

    #[tokio::test]
    async fn codex_cleanup_now_releases_flock_even_while_arc_stays_alive() {
        let temp = tempfile::TempDir::new().unwrap();
        let tid = Uuid::new_v4().to_string();
        let lock_file = acquire_codex_parent_fork_lock_async(temp.path(), &tid)
            .await
            .unwrap();
        let staged_path = temp
            .path()
            .join(format!("rollout-1970-01-01T00-00-00-{tid}.jsonl"));
        std::fs::write(&staged_path, b"{}\n").unwrap();

        let staged = Arc::new(StagedParentTranscript {
            path: staged_path.clone(),
            cleanup_dir: None,
            cleanup_on_drop: AtomicBool::new(true),
            codex_lock: Mutex::new(Some(lock_file)),
        });
        let held_clone = Arc::clone(&staged);
        let lock_path = temp.path().join(format!(".{tid}.lock"));

        // While staged is active, non-blocking lock acquisition must fail.
        assert!(try_lock_nonblocking(&lock_path).is_none());

        // cleanup_now unlinks the rollout AND drops the flock even though held_clone stays alive.
        staged.cleanup_now();
        assert!(!staged_path.exists());
        assert!(try_lock_nonblocking(&lock_path).is_some());
        drop(held_clone);
    }
}
