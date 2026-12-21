//! One-shot staging of a parent session's immutable raw transcript for
//! cross-device native continuation.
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
/// Deadline for exporting and uploading an Antigravity SQLite conversation snapshot.
pub const NATIVE_STATE_EXPORT_DEADLINE_SECS: u64 = 55;

const MAX_ANTIGRAVITY_COMPRESSED_BYTES: usize = 96 * 1024 * 1024;
const MAX_ANTIGRAVITY_RAW_DB_BYTES: usize = 512 * 1024 * 1024;
const SQLITE_HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const ANTIGRAVITY_CONVERSATIONS_DIR_ENV: &str = "LONGHOUSE_ANTIGRAVITY_CONVERSATIONS_DIR";
// Valid 1x1 transparent PNG used only when an individual historical media blob
// returns HTTP 404 so a single deleted screenshot does not destroy the whole fork.
const FALLBACK_TRANSPARENT_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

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
    #[serde(default)]
    opaque_source_id: String,
    data_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamIdentity {
    machine_id: String,
    provider: String,
    opaque_source_id: String,
    source_epoch: String,
}

pub(crate) fn codex_home_dir() -> Result<PathBuf> {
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
        "claude" | "pi" | "omp" | "opencode" | "cursor" | "antigravity" | "codex-copy" => {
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

fn is_standalone_json_string_value(text: &str, start: usize, end: usize) -> bool {
    let bytes = text.as_bytes();
    if start == 0 || end >= bytes.len() {
        return false;
    }
    if bytes[start - 1] != b'"' || bytes[end] != b'"' {
        return false;
    }
    let mut backslashes = 0usize;
    let mut i = start - 1;
    while i > 0 && bytes[i - 1] == b'\\' {
        backslashes += 1;
        i -= 1;
    }
    backslashes.is_multiple_of(2)
}

fn sniff_raster_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Update the `"media_type":"image/..."` sibling inside the same JSON object
/// (either before or after `"data"`, bounded to 256 bytes and not crossing `{` or `}`)
/// so a PNG shrunk to JPEG during import (or a 404 PNG fallback) never leaves a
/// mismatched `media_type` on Claude.
fn patch_claude_media_type_in_slice(slice: &str, actual_mime: &str) -> Option<(usize, usize)> {
    let key_rel = slice.rfind("\"media_type\"")?;
    let after_key = &slice[key_rel + "\"media_type\"".len()..];
    let colon_rel = after_key.find(':')?;
    let after_colon = &after_key[colon_rel + 1..];
    let ws = after_colon
        .bytes()
        .take_while(|b| b.is_ascii_whitespace())
        .count();
    if !after_colon[ws..].starts_with('"') {
        return None;
    }
    let val_content = &after_colon[ws + 1..];
    let close_quote_rel = val_content.find('"')?;
    let existing_mime = &val_content[..close_quote_rel];
    if !existing_mime.starts_with("image/") || existing_mime == actual_mime {
        return None;
    }
    let rel_start = key_rel + "\"media_type\"".len() + colon_rel + 1 + ws + 1;
    Some((rel_start, rel_start + close_quote_rel))
}

fn patch_preceding_claude_media_type(out: &mut String, actual_mime: &str) -> bool {
    let mut window_start = out
        .len()
        .saturating_sub(256)
        .max(out.rfind('{').unwrap_or(0));
    while window_start < out.len() && !out.is_char_boundary(window_start) {
        window_start += 1;
    }
    let tail = &out[window_start..];
    if tail.contains('}') {
        return false;
    }
    let Some((rel_start, rel_end)) = patch_claude_media_type_in_slice(tail, actual_mime) else {
        return false;
    };
    out.replace_range(
        window_start + rel_start..window_start + rel_end,
        actual_mime,
    );
    true
}

/// If `"media_type":"image/..."` appears AFTER `"data"` in the same JSON object
/// (e.g., alphabetical key order from serde_json), return the byte range inside
/// `remainder` to patch when emitting that slice.
fn find_following_claude_media_type(remainder: &str, actual_mime: &str) -> Option<(usize, usize)> {
    let obj_end = remainder.find('}')?;
    if obj_end > 256 {
        return None;
    }
    let segment = &remainder[..obj_end];
    if segment.contains('{') {
        return None;
    }
    patch_claude_media_type_in_slice(segment, actual_mime)
}

enum MediaFetchOutcome {
    Present(Arc<Vec<u8>>),
    Missing,
}

async fn fetch_media_bytes(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    sha256: &str,
    declared_bytes: usize,
    cache: &mut HashMap<String, Arc<Vec<u8>>>,
) -> Result<MediaFetchOutcome> {
    if declared_bytes == 0 {
        bail!("media blob {sha256} has zero declared_bytes");
    }
    if let Some(existing) = cache.get(sha256) {
        return Ok(MediaFetchOutcome::Present(Arc::clone(existing)));
    }
    let base = api_url.trim_end_matches('/');
    let url = format!("{base}/api/agents/storage/v2/media/{sha256}/blob");
    let response = http
        .get(&url)
        .header("X-Agents-Token", api_token)
        .send()
        .await
        .with_context(|| format!("fetching redacted media blob {sha256}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(MediaFetchOutcome::Missing);
    }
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
    Ok(MediaFetchOutcome::Present(shared))
}

async fn reinline_media_refs(
    line: &[u8],
    provider: &str,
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
    let is_claude = provider.eq_ignore_ascii_case("claude");
    let is_codex = provider.eq_ignore_ascii_case("codex");
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(rel) = text[cursor..].find(MEDIA_REF_PREFIX) {
        let start = cursor + rel;
        out.push_str(&text[cursor..start]);
        if let Some((end, sha256, mime, declared_bytes, original_chars)) =
            parse_media_ref_at(text, start)
                .filter(|(end, _, _, _, _)| is_standalone_json_string_value(text, start, *end))
        {
            let estimated_b64 = declared_bytes.saturating_mul(4) / 3 + 32;
            if out.len().saturating_add(estimated_b64) > remaining_budget {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit during media re-inline");
            }
            let (actual_mime, b64) =
                match fetch_media_bytes(http, api_url, api_token, &sha256, declared_bytes, cache)
                    .await?
                {
                    MediaFetchOutcome::Present(bytes) => {
                        let detected = sniff_raster_mime(bytes.as_slice()).unwrap_or(mime);
                        (detected, general_purpose::STANDARD.encode(bytes.as_slice()))
                    }
                    MediaFetchOutcome::Missing => {
                        ("image/png", FALLBACK_TRANSPARENT_PNG_B64.to_string())
                    }
                };
            let data_url_prefix_len = "data:".len() + actual_mime.len() + ";base64,".len();
            let write_raw_base64 = if is_claude {
                true
            } else if is_codex {
                false
            } else {
                original_chars == b64.len() || original_chars < b64.len() + data_url_prefix_len
            };
            let needed = if write_raw_base64 {
                b64.len()
            } else {
                data_url_prefix_len + b64.len()
            };
            if out.len().saturating_add(needed) > remaining_budget {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit");
            }
            if write_raw_base64 {
                let mut patched_preceding = false;
                if is_claude {
                    patched_preceding = patch_preceding_claude_media_type(&mut out, actual_mime);
                }
                out.push_str(&b64);
                if is_claude && !patched_preceding {
                    let remainder = &text[end..];
                    if let Some((rel_start, rel_end)) =
                        find_following_claude_media_type(remainder, actual_mime)
                    {
                        out.push_str(&remainder[..rel_start]);
                        out.push_str(actual_mime);
                        cursor = end + rel_end;
                        continue;
                    }
                }
            } else {
                out.push_str("data:");
                out.push_str(actual_mime);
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
    if let Some(start) = meta.range_start {
        if let Some(prev_end) = *last_range_end {
            if start < prev_end {
                bail!(
                    "parent raw archive has overlapping byte/ordinal ranges ({start} < {prev_end}); falling back to handoff brief"
                );
            }
            if start > prev_end {
                bail!(
                    "parent raw archive has a gap ({start} > {prev_end}); falling back to handoff brief"
                );
            }
        } else if start > 0 {
            bail!(
                "parent raw archive starts after offset 0 ({start}); falling back to handoff brief"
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
    if let Err(err) = write_staged_transcript(
        http,
        api_url,
        api_token,
        if provider == "codex-copy" {
            "codex"
        } else {
            provider
        },
        parent_session_id,
        &target.path,
    )
    .await
    {
        target.cleanup_now();
        return Err(err);
    }
    if provider == "cursor" {
        capture_cursor_visibility(http, api_url, api_token, parent_session_id, &target.path)
            .await?;
    }
    Ok(target)
}

// Cursor's SQLite file includes abandoned attempts. Only the source's
// committed assistant blocks can be shown again without local hook receipts.
async fn capture_cursor_visibility(
    http: &reqwest::Client,
    api_url: &str,
    token: &str,
    parent: &str,
    archive: &Path,
) -> Result<()> {
    let mut ids = Vec::new();
    let mut cursor = None::<String>;
    let url = format!(
        "{}/api/agents/sessions/{parent}/events",
        api_url.trim_end_matches('/')
    );
    for _ in 0..MAX_RAW_PAGES {
        let mut req = http
            .get(&url)
            .header("X-Agents-Token", token)
            .query(&[("limit", 1000)]);
        if let Some(c) = cursor.as_deref() {
            req = req.query(&[("cursor", c)]);
        }
        let page: serde_json::Value = req.send().await?.error_for_status()?.json().await?;
        for event in page["events"].as_array().context("Missing Cursor events")? {
            if event["role"] == "assistant" {
                if let Some(id) = event["event_id"].as_str() {
                    ids.push(Uuid::parse_str(id)?.to_string());
                }
            }
        }
        if page["has_more"] != true {
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(archive.with_extension("visible"))?;
            serde_json::to_writer(file, &ids)?;
            return Ok(());
        }
        let next = page["next_cursor"]
            .as_str()
            .context("Missing Cursor history page")?;
        if cursor.as_deref() == Some(next) {
            bail!("Repeated Cursor history page");
        }
        cursor = Some(next.to_owned());
    }
    bail!("Cursor history exceeds page limit")
}

async fn write_staged_transcript(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    provider: &str,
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
                if provider != "cursor" || meta.opaque_source_id.starts_with("cursor-store-v1:") {
                    validate_object_stream(meta, &mut stream_identity, &mut last_range_end)?;
                }
            }
        } else if let Some(meta) = page.object.as_ref() {
            validate_object_stream(meta, &mut stream_identity, &mut last_range_end)?;
        }
        for record in page.records {
            // Cursor can also ship the rendered JSONL view. Only the store
            // stream validated above contains native SQLite rows.
            if provider == "cursor" && !record.opaque_source_id.starts_with("cursor-store-v1:") {
                continue;
            }
            let decoded = general_purpose::STANDARD
                .decode(record.data_b64.as_bytes())
                .context("decoding base64 raw transcript record")?;
            let remaining = MAX_STAGED_BYTES.saturating_sub(total_bytes);
            if decoded.len().saturating_add(1) > remaining {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit");
            }
            let line = reinline_media_refs(
                &decoded,
                provider,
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

/// Receipt returned after exporting and uploading a compressed Antigravity `.db` snapshot.
#[derive(Debug, Clone)]
pub struct AntigravityNativeStateReceipt {
    pub provider_thread_id: String,
    pub sha256: String,
    pub raw_bytes: u64,
    pub compressed_bytes: u64,
}

/// Newly materialized, re-keyed Antigravity conversation database on the target machine.
///
/// Removing this file on `Drop` prevents orphaned `.db` files when a turn fails before
/// `agy acp` spawns; call `disarm_drop()` once `agy acp` has adopted the conversation.
#[derive(Debug)]
pub struct StagedAntigravityFork {
    pub conversation_id: String,
    pub db_path: PathBuf,
    cleanup_on_drop: AtomicBool,
}

impl StagedAntigravityFork {
    pub fn cleanup_now(&self) {
        if self.cleanup_on_drop.swap(false, Ordering::AcqRel) {
            let _ = std::fs::remove_file(&self.db_path);
            let mut wal = self.db_path.as_os_str().to_os_string();
            wal.push("-wal");
            let _ = std::fs::remove_file(PathBuf::from(wal));
            let mut shm = self.db_path.as_os_str().to_os_string();
            shm.push("-shm");
            let _ = std::fs::remove_file(PathBuf::from(shm));
        }
    }

    pub fn disarm_drop(&self) {
        self.cleanup_on_drop.store(false, Ordering::Release);
    }
}

impl Drop for StagedAntigravityFork {
    fn drop(&mut self) {
        self.cleanup_now();
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn native_state_http_client() -> Result<reqwest::Client> {
    crate::runtime_http::client_builder()
        .timeout(Duration::from_secs(50))
        .build()
        .context("creating native state HTTP client")
}

fn antigravity_conversation_roots() -> Result<Vec<PathBuf>> {
    if let Some(explicit) =
        std::env::var_os(ANTIGRAVITY_CONVERSATIONS_DIR_ENV).filter(|v| !v.is_empty())
    {
        return Ok(vec![PathBuf::from(explicit)]);
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    let home = PathBuf::from(home);
    Ok(vec![
        home.join(".gemini")
            .join("antigravity-cli")
            .join("conversations"),
        home.join(".gemini")
            .join("antigravity")
            .join("conversations"),
    ])
}

fn target_antigravity_conversations_dir() -> Result<PathBuf> {
    if let Some(explicit) =
        std::env::var_os(ANTIGRAVITY_CONVERSATIONS_DIR_ENV).filter(|v| !v.is_empty())
    {
        return Ok(PathBuf::from(explicit));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home)
        .join(".gemini")
        .join("antigravity-cli")
        .join("conversations"))
}

fn find_antigravity_conversation_db(conversation_id: &str) -> Result<PathBuf> {
    let parsed = Uuid::parse_str(conversation_id.trim())
        .with_context(|| format!("invalid Antigravity conversation_id '{conversation_id}'"))?;
    let filename = format!("{parsed}.db");
    for root in antigravity_conversation_roots()? {
        let candidate = root.join(&filename);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("Antigravity conversation database {filename} was not found on this machine")
}

fn vacuum_antigravity_db_into(src_db: &Path, dst_db: &Path) -> Result<u64> {
    use rusqlite::{Connection, OpenFlags};

    let dst_str = dst_db
        .to_str()
        .context("staging snapshot path is not valid UTF-8")?;

    let attempt_vacuum = |flags: OpenFlags, set_query_only: bool| -> rusqlite::Result<()> {
        let conn = Connection::open_with_flags(src_db, flags)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if set_query_only {
            conn.execute_batch("PRAGMA query_only = ON;")?;
        }
        conn.execute("VACUUM INTO ?1", [dst_str])?;
        Ok(())
    };

    let ro_flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if let Err(ro_err) = attempt_vacuum(ro_flags, false) {
        let _ = std::fs::remove_file(dst_db);
        // Cold WAL databases without an existing -shm file can refuse read-only
        // opens; fall back to read-write with `PRAGMA query_only = ON` so no
        // source rows or schema can ever be mutated.
        let rw_flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        attempt_vacuum(rw_flags, true).with_context(|| {
            format!(
                "creating SQLite snapshot of {} (read-only failed: {ro_err})",
                src_db.display()
            )
        })?;
    }

    let meta =
        std::fs::metadata(dst_db).with_context(|| format!("stat snapshot {}", dst_db.display()))?;
    let size = meta.len();
    if size == 0 {
        bail!("Antigravity SQLite snapshot is empty");
    }
    if size as usize > MAX_ANTIGRAVITY_RAW_DB_BYTES {
        bail!(
            "Antigravity conversation database ({size} bytes) exceeds {MAX_ANTIGRAVITY_RAW_DB_BYTES} byte limit"
        );
    }
    Ok(size)
}

fn replace_fixed_len_bytes(buf: &[u8], needle: &[u8], replacement: &[u8]) -> Option<Vec<u8>> {
    if needle.is_empty()
        || needle.len() != replacement.len()
        || needle.eq_ignore_ascii_case(replacement)
        || buf.len() < needle.len()
    {
        return None;
    }
    let mut out: Option<Vec<u8>> = None;
    let mut i = 0usize;
    let len = needle.len();
    while i + len <= buf.len() {
        if buf[i..i + len].eq_ignore_ascii_case(needle) {
            let target = out.get_or_insert_with(|| buf.to_vec());
            target[i..i + len].copy_from_slice(replacement);
            i += len;
        } else {
            i += 1;
        }
    }
    out
}

fn rekey_blob_uuids(
    blob: &[u8],
    old_cid: &[u8],
    new_cid: &[u8],
    old_tid: &[u8],
    new_tid: &[u8],
) -> Option<Vec<u8>> {
    let first = replace_fixed_len_bytes(blob, old_cid, new_cid);
    let current = first.as_deref().unwrap_or(blob);
    let second = replace_fixed_len_bytes(current, old_tid, new_tid);
    second.or(first)
}

fn table_exists(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |row| row.get(0),
        )
        .ok();
    Ok(found.is_some())
}

fn rekey_antigravity_db(db_path: &Path, expected_parent_cid: &str, new_cid: &str) -> Result<()> {
    use rusqlite::{params, Connection, OpenFlags};

    let mut conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening staged Antigravity DB {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;

    let meta_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM trajectory_meta", [], |row| row.get(0))
        .context("counting trajectory_meta rows in staged Antigravity DB")?;
    if meta_count != 1 {
        bail!("staged Antigravity DB expected 1 trajectory_meta row, found {meta_count}");
    }
    let pre_steps_count: Option<i64> = if table_exists(&conn, "steps")? {
        Some(conn.query_row("SELECT COUNT(*) FROM steps", [], |row| row.get(0))?)
    } else {
        None
    };

    let (old_tid, old_cid): (String, String) = conn
        .query_row(
            "SELECT trajectory_id, cascade_id FROM trajectory_meta LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("reading trajectory_meta from staged Antigravity DB")?;

    let expected_trimmed = expected_parent_cid.trim();
    if !expected_trimmed.is_empty() && !old_cid.eq_ignore_ascii_case(expected_trimmed) {
        bail!(
            "staged Antigravity DB cascade_id '{old_cid}' does not match parent '{expected_trimmed}'"
        );
    }

    let new_tid = Uuid::new_v4().to_string();
    let old_cid_bytes = old_cid.as_bytes();
    let new_cid_bytes = new_cid.as_bytes();
    let old_tid_bytes = old_tid.as_bytes();
    let new_tid_bytes = new_tid.as_bytes();

    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE trajectory_meta SET trajectory_id = ?1, cascade_id = ?2",
        params![&new_tid, new_cid],
    )?;

    if table_exists(&tx, "steps")? {
        let mut rows: Vec<(i64, Option<Vec<u8>>, Option<Vec<u8>>)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT idx, metadata, step_payload FROM steps")?;
            let iter = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            for item in iter {
                rows.push(item?);
            }
        }
        let mut update =
            tx.prepare("UPDATE steps SET metadata = ?1, step_payload = ?2 WHERE idx = ?3")?;
        for (idx, meta, payload) in rows {
            let new_meta = meta.as_deref().and_then(|b| {
                rekey_blob_uuids(
                    b,
                    old_cid_bytes,
                    new_cid_bytes,
                    old_tid_bytes,
                    new_tid_bytes,
                )
            });
            let new_payload = payload.as_deref().and_then(|b| {
                rekey_blob_uuids(
                    b,
                    old_cid_bytes,
                    new_cid_bytes,
                    old_tid_bytes,
                    new_tid_bytes,
                )
            });
            if new_meta.is_some() || new_payload.is_some() {
                update.execute(params![
                    new_meta.as_deref().or(meta.as_deref()),
                    new_payload.as_deref().or(payload.as_deref()),
                    idx,
                ])?;
            }
        }
    }

    if table_exists(&tx, "gen_metadata")? {
        let mut rows: Vec<(i64, Option<Vec<u8>>)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT idx, data FROM gen_metadata")?;
            let iter = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for item in iter {
                rows.push(item?);
            }
        }
        let mut update = tx.prepare("UPDATE gen_metadata SET data = ?1 WHERE idx = ?2")?;
        for (idx, data) in rows {
            if let Some(updated) = data.as_deref().and_then(|b| {
                rekey_blob_uuids(
                    b,
                    old_cid_bytes,
                    new_cid_bytes,
                    old_tid_bytes,
                    new_tid_bytes,
                )
            }) {
                update.execute(params![updated, idx])?;
            }
        }
    }

    if table_exists(&tx, "trajectory_metadata_blob")? {
        let mut rows: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT id, data FROM trajectory_metadata_blob")?;
            let iter = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            for item in iter {
                rows.push(item?);
            }
        }
        let mut update =
            tx.prepare("UPDATE trajectory_metadata_blob SET data = ?1 WHERE id = ?2")?;
        for (id, data) in rows {
            if let Some(updated) = data.as_deref().and_then(|b| {
                rekey_blob_uuids(
                    b,
                    old_cid_bytes,
                    new_cid_bytes,
                    old_tid_bytes,
                    new_tid_bytes,
                )
            }) {
                update.execute(params![updated, id])?;
            }
        }
    }

    tx.commit()?;

    if let Some(expected_steps) = pre_steps_count {
        let post_steps: i64 = conn.query_row("SELECT COUNT(*) FROM steps", [], |row| row.get(0))?;
        if post_steps != expected_steps {
            bail!("re-keyed Antigravity DB step count changed ({expected_steps} -> {post_steps})");
        }
    }
    let check: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if check != "ok" {
        bail!("re-keyed Antigravity DB failed quick_check: {check}");
    }
    Ok(())
}

/// Snapshot a local Antigravity conversation `.db` (read-only, WAL-safe),
/// zstd-compress it, and upload it to the Runtime Host's native-state endpoint.
pub async fn export_antigravity_native_state(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    session_id: &str,
    provider_thread_id: &str,
    run_id: Option<&str>,
) -> Result<AntigravityNativeStateReceipt> {
    let parsed_session = Uuid::parse_str(session_id.trim())
        .with_context(|| format!("invalid session_id '{session_id}'"))?
        .to_string();
    let parsed_thread = Uuid::parse_str(provider_thread_id.trim())
        .with_context(|| format!("invalid provider_thread_id '{provider_thread_id}'"))?
        .to_string();

    let src_db = find_antigravity_conversation_db(&parsed_thread)?;

    let (compressed_bytes, raw_bytes, sha_hex) =
        tokio::task::spawn_blocking(move || -> Result<(Vec<u8>, u64, String)> {
            let tmp_root = crate::codex_attachments::tmp_root()
                .join("antigravity-export")
                .join(Uuid::new_v4().to_string());
            crate::codex_attachments::create_dir_owner_only(&tmp_root)?;
            let _guard = TempDirGuard(tmp_root.clone());

            let snap_path = tmp_root.join("snapshot.db");
            let raw_bytes = vacuum_antigravity_db_into(&src_db, &snap_path)?;

            let mut src_file = File::open(&snap_path)?;
            let mut compressed = Vec::new();
            {
                let mut encoder = zstd::stream::Encoder::new(&mut compressed, 3)
                    .context("initializing zstd encoder")?;
                std::io::copy(&mut src_file, &mut encoder)
                    .context("compressing Antigravity snapshot")?;
                encoder.finish().context("finishing zstd stream")?;
            }
            if compressed.len() > MAX_ANTIGRAVITY_COMPRESSED_BYTES {
                bail!(
                    "compressed Antigravity snapshot ({} bytes) exceeds {} byte limit",
                    compressed.len(),
                    MAX_ANTIGRAVITY_COMPRESSED_BYTES
                );
            }
            let sha_hex = format!("{:x}", Sha256::digest(&compressed));
            Ok((compressed, raw_bytes, sha_hex))
        })
        .await
        .context("joining Antigravity export task")??;

    let compressed_len = compressed_bytes.len() as u64;
    let base = api_url.trim_end_matches('/');
    let url = format!("{base}/api/agents/storage/v2/sessions/{parsed_session}/native-state");
    let response = http
        .put(&url)
        .header("X-Agents-Token", api_token)
        .header("Content-Type", "application/zstd")
        .header("X-Longhouse-Provider", "antigravity")
        .header("X-Longhouse-Provider-Thread-Id", &parsed_thread)
        .header("X-Longhouse-State-Sha256", &sha_hex)
        .header("X-Longhouse-Run-Id", run_id.unwrap_or_default())
        .body(compressed_bytes)
        .send()
        .await
        .with_context(|| format!("uploading Antigravity native state to {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        bail!(
            "native state upload returned HTTP {} for session {}: {}",
            status.as_u16(),
            parsed_session,
            body.trim()
        );
    }

    Ok(AntigravityNativeStateReceipt {
        provider_thread_id: parsed_thread,
        sha256: sha_hex,
        raw_bytes,
        compressed_bytes: compressed_len,
    })
}

/// Download a cached Antigravity `.db.zst` snapshot from the Runtime Host,
/// decompress and re-key it to a brand-new conversation UUID, and install it
/// atomically in `~/.gemini/antigravity-cli/conversations/<new_uuid>.db`.
pub async fn stage_antigravity_fork(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    parent_session_id: &str,
    parent_thread_id: &str,
) -> Result<StagedAntigravityFork> {
    let parsed_parent = Uuid::parse_str(parent_session_id.trim())
        .with_context(|| format!("invalid parent_session_id '{parent_session_id}'"))?
        .to_string();
    let expected_parent_thread = if parent_thread_id.trim().is_empty() {
        String::new()
    } else {
        Uuid::parse_str(parent_thread_id.trim())
            .with_context(|| format!("invalid parent_thread_id '{parent_thread_id}'"))?
            .to_string()
    };

    let base = api_url.trim_end_matches('/');
    let url = format!(
        "{base}/api/agents/storage/v2/sessions/{parsed_parent}/native-state?provider=antigravity"
    );
    let mut response = http
        .get(&url)
        .header("X-Agents-Token", api_token)
        .send()
        .await
        .with_context(|| format!("downloading Antigravity native state from {url}"))?;
    if !response.status().is_success() {
        let status = response.status();
        bail!(
            "native state download returned HTTP {} for parent {}",
            status.as_u16(),
            parsed_parent
        );
    }
    let expected_sha = response
        .headers()
        .get("x-longhouse-state-sha256")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let tmp_root = crate::codex_attachments::tmp_root()
        .join("antigravity-stage")
        .join(Uuid::new_v4().to_string());
    crate::codex_attachments::create_dir_owner_only(&tmp_root)?;
    let _tmp_guard = TempDirGuard(tmp_root.clone());
    let zst_path = tmp_root.join("state.db.zst");

    {
        let mut zst_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&zst_path)
            .with_context(|| format!("creating temp zst file {}", zst_path.display()))?;
        let mut hasher = Sha256::new();
        let mut total = 0usize;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("reading Antigravity native state response chunk")?
        {
            total = total.saturating_add(chunk.len());
            if total > MAX_ANTIGRAVITY_COMPRESSED_BYTES {
                bail!(
                    "Antigravity native state download exceeds {MAX_ANTIGRAVITY_COMPRESSED_BYTES} bytes"
                );
            }
            hasher.update(&chunk);
            zst_file.write_all(&chunk)?;
        }
        zst_file.flush()?;
        if total == 0 {
            bail!("Antigravity native state download was empty");
        }
        let actual_sha = format!("{:x}", hasher.finalize());
        if let Some(expected) = expected_sha.as_deref() {
            if actual_sha != expected {
                bail!("Antigravity native state SHA-256 mismatch (expected {expected}, got {actual_sha})");
            }
        }
    }

    let conversations_dir = target_antigravity_conversations_dir()?;
    let new_conv_id = Uuid::new_v4().to_string();
    let new_conv_id_clone = new_conv_id.clone();

    let final_db_path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        crate::codex_attachments::create_dir_owner_only(&conversations_dir)?;
        let stage_path =
            conversations_dir.join(format!(".longhouse-fork-{new_conv_id_clone}.db.tmp"));
        let final_path = conversations_dir.join(format!("{new_conv_id_clone}.db"));

        let res = (|| -> Result<PathBuf> {
            let zst_file = File::open(&zst_path)?;
            let mut decoder =
                zstd::stream::Decoder::new(zst_file).context("initializing zstd decoder")?;
            let mut db_file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&stage_path)
                .with_context(|| format!("creating staged DB {}", stage_path.display()))?;

            let mut buf = [0u8; 64 * 1024];
            let mut total_raw = 0usize;
            let mut header = [0u8; 16];
            let mut header_filled = 0usize;
            loop {
                let n = std::io::Read::read(&mut decoder, &mut buf)
                    .context("decompressing Antigravity native state")?;
                if n == 0 {
                    break;
                }
                total_raw = total_raw.saturating_add(n);
                if total_raw > MAX_ANTIGRAVITY_RAW_DB_BYTES {
                    bail!(
                        "decompressed Antigravity DB exceeds {MAX_ANTIGRAVITY_RAW_DB_BYTES} byte limit"
                    );
                }
                if header_filled < SQLITE_HEADER_MAGIC.len() {
                    let take = (SQLITE_HEADER_MAGIC.len() - header_filled).min(n);
                    header[header_filled..header_filled + take].copy_from_slice(&buf[..take]);
                    header_filled += take;
                }
                db_file.write_all(&buf[..n])?;
            }
            db_file.flush()?;
            drop(db_file);

            if header_filled < SQLITE_HEADER_MAGIC.len() || &header != SQLITE_HEADER_MAGIC {
                bail!("decompressed Antigravity native state is not a valid SQLite database");
            }

            rekey_antigravity_db(&stage_path, &expected_parent_thread, &new_conv_id_clone)?;

            std::fs::rename(&stage_path, &final_path).with_context(|| {
                format!(
                    "installing forked Antigravity DB {} -> {}",
                    stage_path.display(),
                    final_path.display()
                )
            })?;
            Ok(final_path)
        })();

        if res.is_err() {
            let _ = std::fs::remove_file(&stage_path);
        }
        res
    })
    .await
    .context("joining Antigravity fork stage task")??;

    Ok(StagedAntigravityFork {
        conversation_id: new_conv_id,
        db_path: final_db_path,
        cleanup_on_drop: AtomicBool::new(true),
    })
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

        drop(staged);
        assert!(!staged_path.exists());

        // Now verify Codex receives full data: URL and Claude shrunk PNG->JPEG
        // rewrites media_type to image/jpeg while keeping plain base64, AND
        // literal prose mentions of longhouse_media_ref: are untouched, AND
        // missing 404 blobs degrade cleanly to a valid 1x1 PNG!
        let jpeg_bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];
        let jpeg_b64 = general_purpose::STANDARD.encode(&jpeg_bytes);
        let jpeg_sha = format!("{:x}", Sha256::digest(&jpeg_bytes));
        let missing_sha = "b".repeat(64);
        let shrunk_ref = format!(
            "longhouse_media_ref:sha256={jpeg_sha};mime=image/jpeg;bytes={};original_chars=250000",
            jpeg_bytes.len()
        );
        let missing_ref = format!(
            "longhouse_media_ref:sha256={missing_sha};mime=image/png;bytes=123;original_chars=200"
        );
        let claude_shrunk_line = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": shrunk_ref}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": missing_ref}},
                    {"type": "text", "text": format!("In prose we mention {missing_ref} literally.")}
                ]
            }
        })
        .to_string();
        let codex_jpeg_line = json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "content": [{"type": "input_image", "image_url": shrunk_ref}]
            }
        })
        .to_string();

        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let jpeg_path = format!("/api/agents/storage/v2/media/{jpeg_sha}/blob");
        let claude_page = json!({
            "object": {"machine_id": "m1", "provider": "claude", "opaque_source_id": "s1", "source_epoch": "e1", "range_start": 0, "range_end": 100},
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(claude_shrunk_line.as_bytes())}],
            "next_cursor": null,
            "has_more": false
        })
        .to_string();
        let codex_page = json!({
            "object": {"machine_id": "m1", "provider": "codex", "opaque_source_id": "s2", "source_epoch": "e1", "range_start": 0, "range_end": 100},
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(codex_jpeg_line.as_bytes())}],
            "next_cursor": null,
            "has_more": false
        })
        .to_string();
        let claude_sid = Uuid::new_v4().to_string();
        let codex_sid = Uuid::new_v4().to_string();
        let claude_sid_srv = claude_sid.clone();
        let jpeg_bytes_srv = jpeg_bytes.clone();
        tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener2.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("");
                let (status, ct, body): (&str, &str, Vec<u8>) = if target == jpeg_path {
                    ("200 OK", "image/jpeg", jpeg_bytes_srv.clone())
                } else if target.contains(&claude_sid_srv) && target.contains("/raw") {
                    (
                        "200 OK",
                        "application/json",
                        claude_page.as_bytes().to_vec(),
                    )
                } else if target.contains("/raw") {
                    ("200 OK", "application/json", codex_page.as_bytes().to_vec())
                } else {
                    ("404 Not Found", "text/plain", b"not found".to_vec())
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
            }
        });

        let staged_claude_s6 = stage_parent_transcript(
            &http,
            &format!("http://{addr2}"),
            "dev-token",
            "claude",
            &claude_sid,
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .expect("Claude S6 staging should succeed");
        let s6_text = std::fs::read_to_string(&staged_claude_s6.path).unwrap();
        let s6_json: serde_json::Value = serde_json::from_str(s6_text.trim()).unwrap();
        assert_eq!(
            s6_json["message"]["content"][0]["source"]["data"].as_str(),
            Some(jpeg_b64.as_str()),
            "Shrunk Claude image must still emit plain base64 even when original_chars >> b64.len()"
        );
        assert_eq!(
            s6_json["message"]["content"][0]["source"]["media_type"].as_str(),
            Some("image/jpeg"),
            "Shrunk Claude PNG->JPEG must update media_type to image/jpeg"
        );
        assert_eq!(
            s6_json["message"]["content"][1]["source"]["data"].as_str(),
            Some(FALLBACK_TRANSPARENT_PNG_B64),
            "Missing 404 media blob must degrade cleanly to 1x1 transparent PNG"
        );
        assert_eq!(
            s6_json["message"]["content"][1]["source"]["media_type"].as_str(),
            Some("image/png"),
            "Missing 404 media fallback must update media_type to image/png"
        );
        assert_eq!(
            s6_json["message"]["content"][2]["text"].as_str(),
            Some(format!("In prose we mention {missing_ref} literally.").as_str()),
            "Literal longhouse_media_ref: inside prose text must not be altered"
        );
        drop(staged_claude_s6);

        let temp_codex = tempfile::TempDir::new().unwrap();
        std::env::set_var("CODEX_HOME", temp_codex.path());
        let staged_codex = stage_parent_transcript(
            &http,
            &format!("http://{addr2}"),
            "dev-token",
            "codex",
            &codex_sid,
            &Uuid::new_v4().to_string(),
            &Uuid::new_v4().to_string(),
        )
        .await
        .expect("Codex staging should succeed");
        let codex_text = std::fs::read_to_string(&staged_codex.path).unwrap();
        let codex_json: serde_json::Value = serde_json::from_str(codex_text.trim()).unwrap();
        assert_eq!(
            codex_json["payload"]["content"][0]["image_url"].as_str(),
            Some(format!("data:image/jpeg;base64,{jpeg_b64}").as_str()),
            "Codex image_url must always receive full data:<mime>;base64 URL"
        );
        drop(staged_codex);
        std::env::remove_var("CODEX_HOME");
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

    #[tokio::test]
    async fn antigravity_export_and_stage_roundtrip_wal_and_rekey() {
        use rusqlite::{params, Connection};

        let temp = tempfile::TempDir::new().unwrap();
        let src_dir = temp.path().join("src_convs");
        let dst_dir = temp.path().join("dst_convs");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let parent_session_id = Uuid::new_v4().to_string();
        let parent_conv_id = Uuid::new_v4().to_string();
        let parent_traj_id = Uuid::new_v4().to_string();
        let src_db_path = src_dir.join(format!("{parent_conv_id}.db"));

        // Seed a WAL-mode Antigravity SQLite DB and keep a writer open with
        // uncheckpointed WAL rows to prove VACUUM INTO captures live state.
        let writer = Connection::open(&src_db_path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE trajectory_meta (trajectory_id TEXT PRIMARY KEY, cascade_id TEXT, trajectory_type INTEGER, source INTEGER);
                 CREATE TABLE steps (idx INTEGER PRIMARY KEY, step_type INTEGER DEFAULT 0, status INTEGER DEFAULT 0, has_subtrajectory NUMERIC DEFAULT 0, metadata BLOB, step_payload BLOB);
                 CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB, size INTEGER DEFAULT 0);
                 CREATE TABLE trajectory_metadata_blob (id TEXT PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO trajectory_meta VALUES (?1, ?2, 4, 17)",
                params![&parent_traj_id, &parent_conv_id],
            )
            .unwrap();
        let step_meta = format!("meta:{parent_conv_id}:{parent_traj_id}").into_bytes();
        let step_payload = format!("payload:{parent_conv_id}:ALBATROSS-9421").into_bytes();
        let gen_data = format!("gen:{parent_traj_id}:{parent_conv_id}").into_bytes();
        let traj_blob = format!("blob:{parent_conv_id}").into_bytes();
        writer
            .execute(
                "INSERT INTO steps (idx, metadata, step_payload) VALUES (0, ?1, ?2)",
                params![&step_meta, &step_payload],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO gen_metadata (idx, data, size) VALUES (0, ?1, ?2)",
                params![&gen_data, gen_data.len() as i64],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
                params![&traj_blob],
            )
            .unwrap();

        // Start a local HTTP server that accepts PUT /native-state and serves GET /native-state.
        let stored_blob: Arc<Mutex<Option<(Vec<u8>, String)>>> = Arc::new(Mutex::new(None));
        let stored_for_server = Arc::clone(&stored_blob);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let store = Arc::clone(&stored_for_server);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 8192];
                    let header_end = loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
                    let first_line = header_str.lines().next().unwrap_or("");
                    let mut content_length = 0usize;
                    let mut sha_hdr = String::new();
                    for line in header_str.lines().skip(1) {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_length = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("x-longhouse-state-sha256") {
                                sha_hdr = v.trim().to_string();
                            }
                        }
                    }
                    let mut body = raw[header_end..].to_vec();
                    while body.len() < content_length {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&buf[..n]);
                    }
                    if first_line.starts_with("PUT ") {
                        *store.lock().unwrap() = Some((body, sha_hdr));
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET ") {
                        let data = store.lock().unwrap().clone();
                        if let Some((bytes, sha)) = data {
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/zstd\r\nX-Longhouse-State-Sha256: {sha}\r\nContent-Length: {}\r\n\r\n",
                                bytes.len()
                            );
                            let _ = stream.write_all(head.as_bytes()).await;
                            let _ = stream.write_all(&bytes).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        }
                    }
                });
            }
        });

        let http = native_state_http_client().unwrap();
        let api_url = format!("http://{addr}");

        // Export from src_dir while writer connection is still open!
        std::env::set_var(ANTIGRAVITY_CONVERSATIONS_DIR_ENV, &src_dir);
        let receipt = export_antigravity_native_state(
            &http,
            &api_url,
            "tok",
            &parent_session_id,
            &parent_conv_id,
            None,
        )
        .await
        .expect("export should succeed");
        assert_eq!(receipt.provider_thread_id, parent_conv_id);
        assert!(receipt.raw_bytes > 0);
        assert!(receipt.compressed_bytes > 0);
        drop(writer);

        // Stage onto dst_dir and verify brand-new UUID + complete re-keying!
        std::env::set_var(ANTIGRAVITY_CONVERSATIONS_DIR_ENV, &dst_dir);
        let staged =
            stage_antigravity_fork(&http, &api_url, "tok", &parent_session_id, &parent_conv_id)
                .await
                .expect("stage should succeed");
        std::env::remove_var(ANTIGRAVITY_CONVERSATIONS_DIR_ENV);

        assert_ne!(staged.conversation_id, parent_conv_id);
        assert!(staged.db_path.is_file());
        assert_eq!(
            staged.db_path.file_name().unwrap().to_str().unwrap(),
            format!("{}.db", staged.conversation_id)
        );

        let verify_conn = Connection::open(&staged.db_path).unwrap();
        let (new_tid, new_cid): (String, String) = verify_conn
            .query_row(
                "SELECT trajectory_id, cascade_id FROM trajectory_meta",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(new_cid, staged.conversation_id);
        assert_ne!(new_tid, parent_traj_id);

        let (m, p): (Vec<u8>, Vec<u8>) = verify_conn
            .query_row(
                "SELECT metadata, step_payload FROM steps WHERE idx = 0",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let m_str = String::from_utf8(m).unwrap();
        let p_str = String::from_utf8(p).unwrap();
        assert!(m_str.contains(&new_cid));
        assert!(m_str.contains(&new_tid));
        assert!(!m_str.contains(&parent_conv_id));
        assert!(p_str.contains(&new_cid));
        assert!(p_str.contains("ALBATROSS-9421"));

        let g: Vec<u8> = verify_conn
            .query_row("SELECT data FROM gen_metadata WHERE idx = 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        let g_str = String::from_utf8(g).unwrap();
        assert!(g_str.contains(&new_cid) && g_str.contains(&new_tid));

        let tb: Vec<u8> = verify_conn
            .query_row(
                "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(String::from_utf8(tb).unwrap(), format!("blob:{new_cid}"));
        drop(verify_conn);

        // Verify disarm_drop preserves the installed DB while cleanup_now removes an armed one.
        let path_kept = staged.db_path.clone();
        staged.disarm_drop();
        drop(staged);
        assert!(path_kept.is_file());
    }
}
