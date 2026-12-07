//! One-shot staging of a parent session's immutable raw transcript for
//! cross-device native fork (`claude`, `codex`).
//!
//! Longhouse never writes into a provider's internal database or syncs session
//! files two-way. When a user explicitly continues a session on another machine,
//! this module downloads the parent's raw JSONL records from storage-v2,
//! re-inlines any redacted raster images, writes the verbatim bytes to a
//! private staging path, and hands that path to the provider CLI's native fork.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
const MAX_STAGED_BYTES: usize = 128 * 1024 * 1024;
const MAX_MEDIA_CACHE_ENTRIES: usize = 32;

#[derive(Debug)]
pub struct StagedParentTranscript {
    /// Staged `.jsonl` path passed to the provider CLI (or discovered by Codex).
    pub path: PathBuf,
    /// Temporary parent directory to remove after the run finishes (Claude only).
    /// Codex stages inside `$CODEX_HOME/sessions/.longhouse-fork-stage/` under a
    /// per-parent `flock` and unlinks `path` immediately after `thread/fork` returns.
    pub cleanup_dir: Option<PathBuf>,
    cleanup_on_drop: AtomicBool,
    /// Per-parent exclusive lock held across Codex stage + `thread/fork` + unlink.
    _codex_lock: Option<File>,
}

impl StagedParentTranscript {
    /// Delete the staged file or directory immediately and mark it cleaned.
    pub fn cleanup_now(&self) {
        if !self.cleanup_on_drop.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(dir) = self.cleanup_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        } else {
            let _ = std::fs::remove_file(&self.path);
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
struct RawExportPage {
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

fn set_private_dir(dir: &Path) -> Result<()> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("setting permissions on {}", dir.display()))
}

fn codex_home_dir() -> Result<PathBuf> {
    if let Some(explicit) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(explicit));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".codex"))
}

fn acquire_codex_parent_fork_lock(stage_dir: &Path, parent_thread_id: &str) -> Result<File> {
    let lock_path = stage_dir.join(format!(".{parent_thread_id}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening Codex fork stage lock {}", lock_path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("locking Codex fork stage {}", lock_path.display()));
    }
    Ok(file)
}

fn staging_target_for_provider(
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
            std::fs::create_dir_all(&dir)?;
            set_private_dir(&dir)?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("{parsed_session_id}.jsonl")),
                cleanup_dir: Some(dir),
                cleanup_on_drop: AtomicBool::new(true),
                _codex_lock: None,
            })
        }
        "codex" => {
            let parsed_tid = Uuid::parse_str(parent_thread_id.trim()).with_context(|| {
                format!("invalid parent provider thread UUID for Codex fork: {parent_thread_id}")
            })?;
            let dir = codex_home_dir()?.join("sessions").join(FORK_STAGE_DIR_NAME);
            std::fs::create_dir_all(&dir)?;
            set_private_dir(&dir)?;
            let tid_str = parsed_tid.to_string();
            let lock_file = acquire_codex_parent_fork_lock(&dir, &tid_str)?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("rollout-1970-01-01T00-00-00-{tid_str}.jsonl")),
                cleanup_dir: None,
                cleanup_on_drop: AtomicBool::new(true),
                _codex_lock: Some(lock_file),
            })
        }
        other => bail!("provider={other} does not support cross-device raw transcript staging"),
    }
}

/// Reap stale fork-staging leftovers on daemon boot (both Claude temp dirs and
/// Codex `.longhouse-fork-stage` rollouts that survived a SIGKILL).
pub fn cleanup_orphan_fork_staging() {
    let claude_root = crate::codex_attachments::tmp_root().join(CLAUDE_FORK_STAGE_SUBDIR);
    if let Ok(entries) = std::fs::read_dir(&claude_root) {
        for entry in entries.flatten() {
            let path = entry.path();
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
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
}

/// Find and parse `longhouse_media_ref:sha256=<64hex>;mime=<mime>;bytes=<n>;original_chars=<m>` tokens.
/// Returns `(end_offset, sha256_lower, canonical_mime, declared_bytes)`.
fn parse_media_ref_at(text: &str, start: usize) -> Option<(usize, String, &'static str, usize)> {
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
    let bytes = response.bytes().await?.to_vec();
    if declared_bytes > 0 && bytes.len() != declared_bytes {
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
        if let Some((end, sha256, mime, declared_bytes)) = parse_media_ref_at(text, start) {
            let estimated_b64 = declared_bytes.saturating_mul(4) / 3 + 32;
            if out.len().saturating_add(estimated_b64) > remaining_budget {
                bail!("parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit during media re-inline");
            }
            match fetch_media_bytes(http, api_url, api_token, &sha256, declared_bytes, cache).await
            {
                Ok(bytes) => {
                    let b64 = general_purpose::STANDARD.encode(bytes.as_slice());
                    if out.len().saturating_add(b64.len() + mime.len() + 16) > remaining_budget {
                        bail!(
                            "parent raw transcript exceeds {MAX_STAGED_BYTES} byte staging limit"
                        );
                    }
                    out.push_str("data:");
                    out.push_str(mime);
                    out.push_str(";base64,");
                    out.push_str(&b64);
                }
                Err(_) => {
                    // Preserve placeholder if a media object is unavailable rather than corrupting JSON.
                    out.push_str(&text[start..end]);
                }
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
    let target = Arc::new(staging_target_for_provider(
        provider,
        parent_session_id,
        parent_thread_id,
        staging_scope_id,
    )?);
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
        .open(dest_path)
        .with_context(|| format!("creating staged transcript {}", dest_path.display()))?;

    let mut cursor: Option<String> = None;
    let mut media_cache: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
    let mut total_bytes: usize = 0;
    let mut total_records: usize = 0;
    let mut completed = false;

    for _ in 0..MAX_RAW_PAGES {
        let mut req = http
            .get(format!(
                "{base}/api/agents/storage/v2/sessions/{parent_session_id}/raw"
            ))
            .header("X-Agents-Token", api_token);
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
        let (end, parsed_sha, mime, bytes) =
            parse_media_ref_at(&placeholder, 1).expect("should parse");
        assert_eq!(parsed_sha, sha);
        assert_eq!(mime, "image/png");
        assert_eq!(bytes, 4);
        assert_eq!(&placeholder[end..], "\"");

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
    async fn stage_parent_transcript_paginates_reinlines_media_and_drops_cleanly() {
        let img_bytes = b"PNG!".to_vec();
        let img_sha = format!("{:x}", Sha256::digest(&img_bytes));
        let placeholder = format!(
            "longhouse_media_ref:sha256={img_sha};mime=image/png;bytes={};original_chars=600",
            img_bytes.len()
        );
        let line1 = json!({"type": "user", "text": "hello"}).to_string();
        let line2 = json!({"type": "user", "image": placeholder}).to_string();
        let page1_body = json!({
            "records": [{"source_position": 0, "data_b64": general_purpose::STANDARD.encode(line1.as_bytes())}],
            "next_cursor": "page2",
            "has_more": true
        })
        .to_string();
        let page2_body = json!({
            "records": [{"source_position": 1, "data_b64": general_purpose::STANDARD.encode(line2.as_bytes())}],
            "next_cursor": null,
            "has_more": false
        })
        .to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let media_path = format!("/api/agents/storage/v2/media/{img_sha}/blob");
        tokio::spawn(async move {
            for _ in 0..4 {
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
        assert_eq!(lines[0], line1);
        let expected_data_url = format!(
            "data:image/png;base64,{}",
            general_purpose::STANDARD.encode(b"PNG!")
        );
        assert!(lines[1].contains(&expected_data_url));
        // Dropping the Arc automatically cleans up via RAII Drop.
        drop(staged);
        assert!(!staged_path.exists());
    }
}
