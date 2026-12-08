//! Image attachment fetch + LocalImage payload builder for the codex bridge.
//!
//! The runtime host stores attachment blobs and stamps their machine URLs
//! into the IPC payload that the backend hands to `codex-bridge send`.
//! This module pulls the bytes back over `X-Agents-Token`, writes them
//! into a per-session tmpdir, verifies sha256 against the runtime-host
//! row, and returns paths the bridge can hand to Codex via
//! `UserInput::LocalImage`.
//!
//! Codex itself loads the file off disk — we never hand it base64.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const ATTACHMENT_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const TMP_ROOT_NAME: &str = "lh-attach";
const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024; // 2 MB server cap + ample headroom

/// Reference to a single blob the engine should fetch from the runtime
/// host before invoking turn/start or turn/steer.
///
/// Mirrors the JSON the backend stamps into the IPC payload:
/// `{"id": "...", "mime_type": "image/png", "sha256": "...", "blob_url": "https://..."}`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AttachmentRef {
    pub id: String,
    pub mime_type: String,
    pub sha256: String,
    pub blob_url: String,
}

/// Outcome of fetching one attachment to disk.
#[derive(Debug, Clone)]
pub struct FetchedAttachment {
    pub path: PathBuf,
    pub bytes: usize,
}

/// Parse the optional `attachments` array from an IPC request.
///
/// Returns `Ok(vec![])` when the array is missing or empty so the no-image
/// path stays a free zero-overhead branch. Surfaces a clear error when the
/// shape is wrong rather than silently dropping fields.
pub fn parse_attachments(request: &Value) -> Result<Vec<AttachmentRef>> {
    let Some(value) = request.get("attachments") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .context("'attachments' must be a JSON array")?;
    let mut out = Vec::with_capacity(array.len());
    for (idx, item) in array.iter().enumerate() {
        let parsed: AttachmentRef = serde_json::from_value(item.clone())
            .with_context(|| format!("attachments[{idx}] is not a valid AttachmentRef"))?;
        if Uuid::parse_str(&parsed.id).is_err() {
            bail!("attachments[{idx}].id is not a valid UUID");
        }
        if parsed.sha256.len() != 64 || !parsed.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("attachments[{idx}].sha256 must be 64 hex chars");
        }
        validate_blob_url(&parsed.blob_url)
            .with_context(|| format!("attachments[{idx}].blob_url"))?;
        out.push(parsed);
    }
    Ok(out)
}

/// Reject anything that isn't a relative path under `/api/agents/`.
///
/// The engine forwards `X-Agents-Token` to whatever URL we resolve, so an
/// absolute URL — even with the right scheme — would let a leaked or
/// malformed payload exfiltrate the machine token. Keeping this strict
/// also means tests can only assert one canonical resolution path.
fn validate_blob_url(blob_url: &str) -> Result<()> {
    let trimmed = blob_url.trim();
    if trimmed.is_empty() {
        bail!("is empty");
    }
    if !trimmed.starts_with('/') {
        bail!("must be a relative path starting with '/'");
    }
    if !trimmed.starts_with("/api/agents/") {
        bail!("must point at /api/agents/");
    }
    if trimmed.contains("..") {
        bail!("must not contain '..'");
    }
    Ok(())
}

/// Per-session tmpdir for attachment blobs, under `tmp_root()` so cleanup on
/// engine restart is straightforward. Session id is verified to be a UUID
/// before reaching here so `..` / `/` can never escape.
pub fn session_tmpdir(session_id: &str) -> PathBuf {
    tmp_root().join(session_id)
}

/// Root tmpdir for all sessions: `$TMPDIR/lh-attach-<uid>`, one per user,
/// because `$TMPDIR` is a shared `/tmp` on Linux. Used by startup orphan
/// cleanup.
pub fn tmp_root() -> PathBuf {
    tmp_root_in(&std::env::temp_dir())
}

fn tmp_root_in(temp_dir: &std::path::Path) -> PathBuf {
    #[cfg(unix)]
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let user = 0;
    temp_dir.join(format!("{TMP_ROOT_NAME}-{user}"))
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "bin",
    }
}

/// Resolve `blob_url` against the engine's configured `api_url`.
/// `validate_blob_url` already enforced relative + `/api/agents/` prefix,
/// so we just join here. The backend never has to know what hostname the
/// engine actually reaches it at, and we never send the machine token to
/// an arbitrary origin.
fn resolve_blob_url(api_url: &str, blob_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    format!("{base}{blob_url}")
}

/// Fetch one attachment over HTTP, verify sha256, and write it under
/// `session_tmpdir(session_id)` with mode 0600.
pub async fn fetch_one(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    session_id: &str,
    attachment: &AttachmentRef,
) -> Result<FetchedAttachment> {
    let dir = session_tmpdir(session_id);
    fetch_one_into(http, api_url, api_token, session_id, attachment, &dir).await
}

/// `fetch_one` into an explicit directory; `input_attachments` uses this for
/// input- and run-scoped staging so one input's cleanup cannot touch another's.
pub async fn fetch_one_into(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    session_id: &str,
    attachment: &AttachmentRef,
    dir: &std::path::Path,
) -> Result<FetchedAttachment> {
    if Uuid::parse_str(session_id).is_err() {
        bail!("session_id {session_id:?} is not a valid UUID");
    }
    if Uuid::parse_str(&attachment.id).is_err() {
        bail!("attachment id {:?} is not a valid UUID", attachment.id);
    }
    validate_blob_url(&attachment.blob_url)?;
    let started = Instant::now();
    let resolved_url = resolve_blob_url(api_url, &attachment.blob_url);
    let response = http
        .get(&resolved_url)
        .header("X-Agents-Token", api_token)
        .timeout(ATTACHMENT_FETCH_TIMEOUT)
        .send()
        .await
        .with_context(|| {
            format!(
                "fetching attachment {} from {}",
                attachment.id, resolved_url
            )
        })?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!(
            "attachment_fetch_failed: HTTP {} fetching {} ({})",
            status,
            attachment.id,
            body.chars().take(200).collect::<String>()
        );
    }

    let bytes = read_capped_body(response, &attachment.id, MAX_BLOB_BYTES).await?;

    let actual = format!("{:x}", Sha256::digest(&bytes));
    if !actual.eq_ignore_ascii_case(&attachment.sha256) {
        bail!(
            "attachment_fetch_failed: sha256 mismatch for {} (expected {}, got {})",
            attachment.id,
            attachment.sha256,
            actual
        );
    }

    let path = dir.join(format!(
        "{}.{}",
        attachment.id,
        extension_for_mime(&attachment.mime_type)
    ));
    // Off the executor: on a stalled disk a create or write can block for
    // seconds, and here it would freeze the control channel with it.
    let write_dir = dir.to_path_buf();
    let write_path = path.clone();
    let bytes_len = bytes.len();
    tokio::task::spawn_blocking(move || -> Result<()> {
        create_dir_owner_only(&write_dir)
            .with_context(|| format!("creating attachment tmpdir {}", write_dir.display()))?;
        write_owner_only(&write_path, &bytes)
            .with_context(|| format!("writing attachment blob {}", write_path.display()))
    })
    .await
    .context("attachment write task failed")??;

    let elapsed_ms = started.elapsed().as_millis();
    eprintln!(
        "[codex-attach] fetched id={} bytes={} elapsed_ms={} path={}",
        attachment.id,
        bytes_len,
        elapsed_ms,
        path.display()
    );

    Ok(FetchedAttachment {
        path,
        bytes: bytes_len,
    })
}

/// Read a blob body chunk by chunk and stop at `cap`: a declared length over
/// it is refused before any body is read, and a body that runs past it (no
/// length, or a lying one) is refused at the chunk that crosses it, so a
/// hostile or broken host cannot make the engine buffer an unbounded body.
async fn read_capped_body(
    mut response: reqwest::Response,
    attachment_id: &str,
    cap: usize,
) -> Result<Vec<u8>> {
    let too_large = |size: String| {
        anyhow!("attachment_fetch_failed: blob {attachment_id} is {size} bytes, exceeds engine cap of {cap}")
    };
    if let Some(declared) = response.content_length() {
        if declared > cap as u64 {
            return Err(too_large(declared.to_string()));
        }
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .with_context(|| format!("reading body for attachment {attachment_id}"))?
    {
        if bytes.len() + chunk.len() > cap {
            return Err(too_large(format!("more than {cap}")));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Create `dir` owner-only. Under `tmp_root()` (the shared temp directory)
/// the root and every level below it must be this user's own private
/// directory (`config::ensure_private_dir`), so another local user cannot
/// pre-create or swap any of them.
pub(crate) fn create_dir_owner_only(dir: &std::path::Path) -> Result<()> {
    create_dir_owner_only_under(&tmp_root(), dir)
}

fn create_dir_owner_only_under(root: &std::path::Path, dir: &std::path::Path) -> Result<()> {
    match dir.strip_prefix(root) {
        Ok(relative) => {
            crate::config::ensure_private_dir(root)?;
            let mut current = root.to_path_buf();
            for component in relative.components() {
                current.push(component);
                crate::config::ensure_private_dir(&current)?;
            }
        }
        Err(_) => {
            if let Some(parent) = dir.parent() {
                fs::create_dir_all(parent)?;
            }
            crate::config::ensure_private_dir(dir)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_owner_only(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    // No fsync: the host keeps the blob, so a lost temp file is refetched.
    file.write_all(bytes)?;
    Ok(())
}

#[cfg(not(unix))]
fn write_owner_only(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    fs::write(path, bytes)?;
    Ok(())
}

/// Fetch all attachments concurrently. On any failure, deletes the
/// per-session tmpdir so the bridge never hands Codex a partial set.
pub async fn fetch_all(
    http: &reqwest::Client,
    api_url: &str,
    api_token: &str,
    session_id: &str,
    attachments: &[AttachmentRef],
) -> Result<Vec<FetchedAttachment>> {
    if attachments.is_empty() {
        return Ok(Vec::new());
    }
    let started = Instant::now();
    let mut handles = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let http = http.clone();
        let api_url = api_url.to_string();
        let token = api_token.to_string();
        let session = session_id.to_string();
        let attachment = attachment.clone();
        handles.push(tokio::spawn(async move {
            fetch_one(&http, &api_url, &token, &session, &attachment).await
        }));
    }
    let mut fetched = Vec::with_capacity(attachments.len());
    let mut first_err: Option<anyhow::Error> = None;
    for handle in handles {
        match handle.await {
            Ok(Ok(item)) => fetched.push(item),
            Ok(Err(err)) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            Err(join_err) => {
                if first_err.is_none() {
                    first_err = Some(anyhow!("attachment fetch task panicked: {join_err}"));
                }
            }
        }
    }
    if let Some(err) = first_err {
        cleanup_session_tmpdir(session_id);
        eprintln!(
            "[codex-attach] fetch_all failed session={} count={} elapsed_ms={} error={}",
            session_id,
            attachments.len(),
            started.elapsed().as_millis(),
            err
        );
        return Err(err);
    }
    let total_bytes: usize = fetched.iter().map(|f| f.bytes).sum();
    eprintln!(
        "[codex-attach] fetch_all ok session={} count={} total_bytes={} elapsed_ms={}",
        session_id,
        fetched.len(),
        total_bytes,
        started.elapsed().as_millis()
    );
    Ok(fetched)
}

/// Best-effort wipe of a session's attachment tmpdir. Called on Stop and
/// when fetch_all bails partway through.
pub fn cleanup_session_tmpdir(session_id: &str) {
    let dir = session_tmpdir(session_id);
    if dir.exists() {
        if let Err(err) = fs::remove_dir_all(&dir) {
            eprintln!(
                "[codex-attach] cleanup tmpdir {} failed: {}",
                dir.display(),
                err
            );
        }
    }
}

/// Wipe every per-session attachment tmpdir under `tmp_root()`.
///
/// Called once at engine startup. A previous engine process may have
/// crashed mid-turn and left blobs on disk; we'd rather drop them than
/// leak them into a fresh session by accident.
pub fn cleanup_orphan_tmpdirs() {
    let root = tmp_root();
    if !root.exists() {
        return;
    }
    match fs::remove_dir_all(&root) {
        Ok(_) => {
            eprintln!("[codex-attach] cleared orphan tmpdir {}", root.display());
        }
        Err(err) => {
            eprintln!(
                "[codex-attach] startup cleanup of {} failed: {}",
                root.display(),
                err
            );
        }
    }
}

/// Build the `input` array for `turn/start` / `turn/steer`. LocalImage
/// items come first, then a Text item — matches Codex's CLI drag-drop
/// ordering. When `text` is empty and there are attachments, we still
/// emit an empty Text element so app-server always has an anchor.
pub fn build_user_input_items(text: &str, fetched: &[FetchedAttachment]) -> Vec<Value> {
    let paths: Vec<PathBuf> = fetched.iter().map(|item| item.path.clone()).collect();
    build_user_input_items_from_paths(text, &paths)
}

/// Same `input` array from already-staged paths (Console turns stage under
/// the run's cwd through `input_attachments`, not this module's tmpdir).
pub fn build_user_input_items_from_paths(text: &str, paths: &[PathBuf]) -> Vec<Value> {
    let mut items: Vec<Value> = paths
        .iter()
        .map(|path| {
            json!({
                "type": "localImage",
                "path": path.to_string_lossy(),
            })
        })
        .collect();
    items.push(json!({ "type": "text", "text": text }));
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve one response: `head` then `MAX_BLOB_BYTES + 1` body bytes, and
    /// then hold the connection open, so only a reader that stops at the cap
    /// returns before the fetch timeout.
    async fn serve_oversized_body(head: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 4096];
            let _ = stream.read(&mut request).await;
            stream.write_all(head.as_bytes()).await.unwrap();
            let chunk = vec![b'x'; 64 * 1024];
            let mut sent = 0;
            while sent <= MAX_BLOB_BYTES {
                if stream.write_all(&chunk).await.is_err() {
                    return;
                }
                sent += chunk.len();
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn an_oversized_blob_is_refused_without_reading_it_whole() {
        let id = sample_id();
        let attachment = AttachmentRef {
            id: id.clone(),
            sha256: "0".repeat(64),
            mime_type: "image/png".to_string(),
            blob_url: sample_blob_url(&id),
        };
        let staging = tempfile::tempdir().unwrap();
        for head in [
            // No length: only the running total can stop it.
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nConnection: close\r\n\r\n",
            // A declared length over the cap is refused before the body.
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 104857600\r\n\r\n",
        ] {
            let (api_url, server) = serve_oversized_body(head).await;
            let fetched = tokio::time::timeout(
                Duration::from_secs(5),
                fetch_one_into(
                    &reqwest::Client::new(),
                    &api_url,
                    "token",
                    "11111111-1111-4111-8111-111111111111",
                    &attachment,
                    staging.path(),
                ),
            )
            .await;
            server.abort();
            let error = fetched
                .expect("an oversized body must be refused at the cap, not read to the end")
                .unwrap_err()
                .to_string();
            assert!(error.contains("exceeds engine cap"), "{error}");
        }
        assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn staging_lives_in_a_per_user_root_that_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = tmp_root_in(temp.path());
        let name = format!("lh-attach-{}", unsafe { libc::geteuid() });
        assert_eq!(root, temp.path().join(&name));
        assert_eq!(tmp_root(), std::env::temp_dir().join(&name));
        assert!(session_tmpdir("s").starts_with(tmp_root()));

        let session = "11111111-1111-4111-8111-111111111111";
        let staging = root.join(session).join("input-1");
        create_dir_owner_only_under(&root, &staging).unwrap();
        for dir in [&root, &root.join(session), &staging] {
            let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{}", dir.display());
        }

        // A root someone else could write to is refused, not repaired.
        fs::remove_dir_all(&root).unwrap();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        let error = create_dir_owner_only_under(&root, &staging)
            .unwrap_err()
            .to_string();
        assert!(error.contains("writable by other users"), "{error}");
        assert!(!root.join(session).exists());
        assert_eq!(
            fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o777
        );
    }

    #[test]
    fn parse_attachments_handles_missing_field() {
        let req = json!({"text": "hi"});
        assert!(parse_attachments(&req).unwrap().is_empty());
    }

    #[test]
    fn parse_attachments_handles_null() {
        let req = json!({"attachments": null});
        assert!(parse_attachments(&req).unwrap().is_empty());
    }

    fn sample_id() -> String {
        Uuid::new_v4().to_string()
    }

    fn sample_blob_url(id: &str) -> String {
        format!(
            "/api/agents/sessions/{}/inputs/1/attachments/{}/blob",
            sample_id(),
            id,
        )
    }

    #[test]
    fn parse_attachments_round_trips_one() {
        let id = sample_id();
        let sha = "a".repeat(64);
        let req = json!({
            "attachments": [{
                "id": id,
                "mime_type": "image/png",
                "sha256": sha,
                "blob_url": sample_blob_url(&id),
            }]
        });
        let parsed = parse_attachments(&req).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, id);
        assert_eq!(parsed[0].mime_type, "image/png");
    }

    #[test]
    fn parse_attachments_rejects_short_sha() {
        let id = sample_id();
        let req = json!({
            "attachments": [{
                "id": id,
                "mime_type": "image/png",
                "sha256": "short",
                "blob_url": sample_blob_url(&id),
            }]
        });
        assert!(parse_attachments(&req).is_err());
    }

    #[test]
    fn parse_attachments_rejects_non_uuid_id() {
        let sha = "a".repeat(64);
        let req = json!({
            "attachments": [{
                "id": "../etc/passwd",
                "mime_type": "image/png",
                "sha256": sha,
                "blob_url": "/api/agents/sessions/x/inputs/1/attachments/y/blob",
            }]
        });
        assert!(parse_attachments(&req).is_err());
    }

    #[test]
    fn parse_attachments_rejects_absolute_blob_url() {
        let id = sample_id();
        let sha = "a".repeat(64);
        let req = json!({
            "attachments": [{
                "id": id,
                "mime_type": "image/png",
                "sha256": sha,
                "blob_url": "https://attacker.example/api/agents/sessions/x/blob",
            }]
        });
        assert!(parse_attachments(&req).is_err());
    }

    #[test]
    fn parse_attachments_rejects_path_traversal() {
        let id = sample_id();
        let sha = "a".repeat(64);
        let req = json!({
            "attachments": [{
                "id": id,
                "mime_type": "image/png",
                "sha256": sha,
                "blob_url": "/api/agents/../private",
            }]
        });
        assert!(parse_attachments(&req).is_err());
    }

    #[test]
    fn build_user_input_orders_images_before_text() {
        let fetched = vec![
            FetchedAttachment {
                path: PathBuf::from("/tmp/a.png"),
                bytes: 10,
            },
            FetchedAttachment {
                path: PathBuf::from("/tmp/b.jpg"),
                bytes: 20,
            },
        ];
        let items = build_user_input_items("look", &fetched);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["type"], "localImage");
        assert_eq!(items[0]["path"], "/tmp/a.png");
        assert_eq!(items[1]["type"], "localImage");
        assert_eq!(items[2]["type"], "text");
        assert_eq!(items[2]["text"], "look");
    }

    #[test]
    fn build_user_input_keeps_text_when_no_attachments() {
        let items = build_user_input_items("hello", &[]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["type"], "text");
        assert_eq!(items[0]["text"], "hello");
    }

    #[test]
    fn build_user_input_emits_empty_text_when_only_images() {
        let fetched = vec![FetchedAttachment {
            path: PathBuf::from("/tmp/a.png"),
            bytes: 10,
        }];
        let items = build_user_input_items("", &fetched);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["type"], "localImage");
        assert_eq!(items[1]["type"], "text");
        assert_eq!(items[1]["text"], "");
    }

    #[test]
    fn resolve_blob_url_joins_relative_path() {
        assert_eq!(
            resolve_blob_url(
                "https://api.example",
                "/api/agents/sessions/s/inputs/1/blob"
            ),
            "https://api.example/api/agents/sessions/s/inputs/1/blob"
        );
        assert_eq!(
            resolve_blob_url("https://api.example/", "/api/agents/x"),
            "https://api.example/api/agents/x"
        );
    }

    #[test]
    fn extension_for_mime_maps_jpeg_to_jpg() {
        assert_eq!(extension_for_mime("image/jpeg"), "jpg");
        assert_eq!(extension_for_mime("image/png"), "png");
        assert_eq!(extension_for_mime("image/webp"), "webp");
        assert_eq!(extension_for_mime("image/gif"), "gif");
        assert_eq!(extension_for_mime("application/octet-stream"), "bin");
    }
}
