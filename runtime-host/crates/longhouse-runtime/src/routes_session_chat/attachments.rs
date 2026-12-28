//! Multipart attachment parsing, validation, atomic 0600 blob storage, and
//! preview/engine attachment fetch handlers.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{Duration as ChronoDuration, Utc};
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::http_util::{json_err, str_field};
use crate::routes_auth::authenticate_user;
use crate::routes_ingest::{media_safety_headers, parse_media_url_token};
use crate::AppState;

use super::{
    parse_uuid_404, ptr_str, sha256_hex_bytes, verify_device_agents_caller,
    ALLOWED_ATTACHMENT_MIMES, BLOB_RETENTION_SECS, MAX_ATTACHMENTS_PER_INPUT, MAX_ATTACHMENT_BYTES,
    MAX_MULTIPART_BODY_BYTES, MEDIA_URL_TOKEN_TTL_SECS, MEDIA_URL_TOKEN_VERSION,
};

pub(super) fn input_attachment_token_subject(
    session_id: &str,
    client_request_id: &str,
    index: usize,
) -> String {
    format!(
        "input-attachment:{}:{}:{}",
        session_id.trim().to_ascii_lowercase(),
        client_request_id,
        index
    )
}

pub(super) fn mint_media_url_token(owner_id: i64, subject: &str, jwt_secret: &str) -> Option<String> {
    let secret = jwt_secret.trim();
    if owner_id <= 0 || subject.trim().is_empty() || secret.is_empty() {
        return None;
    }
    let bucket = Utc::now().timestamp().div_euclid(MEDIA_URL_TOKEN_TTL_SECS);
    let expires_at = (bucket + 2) * MEDIA_URL_TOKEN_TTL_SECS;
    let payload = format!(
        "{MEDIA_URL_TOKEN_VERSION}.{owner_id}.{expires_at}.{}",
        subject.trim().to_ascii_lowercase()
    );
    let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, payload.as_bytes());
    let sig = URL_SAFE_NO_PAD.encode(tag.as_ref());
    Some(format!("{encoded}.{sig}"))
}

pub(super) fn is_safe_client_request_id_for_url(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !(bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub(super) fn input_attachment_url(
    session_id: &str,
    client_request_id: Option<&str>,
    index: usize,
    owner_id: i64,
    jwt_secret: Option<&str>,
) -> Option<String> {
    let crid = client_request_id?;
    if !is_safe_client_request_id_for_url(crid) {
        return None;
    }
    let mut url = format!("/api/sessions/{session_id}/input-attachments/{crid}/{index}");
    if let Some(secret) = jwt_secret {
        let subject = input_attachment_token_subject(session_id, crid, index);
        if let Some(tok) = mint_media_url_token(owner_id, &subject, secret) {
            url.push_str("?mt=");
            url.push_str(&tok);
        }
    }
    Some(url)
}

// ---------------------------------------------------------------------------
// Multipart parser + private attachment storage (0700 / 0600 + traversal guard)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct InputUpload {
    pub filename: Option<String>,
    pub mime_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct InputUploads {
    pub files: Vec<InputUpload>,
    pub payload_digest: String,
    pub console_digest: String,
}

impl InputUploads {
    /// Exact byte-for-byte parity with `zerg.services.session_input_uploads.InputUploads.build`.
    fn digest(text: &str, intent: &str, files: &[InputUpload]) -> String {
        let mut payload = Sha256::new();
        payload.update(b"longhouse-input-payload-v1\0");
        payload.update(text.as_bytes());
        payload.update(b"\0");
        payload.update(intent.as_bytes());

        for upload in files {
            let fname = upload.filename.as_deref().unwrap_or("");
            let len_str = upload.data.len().to_string();
            for comp in [fname, upload.mime_type.as_str(), len_str.as_str()] {
                payload.update(comp.as_bytes());
                payload.update(b"\0");
            }
            payload.update(&upload.data);
        }
        format!("{:x}", payload.finalize())
    }

    pub fn build(text: &str, intent: &str, files: Vec<InputUpload>) -> Self {
        let mut console = Sha256::new();
        console.update(b"longhouse-console-attachments-v1\0");
        for upload in &files {
            console.update(upload.mime_type.as_bytes());
            console.update(b"\0");
            console.update(sha256_hex_bytes(&upload.data).as_bytes());
            console.update(b"\0");
        }

        Self {
            payload_digest: Self::digest(text, intent, &files),
            files,
            console_digest: format!("{:x}", console.finalize()),
        }
    }
}

#[derive(Debug, Default)]
pub struct ParsedMultipartInput {
    pub fields: HashMap<String, String>,
    pub files: Vec<InputUpload>,
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"');
                if !b.is_empty() && b.len() <= 200 {
                    return Some(b.to_string());
                }
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_disposition_param(header_val: &str, param_name: &str) -> Option<String> {
    for part in header_val.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case(param_name) {
                let unquoted = v.trim().trim_matches('"');
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

pub fn sanitize_upload_filename(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    // Strip any path separators or traversal segments.
    let base = raw
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or("")
        .replace('\0', "");
    let cleaned = base.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned.chars().take(255).collect())
}

pub fn image_signature_matches(mime_type: &str, data: &[u8]) -> bool {
    match mime_type {
        "image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => data.starts_with(b"\xff\xd8\xff"),
        "image/gif" => data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a"),
        "image/webp" => data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP",
        _ => false,
    }
}

pub fn parse_multipart_input(
    content_type: &str,
    body: &[u8],
) -> Result<ParsedMultipartInput, (StatusCode, &'static str, String)> {
    if body.len() > MAX_MULTIPART_BODY_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "Multipart upload exceeds maximum size".to_string(),
        ));
    }
    let Some(boundary) = extract_multipart_boundary(content_type) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_multipart",
            "Expected multipart/form-data request with boundary".to_string(),
        ));
    };
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let Some(mut pos) = find_bytes(body, delim_bytes) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_multipart",
            "Multipart boundary not found in body".to_string(),
        ));
    };
    pos += delim_bytes.len();

    let mut parsed = ParsedMultipartInput::default();
    let mut part_count = 0usize;

    while pos < body.len() {
        part_count += 1;
        if part_count > 64 {
            return Err((
                StatusCode::BAD_REQUEST,
                "invalid_multipart",
                "Too many multipart sections".to_string(),
            ));
        }
        if body[pos..].starts_with(b"--") {
            break;
        }
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }

        let Some(next_rel) = find_bytes(&body[pos..], delim_bytes) else {
            break;
        };
        let part_end = pos + next_rel;
        let part = &body[pos..part_end];
        pos = part_end + delim_bytes.len();

        let (hdr_bytes, mut data_slice) = if let Some(idx) = find_bytes(part, b"\r\n\r\n") {
            (&part[..idx], &part[idx + 4..])
        } else if let Some(idx) = find_bytes(part, b"\n\n") {
            (&part[..idx], &part[idx + 2..])
        } else {
            continue;
        };

        if data_slice.ends_with(b"\r\n") {
            data_slice = &data_slice[..data_slice.len() - 2];
        } else if data_slice.ends_with(b"\n") {
            data_slice = &data_slice[..data_slice.len() - 1];
        }

        let Ok(hdr_text) = std::str::from_utf8(hdr_bytes) else {
            continue;
        };
        let mut field_name: Option<String> = None;
        let mut filename: Option<String> = None;
        let mut part_ct: Option<String> = None;

        for line in hdr_text.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let k_lower = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_lower == "content-disposition" {
                field_name = parse_disposition_param(v_trim, "name");
                filename = parse_disposition_param(v_trim, "filename");
            } else if k_lower == "content-type" {
                let ct = v_trim
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if !ct.is_empty() {
                    part_ct = Some(ct);
                }
            }
        }

        let Some(name) = field_name else {
            continue;
        };

        if name == "attachments" {
            parsed.files.push(InputUpload {
                filename: sanitize_upload_filename(filename.as_deref()),
                mime_type: part_ct.unwrap_or_default(),
                data: data_slice.to_vec(),
            });
        } else if let Ok(val) = std::str::from_utf8(data_slice) {
            parsed.fields.insert(name, val.to_string());
        }
    }

    Ok(parsed)
}

pub fn validate_uploaded_attachments(
    files: &[InputUpload],
) -> Result<(), (StatusCode, &'static str, String)> {
    if files.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            "empty_attachments",
            "multipart input requires at least one attachment".to_string(),
        ));
    }
    if files.len() > MAX_ATTACHMENTS_PER_INPUT {
        return Err((
            StatusCode::BAD_REQUEST,
            "too_many_attachments",
            format!("too many attachments (max {MAX_ATTACHMENTS_PER_INPUT})"),
        ));
    }
    for upload in files {
        if !ALLOWED_ATTACHMENT_MIMES.contains(&upload.mime_type.as_str()) {
            return Err((
                StatusCode::BAD_REQUEST,
                "unsupported_attachment_type",
                format!("unsupported attachment type: {}", upload.mime_type),
            ));
        }
        if upload.data.len() > MAX_ATTACHMENT_BYTES {
            return Err((
                StatusCode::BAD_REQUEST,
                "attachment_oversize",
                format!(
                    "attachment {:?} exceeds {}MB",
                    upload.filename.as_deref().unwrap_or("image"),
                    MAX_ATTACHMENT_BYTES / 1024 / 1024
                ),
            ));
        }
        if upload.data.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "empty_attachment",
                "attachments must not be empty".to_string(),
            ));
        }
        if !image_signature_matches(&upload.mime_type, &upload.data) {
            return Err((
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "attachment_signature_mismatch",
                format!(
                    "attachment bytes do not match declared type: {}",
                    upload.mime_type
                ),
            ));
        }
    }
    Ok(())
}

pub fn attachment_storage_root(data_dir: &Path) -> PathBuf {
    data_dir.join("input-attachments")
}

/// Safely validate a relative attachment path and ensure its canonical location
/// stays strictly inside `root`. Rejects absolute paths, `..`, backslashes,
/// NUL bytes, and symlink escapes.
pub fn resolve_safe_attachment_path(root: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty()
        || relative.len() > 1024
        || relative.contains('\\')
        || relative.contains('\0')
    {
        return None;
    }
    let rel_path = Path::new(relative);
    if rel_path.is_absolute() {
        return None;
    }
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => {}
            _ => return None,
        }
    }
    let canonical_root = fs::canonicalize(root).ok()?;
    let candidate = canonical_root.join(rel_path);
    let canonical_candidate = fs::canonicalize(&candidate).ok()?;
    if !canonical_candidate.starts_with(&canonical_root) {
        return None;
    }
    if !canonical_candidate.is_file() {
        return None;
    }
    Some(canonical_candidate)
}

pub(super) fn find_existing_attachment_blob(data_dir: &Path, blob_path: &str) -> Option<PathBuf> {
    // Primary Rust root: data_dir/input-attachments/<blob_path>
    if let Some(p) = resolve_safe_attachment_path(&attachment_storage_root(data_dir), blob_path) {
        return Some(p);
    }
    // Legacy Python root fallback for pre-existing attachments: data_dir/attachments/<blob_path>
    resolve_safe_attachment_path(&data_dir.join("attachments"), blob_path)
}

#[cfg(unix)]
fn set_dir_mode_0700(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_dir_mode_0700(_path: &Path) {}

#[cfg(unix)]
#[allow(dead_code)]
fn set_file_mode_0600(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_file_mode_0600(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Write attachment bytes atomically (temp write + 0600 + rename) under
/// `{data_dir}/input-attachments/{owner_id}/{session_id}/{attach_id}.bin`
/// and return `(relative_blob_path, absolute_blob_path, sha256)`.
pub fn write_private_attachment_blob(
    data_dir: &Path,
    owner_id: i64,
    session_id: &str,
    attach_id: &str,
    data: &[u8],
) -> std::io::Result<(String, PathBuf, String)> {
    let root = attachment_storage_root(data_dir);
    let owner_dir = root.join(owner_id.to_string());
    let session_dir = owner_dir.join(session_id);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&session_dir)?;
    }
    #[cfg(not(unix))]
    fs::create_dir_all(&session_dir)?;
    set_dir_mode_0700(&root);
    set_dir_mode_0700(&owner_dir);
    set_dir_mode_0700(&session_dir);

    let file_name = format!("{attach_id}.bin");
    let final_path = session_dir.join(&file_name);
    let tmp_path = session_dir.join(format!("{attach_id}.{}.tmp", Uuid::new_v4().simple()));

    {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, &final_path)?;
    if let Ok(dir) = fs::File::open(&session_dir) {
        let _ = dir.sync_all();
    }

    let relative = format!("{owner_id}/{session_id}/{file_name}");
    let digest = sha256_hex_bytes(data);
    Ok((relative, final_path, digest))
}

pub(super) fn prune_attachment_paths(data_dir: &Path, raw_paths: &[Value]) {
    let primary_root = attachment_storage_root(data_dir);
    let legacy_root = data_dir.join("attachments");
    for item in raw_paths {
        let Some(rel) = item.as_str() else {
            continue;
        };
        if let Some(p) = resolve_safe_attachment_path(&primary_root, rel) {
            let _ = fs::remove_file(p);
        } else if let Some(p) = resolve_safe_attachment_path(&legacy_root, rel) {
            let _ = fs::remove_file(p);
        }
    }
}

fn attachment_ref(session_id: &str, receipt_id: &str, id: &str, mime: &str, digest: &str) -> Value {
    json!({
        "id": id,
        "mime_type": mime,
        "sha256": digest,
        "blob_url": format!("/api/agents/sessions/{session_id}/inputs/{receipt_id}/attachments/{id}/blob"),
    })
}

/// Verify the entire submitted set, including order. An expired row or missing
/// blob must never turn a multipart input into a different prompt.
pub(super) fn queued_attachment_refs(data_dir: &Path, receipt: &Value) -> Option<Vec<Value>> {
    let session_id = receipt["session_id"].as_str()?;
    let receipt_id = receipt["id"].as_str()?;
    let rows = receipt["attachments"].as_array()?;
    if rows.is_empty() || rows.len() > MAX_ATTACHMENTS_PER_INPUT {
        return None;
    }
    let mut files = Vec::with_capacity(rows.len());
    let mut refs = Vec::with_capacity(rows.len());
    for row in rows {
        let path = find_existing_attachment_blob(data_dir, row["blob_path"].as_str()?)?;
        if fs::metadata(&path).ok()?.len() > MAX_ATTACHMENT_BYTES as u64 {
            return None;
        }
        let data = fs::read(path).ok()?;
        let digest = sha256_hex_bytes(&data);
        if row["sha256"] != digest {
            return None;
        }
        let mime = row["mime_type"].as_str()?;
        refs.push(attachment_ref(
            session_id,
            receipt_id,
            row["id"].as_str()?,
            mime,
            &digest,
        ));
        files.push(InputUpload {
            filename: row["original_filename"].as_str().map(str::to_owned),
            mime_type: mime.to_string(),
            data,
        });
    }
    let text = receipt["text"].as_str()?;
    let intent = receipt["intent"].as_str()?;
    let matches = |intent| receipt["payload_digest"] == InputUploads::digest(text, intent, &files);
    // Requeuing a refused steer changes its receipt intent to auto.
    (matches(intent) || (intent == "auto" && matches("steer"))).then_some(refs)
}

pub(super) async fn store_uploads_for_receipt(
    state: &AppState,
    uploads: &InputUploads,
    owner_id: i64,
    session_id: &str,
    receipt_id: &str,
) -> Option<Vec<Value>> {
    let mut refs = Vec::with_capacity(uploads.files.len());
    let expires_at = (Utc::now() + ChronoDuration::seconds(BLOB_RETENTION_SECS)).to_rfc3339();

    for upload in &uploads.files {
        let attach_id = Uuid::new_v4().hyphenated().to_string();
        let data_dir = state.data_dir.clone();
        let sid = session_id.to_string();
        let aid = attach_id.clone();
        let bytes = upload.data.clone();
        let (rel_path, abs_path, digest) = tokio::task::spawn_blocking(move || {
            write_private_attachment_blob(&data_dir, owner_id, &sid, &aid, &bytes)
        })
        .await
        .ok()?
        .ok()?;

        let rpc_res = state
            .catalog
            .call(
                "session.input.attachment.create.v2",
                json!({
                    "attachment": {
                        "id": attach_id,
                        "input_receipt_id": receipt_id,
                        "owner_id": owner_id,
                        "session_id": session_id,
                        "mime_type": upload.mime_type,
                        "byte_size": upload.data.len() as i64,
                        "sha256": digest,
                        "blob_path": rel_path,
                        "original_filename": upload.filename,
                        "original_byte_size": upload.data.len() as i64,
                        "expires_at": expires_at,
                    }
                }),
            )
            .await;

        if let Ok(val) = rpc_res {
            if let Some(pruned) = val.get("pruned_blob_paths").and_then(Value::as_array) {
                prune_attachment_paths(&state.data_dir, pruned);
            }
            if val["attachment"].is_object() {
                refs.push(attachment_ref(
                    session_id,
                    receipt_id,
                    &attach_id,
                    &upload.mime_type,
                    &digest,
                ));
                continue;
            }
        }
        let _ = fs::remove_file(abs_path);
        return None;
    }
    Some(refs)
}

pub(super) async fn delete_uploads_for_receipt(
    state: &AppState,
    owner_id: i64,
    session_id: &str,
    receipt_id: &str,
) {
    if let Ok(val) = state
        .catalog
        .call(
            "session.input.attachment.delete.v2",
            json!({
                "owner_id": owner_id,
                "session_id": session_id,
                "input_receipt_id": receipt_id,
            }),
        )
        .await
    {
        if let Some(paths) = val.get("blob_paths").and_then(Value::as_array) {
            prune_attachment_paths(&state.data_dir, paths);
        }
    }
}


// ---------------------------------------------------------------------------
// 8 & 9. Attachment preview (`GET /input-attachments/...`) & engine blob fetch
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct AttachmentPreviewQuery {
    pub mt: Option<String>,
}

/// `GET /api/sessions/{session_id}/input-attachments/{client_request_id}/{index}`
pub async fn fetch_input_attachment_preview_handler(
    State(state): State<AppState>,
    AxumPath((session_id, client_request_id, index)): AxumPath<(String, String, i64)>,
    Query(query): Query<AttachmentPreviewQuery>,
    headers: HeaderMap,
) -> Response {
    let session_uuid = match parse_uuid_404(&session_id) {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    if index < 0 {
        return json_err(StatusCode::NOT_FOUND, "not found");
    }
    let idx = index as usize;

    // Authorize via signed ?mt= token bound to this exact attachment, OR ambient browser auth.
    let signed_owner = query.mt.as_deref().and_then(|tok| {
        let secret = state.auth.jwt_secret.as_deref()?;
        let subject = input_attachment_token_subject(&session_uuid, &client_request_id, idx);
        parse_media_url_token(tok, &subject, secret, Utc::now().timestamp())
    });

    let owner_id = if let Some(oid) = signed_owner {
        oid
    } else {
        match authenticate_user(&headers, &state).await {
            Ok(c) => c.owner_id,
            Err(_) => return json_err(StatusCode::UNAUTHORIZED, "Not authenticated"),
        }
    };

    let receipt_res = match state
        .catalog
        .call(
            "session.input.receipt.read.v2",
            json!({
                "owner_id": owner_id,
                "session_id": session_uuid,
                "client_request_id": client_request_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "attachment catalog unavailable",
            );
        }
    };
    if receipt_res.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(StatusCode::NOT_FOUND, "not found");
    }
    let Some(receipt_id) = ptr_str(&receipt_res, "/receipt/id") else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };

    let list_res = match state
        .catalog
        .call(
            "session.input.attachment.list.v2",
            json!({
                "owner_id": owner_id,
                "session_id": session_uuid,
                "input_receipt_id": receipt_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "attachment catalog unavailable",
            );
        }
    };
    let Some(row) = list_res
        .get("attachments")
        .and_then(Value::as_array)
        .and_then(|arr| arr.get(idx))
    else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };

    let mime_type = str_field(row, "mime_type").unwrap_or("");
    let blob_rel = str_field(row, "blob_path").unwrap_or("");
    if str_field(row, "session_id") != Some(session_uuid.as_str())
        || !mime_type.starts_with("image/")
    {
        return json_err(StatusCode::NOT_FOUND, "not found");
    }

    let Some(blob_path) = find_existing_attachment_blob(&state.data_dir, blob_rel) else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };
    let bytes = match tokio::task::spawn_blocking(move || fs::read(blob_path))
        .await
        .ok()
        .and_then(Result::ok)
    {
        Some(b) => b,
        None => return json_err(StatusCode::NOT_FOUND, "not found"),
    };

    let (safe_ct, safety_headers) = media_safety_headers(Some(mime_type));
    let mut resp = (StatusCode::OK, bytes).into_response();
    if let Ok(hv) = HeaderValue::from_str(safe_ct) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    for (k, v) in safety_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(hn, hv);
        }
    }
    resp
}

/// `GET /api/agents/sessions/{session_id}/inputs/{input_id}/attachments/{attachment_id}/blob`
pub async fn fetch_attachment_blob_handler(
    State(state): State<AppState>,
    AxumPath((session_id, input_id, attachment_id)): AxumPath<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let session_uuid = match parse_uuid_404(&session_id) {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let input_uuid = match parse_uuid_404(&input_id) {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let attach_uuid = match parse_uuid_404(&attachment_id) {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };

    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let res = match state
        .catalog
        .call(
            "session.input.attachment.read.v2",
            json!({
                "owner_id": principal.owner_id,
                "session_id": session_uuid,
                "input_receipt_id": input_uuid,
                "attachment_id": attach_uuid,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                "attachment catalog unavailable",
            );
        }
    };

    let Some(row) = res.get("attachment").filter(|v| v.is_object()) else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };
    if str_field(row, "session_id") != Some(session_uuid.as_str()) {
        return json_err(StatusCode::NOT_FOUND, "not found");
    }

    let blob_rel = str_field(row, "blob_path").unwrap_or("");
    let mime_type = str_field(row, "mime_type").unwrap_or("application/octet-stream");
    let sha256 = str_field(row, "sha256").unwrap_or("");
    let byte_size = row.get("byte_size").and_then(Value::as_i64).unwrap_or(0);

    let Some(blob_path) = find_existing_attachment_blob(&state.data_dir, blob_rel) else {
        return json_err(StatusCode::NOT_FOUND, "not found");
    };
    let bytes = match tokio::task::spawn_blocking(move || fs::read(blob_path))
        .await
        .ok()
        .and_then(Result::ok)
    {
        Some(b) => b,
        None => return json_err(StatusCode::NOT_FOUND, "not found"),
    };

    let (served_mime, safety_headers) = media_safety_headers(Some(mime_type));
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(served_mime));
    for (k, v) in safety_headers {
        if let Ok(name) = HeaderName::from_bytes(k.as_bytes()) {
            resp.headers_mut().insert(name, HeaderValue::from_static(v));
        }
    }
    if let Ok(hv) = HeaderValue::from_str(sha256) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-attachment-sha256"), hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&byte_size.to_string()) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-attachment-bytes"), hv);
    }
    resp
}
