//! One-shot staging of a parent session's immutable raw transcript for
//! cross-device native fork (`claude`, `codex`).
//!
//! Longhouse never writes into a provider's internal database or syncs session
//! files two-way. When a user explicitly continues a session on another machine,
//! this module downloads the parent's raw JSONL records from storage-v2,
//! re-inlines any redacted raster images, writes the verbatim bytes to a
//! private staging path, and hands that path to the provider CLI's native fork.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose, Engine as _};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// Directory name ignored by discovery and live file watching under provider roots.
pub const FORK_STAGE_DIR_NAME: &str = ".longhouse-fork-stage";

const MEDIA_REF_PREFIX: &str = "longhouse_media_ref:sha256=";
const MAX_RAW_PAGES: usize = 2000;
const MAX_STAGED_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct StagedParentTranscript {
    /// Staged `.jsonl` path passed to the provider CLI (or discovered by Codex).
    pub path: PathBuf,
    /// Temporary parent directory to remove after the run finishes (Claude only).
    /// Codex stages directly inside `$CODEX_HOME/sessions/.longhouse-fork-stage/`
    /// and unlinks `path` immediately after `thread/fork` returns.
    pub cleanup_dir: Option<PathBuf>,
}

impl StagedParentTranscript {
    pub fn cleanup_now(&self) {
        if let Some(dir) = self.cleanup_dir.as_deref() {
            let _ = std::fs::remove_dir_all(dir);
        } else {
            let _ = std::fs::remove_file(&self.path);
        }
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

fn staging_target_for_provider(
    provider: &str,
    parent_session_id: &str,
    parent_thread_id: &str,
    run_id: &str,
) -> Result<StagedParentTranscript> {
    match provider {
        "claude" => {
            let dir = crate::codex_attachments::tmp_root()
                .join("fork-stage")
                .join(run_id);
            std::fs::create_dir_all(&dir)?;
            set_private_dir(&dir)?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("{parent_session_id}.jsonl")),
                cleanup_dir: Some(dir),
            })
        }
        "codex" => {
            let safe_tid = parent_thread_id.trim();
            if safe_tid.is_empty()
                || safe_tid.contains('/')
                || safe_tid.contains('\\')
                || safe_tid.contains("..")
            {
                bail!("invalid parent provider thread id for Codex fork staging");
            }
            let dir = codex_home_dir()?.join("sessions").join(FORK_STAGE_DIR_NAME);
            std::fs::create_dir_all(&dir)?;
            set_private_dir(&dir)?;
            Ok(StagedParentTranscript {
                path: dir.join(format!("rollout-1970-01-01T00-00-00-{safe_tid}.jsonl")),
                cleanup_dir: None,
            })
        }
        other => bail!("provider={other} does not support cross-device raw transcript staging"),
    }
}

/// Find and parse `longhouse_media_ref:sha256=<64hex>;mime=<mime>;bytes=<n>;original_chars=<m>` tokens.
fn parse_media_ref_at(text: &str, start: usize) -> Option<(usize, String, String)> {
    let rest = text.get(start..)?.strip_prefix(MEDIA_REF_PREFIX)?;
    if rest.len() < 64 {
        return None;
    }
    let sha256 = &rest[..64];
    if !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let after_sha = rest.get(64..)?.strip_prefix(";mime=")?;
    let (mime, after_mime) = after_sha.split_once(";bytes=")?;
    let bytes_end = after_mime
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if bytes_end == 0 {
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
    let consumed = MEDIA_REF_PREFIX.len()
        + 64
        + ";mime=".len()
        + mime.len()
        + ";bytes=".len()
        + bytes_end
        + ";original_chars=".len()
        + chars_end;
    Some((
        start + consumed,
        sha256.to_ascii_lowercase(),
        mime.to_string(),
    ))
}

async fn fetch_media_bytes(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    sha256: &str,
    cache: &mut HashMap<String, Vec<u8>>,
) -> Result<Vec<u8>> {
    if let Some(existing) = cache.get(sha256) {
        return Ok(existing.clone());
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
    let actual_sha = format!("{:x}", Sha256::digest(&bytes));
    if actual_sha != sha256 {
        bail!("media blob digest mismatch: expected {sha256}, got {actual_sha}");
    }
    cache.insert(sha256.to_string(), bytes.clone());
    Ok(bytes)
}

async fn reinline_media_refs(
    line: &[u8],
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    cache: &mut HashMap<String, Vec<u8>>,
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
        if let Some((end, sha256, mime)) = parse_media_ref_at(text, start) {
            match fetch_media_bytes(http, api_url, api_token, &sha256, cache).await {
                Ok(bytes) => {
                    let b64 = general_purpose::STANDARD.encode(&bytes);
                    out.push_str(&format!("data:{mime};base64,{b64}"));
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
pub async fn stage_parent_transcript(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    provider: &str,
    parent_session_id: &str,
    parent_thread_id: &str,
    run_id: &str,
) -> Result<StagedParentTranscript> {
    let target =
        staging_target_for_provider(provider, parent_session_id, parent_thread_id, run_id)?;
    let result =
        write_staged_transcript(http, api_url, api_token, parent_session_id, &target.path).await;
    if let Err(err) = result {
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
    let mut media_cache: HashMap<String, Vec<u8>> = HashMap::new();
    let mut total_bytes: usize = 0;
    let mut total_records: usize = 0;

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
            let line =
                reinline_media_refs(&decoded, http, api_url, api_token, &mut media_cache).await?;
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
            break;
        }
        let Some(next) = page.next_cursor else {
            break;
        };
        cursor = Some(next);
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
    fn parse_media_ref_recognizes_canonical_placeholder() {
        let sha = "a".repeat(64);
        let placeholder = format!(
            "\"longhouse_media_ref:sha256={sha};mime=image/png;bytes=4;original_chars=900\""
        );
        let (end, parsed_sha, mime) = parse_media_ref_at(&placeholder, 1).expect("should parse");
        assert_eq!(parsed_sha, sha);
        assert_eq!(mime, "image/png");
        assert_eq!(&placeholder[end..], "\"");
    }

    #[tokio::test]
    async fn stage_parent_transcript_paginates_and_reinlines_media() {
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
            "parent-session-1",
            "parent-thread-1",
            &format!("test-run-{}", uuid::Uuid::new_v4()),
        )
        .await
        .expect("staging should succeed");

        let written = std::fs::read_to_string(&staged.path).unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], line1);
        let expected_data_url = format!(
            "data:image/png;base64,{}",
            general_purpose::STANDARD.encode(b"PNG!")
        );
        assert!(lines[1].contains(&expected_data_url));
        staged.cleanup_now();
        assert!(!staged.path.exists());
    }
}
