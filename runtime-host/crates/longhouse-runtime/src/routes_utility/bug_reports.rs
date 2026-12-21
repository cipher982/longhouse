//! Multipart bug report upload, manifest retrieval, and file fetch with
//! path-traversal guards.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::{json_err, peer_from_extensions};
use crate::object_store::sha256_hex;
use crate::routes_auth::{authenticate_user, reject_cross_origin_form_post};
use crate::routes_ingest::media_safety_headers;
use crate::AppState;

use super::config::{
    ALLOWED_REPORT_MIMES, MAX_REPORT_CONTEXT_BYTES, MAX_REPORT_DESCRIPTION_CHARS, MAX_REPORT_FILES,
    MAX_REPORT_FILE_BYTES, MAX_REPORT_MULTIPART_BODY_BYTES, MAX_REPORT_TOTAL_BYTES,
};
use super::{
    is_safe_report_filename, read_safe_regular_file_under, require_single_tenant_cfg,
    write_private_atomic,
};

// ---------------------------------------------------------------------------
// Section 2: Bug Report Routes (3)
// ---------------------------------------------------------------------------

pub(super) fn bug_report_root(state: &AppState) -> PathBuf {
    state
        .utility
        .config
        .bug_report_root_override
        .clone()
        .unwrap_or_else(|| state.data_dir.join("bug-reports"))
}

struct ReportUpload {
    #[allow(dead_code)]
    filename: String,
    mime_type: String,
    data: Vec<u8>,
}

struct ParsedReportForm {
    description: Option<String>,
    context_json: String,
    source_session_id: Option<String>,
    client_report_id: Option<String>,
    files: Vec<ReportUpload>,
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    for part in content_type.split(';').skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let b = v.trim().trim_matches('"').trim();
                if !b.is_empty() && b.len() <= 128 {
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

fn extract_disposition_param(header_val: &str, key: &str) -> Option<String> {
    for part in header_val.split(';').skip(1) {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn parse_report_multipart(content_type: &str, body: &[u8]) -> Result<ParsedReportForm, Response> {
    let Some(boundary) = extract_multipart_boundary(content_type) else {
        return Err(report_error(
            "invalid_multipart",
            "Expected multipart/form-data request with boundary.",
            StatusCode::BAD_REQUEST,
        ));
    };
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let Some(first_pos) = find_bytes(body, delim_bytes) else {
        return Err(report_error(
            "invalid_multipart",
            "Multipart boundary not found in body.",
            StatusCode::BAD_REQUEST,
        ));
    };

    let mut form = ParsedReportForm {
        description: None,
        context_json: "{}".to_string(),
        source_session_id: None,
        client_report_id: None,
        files: Vec::new(),
    };

    let mut cursor = first_pos + delim_bytes.len();
    let mut sections = 0usize;
    while cursor < body.len() {
        sections += 1;
        if sections > 32 {
            return Err(report_error(
                "invalid_multipart",
                "Too many multipart sections.",
                StatusCode::BAD_REQUEST,
            ));
        }
        if body[cursor..].starts_with(b"--") {
            break;
        }
        if body[cursor..].starts_with(b"\r\n") {
            cursor += 2;
        } else if body[cursor..].starts_with(b"\n") {
            cursor += 1;
        }
        let next_pos = find_bytes(&body[cursor..], delim_bytes).map(|o| cursor + o);
        let section_end = match next_pos {
            Some(p) => p,
            None => break,
        };
        let mut section = &body[cursor..section_end];
        if section.ends_with(b"\r\n") {
            section = &section[..section.len() - 2];
        } else if section.ends_with(b"\n") {
            section = &section[..section.len() - 1];
        }
        cursor = section_end + delim_bytes.len();

        let (hdr_bytes, data_bytes) = if let Some(sep) = find_bytes(section, b"\r\n\r\n") {
            (&section[..sep], &section[sep + 4..])
        } else if let Some(sep) = find_bytes(section, b"\n\n") {
            (&section[..sep], &section[sep + 2..])
        } else {
            continue;
        };

        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        let mut field_name: Option<String> = None;
        let mut filename: Option<String> = None;
        let mut part_ct = "application/octet-stream".to_string();
        for line in hdr_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v.trim();
                if kl == "content-disposition" {
                    field_name = extract_disposition_param(vt, "name");
                    filename = extract_disposition_param(vt, "filename");
                } else if kl == "content-type" {
                    part_ct = vt.to_string();
                }
            }
        }
        match field_name.as_deref() {
            Some("description") => {
                form.description = Some(String::from_utf8_lossy(data_bytes).into_owned());
            }
            Some("context_json") => {
                form.context_json = String::from_utf8_lossy(data_bytes).into_owned();
            }
            Some("source_session_id") => {
                let s = String::from_utf8_lossy(data_bytes).trim().to_string();
                if !s.is_empty() {
                    form.source_session_id = Some(s);
                }
            }
            Some("client_report_id") => {
                let s = String::from_utf8_lossy(data_bytes).trim().to_string();
                if !s.is_empty() {
                    form.client_report_id = Some(s);
                }
            }
            Some("files") => {
                if form.files.len() >= MAX_REPORT_FILES {
                    return Err(report_error(
                        "report_too_many_files",
                        &format!("Too many report images (maximum {MAX_REPORT_FILES})."),
                        StatusCode::BAD_REQUEST,
                    ));
                }
                if data_bytes.len() > MAX_REPORT_FILE_BYTES {
                    return Err(report_error(
                        "report_image_too_large",
                        "An attached image is too large.",
                        StatusCode::PAYLOAD_TOO_LARGE,
                    ));
                }
                form.files.push(ReportUpload {
                    filename: filename.unwrap_or_else(|| "image".to_string()),
                    mime_type: part_ct,
                    data: data_bytes.to_vec(),
                });
            }
            _ => {}
        }
    }
    Ok(form)
}

fn report_error(code: &str, message: &str, status: StatusCode) -> Response {
    (
        status,
        Json(json!({
            "detail": {
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response()
}

fn canonical_json_value(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let mut sorted: BTreeMap<String, Value> = BTreeMap::new();
            for (k, val) in map {
                sorted.insert(k.clone(), canonical_json_value(val));
            }
            let mut out = Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonical_json_value).collect()),
        other => other.clone(),
    }
}

fn compute_report_payload_sha256(
    description: &str,
    context_bytes: &[u8],
    source_session_id: Option<&str>,
    uploads: &[ReportUpload],
    include_source_session: bool,
) -> String {
    let mut hasher = Sha256::new();
    let mut feed = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_be_bytes());
        hasher.update(bytes);
    };
    feed(description.as_bytes());
    feed(context_bytes);
    if include_source_session {
        feed(source_session_id.unwrap_or("").as_bytes());
    }
    for u in uploads {
        let base_mime = u
            .mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        feed(base_mime.as_bytes());
        feed(&u.data);
    }
    format!("{:x}", hasher.finalize())
}

fn read_report_manifest_disk(state: &AppState, report_id: &str, owner_id: i64) -> Option<Value> {
    let canonical_id = Uuid::parse_str(report_id.trim())
        .ok()?
        .hyphenated()
        .to_string();
    let bytes =
        read_safe_regular_file_under(&bug_report_root(state), &[&canonical_id, "manifest.json"])?;
    let manifest: Value = serde_json::from_slice(&bytes).ok()?;
    let manifest_owner = manifest.get("owner_id").and_then(Value::as_i64)?;
    if manifest_owner != owner_id {
        return None;
    }
    Some(manifest)
}

/// `POST /api/reports`
pub(super) async fn upload_bug_report_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let peer = peer_from_extensions(req.extensions());
    let headers = req.headers().clone();
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) =
        reject_cross_origin_form_post(&headers, peer, &state.auth, &state.auth_runtime.config)
    {
        return resp;
    }

    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let body = match axum::body::to_bytes(req.into_body(), MAX_REPORT_MULTIPART_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return report_error(
                "report_too_large",
                "Bug report upload exceeds the maximum size.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
    };
    let form = match parse_report_multipart(ct, &body) {
        Ok(f) => f,
        Err(resp) => return resp,
    };

    let clean_desc = form.description.as_deref().unwrap_or("").trim().to_string();
    if clean_desc.is_empty() {
        return report_error(
            "report_description_required",
            "A bug description is required.",
            StatusCode::BAD_REQUEST,
        );
    }
    if clean_desc.chars().count() > MAX_REPORT_DESCRIPTION_CHARS {
        return report_error(
            "report_description_too_long",
            "The bug description is too long.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let parsed_ctx: Value =
        match serde_json::from_str::<Value>(if form.context_json.trim().is_empty() {
            "{}"
        } else {
            &form.context_json
        }) {
            Ok(v) if v.is_object() => canonical_json_value(&v),
            _ => {
                return report_error(
                    "report_context_invalid",
                    "The report context is invalid.",
                    StatusCode::BAD_REQUEST,
                );
            }
        };
    let context_bytes = serde_json::to_vec(&parsed_ctx).unwrap_or_else(|_| b"{}".to_vec());
    if context_bytes.len() > MAX_REPORT_CONTEXT_BYTES {
        return report_error(
            "report_context_too_large",
            "The report context is too large.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let normalized_source_session = if let Some(ref raw_sid) = form.source_session_id {
        match Uuid::parse_str(raw_sid) {
            Ok(u) => {
                let sid = u.hyphenated().to_string();
                let check = state
                    .catalog
                    .call(
                        "session.read.v2",
                        json!({"session_id": sid, "owner_id": caller.owner_id}),
                    )
                    .await;
                if let Ok(ref res) = check {
                    if res.get("found").and_then(Value::as_bool) == Some(false) {
                        return json_err(StatusCode::NOT_FOUND, "Session not found");
                    }
                }
                Some(sid)
            }
            Err(_) => return json_err(StatusCode::BAD_REQUEST, "invalid source_session_id"),
        }
    } else {
        None
    };

    let mut total_upload_bytes = 0usize;
    for upload in &form.files {
        let base_mime = upload
            .mime_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !ALLOWED_REPORT_MIMES.iter().any(|(m, _)| *m == base_mime) {
            return report_error(
                "report_unsupported_media",
                &format!("Unsupported report image type: {base_mime}."),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            );
        }
        if upload.data.is_empty() {
            return report_error(
                "report_image_empty",
                "An attached image is empty.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
        if upload.data.len() > MAX_REPORT_FILE_BYTES {
            return report_error(
                "report_image_too_large",
                "An attached image is too large.",
                StatusCode::PAYLOAD_TOO_LARGE,
            );
        }
        total_upload_bytes += upload.data.len();
    }
    if clean_desc.len() + context_bytes.len() + total_upload_bytes > MAX_REPORT_TOTAL_BYTES {
        return report_error(
            "report_too_large",
            "The bug report is too large.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }

    let report_id = match form.client_report_id {
        Some(ref cid) => match Uuid::parse_str(cid) {
            Ok(u) => u.hyphenated().to_string(),
            Err(_) => {
                return report_error(
                    "report_id_invalid",
                    "The report could not be identified.",
                    StatusCode::BAD_REQUEST,
                );
            }
        },
        None => Uuid::new_v4().hyphenated().to_string(),
    };

    let payload_sha256 = compute_report_payload_sha256(
        &clean_desc,
        &context_bytes,
        normalized_source_session.as_deref(),
        &form.files,
        true,
    );
    let legacy_sha256 = compute_report_payload_sha256(
        &clean_desc,
        &context_bytes,
        normalized_source_session.as_deref(),
        &form.files,
        false,
    );

    let root = bug_report_root(&state);
    if let Err(err) = fs::create_dir_all(&root) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed creating report directory: {err}"),
        );
    }
    let final_dir = root.join(&report_id);
    if final_dir.exists() {
        return replay_or_conflict_report(
            &state,
            &report_id,
            caller.owner_id,
            &payload_sha256,
            &legacy_sha256,
        );
    }

    // Reports share the workspace's storage ceiling with everything else it keeps.
    let report_bytes = (clean_desc.len() + context_bytes.len() + total_upload_bytes) as u64;
    let Ok(reservation) =
        state
            .ingest
            .budget
            .reserve(state.stored_bytes_ceiling, report_bytes, 0, false)
    else {
        return report_error(
            "report_storage_full",
            "This workspace is out of storage, so the report was not saved.",
            StatusCode::INSUFFICIENT_STORAGE,
        );
    };

    let created_at = Utc::now().to_rfc3339();
    let tmp_dir = root.join(format!(".{report_id}.{}", Uuid::new_v4().simple()));
    if let Err(err) = fs::create_dir_all(&tmp_dir) {
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed creating temporary report directory: {err}"),
        );
    }

    let mut files_meta = Vec::new();
    let write_all = (|| -> std::io::Result<()> {
        let desc_bytes = clean_desc.as_bytes();
        write_private_atomic(&tmp_dir.join("description.md"), desc_bytes)?;
        files_meta.push(json!({
            "name": "description.md",
            "mime_type": "text/markdown",
            "byte_size": desc_bytes.len(),
            "sha256": sha256_hex(desc_bytes),
            "kind": "description",
        }));
        write_private_atomic(&tmp_dir.join("context.json"), &context_bytes)?;
        files_meta.push(json!({
            "name": "context.json",
            "mime_type": "application/json",
            "byte_size": context_bytes.len(),
            "sha256": sha256_hex(&context_bytes),
            "kind": "context",
        }));
        for (i, upload) in form.files.iter().enumerate() {
            let base_mime = upload
                .mime_type
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let ext = ALLOWED_REPORT_MIMES
                .iter()
                .find(|(m, _)| *m == base_mime)
                .map(|(_, e)| *e)
                .unwrap_or("bin");
            let fname = format!("image-{i}.{ext}");
            write_private_atomic(&tmp_dir.join(&fname), &upload.data)?;
            files_meta.push(json!({
                "name": fname,
                "mime_type": base_mime,
                "byte_size": upload.data.len(),
                "sha256": sha256_hex(&upload.data),
                "kind": "image",
            }));
        }
        let manifest = json!({
            "schema_version": 1,
            "report_id": report_id,
            "owner_id": caller.owner_id,
            "created_at": created_at,
            "source_session_id": normalized_source_session,
            "payload_sha256": payload_sha256,
            "files": files_meta,
        });
        let mut manifest_bytes = serde_json::to_vec_pretty(&manifest).unwrap_or_default();
        manifest_bytes.push(b'\n');
        write_private_atomic(&tmp_dir.join("manifest.json"), &manifest_bytes)?;
        Ok(())
    })();

    if let Err(err) = write_all {
        let _ = fs::remove_dir_all(&tmp_dir);
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed writing bug report: {err}"),
        );
    }

    if let Err(_) = fs::rename(&tmp_dir, &final_dir) {
        let _ = fs::remove_dir_all(&tmp_dir);
        if final_dir.exists() {
            return replay_or_conflict_report(
                &state,
                &report_id,
                caller.owner_id,
                &payload_sha256,
                &legacy_sha256,
            );
        }
        return json_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed publishing bug report",
        );
    }
    if let Some(reservation) = reservation {
        reservation.commit(report_bytes, 0);
    }

    (
        StatusCode::OK,
        Json(json!({
            "report_id": report_id,
            "created_at": created_at,
            "source_session_id": normalized_source_session,
            "files": files_meta,
        })),
    )
        .into_response()
}

fn replay_or_conflict_report(
    state: &AppState,
    report_id: &str,
    owner_id: i64,
    payload_sha256: &str,
    legacy_sha256: &str,
) -> Response {
    let Some(manifest) = read_report_manifest_disk(state, report_id, owner_id) else {
        return report_error(
            "report_id_conflict",
            "The report could not be reused.",
            StatusCode::CONFLICT,
        );
    };
    let stored = manifest
        .get("payload_sha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !stored.is_empty() && stored != payload_sha256 && stored != legacy_sha256 {
        return report_error(
            "report_id_conflict",
            "This report id was already used for different evidence.",
            StatusCode::CONFLICT,
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "report_id": manifest.get("report_id"),
            "created_at": manifest.get("created_at"),
            "source_session_id": manifest.get("source_session_id"),
            "files": manifest.get("files").cloned().unwrap_or_else(|| json!([])),
        })),
    )
        .into_response()
}

/// `GET /api/agents/reports/{report_id}/manifest`
pub(super) async fn get_bug_report_manifest_handler(
    State(state): State<AppState>,
    AxumPath(report_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let principal = match verify_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Some(manifest) = read_report_manifest_disk(&state, &report_id, principal.owner_id) else {
        return json_err(StatusCode::NOT_FOUND, "report not found");
    };
    (StatusCode::OK, Json(manifest)).into_response()
}

/// `GET /api/agents/reports/{report_id}/files/{filename}`
pub(super) async fn get_bug_report_file_handler(
    State(state): State<AppState>,
    AxumPath((report_id, filename)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let principal = match verify_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !is_safe_report_filename(&filename) {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    }
    let Ok(canonical_id) = Uuid::parse_str(report_id.trim()).map(|u| u.hyphenated().to_string())
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    let Some(manifest) = read_report_manifest_disk(&state, &canonical_id, principal.owner_id)
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    let Some(entry) = manifest
        .get("files")
        .and_then(Value::as_array)
        .and_then(|files| {
            files
                .iter()
                .find(|item| item.get("name").and_then(Value::as_str) == Some(filename.as_str()))
        })
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };

    let expected_size = entry.get("byte_size").and_then(Value::as_u64);
    let Some(bytes) =
        read_safe_regular_file_under(&bug_report_root(&state), &[&canonical_id, &filename])
    else {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    };
    if expected_size != Some(bytes.len() as u64) {
        return json_err(StatusCode::NOT_FOUND, "report file not found");
    }

    let (served_mime, safety_headers) =
        media_safety_headers(entry.get("mime_type").and_then(Value::as_str));
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(served_mime));
    for (k, v) in safety_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.to_ascii_lowercase().as_bytes()),
            HeaderValue::from_str(v),
        ) {
            h.insert(hn, hv);
        }
    }
    if !h.contains_key(header::CONTENT_DISPOSITION) {
        if let Ok(v) = HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
            h.insert(header::CONTENT_DISPOSITION, v);
        }
    }
    resp
}
