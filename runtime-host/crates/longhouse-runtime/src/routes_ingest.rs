//! Wave 3C native Rust ingest, media, native-state, and ingest-health HTTP routes:
//! - `POST /api/agents/storage/v2/envelopes`
//! - `POST /api/agents/storage/v2/media/claims`
//! - `HEAD /api/agents/storage/v2/media/{media_hash}`
//! - `PUT  /api/agents/storage/v2/media/{media_hash}`
//! - `GET  /api/agents/storage/v2/media/{media_hash}/blob`
//! - `HEAD /api/media/{sha256}`
//! - `GET  /api/media/{sha256}/blob`
//! - `GET  /api/agents/storage/v2/sessions`
//! - `GET  /api/agents/storage/v2/sessions/{session_id}/events`
//! - `GET  /api/agents/storage/v2/sessions/{session_id}/raw`
//! - `GET  /api/agents/storage/v2/sessions/{session_id}/native-state`
//! - `PUT  /api/agents/storage/v2/sessions/{session_id}/native-state`
//! - `GET  /api/agents/ingest-health`
//!
//! Media rules these routes hold:
//! - `sha256` is the only integrity authority. MIME type, width, height and
//!   filename are advisory: a sha256 match is success even when providers
//!   disagree on MIME, and 409 is reserved for bytes that hash differently from
//!   the claimed hash.
//! - Upload is idempotent and claim-first: `media/claims` answers needed vs
//!   present without parsing transcript JSON or opening raw objects, and after a
//!   `PUT` timeout the retry claims again before resending bytes.
//! - `pending`, `missing`, `failed` and `oversize` belong to a reference or
//!   repair item, never to the deduped object row: one blob can be present for
//!   one session and failed for another.
//! - A sha256 is not a bearer capability. Reads require the caller to see at
//!   least one session that references the blob (owner-scoped manifest read),
//!   and dedupe is tenant-scoped.
//! - Media is not a third data plane: it rides the existing storage and shipper
//!   lanes and their backoff, with no independent retry loop that could fight
//!   transcript repair, and no object-store requirement for self-host. Thumbnails
//!   are derived cache; OCR and captions are downstream enrichment.
//! - The live transcript does not wait for media upload once a valid hash and
//!   ref exist, and a media upload timeout never forces transcript replay.
//!
//! Architectural invariants:
//! - Zero process-global mutable tenant state and zero `std::env::var` inside handlers.
//! - Per-tenant bounded concurrency semaphores and bounded known-epoch cache live on
//!   [`IngestRuntimeState`] (embedded on [`AppState`]).
//! - Host-wide `NormalizerPool` lives on `state.host.normalizer`.
//! - Every object-store operation uses `ImmutableObjectStore::new(state.objects_root.clone())`.
//! - Strict owner scoping on every route (fail closed on 401/403/404).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, head, post};
use axum::{Json, Router};
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures_util::StreamExt;
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

use longhouse_catalog_core::envelope::{hex_lower, is_valid_storage_provider};
use longhouse_catalog_core::render_projection::{
    later_batch_closes, storage_projectors_for_provider, MAX_OPEN_CALLS,
    SEMANTIC_PROJECTION_VERSION,
};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::title::sanitize_timeline_title;
use longhouse_catalog_core::validation::{is_canonical_uuid, is_lower_sha256};

use crate::agent_auth::{verify_agents_caller, AgentAuthError, AgentPrincipal};
use crate::catalog_backend::CatalogBackendError;
use crate::object_store::{
    decode_envelope_wire, encode_raw_object_payload, encode_render_object_payload,
    DecodedEnvelopeWire, EnvelopeRecord, ImmutableObjectStore, ObjectStoreError, SealedObject,
};
use crate::routes_auth::{authenticate_user, constant_time_eq};
use crate::shape_canary::{observe_envelope, ShapeCanary};
use crate::transcript_render::{
    call_text, decode_raw_export_cursor_token, decode_render_detail_cursor_token, is_tool_start,
    project_render_events_page, raw_export_cursor_token, PageCut, read_raw_object, read_render_object,
    semantic_event_included, sha256_hex_bytes, DecodedRenderObject,
    ObjectReadError, RawExportCursor, RenderDetailCursor, RenderObjectSpec, RenderRecord,
};
use crate::AppState;
mod quota;

// ---------------------------------------------------------------------------
// Wire & storage bounds (matching `server/zerg/routers/agents_storage_v2.py`)
// ---------------------------------------------------------------------------

pub const MAX_WIRE_BODY_BYTES: usize = 48 * 1024 * 1024;
pub const MAX_RECORDS: usize = 10_000;
pub const MAX_MEDIA_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_MEDIA_CLAIMS: usize = 512;
pub const MAX_MEDIA_REFS: usize = 1_000;
pub const MAX_RENDER_COMPRESSED_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_RAW_COMPRESSED_BYTES: usize = 40 * 1024 * 1024;
pub const MAX_RAW_EXPORT_PAGE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_NATIVE_STATE_COMPRESSED_BYTES: usize = 96 * 1024 * 1024;
pub const NATIVE_STATE_CACHE_BUDGET_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

const RENDER_MANIFEST_LIMIT: usize = 1_000;
const MAX_AGGREGATE_RENDER_EVENTS: usize = 250_000;
const MAX_AGGREGATE_RENDER_BYTES: usize = 64 * 1024 * 1024;

const DEFAULT_LIVE_INGEST_CONCURRENCY: usize = 16;
const DEFAULT_REPAIR_INGEST_CONCURRENCY: usize = 4;
const INGEST_PERMIT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
const INLINE_NORMALIZER_TIMEOUT: Duration = Duration::from_secs(10);
const KNOWN_EPOCHS_MAX_ENTRIES: usize = 4_096;

const DEFAULT_INGEST_STALE_THRESHOLD_HOURS: f64 = 4.0;
const DEFAULT_DEVICE_ONLINE_THRESHOLD_MINUTES: i64 = 15;

const CAPTURE_WITNESS_KIND: &str = "capture.witness";
const INTERACTION_PROVIDER_NOTIFICATION: &str = "provider_notification";
const INTERACTION_PROVIDER_REASONING: &str = "provider_reasoning";
const INTERACTION_PROVIDER_SYSTEM: &str = "provider_system";
const INTERACTION_COMPACTION_BOUNDARY: &str = "compaction_boundary";
const MEDIA_URL_TOKEN_VERSION: &str = "1";

const TITLE_SOURCE_MAX_CHARS: usize = 6_000;
const TITLE_SOURCE_SIDE_CHARS: usize = 3_000;
const TITLE_SOURCE_GAP: &str = "\n[…]\n";
const PREVIEW_MAX_CHARS: usize = 500;
const OPEN_CALL_ID_CHARS: usize = 255;
const OPEN_CALL_TOOL_CHARS: usize = 255;
const OPEN_CALL_INTENT_CHARS: usize = 160;

/// Strict CSP keeping served transcript media inert if opened directly.
pub const MEDIA_CONTENT_SECURITY_POLICY: &str =
    "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox";

const ALLOWED_MEDIA_MIME_TYPES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];
const SUPPORTED_NATIVE_STATE_PROVIDERS: &[&str] = &["antigravity"];

// ---------------------------------------------------------------------------
// Per-tenant ingest runtime state (zero global mutable statics)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct KnownEpochCache {
    order: VecDeque<String>,
    entries: HashMap<String, Option<u64>>,
}

impl KnownEpochCache {
    fn contains(&mut self, epoch: &str) -> bool {
        if self.entries.contains_key(epoch) {
            self.touch(epoch);
            true
        } else {
            false
        }
    }

    fn continues_last_commit(&self, epoch: &str, range_start: u64) -> bool {
        self.entries
            .get(epoch)
            .and_then(|v| *v)
            .is_some_and(|end| end == range_start)
    }

    fn remember(&mut self, epoch: &str, committed_end: Option<u64>) {
        let merged_end = match (self.entries.get(epoch).copied().flatten(), committed_end) {
            (Some(prev), Some(next)) => Some(prev.max(next)),
            (Some(prev), None) => Some(prev),
            (None, next) => next,
        };
        if self.entries.contains_key(epoch) {
            self.entries.insert(epoch.to_string(), merged_end);
            self.touch(epoch);
            return;
        }
        while self.entries.len() >= KNOWN_EPOCHS_MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.entries.insert(epoch.to_string(), merged_end);
        self.order.push_back(epoch.to_string());
    }

    fn touch(&mut self, epoch: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == epoch) {
            if let Some(k) = self.order.remove(pos) {
                self.order.push_back(k);
            }
        }
    }
}

/// Per-tenant bounded concurrency and configuration state for ingest routes.
///
/// Embedded on [`AppState`] inside [`crate::context::TenantContext`] so each tenant
/// has isolated permits, epoch caches, and thresholds with zero process-global state.
#[derive(Debug)]
pub struct IngestRuntimeState {
    pub(crate) budget: quota::Budget,
    pub archive_tenant_id: String,
    pub ingest_stale_threshold_hours: f64,
    pub device_online_threshold_minutes: i64,
    live_permits: Arc<Semaphore>,
    repair_permits: Arc<Semaphore>,
    known_epochs: Mutex<KnownEpochCache>,
    pub shape_canary: ShapeCanary,
}

impl Default for IngestRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

impl IngestRuntimeState {
    pub fn new() -> Self {
        Self::with_config(
            "default".to_string(),
            DEFAULT_LIVE_INGEST_CONCURRENCY,
            DEFAULT_REPAIR_INGEST_CONCURRENCY,
            DEFAULT_INGEST_STALE_THRESHOLD_HOURS,
            DEFAULT_DEVICE_ONLINE_THRESHOLD_MINUTES,
        )
    }

    pub fn with_tenant_id(archive_tenant_id: String) -> Self {
        Self::with_config(
            archive_tenant_id,
            DEFAULT_LIVE_INGEST_CONCURRENCY,
            DEFAULT_REPAIR_INGEST_CONCURRENCY,
            DEFAULT_INGEST_STALE_THRESHOLD_HOURS,
            DEFAULT_DEVICE_ONLINE_THRESHOLD_MINUTES,
        )
    }

    pub fn with_config(
        archive_tenant_id: String,
        live_concurrency: usize,
        repair_concurrency: usize,
        ingest_stale_threshold_hours: f64,
        device_online_threshold_minutes: i64,
    ) -> Self {
        let tenant = if archive_tenant_id.trim().is_empty() {
            "default".to_string()
        } else {
            archive_tenant_id
        };
        Self {
            archive_tenant_id: tenant,
            ingest_stale_threshold_hours: ingest_stale_threshold_hours.max(0.0),
            device_online_threshold_minutes: device_online_threshold_minutes.max(1),
            live_permits: Arc::new(Semaphore::new(live_concurrency.max(1))),
            repair_permits: Arc::new(Semaphore::new(repair_concurrency.max(1))),
            budget: quota::Budget::default(),
            known_epochs: Mutex::new(KnownEpochCache::default()),
            shape_canary: ShapeCanary::default(),
        }
    }

    async fn acquire_lane_permit(&self, lane: &str) -> Result<OwnedSemaphorePermit, ()> {
        let sem = if lane == "repair" {
            Arc::clone(&self.repair_permits)
        } else {
            Arc::clone(&self.live_permits)
        };
        match tokio::time::timeout(INGEST_PERMIT_ACQUIRE_TIMEOUT, sem.acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            _ => Err(()),
        }
    }

    fn epoch_is_known(&self, source_epoch: &str) -> bool {
        self.known_epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(source_epoch)
    }

    fn continues_last_commit(&self, source_epoch: &str, range_start: u64) -> bool {
        self.known_epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .continues_last_commit(source_epoch, range_start)
    }

    fn remember_source_epoch(&self, source_epoch: &str, committed_end: Option<u64>) {
        self.known_epochs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(source_epoch, committed_end);
    }
}

// ---------------------------------------------------------------------------
// Router registration (13 routes; zero duplicates with `routes_storage.rs`)
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/api/agents/storage/v2/envelopes",
            post(commit_storage_v2_envelope_handler).layer(axum::extract::DefaultBodyLimit::max(
                MAX_WIRE_BODY_BYTES + 64 * 1024,
            )),
        )
        .route(
            "/api/agents/storage/v2/media/claims",
            post(claim_storage_v2_media_handler).layer(axum::extract::DefaultBodyLimit::max(
                MAX_WIRE_BODY_BYTES + 64 * 1024,
            )),
        )
        .route(
            "/api/agents/storage/v2/media/{media_hash}",
            head(head_storage_v2_media_handler)
                .put(put_storage_v2_media_handler)
                .layer(axum::extract::DefaultBodyLimit::max(
                    MAX_MEDIA_BYTES + 64 * 1024,
                )),
        )
        .route(
            "/api/agents/storage/v2/media/{media_hash}/blob",
            get(get_storage_v2_media_blob_handler),
        )
        .route("/api/media/{sha256}", head(head_browser_media_handler))
        .route(
            "/api/media/{sha256}/blob",
            get(get_browser_media_blob_handler),
        )
        .route(
            "/api/agents/storage/v2/sessions",
            get(list_storage_v2_sessions_handler),
        )
        .route(
            "/api/agents/storage/v2/sessions/{session_id}/events",
            get(read_storage_v2_session_events_handler),
        )
        .route(
            "/api/agents/storage/v2/sessions/{session_id}/raw",
            get(read_storage_v2_session_raw_handler),
        )
        .route(
            "/api/agents/storage/v2/sessions/{session_id}/native-state",
            get(get_storage_v2_session_native_state_handler)
                .put(put_storage_v2_session_native_state_handler)
                .layer(axum::extract::DefaultBodyLimit::max(
                    MAX_NATIVE_STATE_COMPRESSED_BYTES + 64 * 1024,
                )),
        )
        .route("/api/agents/ingest-health", get(get_ingest_health_handler))
}

// ---------------------------------------------------------------------------
// Shared error, auth, validation, and header helpers
// ---------------------------------------------------------------------------

fn storage_error(status: StatusCode, code: &str, message: &str) -> Response {
    storage_error_with(status, code, message, json!({}), &[])
}

fn storage_error_with(
    status: StatusCode,
    code: &str,
    message: &str,
    details: Value,
    extra_headers: &[(&str, String)],
) -> Response {
    let body = Json(json!({
        "detail": {
            "code": code,
            "message": message,
            "details": details,
        }
    }));
    let mut resp = (status, body).into_response();
    let mut has_retry_after = false;
    for (k, v) in extra_headers {
        if k.eq_ignore_ascii_case("retry-after") {
            has_retry_after = true;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, val);
        }
    }
    if !has_retry_after
        && status == StatusCode::SERVICE_UNAVAILABLE
        && matches!(code, "catalog_unavailable" | "storage_lane_busy")
    {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

fn map_catalog_error(err: &CatalogBackendError) -> Response {
    let status = match err.code.as_str() {
        "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
        "source_epoch_conflict" | "media_unavailable" | "conflict" => StatusCode::CONFLICT,
        "session_deleted" => StatusCode::GONE,
        "not_found" => StatusCode::NOT_FOUND,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    let details = err.details.clone().unwrap_or_else(|| json!({}));
    if err.code == "resource_exhausted" && err.retryable {
        return storage_error_with(
            StatusCode::SERVICE_UNAVAILABLE,
            &err.code,
            &err.message,
            details,
            &[
                (
                    "X-Longhouse-Storage-Backpressure",
                    "storage_lane_busy".to_string(),
                ),
                ("X-Longhouse-Storage-Lane", "catalog".to_string()),
                ("Retry-After", "1".to_string()),
            ],
        );
    }
    storage_error_with(status, &err.code, &err.message, details, &[])
}

fn canonical_text(raw: &str, field: &str, max_bytes: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("{field} must be a non-empty string"));
    }
    if raw.len() > max_bytes {
        return Err(format!("{field} exceeds {max_bytes} UTF-8 bytes"));
    }
    if raw.chars().any(|c| (c as u32) < 32 || (c as u32) == 127) {
        return Err(format!("{field} contains control characters"));
    }
    Ok(raw.to_string())
}

fn bounded_text(raw: &str, field: &str, max_bytes: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("{field} must be a non-empty string"));
    }
    if raw.len() > max_bytes {
        return Err(format!("{field} exceeds {max_bytes} UTF-8 bytes"));
    }
    Ok(raw.to_string())
}

pub fn is_valid_media_hash(value: &str) -> bool {
    is_lower_sha256(value)
}

pub fn allowed_media_mime_type(value: Option<&str>) -> Option<&'static str> {
    let raw = value?;
    let base = raw.split(';').next()?.trim().to_ascii_lowercase();
    ALLOWED_MEDIA_MIME_TYPES
        .iter()
        .copied()
        .find(|allowed| *allowed == base.as_str())
}

/// Sanitize a stored media MIME type and return `(served_content_type, extra_safety_headers)`.
pub fn media_safety_headers(
    mime_type: Option<&str>,
) -> (&'static str, Vec<(&'static str, &'static str)>) {
    let mut headers = vec![
        ("X-Content-Type-Options", "nosniff"),
        ("Content-Security-Policy", MEDIA_CONTENT_SECURITY_POLICY),
    ];
    match allowed_media_mime_type(mime_type) {
        Some(served) => (served, headers),
        None => {
            headers.push(("Content-Disposition", "attachment"));
            ("application/octet-stream", headers)
        }
    }
}

fn media_object_relative_path(media_hash: &str) -> String {
    format!(
        "media/v2/sha256/{}/{}/{}.bin",
        &media_hash[..2],
        &media_hash[2..4],
        media_hash
    )
}

fn media_blob_response(
    media_hash: &str,
    mime_type: Option<&str>,
    byte_size: usize,
    content: Option<Vec<u8>>,
) -> Response {
    let (served_mime, safety) = media_safety_headers(mime_type);
    let body = match content {
        Some(bytes) => Body::from(bytes),
        None => Body::empty(),
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(served_mime));
    if let Ok(v) = HeaderValue::from_str(&byte_size.to_string()) {
        headers.insert(header::CONTENT_LENGTH, v);
    }
    if let Ok(v) = HeaderValue::from_str(media_hash) {
        headers.insert(HeaderName::from_static("x-media-sha256"), v);
    }
    if let Ok(v) = HeaderValue::from_str(&format!("\"{media_hash}\"")) {
        headers.insert(header::ETAG, v);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=31536000, immutable"),
    );
    for (k, v) in safety {
        headers.insert(
            HeaderName::from_bytes(k.as_bytes()).expect("valid static header name"),
            HeaderValue::from_static(v),
        );
    }
    resp
}

fn parse_storage_lane(headers: &HeaderMap) -> Result<&'static str, Response> {
    let raw = headers
        .get("x-longhouse-storage-lane")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match raw.as_str() {
        "live" => Ok("live"),
        "repair" => Ok("repair"),
        _ => Err(storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_lane",
            "X-Longhouse-Storage-Lane must be live or repair.",
        )),
    }
}

fn parse_content_encoding(headers: &HeaderMap, allow_zstd: bool) -> Result<&'static str, Response> {
    let raw = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    match raw.as_str() {
        "" | "identity" => Ok("identity"),
        "zstd" if allow_zstd => Ok("zstd"),
        _ => {
            let msg = if allow_zstd {
                "Storage v2 accepts zstd, identity envelope bodies."
            } else {
                "Storage v2 media accepts identity encoding only."
            };
            Err(storage_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_content_encoding",
                msg,
            ))
        }
    }
}

async fn read_bounded_body(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
    too_large_code: &str,
    too_large_msg: &str,
) -> Result<Vec<u8>, Response> {
    if let Some(cl_hdr) = headers.get(header::CONTENT_LENGTH) {
        let parsed = cl_hdr
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i64>().ok())
            .ok_or_else(|| {
                storage_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_content_length",
                    "Content-Length is invalid.",
                )
            })?;
        if parsed < 0 || (parsed as usize) > max_bytes {
            return Err(storage_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                too_large_code,
                too_large_msg,
            ));
        }
    }
    let mut stream = body.into_data_stream();
    let mut buf = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|_| {
            storage_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "Failed to read request body.",
            )
        })?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(storage_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                too_large_code,
                too_large_msg,
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn decompress_zstd_bounded_wire(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, Response> {
    let mut decoder = zstd::stream::read::Decoder::new(input).map_err(|_| {
        storage_error(
            StatusCode::BAD_REQUEST,
            "invalid_content_encoding",
            "Storage-v2 body is not valid zstd.",
        )
    })?;
    decoder
        .window_log_max(crate::object_store::ZSTD_MAX_WINDOW_LOG)
        .map_err(|_| {
            storage_error(
                StatusCode::BAD_REQUEST,
                "invalid_content_encoding",
                "Storage-v2 body is not valid zstd.",
            )
        })?;
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        match std::io::Read::read(&mut decoder, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(storage_error(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "storage_envelope_too_large",
                        &format!("Storage-v2 envelope decodes past {max_bytes} bytes."),
                    ));
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => {
                return Err(storage_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_content_encoding",
                    "Storage-v2 body is not valid zstd.",
                ));
            }
        }
    }
    Ok(out)
}

/// Verify an owner-scoped signed media URL token (`?mt=...`).
///
/// For header-less fetches (an image inside a document, or a client that has a
/// bearer token but no cookie). The token is an HMAC over owner id, one subject
/// (the media sha256 here) and a 24 h expiry bucket, so a re-render is a cache
/// hit. It authorizes that one blob for that one owner; a bad or expired token
/// falls back to ambient credentials in `authorize_media_caller` and never
/// grants anything.
pub fn parse_media_url_token(
    token: &str,
    sha256: &str,
    jwt_secret: &str,
    now_epoch_secs: i64,
) -> Option<i64> {
    let secret = jwt_secret.trim();
    if token.is_empty() || secret.is_empty() {
        return None;
    }
    let (payload_b64, sig_b64) = token.split_once('.')?;
    if payload_b64.is_empty() || sig_b64.is_empty() {
        return None;
    }
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let payload_str = std::str::from_utf8(&payload_bytes).ok()?;
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let tag = hmac::sign(&key, payload_str.as_bytes());
    let expected_sig = URL_SAFE_NO_PAD.encode(tag.as_ref());
    if !constant_time_eq(sig_b64.as_bytes(), expected_sig.as_bytes()) {
        return None;
    }
    let mut parts = payload_str.splitn(4, '.');
    let version = parts.next()?;
    let raw_owner_id = parts.next()?;
    let raw_expires = parts.next()?;
    let bound_hash = parts.next()?;
    if version != MEDIA_URL_TOKEN_VERSION {
        return None;
    }
    let owner_id: i64 = raw_owner_id.parse().ok()?;
    let expires_at: i64 = raw_expires.parse().ok()?;
    if owner_id <= 0 {
        return None;
    }
    if bound_hash != sha256.trim().to_ascii_lowercase() {
        return None;
    }
    if now_epoch_secs >= expires_at {
        return None;
    }
    Some(owner_id)
}

enum MediaAuthResult {
    Owner(i64),
    Http(Response),
}

async fn authorize_media_caller(
    headers: &HeaderMap,
    sha256: &str,
    mt: Option<&str>,
    state: &AppState,
) -> MediaAuthResult {
    // 1. Signed media URL token bound to this exact sha256.
    if let Some(tok) = mt.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(secret) = state.auth.jwt_secret.as_deref() {
            if let Some(owner_id) =
                parse_media_url_token(tok, sha256, secret, Utc::now().timestamp())
            {
                return MediaAuthResult::Owner(owner_id);
            }
        }
    }

    // 2. Ambient browser or device credential (cookie, Bearer JWT, Bearer zdt_, X-Agents-Token, or auth_disabled).
    if state.auth.auth_disabled {
        return MediaAuthResult::Owner(state.auth.default_owner_id);
    }

    // If X-Agents-Token is provided, resolve directly through agent auth.
    if headers.contains_key("x-agents-token") {
        return match verify_agents_caller(headers, state).await {
            Ok(principal) => MediaAuthResult::Owner(principal.owner_id),
            Err(AgentAuthError::Http(code, body)) => {
                MediaAuthResult::Http((code, Json(body)).into_response())
            }
        };
    }

    match authenticate_user(headers, state).await {
        Ok(caller) => MediaAuthResult::Owner(caller.owner_id),
        Err(resp) => MediaAuthResult::Http(resp),
    }
}

// ---------------------------------------------------------------------------
// 1. POST /api/agents/storage/v2/envelopes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedEnvelope {
    header: Value,
    records: Vec<EnvelopeRecord>,
    tenant_id: String,
    machine_id: String,
    session_id: Uuid,
    provider: String,
    opaque_source_id: String,
    source_epoch: Uuid,
    predecessor_source_epoch: Option<Uuid>,
    opened_at: DateTime<Utc>,
    range_kind: String,
    range_start: u64,
    range_end: u64,
    provenance_kind: String,
    expected_envelope_id: String,
    session_facts: Map<String, Value>,
    media_refs: Vec<Value>,
    provider_facts: Vec<Value>,
    render_spec: Option<RenderObjectSpec>,
}

fn resolve_envelope_machine_id(
    principal: &AgentPrincipal,
    payload: &Map<String, Value>,
) -> Result<String, Response> {
    let raw = match principal.device_id.as_deref() {
        Some(dev) => Some(dev),
        None => payload.get("machine_id").and_then(Value::as_str),
    };
    let Some(s) = raw else {
        return Err(storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_envelope",
            "machine_id must be a non-empty string",
        ));
    };
    canonical_text(s, "machine_id", 255)
        .map_err(|msg| storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_envelope", &msg))
}

fn parse_utc_rfc3339(val: Option<&Value>, field: &str) -> Result<DateTime<Utc>, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be an RFC3339 timestamp"));
    };
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|_| format!("{field} must be an RFC3339 timestamp with timezone"))
}

fn parse_session_facts_wire(val: Option<&Value>) -> Result<Map<String, Value>, String> {
    const REQUIRED: &[&str] = &[
        "environment",
        "project",
        "cwd",
        "git_repo",
        "git_branch",
        "started_at",
        "last_activity_at",
        "ended_at",
        "origin_kind",
        "hidden_from_default_timeline",
        "launch_actor",
        "launch_surface",
    ];
    const OPTIONAL: &[&str] = &[
        "provider_session_id",
        "provider_version",
        "is_subagent",
        "parent_provider_session_id",
        "parent_tool_call_id",
        "workflow_run_id",
        "parent_longhouse_session_id",
    ];
    let Some(obj) = val.and_then(Value::as_object) else {
        return Err("session fields do not match protocol v2".to_string());
    };
    if !REQUIRED.iter().all(|k| obj.contains_key(*k))
        || !obj
            .keys()
            .all(|k| REQUIRED.contains(&k.as_str()) || OPTIONAL.contains(&k.as_str()))
    {
        return Err("session fields do not match protocol v2".to_string());
    }
    let mut out = obj.clone();
    out.entry("is_subagent".to_string())
        .or_insert(Value::Bool(false));
    for k in OPTIONAL {
        out.entry((*k).to_string()).or_insert(Value::Null);
    }
    let pv = out
        .get("provider_version")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(|s| Value::String(s.to_string()))
        .unwrap_or(Value::Null);
    out.insert("provider_version".to_string(), pv);

    let env_s = out
        .get("environment")
        .and_then(Value::as_str)
        .ok_or_else(|| "session.environment must be a non-empty string".to_string())?;
    let env_s = canonical_text(env_s, "session.environment", 32)?;
    out.insert("environment".to_string(), Value::String(env_s));

    for (field, max_b) in [
        ("project", 255usize),
        ("cwd", 4_096),
        ("git_repo", 500),
        ("git_branch", 255),
    ] {
        if let Some(v) = out.get(field) {
            if !v.is_null() {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("session.{field} must be a non-empty string"))?;
                let s = bounded_text(s, &format!("session.{field}"), max_b)?;
                out.insert(field.to_string(), Value::String(s));
            }
        }
    }
    for (field, max_b) in [
        ("origin_kind", 64usize),
        ("launch_actor", 32),
        ("launch_surface", 32),
        ("provider_session_id", 255),
        ("parent_provider_session_id", 255),
        ("parent_tool_call_id", 255),
        ("workflow_run_id", 255),
        ("parent_longhouse_session_id", 64),
    ] {
        if let Some(v) = out.get(field) {
            if !v.is_null() {
                let s = v
                    .as_str()
                    .ok_or_else(|| format!("session.{field} must be a non-empty string"))?;
                let s = canonical_text(s, &format!("session.{field}"), max_b)?;
                out.insert(field.to_string(), Value::String(s));
            }
        }
    }

    let started_at = parse_utc_rfc3339(out.get("started_at"), "session.started_at")?;
    let last_activity_at =
        parse_utc_rfc3339(out.get("last_activity_at"), "session.last_activity_at")?;
    let ended_at = match out.get("ended_at") {
        Some(Value::Null) | None => None,
        Some(v) => Some(parse_utc_rfc3339(Some(v), "session.ended_at")?),
    };
    if last_activity_at < started_at {
        return Err("session.last_activity_at cannot precede session.started_at".to_string());
    }
    if let Some(ea) = ended_at {
        if ea < started_at {
            return Err("session.ended_at cannot precede session.started_at".to_string());
        }
    }
    for field in ["hidden_from_default_timeline", "is_subagent"] {
        if !out.get(field).is_some_and(Value::is_boolean) {
            return Err(format!("session.{field} must be a boolean"));
        }
    }
    out.insert(
        "started_at".to_string(),
        Value::String(started_at.to_rfc3339()),
    );
    out.insert(
        "last_activity_at".to_string(),
        Value::String(last_activity_at.to_rfc3339()),
    );
    out.insert(
        "ended_at".to_string(),
        match ended_at {
            Some(dt) => Value::String(dt.to_rfc3339()),
            None => Value::Null,
        },
    );
    Ok(out)
}

fn parse_media_refs_wire(
    val: Option<&Value>,
    range_start: u64,
    range_end: u64,
) -> Result<Vec<Value>, String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Err(format!(
            "media must contain at most {MAX_MEDIA_REFS} references"
        ));
    };
    if arr.len() > MAX_MEDIA_REFS {
        return Err(format!(
            "media must contain at most {MAX_MEDIA_REFS} references"
        ));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen: HashSet<(String, u64, String)> = HashSet::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err("each media reference has invalid fields".to_string());
        };
        if obj.len() != 4
            || !["sha256", "source_position", "ref_key", "availability"]
                .iter()
                .all(|k| obj.contains_key(*k))
        {
            return Err("each media reference has invalid fields".to_string());
        }
        let media_hash = obj
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| is_lower_sha256(s))
            .ok_or_else(|| "media.sha256 must be lowercase SHA-256 hex".to_string())?
            .to_string();
        let pos_val = obj.get("source_position").unwrap();
        if pos_val.is_boolean() {
            return Err("media.source_position is outside the raw envelope".to_string());
        }
        let pos = pos_val
            .as_u64()
            .filter(|&p| p >= range_start && p < range_end)
            .ok_or_else(|| "media.source_position is outside the raw envelope".to_string())?;
        let ref_key = obj
            .get("ref_key")
            .and_then(Value::as_str)
            .ok_or_else(|| "media.ref_key must be a non-empty string".to_string())?;
        let ref_key = canonical_text(ref_key, "media.ref_key", 255)?;
        let availability = obj
            .get("availability")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "available" | "missing"))
            .ok_or_else(|| "media.availability must be available or missing".to_string())?
            .to_string();
        if !seen.insert((media_hash.clone(), pos, ref_key.clone())) {
            return Err("media references must not contain duplicates".to_string());
        }
        out.push(json!({
            "media_hash": media_hash,
            "source_position": pos,
            "ref_key": ref_key,
            "availability": availability,
        }));
    }
    Ok(out)
}

fn parse_provider_facts_wire(val: Option<&Value>, range_start: u64, range_end: u64) -> Vec<Value> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut facts = Vec::new();
    for item in arr.iter().take(1_000) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.len() != 4
            || !["kind", "at", "source_position", "payload"]
                .iter()
                .all(|k| obj.contains_key(*k))
        {
            continue;
        }
        let Some(kind) = obj
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let pos_val = obj.get("source_position").unwrap();
        if pos_val.is_boolean() {
            continue;
        }
        let Some(pos) = pos_val
            .as_u64()
            .filter(|&p| p >= range_start && p < range_end)
        else {
            continue;
        };
        let Ok(at) = parse_utc_rfc3339(obj.get("at"), "fact at") else {
            continue;
        };
        let Some(payload) = obj.get("payload").filter(|v| v.is_object()) else {
            continue;
        };
        facts.push(json!({
            "kind": kind,
            "at": at.to_rfc3339(),
            "source_position": pos,
            "payload": payload,
        }));
    }
    facts
}

fn parse_render_records_from_json(
    raw_records: &[Value],
    range_start: u64,
    range_end: u64,
    raw_record_count: usize,
) -> Result<Vec<RenderRecord>, String> {
    if raw_records.len() > MAX_RECORDS {
        return Err(format!(
            "render.records must contain at most {MAX_RECORDS} items"
        ));
    }
    let mut out = Vec::with_capacity(raw_records.len());
    for item in raw_records {
        let Some(obj) = item.as_object() else {
            return Err("each render record has invalid fields".to_string());
        };
        let event_id = obj
            .get("event_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 255)
            .ok_or_else(|| "render event_id must contain 1 to 255 UTF-8 bytes".to_string())?
            .to_string();
        let order_time_us = obj
            .get("order_time_us")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_i64)
            .ok_or_else(|| "render record order_time_us must be an integer".to_string())?;
        let source_position = obj
            .get("source_position")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .filter(|&p| p >= range_start && p < range_end)
            .ok_or_else(|| {
                "render record source_position is outside the raw envelope".to_string()
            })?;
        let event_subordinal = obj
            .get("event_subordinal")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                "render record event_subordinal must be an unsigned 32-bit integer".to_string()
            })?;
        let raw_record_ordinal = obj
            .get("raw_record_ordinal")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .filter(|&o| (o as usize) < raw_record_count)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| {
                "render record raw_record_ordinal is outside the raw envelope".to_string()
            })?;
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "user" | "assistant" | "tool" | "system"))
            .ok_or_else(|| "render role is invalid".to_string())?
            .to_string();

        let opt_str = |k: &str| -> Result<Option<String>, String> {
            match obj.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                _ => Err(format!("render {k} must be a string or null")),
            }
        };
        let mut interaction_kind = opt_str("interaction_kind")?;
        let item_val = obj.get("item").filter(|v| !v.is_null()).cloned();
        if let Some(kind) = item_val
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(Value::as_str)
        {
            match kind {
                "reasoning" => {
                    interaction_kind = Some(INTERACTION_PROVIDER_REASONING.to_string());
                }
                "turn_end" => {
                    interaction_kind = Some(INTERACTION_PROVIDER_SYSTEM.to_string());
                }
                "compaction" => {
                    interaction_kind = Some(INTERACTION_COMPACTION_BOUNDARY.to_string());
                }
                _ => {}
            }
        }
        out.push(RenderRecord {
            event_id,
            order_time_us,
            source_position,
            event_subordinal,
            role,
            content_text: opt_str("content_text")?,
            tool_name: opt_str("tool_name")?,
            tool_input_json: obj.get("tool_input_json").filter(|v| !v.is_null()).cloned(),
            tool_output_text: opt_str("tool_output_text")?,
            tool_call_id: opt_str("tool_call_id")?,
            thread_id: opt_str("thread_id")?,
            branch_kind: opt_str("branch_kind")?,
            parent_uuid: opt_str("parent_uuid")?,
            raw_record_ordinal,
            interaction_kind,
            item: item_val,
        });
    }
    Ok(out)
}

fn enrich_render_spec_interaction_kinds(spec: &mut RenderObjectSpec, provider_facts: &[Value]) {
    let mut facts_by_pos: HashMap<u64, Vec<&str>> = HashMap::new();
    for fact in provider_facts {
        let Some(pos) = fact.get("source_position").and_then(Value::as_u64) else {
            continue;
        };
        let Some(kind) = fact.get("kind").and_then(Value::as_str) else {
            continue;
        };
        facts_by_pos.entry(pos).or_default().push(kind);
    }

    for rec in &mut spec.records {
        if rec.interaction_kind.is_some() {
            continue;
        }
        if let Some(kinds) = facts_by_pos.get(&rec.source_position) {
            if rec.role == "system"
                && kinds.iter().any(|k| {
                    matches!(
                        *k,
                        "delegation.task_notification" | "delegation.waiting" | "step.api_error"
                    )
                })
            {
                rec.interaction_kind = Some(INTERACTION_PROVIDER_NOTIFICATION.to_string());
                continue;
            }
            if rec.role == "system" && kinds.contains(&"context.compaction") {
                rec.interaction_kind = Some(INTERACTION_COMPACTION_BOUNDARY.to_string());
                continue;
            }
        }
        if rec.role == "system" {
            if let Some(txt) = rec.content_text.as_deref().map(str::trim) {
                if txt.starts_with("<task-notification>")
                    || (txt.starts_with("Waiting for ") && txt.ends_with(" to finish"))
                {
                    rec.interaction_kind = Some(INTERACTION_PROVIDER_NOTIFICATION.to_string());
                }
            }
        }
    }
}

fn parse_render_spec_wire(
    val: Option<&Value>,
    session_id: Uuid,
    machine_id: &str,
    provider: &str,
    opaque_source_id: &str,
    source_epoch: Uuid,
    range_start: u64,
    range_end: u64,
    raw_record_count: usize,
    source_envelope_id: &str,
) -> Result<Option<RenderObjectSpec>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(obj) = v.as_object() else {
        return Err("render fields do not match protocol v2".to_string());
    };
    if obj.len() != 4
        || ![
            "generation_id",
            "parser_revision",
            "ordering_revision",
            "records",
        ]
        .iter()
        .all(|k| obj.contains_key(*k))
    {
        return Err("render fields do not match protocol v2".to_string());
    }
    let gen_str = obj
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .ok_or_else(|| "render.generation_id must be a canonical UUID".to_string())?;
    let render_generation = Uuid::parse_str(gen_str)
        .map_err(|_| "render.generation_id must be a canonical UUID".to_string())?;
    let parser_revision = obj
        .get("parser_revision")
        .and_then(Value::as_str)
        .ok_or_else(|| "render.parser_revision must be a non-empty string".to_string())?;
    let parser_revision = canonical_text(parser_revision, "render.parser_revision", 128)?;
    let ordering_revision = obj
        .get("ordering_revision")
        .and_then(Value::as_str)
        .ok_or_else(|| "render.ordering_revision must be a non-empty string".to_string())?;
    let ordering_revision = canonical_text(ordering_revision, "render.ordering_revision", 128)?;
    let Some(wire_records) = obj.get("records").and_then(Value::as_array) else {
        return Err("render.records must be an array".to_string());
    };
    let records =
        parse_render_records_from_json(wire_records, range_start, range_end, raw_record_count)?;
    Ok(Some(RenderObjectSpec {
        format_version: 3,
        session_id,
        render_generation,
        parser_revision,
        ordering_revision,
        machine_id: machine_id.to_string(),
        provider: provider.to_string(),
        opaque_source_id: opaque_source_id.to_string(),
        source_epoch,
        source_envelope_id: source_envelope_id.to_string(),
        records,
    }))
}

fn parse_decoded_envelope(
    decoded: DecodedEnvelopeWire,
    tenant_id: &str,
    machine_id: &str,
) -> Result<ParsedEnvelope, Response> {
    let Some(payload) = decoded.header.as_object() else {
        return Err(storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_envelope",
            "Storage-v2 body must be an object.",
        ));
    };
    if payload.get("tenant_id").and_then(Value::as_str) != Some(tenant_id) {
        return Err(storage_error(
            StatusCode::FORBIDDEN,
            "identity_mismatch",
            "tenant_id does not match the authenticated Runtime Host",
        ));
    }
    if payload.get("machine_id").and_then(Value::as_str) != Some(machine_id) {
        return Err(storage_error(
            StatusCode::FORBIDDEN,
            "identity_mismatch",
            "machine_id does not match the authenticated device token",
        ));
    }

    let parse_inner = || -> Result<ParsedEnvelope, String> {
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| is_valid_storage_provider(s))
            .ok_or_else(|| "provider must be canonical lowercase ASCII".to_string())?
            .to_string();
        let opaque_source_id = payload
            .get("opaque_source_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "opaque_source_id must be a non-empty string".to_string())?;
        let opaque_source_id = canonical_text(opaque_source_id, "opaque_source_id", 4_096)?;
        let session_str = payload
            .get("session_id")
            .and_then(Value::as_str)
            .filter(|s| is_canonical_uuid(s))
            .ok_or_else(|| "session_id must be a canonical UUID".to_string())?;
        let session_id = Uuid::parse_str(session_str)
            .map_err(|_| "session_id must be a canonical UUID".to_string())?;
        let epoch_str = payload
            .get("source_epoch")
            .and_then(Value::as_str)
            .filter(|s| is_canonical_uuid(s))
            .ok_or_else(|| "source_epoch must be a canonical UUID".to_string())?;
        let source_epoch = Uuid::parse_str(epoch_str)
            .map_err(|_| "source_epoch must be a canonical UUID".to_string())?;
        let predecessor_source_epoch = match payload.get("predecessor_source_epoch") {
            Some(Value::Null) | None => None,
            Some(Value::String(s)) if is_canonical_uuid(s) => Some(
                Uuid::parse_str(s)
                    .map_err(|_| "predecessor_source_epoch must be a canonical UUID".to_string())?,
            ),
            _ => return Err("predecessor_source_epoch must be a canonical UUID".to_string()),
        };
        let opened_at = parse_utc_rfc3339(payload.get("epoch_opened_at"), "epoch_opened_at")?;
        let range_kind = payload
            .get("range_kind")
            .and_then(Value::as_str)
            .filter(|s| matches!(*s, "byte_offset" | "record_ordinal"))
            .ok_or_else(|| "range_kind must be byte_offset or record_ordinal".to_string())?
            .to_string();
        let range_start = payload
            .get("range_start")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .ok_or_else(|| "source range must use unsigned integers".to_string())?;
        let range_end = payload
            .get("range_end")
            .filter(|v| !v.is_boolean())
            .and_then(Value::as_u64)
            .ok_or_else(|| "source range must use unsigned integers".to_string())?;
        let expected_envelope_id = payload
            .get("expected_envelope_id")
            .and_then(Value::as_str)
            .filter(|s| is_lower_sha256(s))
            .ok_or_else(|| "expected_envelope_id must be lowercase SHA-256 hex".to_string())?
            .to_string();

        let session_facts = parse_session_facts_wire(payload.get("session"))?;
        let media_refs = parse_media_refs_wire(payload.get("media"), range_start, range_end)?;
        let render_spec = parse_render_spec_wire(
            payload.get("render"),
            session_id,
            machine_id,
            &provider,
            &opaque_source_id,
            source_epoch,
            range_start,
            range_end,
            decoded.records.len(),
            &expected_envelope_id,
        )?;
        let provider_facts =
            parse_provider_facts_wire(payload.get("facts"), range_start, range_end);

        Ok(ParsedEnvelope {
            header: decoded.header.clone(),
            records: decoded.records.clone(),
            tenant_id: tenant_id.to_string(),
            machine_id: machine_id.to_string(),
            session_id,
            provider,
            opaque_source_id,
            source_epoch,
            predecessor_source_epoch,
            opened_at,
            range_kind,
            range_start,
            range_end,
            provenance_kind: "native".to_string(),
            expected_envelope_id,
            session_facts,
            media_refs,
            provider_facts,
            render_spec,
        })
    };

    parse_inner()
        .map_err(|msg| storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_envelope", &msg))
}

fn validate_durable_receipt(
    value: Option<&Value>,
    expected_envelope_id: &str,
    expected_object_hash: Option<&str>,
) -> Result<Value, Response> {
    let Some(obj) = value.and_then(Value::as_object) else {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "catalog returned an invalid durable receipt",
        ));
    };
    if obj.get("raw_state").and_then(Value::as_str) != Some("durable") {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "catalog returned an invalid durable receipt",
        ));
    }
    if obj.get("envelope_id").and_then(Value::as_str) != Some(expected_envelope_id) {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "catalog durable receipt envelope identity does not match the request",
        ));
    }
    if let Some(exp_hash) = expected_object_hash {
        if obj.get("object_hash").and_then(Value::as_str) != Some(exp_hash) {
            return Err(storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "catalog durable receipt object identity does not match the sealed object",
            ));
        }
    }
    if !obj.contains_key("commit_seq")
        || !obj.contains_key("render_state")
        || !obj.contains_key("media_state")
        || !obj.get("missing_media_hashes").is_some_and(Value::is_array)
    {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "catalog returned an invalid durable receipt",
        ));
    }
    Ok(Value::Object(obj.clone()))
}

fn select_provider_title(facts: &[Value]) -> Option<(String, &'static str)> {
    let mut user_facts: Vec<(i64, &str)> = Vec::new();
    let mut provider_facts: Vec<(i64, &str)> = Vec::new();
    let mut delegation_facts: Vec<(i64, &str)> = Vec::new();

    for fact in facts {
        let kind = fact.get("kind").and_then(Value::as_str).unwrap_or("");
        let pos = fact
            .get("source_position")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let Some(payload) = fact.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if kind == "session.title" {
            if let Some(title) = payload.get("title").and_then(Value::as_str) {
                let is_user = payload
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("user"));
                if is_user {
                    user_facts.push((pos, title));
                } else {
                    provider_facts.push((pos, title));
                }
            }
        } else if kind == "delegation.metadata" {
            let meta = payload
                .get("metadata")
                .and_then(Value::as_object)
                .unwrap_or(payload);
            let raw_desc = meta
                .get("description")
                .or_else(|| meta.get("agent_nickname"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            if let Some(desc) = raw_desc {
                delegation_facts.push((pos, desc));
            }
        }
    }

    user_facts.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, raw) in user_facts {
        if let Some(title) = sanitize_timeline_title(Some(raw), 6) {
            return Some((title, "user"));
        }
    }
    provider_facts.sort_by_key(|a| a.0);
    for (_, raw) in provider_facts {
        if let Some(title) = sanitize_timeline_title(Some(raw), 6) {
            return Some((title, "provider"));
        }
    }
    delegation_facts.sort_by_key(|a| a.0);
    for (_, raw) in delegation_facts {
        if let Some(title) = sanitize_timeline_title(Some(raw), 10) {
            return Some((title, "provider"));
        }
    }
    None
}

fn conversation_resets_from_render(spec: Option<&RenderObjectSpec>) -> Vec<Value> {
    let Some(spec) = spec else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen: HashSet<(Option<String>, String)> = HashSet::new();
    for rec in &spec.records {
        if rec.branch_kind.as_deref() != Some("conversation_reset") {
            continue;
        }
        let Some(input_obj) = rec.tool_input_json.as_ref().and_then(Value::as_object) else {
            continue;
        };
        let Some(new_id) = input_obj
            .get("provider_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let prev_id = input_obj
            .get("previous_provider_session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if seen.insert((prev_id.clone(), new_id.to_string())) {
            out.push(json!({
                "previous_provider_session_id": prev_id,
                "provider_session_id": new_id,
            }));
            if out.len() == 32 {
                break;
            }
        }
    }
    out
}

fn user_input_candidates_from_render(spec: &RenderObjectSpec) -> Vec<Value> {
    let mut out = Vec::new();
    for rec in &spec.records {
        if rec.role != "user" || rec.tool_name.is_some() {
            continue;
        }
        let Some(text) = rec.content_text.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let secs = rec.order_time_us.div_euclid(1_000_000);
        let nanos = (rec.order_time_us.rem_euclid(1_000_000) as u32) * 1_000;
        let Some(dt) = DateTime::from_timestamp(secs, nanos) else {
            continue;
        };
        let mut obj = Map::new();
        obj.insert("event_id".to_string(), Value::String(rec.event_id.clone()));
        obj.insert("timestamp".to_string(), Value::String(dt.to_rfc3339()));
        obj.insert("text".to_string(), Value::String(text.to_string()));
        if let Some(input_id) = rec
            .item
            .as_ref()
            .and_then(|v| v.get("input_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            obj.insert("input_id".to_string(), Value::String(input_id.to_string()));
        }
        out.push(Value::Object(obj));
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn title_source_excerpt(text: Option<&str>) -> Option<String> {
    let raw = text.filter(|s| !s.is_empty())?;
    let total = raw.chars().count();
    if total <= TITLE_SOURCE_MAX_CHARS {
        return Some(raw.to_string());
    }
    let head: String = raw.chars().take(TITLE_SOURCE_SIDE_CHARS).collect();
    let tail: String = raw
        .chars()
        .skip(total.saturating_sub(TITLE_SOURCE_SIDE_CHARS))
        .collect();
    Some(format!("{head}{TITLE_SOURCE_GAP}{tail}"))
}

fn order_key_value(spec: &RenderObjectSpec, rec: &RenderRecord) -> Value {
    json!([
        rec.order_time_us,
        spec.machine_id,
        spec.provider,
        spec.opaque_source_id,
        spec.source_epoch.to_string(),
        rec.source_position,
        rec.event_subordinal,
    ])
}

fn compute_turn_tail(records: &[RenderRecord], provider: &str) -> Value {
    let mut turn_at_us: Option<i64> = None;
    let mut cleared = false;
    let mut open_order: Vec<String> = Vec::new();
    let mut open_calls: HashMap<String, Value> = HashMap::new();
    let mut closed: Vec<String> = Vec::new();
    let mut ended: Option<bool> = None;
    let mut wake_at_us: Option<i64> = None;
    let mut lead_wake_at_us: Option<i64> = None;
    let mut resumed_at_us: Option<i64> = None;

    for rec in records {
        if rec.branch_kind.as_deref() == Some("abandoned") {
            continue;
        }
        let at_us = rec.order_time_us;
        let is_turn_end = rec
            .item
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(Value::as_str)
            == Some("turn_end");
        if rec.interaction_kind.as_deref() == Some(INTERACTION_PROVIDER_NOTIFICATION)
            && !is_turn_end
        {
            if ended.is_none() {
                lead_wake_at_us = Some(at_us);
            } else if ended == Some(true) {
                wake_at_us = Some(at_us);
            }
            continue;
        }
        let is_user_turn = rec.role == "user"
            && rec.tool_call_id.is_none()
            && rec.interaction_kind.as_deref() != Some(INTERACTION_PROVIDER_NOTIFICATION)
            && semantic_event_included(&rec.role, rec.interaction_kind.as_deref(), false);
        if is_user_turn {
            turn_at_us = Some(at_us);
            ended = Some(false);
            wake_at_us = None;
            cleared = true;
            open_calls.clear();
            open_order.clear();
            closed.clear();
            continue;
        }
        if is_turn_end {
            ended = Some(true);
            wake_at_us = None;
            cleared = true;
            open_calls.clear();
            open_order.clear();
            closed.clear();
            continue;
        }
        if rec.role == "assistant" {
            if ended.is_none() {
                resumed_at_us = Some(at_us);
            } else if ended == Some(true) {
                turn_at_us = Some(wake_at_us.unwrap_or(at_us));
            }
            ended = Some(false);
            wake_at_us = None;
        }
        if rec.role == "assistant" && rec.tool_name.is_none() {
            cleared = true;
            open_calls.clear();
            open_order.clear();
            closed.clear();
        } else if rec.role == "tool" {
            if let Some(tcid) = rec.tool_call_id.as_deref().filter(|s| !s.is_empty()) {
                let call_id = truncate_chars(tcid, OPEN_CALL_ID_CHARS);
                if open_calls.remove(&call_id).is_some() {
                    open_order.retain(|k| k != &call_id);
                } else if !closed.contains(&call_id) && closed.len() < MAX_OPEN_CALLS * 4 {
                    closed.push(call_id);
                }
            }
        } else if let Some(tool_name) = rec.tool_name.as_deref() {
            let call_id = truncate_chars(
                rec.tool_call_id.as_deref().unwrap_or(&rec.event_id),
                OPEN_CALL_ID_CHARS,
            );
            if is_tool_start(rec.item.as_ref()) {
                let to_close: Vec<String> = open_order
                    .iter()
                    .filter(|oid| later_batch_closes(oid, &call_id))
                    .cloned()
                    .collect();
                for oid in to_close {
                    open_calls.remove(&oid);
                    open_order.retain(|k| k != &oid);
                    if closed.len() < MAX_OPEN_CALLS * 4 {
                        closed.push(oid);
                    }
                }
            }
            let provider_intent = rec
                .item
                .as_ref()
                .and_then(|v| v.get("intent"))
                .and_then(Value::as_str);
            let text = call_text(
                Some(tool_name),
                rec.tool_input_json.as_ref(),
                Some(provider),
                &[provider_intent],
            );
            let intent_trunc = text.tool_intent.map(|s| truncate_chars(&s, OPEN_CALL_INTENT_CHARS));
            if !open_calls.contains_key(&call_id) {
                open_order.push(call_id.clone());
            }
            open_calls.insert(
                call_id.clone(),
                json!({
                    "id": call_id,
                    "tool": truncate_chars(tool_name, OPEN_CALL_TOOL_CHARS),
                    "at_us": at_us,
                    "intent": intent_trunc,
                }),
            );
        }
    }

    let skip = open_order.len().saturating_sub(MAX_OPEN_CALLS);
    let open_vec: Vec<Value> = open_order
        .into_iter()
        .skip(skip)
        .filter_map(|k| open_calls.remove(&k))
        .collect();
    json!({
        "turn_at_us": turn_at_us,
        "cleared": cleared,
        "open": open_vec,
        "closed": closed,
        "ended": ended,
        "lead_wake_at_us": lead_wake_at_us,
        "resumed_at_us": resumed_at_us,
        "wake_at_us": wake_at_us,
    })
}

fn build_render_manifest(
    spec: &RenderObjectSpec,
    object_hash: &str,
    payload_hash: &str,
    object_path: &str,
    uncompressed_size: usize,
    compressed_size: usize,
    render_source: &str,
    object_parser_revision: Option<&str>,
    host_generation: bool,
) -> Value {
    let records = &spec.records;
    let first_order_key = records
        .first()
        .and_then(|r| serde_json::to_string(&order_key_value(spec, r)).ok());
    let last_order_key = records
        .last()
        .and_then(|r| serde_json::to_string(&order_key_value(spec, r)).ok());

    let mut user_messages: usize = 0;
    let mut assistant_messages: usize = 0;
    let mut tool_calls: usize = 0;
    let mut abandoned_events: usize = 0;
    let mut first_user: Option<&str> = None;
    let mut last_visible: Option<&str> = None;
    let mut user_turns: Vec<Value> = Vec::new();

    for rec in records {
        let included = semantic_event_included(&rec.role, rec.interaction_kind.as_deref(), false);
        let is_notif = rec.interaction_kind.as_deref() == Some(INTERACTION_PROVIDER_NOTIFICATION);
        let is_conversation = included && !is_notif;

        if included && rec.branch_kind.as_deref() == Some("abandoned") {
            abandoned_events += 1;
        }
        if rec.role == "assistant"
            && rec.tool_name.is_none()
            && !matches!(rec.branch_kind.as_deref(), Some("abandoned" | "reasoning"))
        {
            assistant_messages += 1;
        }
        if rec.tool_name.is_some() && !is_tool_start(rec.item.as_ref()) {
            tool_calls += 1;
        }
        if is_conversation {
            if let Some(txt) = rec
                .content_text
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| rec.tool_output_text.as_deref().filter(|s| !s.is_empty()))
            {
                last_visible = Some(txt);
            }
        }
        if rec.role == "user" {
            let turn = is_conversation;
            if turn {
                user_messages += 1;
                if first_user.is_none() {
                    if let Some(ct) = rec.content_text.as_deref().filter(|s| !s.is_empty()) {
                        first_user = Some(ct);
                    }
                }
            }
            let preview = if turn {
                rec.content_text
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_chars(s, PREVIEW_MAX_CHARS))
            } else {
                None
            };
            user_turns.push(json!({
                "event_id": rec.event_id,
                "order_key": order_key_value(spec, rec),
                "parent_uuid": rec.parent_uuid.as_deref().filter(|s| !s.is_empty()),
                "branch_kind": rec.branch_kind.as_deref().filter(|s| !s.is_empty()),
                "turn": turn,
                "preview": preview,
            }));
        }
    }

    let first_user_preview = first_user.map(|s| truncate_chars(s, PREVIEW_MAX_CHARS));
    let first_user_title_source = title_source_excerpt(first_user);
    let last_visible_preview = last_visible.map(|s| truncate_chars(s, PREVIEW_MAX_CHARS));
    let sem_ver = if spec.provider.eq_ignore_ascii_case("claude") {
        0
    } else {
        SEMANTIC_PROJECTION_VERSION
    };

    let mut manifest = json!({
        "generation_id": spec.render_generation.to_string(),
        "parser_revision": spec.parser_revision,
        "ordering_revision": spec.ordering_revision,
        "object_id": object_hash,
        "object_hash": object_hash,
        "payload_hash": payload_hash,
        "object_path": object_path,
        "uncompressed_size": uncompressed_size,
        "compressed_size": compressed_size,
        "event_count": records.len(),
        "first_order_key": first_order_key,
        "last_order_key": last_order_key,
        "user_messages": user_messages,
        "assistant_messages": assistant_messages,
        "tool_calls": tool_calls,
        "abandoned_events": abandoned_events,
        "first_user_message_preview": first_user_preview,
        "first_user_message_title_source": first_user_title_source,
        "last_visible_text_preview": last_visible_preview,
        "user_turns": user_turns,
        "turn_tail": compute_turn_tail(records, &spec.provider),
        "semantic_projection_version": sem_ver,
        "render_source": render_source,
        "host_generation": host_generation,
    });
    if let Some(rev) = object_parser_revision {
        if let Some(obj) = manifest.as_object_mut() {
            obj.insert(
                "object_parser_revision".to_string(),
                Value::String(rev.to_string()),
            );
        }
    }
    manifest
}

struct SealedRawResult {
    sealed: SealedObject,
    record_hashes: Vec<String>,
}

/// RAII temp spool file for invoking `state.host.normalizer.normalize_raw_envelope`.
struct TempSpoolGuard {
    path: PathBuf,
}

impl Drop for TempSpoolGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The host renders a witnessed Claude byte-range envelope itself: inline at
/// ingest, or through the render shadow when ingest could not.
fn host_render_eligible(parsed: &ParsedEnvelope) -> bool {
    parsed.provider == "claude" && parsed.range_kind == "byte_offset" && carries_witness(parsed)
}

/// The render shadow can rebuild any witnessed envelope, whatever its provider.
fn carries_witness(parsed: &ParsedEnvelope) -> bool {
    parsed
        .provider_facts
        .iter()
        .any(|f| is_envelope_witness(parsed, f))
}

fn is_envelope_witness(parsed: &ParsedEnvelope, fact: &Value) -> bool {
    fact.get("kind").and_then(Value::as_str) == Some(CAPTURE_WITNESS_KIND)
        && fact.get("source_position").and_then(Value::as_u64) == Some(parsed.range_start)
}

/// Attempt inline host normalization when eligible (`claude` + `byte_offset` + `capture.witness`)
/// and `state.host.normalizer` is available. Falls back cleanly (`None`) if unavailable,
/// not eligible, or timed out (so ingest falls back to laptop render or raw-only commit).
async fn try_inline_host_normalize(
    state: &AppState,
    parsed: &ParsedEnvelope,
) -> Option<(RenderObjectSpec, &'static str, String, bool)> {
    if !state.host.normalizer.is_available() {
        return None;
    }
    if parsed.provider == "cursor" {
        return None;
    }

    if !host_render_eligible(parsed) {
        // Not eligible for single-envelope host rendering; preserve laptop render if supplied.
        return None;
    }
    let witness_facts: Vec<Value> = parsed
        .provider_facts
        .iter()
        .filter(|f| is_envelope_witness(parsed, f))
        .cloned()
        .collect();

    // `parse_media_refs_wire` validated every reference; the normalizer reads
    // the hash under its wire name.
    let wire_media_refs: Vec<Value> = parsed
        .media_refs
        .iter()
        .map(|mref| {
            json!({
                "sha256": mref["media_hash"],
                "source_position": mref["source_position"],
                "ref_key": mref["ref_key"],
                "availability": mref["availability"],
            })
        })
        .collect();
    // The envelope names its own media, and its commit grants exactly these
    // references, so the bytes come straight from the content-addressed store.
    // The catalog's owner check reads reference rows, and an image this
    // envelope introduces has none until that commit.
    let available_media: HashSet<String> = parsed
        .media_refs
        .iter()
        .filter(|mref| mref["availability"] == "available")
        .filter_map(|mref| mref["media_hash"].as_str().map(str::to_string))
        .collect();

    // Build spool file in `spawn_blocking` under `state.data_dir/normalizer-spool`.
    let objects_root = state.objects_root.clone();
    let spool_dir = state.data_dir.join("normalizer-spool");
    let raw_records: Vec<(u64, Vec<u8>)> = parsed
        .records
        .iter()
        .map(|r| (r.source_position, r.data.clone()))
        .collect();
    let spool_res = tokio::task::spawn_blocking(
        move || -> std::io::Result<(TempSpoolGuard, Vec<Value>, Map<String, Value>)> {
            let existed = spool_dir.exists();
            std::fs::create_dir_all(&spool_dir)?;
            #[cfg(unix)]
            if !existed {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o700));
            }
            let (spool_path, mut file) = create_private_temp_file(&spool_dir, "ingest.spool")?;
            let mut spooled_records = Vec::with_capacity(raw_records.len());
            let mut offset: u64 = 0;
            for (pos, bytes) in &raw_records {
                file.write_all(bytes)?;
                let len = bytes.len() as u64;
                spooled_records.push(json!({
                    "source_position": pos,
                    "length": len,
                }));
                offset = offset.saturating_add(len);
            }
            let store = ImmutableObjectStore::new(objects_root);
            let mut media_map = Map::new();
            for mh in available_media {
                let bytes = store
                    .read_media_blob(&mh, MAX_MEDIA_BYTES)
                    .map_err(std::io::Error::other)?;
                file.write_all(&bytes)?;
                let len = bytes.len() as u64;
                media_map.insert(
                    mh,
                    json!({
                        "offset": offset,
                        "length": len,
                    }),
                );
                offset = offset.saturating_add(len);
            }
            file.flush()?;
            Ok((
                TempSpoolGuard { path: spool_path },
                spooled_records,
                media_map,
            ))
        },
    )
    .await;

    let (spool_guard, spooled_records, media_map) = match spool_res {
        Ok(Ok(v)) => v,
        _ => return None,
    };

    let norm_req = json!({
        "id": "ingest",
        "provider": parsed.provider,
        "session_id": parsed.session_id.to_string(),
        "source_epoch": parsed.source_epoch.to_string(),
        "epoch_opened_at": parsed.opened_at.to_rfc3339(),
        "range_kind": parsed.range_kind,
        "spool": spool_guard.path.to_string_lossy(),
        "envelopes": [{
            "range_start": parsed.range_start,
            "range_end": parsed.range_end,
            "records": spooled_records,
            "facts": witness_facts,
            "media": wire_media_refs,
        }],
        "media": media_map,
    });

    let answer = match tokio::time::timeout(
        INLINE_NORMALIZER_TIMEOUT,
        state.normalize_raw_envelope(&norm_req),
    )
    .await
    {
        Ok(Ok(v)) => v,
        Ok(Err(err)) => {
            tracing::warn!(
                session_id = %parsed.session_id,
                error = %err,
                "inline host normalizer failed; falling back gracefully"
            );
            return None;
        }
        Err(_) => {
            tracing::warn!(
                session_id = %parsed.session_id,
                "inline host normalizer timed out; falling back gracefully"
            );
            return None;
        }
    };
    drop(spool_guard);

    let generation = answer.get("generation").and_then(Value::as_object)?;
    let gen_id_str = generation.get("generation_id").and_then(Value::as_str)?;
    let gen_uuid = Uuid::parse_str(gen_id_str).ok()?;
    let parser_rev = generation
        .get("parser_revision")
        .and_then(Value::as_str)?
        .to_string();
    let ordering_rev = generation
        .get("ordering_revision")
        .and_then(Value::as_str)?
        .to_string();

    let first_env = answer
        .get("envelopes")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)?;
    if first_env.get("error").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let render_obj = first_env.get("render").and_then(Value::as_object)?;
    if render_obj.get("withheld").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let wire_records = render_obj.get("records").and_then(Value::as_array)?;
    let records = parse_render_records_from_json(
        wire_records,
        parsed.range_start,
        parsed.range_end,
        parsed.records.len(),
    )
    .ok()?;
    let spec = RenderObjectSpec {
        format_version: 3,
        session_id: parsed.session_id,
        render_generation: gen_uuid,
        parser_revision: parser_rev.clone(),
        ordering_revision: ordering_rev,
        machine_id: parsed.machine_id.clone(),
        provider: parsed.provider.clone(),
        opaque_source_id: parsed.opaque_source_id.clone(),
        source_epoch: parsed.source_epoch,
        source_envelope_id: parsed.expected_envelope_id.clone(),
        records,
    };
    Some((spec, "host", parser_rev, true))
}

fn map_object_store_err(err: ObjectStoreError) -> Response {
    match err {
        ObjectStoreError::UnsupportedEncoding(msg) => storage_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_content_encoding",
            &msg,
        ),
        ObjectStoreError::PayloadTooLarge(msg) => storage_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "storage_envelope_too_large",
            &msg,
        ),
        ObjectStoreError::InvalidEncoding(msg) => {
            let code = if msg.contains("JSON") {
                "invalid_json"
            } else {
                "invalid_content_encoding"
            };
            storage_error(StatusCode::BAD_REQUEST, code, &msg)
        }
        ObjectStoreError::Validation(msg) | ObjectStoreError::InvalidPath(msg) => {
            storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_envelope", &msg)
        }
        ObjectStoreError::NotFound(msg) => storage_error(StatusCode::NOT_FOUND, "not_found", &msg),
        ObjectStoreError::Corrupt(msg) | ObjectStoreError::Io(msg) => storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "storage_worker_unavailable",
            &msg,
        ),
    }
}

async fn dispose_rejected_sealed_objects(
    state: &AppState,
    tenant_id: &str,
    session_id: Uuid,
    sealed_raw: &SealedRawResult,
    sealed_render: Option<&SealedObject>,
) {
    let mut unreferenced: HashSet<(&str, String, String)> = HashSet::new();
    unreferenced.insert((
        "raw",
        sealed_raw.sealed.object_path.clone(),
        sealed_raw.sealed.object_hash.clone(),
    ));
    if let Some(sr) = sealed_render {
        unreferenced.insert(("render", sr.object_path.clone(), sr.object_hash.clone()));
    }

    let mut after_kind: Option<String> = None;
    let mut after_key: Option<String> = None;
    loop {
        let page = match state
            .catalog
            .call(
                "storage.session.purge_manifest.v2",
                json!({
                    "session_id": session_id.to_string(),
                    "after_kind": after_kind,
                    "after_key": after_key,
                    "limit": RENDER_MANIFEST_LIMIT,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return,
        };
        let manifest_tenant = page.get("tenant_id").and_then(Value::as_str);
        if page.get("deleted").and_then(Value::as_bool) != Some(true)
            || manifest_tenant.is_some_and(|t| t != tenant_id)
        {
            return;
        }
        let Some(rows) = page.get("objects").and_then(Value::as_array) else {
            return;
        };
        if manifest_tenant.is_none() && !rows.is_empty() {
            return;
        }
        for row in rows {
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "media" {
                continue;
            }
            let kind_static: &'static str = match kind {
                "raw" => "raw",
                "render" => "render",
                _ => return,
            };
            let (Some(path), Some(ohash)) = (
                row.get("object_path").and_then(Value::as_str),
                row.get("object_hash").and_then(Value::as_str),
            ) else {
                return;
            };
            unreferenced.remove(&(kind_static, path.to_string(), ohash.to_string()));
        }
        if unreferenced.is_empty() {
            return;
        }
        if page.get("has_more").and_then(Value::as_bool) != Some(true) || rows.is_empty() {
            break;
        }
        let Some(last) = rows.last() else {
            break;
        };
        after_kind = last.get("kind").and_then(Value::as_str).map(str::to_string);
        after_key = last.get("key").and_then(Value::as_str).map(str::to_string);
        if after_kind.is_none() || after_key.is_none() {
            return;
        }
    }

    let objects_root = state.objects_root.clone();
    let to_delete: Vec<(String, String, usize)> = unreferenced
        .into_iter()
        .map(|(kind, path, hash)| {
            let max_bytes = if kind == "render" {
                MAX_RENDER_COMPRESSED_BYTES
            } else {
                MAX_RAW_COMPRESSED_BYTES
            };
            (path, hash, max_bytes)
        })
        .collect();
    let _ = tokio::task::spawn_blocking(move || {
        let store = ImmutableObjectStore::new(objects_root);
        for (path, hash, max_bytes) in to_delete {
            let _ = store.delete_verified_object(&path, &hash, max_bytes);
        }
    })
    .await;
}

async fn apply_provider_title_best_effort(
    state: &AppState,
    session_id: Uuid,
    title: &str,
    source: &str,
) {
    let resolved_source = if source.eq_ignore_ascii_case("user") {
        "user"
    } else {
        "provider"
    };
    let _ = state
        .catalog
        .call(
            "storage.session.title.complete.v2",
            json!({
                "session_id": session_id.to_string(),
                "title": title,
                "completed_at": Utc::now().to_rfc3339(),
                "source": resolved_source,
            }),
        )
        .await;
}

fn with_server_ms_header(mut resp: Response, started: Instant) -> Response {
    let ms = format!("{:.1}", started.elapsed().as_secs_f64() * 1000.0);
    if let Ok(val) = HeaderValue::from_str(&ms) {
        resp.headers_mut()
            .insert(HeaderName::from_static("x-longhouse-server-ms"), val);
    }
    resp
}

pub async fn commit_storage_v2_envelope_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let started = Instant::now();
    let importing = req
        .headers()
        .get("x-longhouse-import")
        .is_some_and(|v| v == "history");
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let lane = match parse_storage_lane(req.headers()) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    let content_encoding = match parse_content_encoding(req.headers(), true) {
        Ok(ce) => ce,
        Err(resp) => return resp,
    };
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();

    let tenant_id = state.ingest.archive_tenant_id.clone();

    // Acquire bounded per-tenant lane concurrency permit before reading/decoding up to 48 MiB.
    let permit = match state.ingest.acquire_lane_permit(lane).await {
        Ok(p) => p,
        Err(()) => {
            return storage_error_with(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_lane_busy",
                "Storage-v2 worker lane is full; retry the same envelope.",
                json!({}),
                &[
                    (
                        "X-Longhouse-Storage-Backpressure",
                        "storage_lane_busy".to_string(),
                    ),
                    ("X-Longhouse-Storage-Lane", lane.to_string()),
                    ("Retry-After", "5".to_string()),
                ],
            );
        }
    };

    let (parts, body) = req.into_parts();
    let raw_wire_bytes = match read_bounded_body(
        &parts.headers,
        body,
        MAX_WIRE_BODY_BYTES,
        "storage_envelope_too_large",
        &format!("Storage-v2 wire body exceeds {MAX_WIRE_BODY_BYTES} bytes."),
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };

    // Decode envelope wire via `crate::object_store::decode_envelope_wire` (handles zstd/identity,
    // strict protocol-v2 fields, record decoding, range coverage, and `expected_envelope_id`),
    // and name each record's shape for the shape canary in the same worker.
    let effective_encoding = if content_encoding == "zstd" || content_type == "application/zstd" {
        "zstd"
    } else {
        content_encoding
    };
    let (decoded_wire, record_shapes): (DecodedEnvelopeWire, _) = {
        let enc = effective_encoding.to_string();
        match tokio::task::spawn_blocking(move || {
            decode_envelope_wire(&raw_wire_bytes, Some(enc.as_str())).map(|decoded| {
                let shapes = observe_envelope(&decoded.header, &decoded.records);
                (decoded, shapes)
            })
        })
        .await
        {
            Ok(Ok(v)) => v,
            Ok(Err(err)) => return map_object_store_err(err),
            Err(_) => {
                return storage_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_worker_unavailable",
                    "Envelope decode worker failed.",
                );
            }
        }
    };

    let Some(payload_map) = decoded_wire.header.as_object() else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_envelope",
            "Storage-v2 body must be an object.",
        );
    };

    let machine_id = match resolve_envelope_machine_id(&principal, payload_map) {
        Ok(m) => m,
        Err(resp) => return resp,
    };

    // Precheck source epoch if not already known in this tenant's bounded cache.
    let mut epoch_is_new = false;
    if payload_map.get("tenant_id").and_then(Value::as_str) == Some(tenant_id.as_str())
        && payload_map.get("machine_id").and_then(Value::as_str) == Some(machine_id.as_str())
    {
        if let (Some(provider), Some(opaque_source_id), Some(session_id), Some(source_epoch)) = (
            payload_map.get("provider").and_then(Value::as_str),
            payload_map.get("opaque_source_id").and_then(Value::as_str),
            payload_map
                .get("session_id")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s)),
            payload_map
                .get("source_epoch")
                .and_then(Value::as_str)
                .filter(|s| is_canonical_uuid(s)),
        ) {
            if !state.ingest.epoch_is_known(source_epoch) {
                let pred = payload_map
                    .get("predecessor_source_epoch")
                    .and_then(Value::as_str)
                    .filter(|s| is_canonical_uuid(s));
                match state
                    .catalog
                    .call(
                        "storage.source_epoch.precheck.v2",
                        json!({
                            "tenant_id": tenant_id,
                            "machine_id": machine_id,
                            "provider": provider,
                            "opaque_source_id": opaque_source_id,
                            "session_id": session_id,
                            "source_epoch": source_epoch,
                            "predecessor_source_epoch": pred,
                        }),
                    )
                    .await
                {
                    Ok(res) => match res.get("source_epoch_known").and_then(Value::as_bool) {
                        Some(true) => state.ingest.remember_source_epoch(source_epoch, None),
                        Some(false) => epoch_is_new = true,
                        None => {}
                    },
                    Err(err) if err.code == "source_epoch_conflict" => {
                        return map_catalog_error(&err);
                    }
                    Err(_) => {
                        // Leave non-conflict errors to the authoritative commit writer.
                    }
                }
            }
        }
    }

    let parsed = match parse_decoded_envelope(decoded_wire, &tenant_id, &machine_id) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if let Some(shapes) = record_shapes {
        state
            .ingest
            .shape_canary
            .record(&parsed.provider, parsed.session_id, shapes);
    }

    // Release decode permit before catalog RPCs so slow commits don't starve live decode slots.
    drop(permit);

    // Check exact replay unless provably new epoch or contiguous next range.
    let epoch_str = parsed.source_epoch.to_string();
    let skip_exists = epoch_is_new
        || state
            .ingest
            .continues_last_commit(&epoch_str, parsed.range_start);
    if !skip_exists {
        let existing = match state
            .catalog
            .call(
                "storage.raw_object.exists.batch.v2",
                json!({ "envelope_ids": [parsed.expected_envelope_id] }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => return map_catalog_error(&err),
        };
        let Some(first_obj) = existing
            .get("objects")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 1)
            .and_then(|a| a.first())
            .and_then(Value::as_object)
        else {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "catalog returned an invalid raw-object existence result",
            );
        };
        if let Some(receipt_val) = first_obj.get("receipt").filter(|v| !v.is_null()) {
            let stored_hash = first_obj
                .get("object_hash")
                .and_then(Value::as_str)
                .filter(|s| is_lower_sha256(s));
            let Some(stored_hash) = stored_hash else {
                return storage_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "catalog_unavailable",
                    "catalog returned an invalid raw-object existence result",
                );
            };
            let replay_receipt = match validate_durable_receipt(
                Some(receipt_val),
                &parsed.expected_envelope_id,
                Some(stored_hash),
            ) {
                Ok(r) => r,
                Err(resp) => return resp,
            };
            state.ingest.remember_source_epoch(&epoch_str, None);
            if !parsed.provider_facts.is_empty() {
                let _ = state
                    .catalog
                    .call(
                        "session.provider_facts.insert.v2",
                        json!({
                            "session_id": parsed.session_id.to_string(),
                            "source_epoch": epoch_str,
                            "provider_facts": parsed.provider_facts,
                        }),
                    )
                    .await;
                if let Some((title, src)) = select_provider_title(&parsed.provider_facts) {
                    apply_provider_title_best_effort(&state, parsed.session_id, &title, src).await;
                }
            }
            return with_server_ms_header(
                (StatusCode::OK, Json(replay_receipt)).into_response(),
                started,
            );
        }
    }

    // Inline host normalization if eligible and available; fallback to laptop render or raw-only.
    let host_normalized = try_inline_host_normalize(&state, &parsed).await;
    let (mut final_render_spec, render_source, object_parser_rev, host_generation) =
        match host_normalized {
            Some((spec, src, rev, hg)) => (Some(spec), src, Some(rev), hg),
            None => {
                let rev = parsed
                    .render_spec
                    .as_ref()
                    .map(|r| r.parser_revision.clone());
                (parsed.render_spec.clone(), "laptop", rev, false)
            }
        };
    if let Some(ref mut spec) = final_render_spec {
        enrich_render_spec_interaction_kinds(spec, &parsed.provider_facts);
    }

    // Re-acquire bounded lane permit for CPU-heavy compression & fsync sealing.
    let seal_permit = match state.ingest.acquire_lane_permit(lane).await {
        Ok(p) => p,
        Err(()) => {
            return storage_error_with(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_lane_busy",
                "Storage-v2 worker lane is full; retry the same envelope.",
                json!({}),
                &[
                    (
                        "X-Longhouse-Storage-Backpressure",
                        "storage_lane_busy".to_string(),
                    ),
                    ("X-Longhouse-Storage-Lane", lane.to_string()),
                    ("Retry-After", "5".to_string()),
                ],
            );
        }
    };

    let objects_root = state.objects_root.clone();
    let header_for_seal = parsed.header.clone();
    let records_for_seal = parsed.records.clone();
    let envelope_id_for_seal = parsed.expected_envelope_id.clone();
    let render_spec_for_seal = final_render_spec.clone();
    let tenant_for_seal = tenant_id.clone();

    let admission = state.ingest.clone();
    let ceiling = state.stored_bytes_ceiling;
    let sealed_res = tokio::task::spawn_blocking(
        move || -> Result<(SealedRawResult, Option<SealedObject>), Response> {
            let store = ImmutableObjectStore::new(objects_root);

            // Seal immutable raw object via `encode_raw_object_payload` + `seal_raw_object`.
            let raw_payload = encode_raw_object_payload(&header_for_seal, &records_for_seal)
                .map_err(map_object_store_err)?;
            let sealed_obj = store
                .prepare_raw_object(&tenant_for_seal, &envelope_id_for_seal, &raw_payload)
                .map_err(map_object_store_err)?;
            let record_hashes: Vec<String> = records_for_seal
                .iter()
                .map(|r| sha256_hex_bytes(&r.data))
                .collect();
            // Seal immutable render object when present via `encode_render_object_payload` + `seal_render_object`.
            let sealed_render = if let Some(ref rspec) = render_spec_for_seal {
                let render_val = serde_json::to_value(rspec).map_err(|err| {
                    storage_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_envelope",
                        &format!("render spec serialization failed: {err}"),
                    )
                })?;
                let render_payload =
                    encode_render_object_payload(&render_val).map_err(map_object_store_err)?;
                let sealed_r = store
                    .prepare_render_object(&tenant_for_seal, &envelope_id_for_seal, &render_payload)
                    .map_err(map_object_store_err)?;
                Some(sealed_r)
            } else {
                None
            };

            // Reserve both frames before publishing either. The blocking
            // worker owns the reservation even if the client disconnects.
            let source = sealed_obj.meta.uncompressed_bytes;
            let stored = sealed_obj.meta.compressed_bytes
                + sealed_render
                    .as_ref()
                    .map_or(0, |r| r.meta.compressed_bytes);
            let reservation = admission
                .budget
                .reserve(ceiling, stored, source, importing)?;
            let sealed_raw = SealedRawResult {
                sealed: sealed_obj.persist(&store).map_err(map_object_store_err)?,
                record_hashes,
            };
            if let Some(p) = reservation {
                p.commit(stored, source);
            }
            let sealed_render = sealed_render
                .map(|r| r.persist(&store))
                .transpose()
                .map_err(map_object_store_err)?;
            Ok((sealed_raw, sealed_render))
        },
    )
    .await;
    drop(seal_permit);

    let (sealed_raw, sealed_render) = match sealed_res {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(_) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_worker_unavailable",
                "Storage seal worker failed; retry the same envelope.",
            );
        }
    };

    let render_manifest = match (&final_render_spec, &sealed_render) {
        (Some(rspec), Some(srend)) => Some(build_render_manifest(
            rspec,
            &srend.object_hash,
            &srend.payload_hash,
            &srend.object_path,
            srend.uncompressed_bytes as usize,
            srend.compressed_bytes as usize,
            render_source,
            object_parser_rev.as_deref(),
            host_generation,
        )),
        _ => None,
    };

    let projectors: Vec<&str> = if render_manifest.is_some() {
        storage_projectors_for_provider(Some(&parsed.provider))
    } else {
        vec!["render-v2"]
    };
    let input_link_candidates = final_render_spec
        .as_ref()
        .filter(|_| render_manifest.is_some())
        .map(user_input_candidates_from_render)
        .unwrap_or_default();

    let mut commit_params = json!({
        "protocol_version": 2,
        "ingest_lane": lane,
        "tenant_id": parsed.tenant_id,
        "owner_id": principal.owner_id.to_string(),
        "session_id": parsed.session_id.to_string(),
        "machine_id": parsed.machine_id,
        "provider": parsed.provider,
        "opaque_source_id": parsed.opaque_source_id,
        "source_epoch": epoch_str,
        "predecessor_source_epoch": parsed.predecessor_source_epoch.map(|u| u.to_string()),
        "epoch_opened_at": parsed.opened_at.to_rfc3339(),
        "range_kind": parsed.range_kind,
        "range_start": parsed.range_start,
        "range_end": parsed.range_end,
        "record_hashes": sealed_raw.record_hashes,
        "envelope_id": parsed.expected_envelope_id,
        "object_hash": sealed_raw.sealed.object_hash,
        "payload_hash": sealed_raw.sealed.payload_hash,
        "compressed_hash": sealed_raw.sealed.object_hash,
        "object_path": sealed_raw.sealed.object_path,
        "uncompressed_size": sealed_raw.sealed.uncompressed_bytes,
        "compressed_size": sealed_raw.sealed.compressed_bytes,
        "provenance_kind": parsed.provenance_kind,
        "render_state": if render_manifest.is_some() { "ready" } else { "pending" },
        "media_refs": parsed.media_refs,
        "projectors": projectors,
        "render_manifest": render_manifest,
        "session_facts": parsed.session_facts,
        "conversation_resets": conversation_resets_from_render(final_render_spec.as_ref()),
        "provider_facts": parsed.provider_facts,
        "sealed_at": Utc::now().to_rfc3339(),
    });
    if !input_link_candidates.is_empty() {
        if let Some(obj) = commit_params.as_object_mut() {
            obj.insert(
                "input_link_candidates".to_string(),
                Value::Array(input_link_candidates),
            );
        }
    }

    // A live envelope's ship trace: noted before the commit, so the wake
    // frame the commit publishes always finds it (`transcript_latency`).
    let ship_trace = parts
        .headers
        .get(crate::transcript_latency::SHIP_TRACE_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::transcript_latency::ShipTrace::parse);
    if let Some(trace) = ship_trace.as_ref() {
        let newest_row_ms = final_render_spec
            .as_ref()
            .and_then(|spec| spec.records.iter().map(|r| r.order_time_us).max())
            .filter(|us| *us > 0)
            .map(|us| us / 1000);
        state.utility.transcript_latency.note_envelope(
            &parsed.session_id.to_string(),
            trace,
            newest_row_ms,
            started,
        );
    }

    let committed = match state
        .catalog
        .call("storage.raw_object.commit.v2", commit_params)
        .await
    {
        Ok(v) => v,
        Err(err) => {
            if ship_trace.is_some() {
                state
                    .utility
                    .transcript_latency
                    .forget(&parsed.session_id.to_string(), started);
            }
            if err.code == "session_deleted" {
                dispose_rejected_sealed_objects(
                    &state,
                    &tenant_id,
                    parsed.session_id,
                    &sealed_raw,
                    sealed_render.as_ref(),
                )
                .await;
            }
            return map_catalog_error(&err);
        }
    };

    let committed_receipt = match validate_durable_receipt(
        committed.get("receipt"),
        &parsed.expected_envelope_id,
        Some(&sealed_raw.sealed.object_hash),
    ) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let created = committed.get("created").and_then(Value::as_bool) == Some(true);
    if ship_trace.is_some() {
        let commit_seq = committed
            .get("commit_seq")
            .or_else(|| committed.pointer("/receipt/commit_seq"))
            .and_then(|v| match v {
                Value::String(s) => s.parse::<i64>().ok(),
                other => other.as_i64(),
            });
        state.utility.transcript_latency.note_committed(
            &parsed.session_id.to_string(),
            started,
            commit_seq.filter(|_| created),
        );
    }
    state.ingest.remember_source_epoch(
        &epoch_str,
        if created {
            Some(parsed.range_end)
        } else {
            None
        },
    );

    // A witnessed envelope the timeline does not serve yet: ingest could not
    // render it, or rendered it into a generation that does not cover the
    // served one (a new normalizer revision). The render shadow takes the
    // session now instead of on its sweep, which skips a session it checked in
    // the last half hour. This is not `host_render_eligible`: only Claude renders
    // inline, but every provider's turns wait on the shadow after a revision
    // change (on 2026-12-26 Codex and Antigravity turns were hidden for 25 min).
    if created
        && carries_witness(&parsed)
        && committed.get("render_served") == Some(&Value::Bool(false))
    {
        state
            .projectors
            .request_render_shadow(&parsed.session_id.to_string());
    }

    if let Some((title, src)) = select_provider_title(&parsed.provider_facts) {
        apply_provider_title_best_effort(&state, parsed.session_id, &title, src).await;
    }

    with_server_ms_header(
        (StatusCode::OK, Json(committed_receipt)).into_response(),
        started,
    )
}

// ---------------------------------------------------------------------------
// 2. POST /api/agents/storage/v2/media/claims
// ---------------------------------------------------------------------------

pub async fn claim_storage_v2_media_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    // A claim only reads which hashes exist, and no Machine Agent release
    // sends a lane on it (the media PUTs that follow carry one). Missing means
    // live; a value that is present must still be a real lane.
    let lane = if req.headers().contains_key("x-longhouse-storage-lane") {
        match parse_storage_lane(req.headers()) {
            Ok(l) => l,
            Err(resp) => return resp,
        }
    } else {
        "live"
    };
    let _lane_permit = match state.ingest.acquire_lane_permit(lane).await {
        Ok(p) => p,
        Err(()) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_backpressured",
                "Storage-v2 ingest lane is at capacity; retry shortly.",
            );
        }
    };
    let content_encoding = match parse_content_encoding(req.headers(), true) {
        Ok(ce) => ce,
        Err(resp) => return resp,
    };
    let (parts, body) = req.into_parts();
    let raw_bytes = match read_bounded_body(
        &parts.headers,
        body,
        MAX_WIRE_BODY_BYTES,
        "storage_envelope_too_large",
        &format!("Storage-v2 wire body exceeds {MAX_WIRE_BODY_BYTES} bytes."),
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let body_bytes = if content_encoding == "zstd" {
        match tokio::task::spawn_blocking(move || {
            decompress_zstd_bounded_wire(&raw_bytes, MAX_WIRE_BODY_BYTES)
        })
        .await
        {
            Ok(Ok(b)) => b,
            Ok(Err(resp)) => return resp,
            Err(_) => {
                return storage_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_worker_failed",
                    "Storage-v2 decompression worker failed.",
                );
            }
        }
    } else {
        raw_bytes
    };
    let payload: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return storage_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "Storage-v2 body is not valid JSON.",
            );
        }
    };
    let Some(obj) = payload.as_object() else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_envelope",
            "Storage-v2 body must be an object.",
        );
    };
    if obj.len() != 1 || !obj.get("items").is_some_and(Value::is_array) {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_media_claim",
            "Media claim fields are invalid.",
        );
    }
    let items = obj["items"].as_array().unwrap();
    if items.len() > MAX_MEDIA_CLAIMS {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_media_claim",
            &format!("Media claims contain more than {MAX_MEDIA_CLAIMS} objects."),
        );
    }

    let mut metadata: BTreeMap<String, (String, i64)> = BTreeMap::new();
    let mut rejected: Vec<Value> = Vec::new();
    for item in items {
        let raw_hash = item
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let validated = (|| -> Result<(String, String, i64), &'static str> {
            let Some(m) = item.as_object() else {
                return Err("invalid_fields");
            };
            if m.len() != 3
                || !["sha256", "mime_type", "byte_size"]
                    .iter()
                    .all(|k| m.contains_key(*k))
            {
                return Err("invalid_fields");
            }
            let sha = m
                .get("sha256")
                .and_then(Value::as_str)
                .filter(|s| is_valid_media_hash(s))
                .ok_or("sha256 must be lowercase SHA-256 hex")?;
            let mime = m
                .get("mime_type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && s.len() <= 255)
                .ok_or("mime_type must be a non-empty string")?;
            if allowed_media_mime_type(Some(mime)).is_none() {
                return Err("unsupported_mime_type");
            }
            let bs_val = m.get("byte_size").unwrap();
            if bs_val.is_boolean() {
                return Err("unsupported_byte_size");
            }
            let bs = bs_val
                .as_i64()
                .filter(|&n| n > 0 && (n as usize) <= MAX_MEDIA_BYTES)
                .ok_or("unsupported_byte_size")?;
            if let Some(prior) = metadata.get(sha) {
                if prior.0 != mime || prior.1 != bs {
                    return Err("conflicting_metadata");
                }
            }
            Ok((sha.to_string(), mime.to_string(), bs))
        })();
        match validated {
            Ok((sha, mime, bs)) => {
                metadata.insert(sha, (mime, bs));
            }
            Err(reason) => {
                rejected.push(json!({"sha256": raw_hash, "reason": reason}));
            }
        }
    }
    if !rejected.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({"needed": [], "present": [], "rejected": rejected})),
        )
            .into_response();
    }

    let hashes: Vec<String> = metadata.keys().cloned().collect();
    let result = match state
        .catalog
        .call(
            "storage.media.exists.batch.v2",
            json!({
                "media_hashes": hashes,
                "owner_id": principal.owner_id.to_string(),
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => return map_catalog_error(&err),
    };
    let Some(rows) = result.get("objects").and_then(Value::as_array) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Media manifest result is invalid.",
        );
    };
    if rows.len() != hashes.len() {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Media manifest result is invalid.",
        );
    }

    let mut needed = Vec::new();
    let mut present = Vec::new();
    for (media_hash, row) in hashes.iter().zip(rows.iter()) {
        let Some(row_obj) = row.as_object() else {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "Media manifest result is invalid.",
            );
        };
        if row_obj.get("media_hash").and_then(Value::as_str) != Some(media_hash.as_str()) {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "Media manifest result is invalid.",
            );
        }
        let state_val = row_obj.get("state").and_then(Value::as_str).unwrap_or("");
        let expected_size = metadata[media_hash].1;
        if state_val == "present"
            && row_obj.get("byte_size").and_then(Value::as_i64) == Some(expected_size)
        {
            present.push(media_hash.clone());
        } else if state_val == "deleted" {
            rejected.push(json!({"sha256": media_hash, "reason": "deleted"}));
        } else {
            needed.push(media_hash.clone());
        }
    }

    (
        StatusCode::OK,
        Json(json!({
            "needed": needed,
            "present": present,
            "rejected": rejected,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 3 & 4. Media read/HEAD/PUT (`/api/agents/storage/v2/media/*` & `/api/media/*`)
// ---------------------------------------------------------------------------

async fn read_storage_v2_media_manifest_internal(
    state: &AppState,
    media_hash: &str,
    owner_id: i64,
) -> Result<(String, Map<String, Value>), Response> {
    if !is_valid_media_hash(media_hash) {
        return Err(storage_error(
            StatusCode::NOT_FOUND,
            "media_not_found",
            "Media object was not found.",
        ));
    }
    let result = state
        .catalog
        .call(
            "storage.media.read.v2",
            json!({
                "media_hash": media_hash,
                "session_id": Value::Null,
                "owner_id": owner_id.to_string(),
                "limit": 1,
            }),
        )
        .await
        .map_err(|err| map_catalog_error(&err))?;

    let media = result.get("media").and_then(Value::as_object);
    if result.get("found").and_then(Value::as_bool) != Some(true)
        || media.and_then(|m| m.get("state")).and_then(Value::as_str) != Some("present")
    {
        return Err(storage_error(
            StatusCode::NOT_FOUND,
            "media_not_found",
            "Media object was not found.",
        ));
    }
    Ok((media_hash.to_string(), media.unwrap().clone()))
}

async fn read_verified_media_bytes_internal(
    state: &AppState,
    media_hash: &str,
    owner_id: i64,
) -> Result<(String, Map<String, Value>, Vec<u8>), Response> {
    let (canonical_hash, media) =
        read_storage_v2_media_manifest_internal(state, media_hash, owner_id).await?;
    let Some(object_path) = media.get("object_path").and_then(Value::as_str) else {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "media_read_failed",
            "Media object failed verification.",
        ));
    };
    let expected_rel = media_object_relative_path(&canonical_hash);
    if object_path != expected_rel {
        return Err(storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "media_read_failed",
            "Media object failed verification.",
        ));
    }
    let objects_root = state.objects_root.clone();
    let hash_owned = canonical_hash.clone();
    let data = tokio::task::spawn_blocking(move || {
        let store = ImmutableObjectStore::new(objects_root);
        store.read_media_blob(&hash_owned, MAX_MEDIA_BYTES)
    })
    .await
    .map_err(|_| {
        storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "media_read_failed",
            "Media object failed verification.",
        )
    })?
    .map_err(|_| {
        storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "media_read_failed",
            "Media object failed verification.",
        )
    })?;
    Ok((canonical_hash, media, data))
}

#[derive(Debug, Deserialize)]
pub struct PutMediaQuery {
    pub thumb_sha256: Option<String>,
    pub derived_from: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
}

pub async fn put_storage_v2_media_handler(
    State(state): State<AppState>,
    AxumPath(media_hash): AxumPath<String>,
    Query(query): Query<PutMediaQuery>,
    req: Request,
) -> Response {
    let importing = req
        .headers()
        .get("x-longhouse-import")
        .is_some_and(|v| v == "history");
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !is_valid_media_hash(&media_hash) {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_media_object",
            "media_hash must be lowercase SHA-256 hex",
        );
    }
    let declared_ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    let Some(mime_type) = allowed_media_mime_type(Some(declared_ct)) else {
        return storage_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Media must be image/png, image/jpeg, image/webp or image/gif.",
        );
    };
    let lane = match parse_storage_lane(req.headers()) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    if let Err(resp) = parse_content_encoding(req.headers(), false) {
        return resp;
    }
    let thumb_hash = match query.thumb_sha256.as_deref().filter(|s| !s.is_empty()) {
        Some(h) if !is_valid_media_hash(h) => {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_media_object",
                "thumb_sha256 must be lowercase SHA-256 hex",
            );
        }
        Some(h) if h == media_hash => {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_media_object",
                "a media object cannot be its own preview",
            );
        }
        Some(h) => Some(h.to_string()),
        None => None,
    };
    let derived_from = match query.derived_from.as_deref().filter(|s| !s.is_empty()) {
        Some(h) if !is_valid_media_hash(h) => {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_media_object",
                "derived_from must be lowercase SHA-256 hex",
            );
        }
        Some(h) => Some(h.to_string()),
        None => None,
    };
    for (name, val) in [("width", query.width), ("height", query.height)] {
        if let Some(v) = val {
            if !(1..=100_000).contains(&v) {
                return storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_media_object",
                    &format!("{name} must be an integer from 1 through 100000"),
                );
            }
        }
    }

    let _permit = match state.ingest.acquire_lane_permit(lane).await {
        Ok(p) => p,
        Err(()) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_lane_busy",
                "Media storage lane is full.",
            );
        }
    };

    let (parts, body) = req.into_parts();
    let data = match read_bounded_body(
        &parts.headers,
        body,
        MAX_MEDIA_BYTES,
        "media_object_too_large",
        &format!("Storage-v2 media object exceeds {MAX_MEDIA_BYTES} bytes."),
    )
    .await
    {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    if data.is_empty() {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "empty_media_object",
            "Media object cannot be empty.",
        );
    }

    let reservation = match state.ingest.budget.reserve(
        state.stored_bytes_ceiling,
        data.len() as u64,
        data.len() as u64,
        importing,
    ) {
        Ok(p) => p,
        Err(resp) => {
            // A retry of an already durable upload requires no new space.
            if let Ok((_, media, existing)) =
                read_verified_media_bytes_internal(&state, &media_hash, principal.owner_id).await
            {
                if existing == data {
                    return (StatusCode::OK,Json(json!({"v":2,"sha256":media_hash,"mime_type":media.get("mime_type"),"byte_size":data.len(),"created":false,"commit_seq":media.get("commit_seq")}))).into_response();
                }
            }
            return resp;
        }
    };
    let byte_size = data.len();
    let object_path = media_object_relative_path(&media_hash);
    let objects_root = state.objects_root.clone();
    let hash_for_seal = media_hash.clone();

    let seal_res = tokio::task::spawn_blocking(move || -> Result<SealedObject, Response> {
        let store = ImmutableObjectStore::new(objects_root);
        store
            .put_media_blob(&hash_for_seal, &data)
            .map_err(|err| match err {
                ObjectStoreError::Validation(msg) => storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_media_object",
                    &msg,
                ),
                ObjectStoreError::PayloadTooLarge(msg) => storage_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "media_object_too_large",
                    &msg,
                ),
                _ => storage_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "storage_worker_unavailable",
                    "Media seal failed.",
                ),
            })
    })
    .await;

    let sealed_media = match seal_res {
        Ok(Ok(s)) => s,
        Ok(Err(resp)) => return resp,
        Err(_) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "storage_worker_unavailable",
                "Media seal failed.",
            );
        }
    };
    let _ = object_path;
    let object_path = sealed_media.object_path;

    let result = match state
        .catalog
        .call(
            "storage.media.commit.v2",
            json!({
                "media_hash": media_hash,
                "state": "present",
                "mime_type": mime_type,
                "byte_size": byte_size,
                "object_path": object_path,
                "session_refs": [],
                "observed_at": Utc::now().to_rfc3339(),
                "thumb_hash": thumb_hash,
                "derived_from": derived_from,
                "width": query.width,
                "height": query.height,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => return map_catalog_error(&err),
    };

    if let Some(p) = reservation {
        p.commit(byte_size as u64, byte_size as u64);
    }
    let Some(media) = result.get("media").and_then(Value::as_object) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Media manifest commit is invalid.",
        );
    };
    if media.get("state").and_then(Value::as_str) != Some("present")
        || media.get("media_hash").and_then(Value::as_str) != Some(media_hash.as_str())
    {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "Media manifest commit is invalid.",
        );
    }

    let _ = principal.owner_id;
    (
        StatusCode::OK,
        Json(json!({
            "v": 2,
            "sha256": media_hash,
            "mime_type": media.get("mime_type").and_then(Value::as_str).unwrap_or(mime_type),
            "byte_size": media.get("byte_size").and_then(Value::as_i64).unwrap_or(byte_size as i64),
            "created": result.get("created").and_then(Value::as_bool) == Some(true),
            "commit_seq": result.get("commit_seq"),
        })),
    )
        .into_response()
}

pub async fn head_storage_v2_media_handler(
    State(state): State<AppState>,
    AxumPath(media_hash): AxumPath<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    match read_storage_v2_media_manifest_internal(&state, &media_hash, principal.owner_id).await {
        Ok((canonical_hash, media)) => {
            let mime = media.get("mime_type").and_then(Value::as_str);
            let byte_size = media.get("byte_size").and_then(Value::as_u64).unwrap_or(0) as usize;
            media_blob_response(&canonical_hash, mime, byte_size, None)
        }
        Err(resp) => resp,
    }
}

pub async fn get_storage_v2_media_blob_handler(
    State(state): State<AppState>,
    AxumPath(media_hash): AxumPath<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    match read_verified_media_bytes_internal(&state, &media_hash, principal.owner_id).await {
        Ok((canonical_hash, media, data)) => {
            let mime = media.get("mime_type").and_then(Value::as_str);
            let len = data.len();
            media_blob_response(&canonical_hash, mime, len, Some(data))
        }
        Err(resp) => resp,
    }
}

#[derive(Debug, Deserialize)]
pub struct BrowserMediaQuery {
    pub mt: Option<String>,
}

pub async fn head_browser_media_handler(
    State(state): State<AppState>,
    AxumPath(sha256): AxumPath<String>,
    Query(query): Query<BrowserMediaQuery>,
    req: Request,
) -> Response {
    let owner_id =
        match authorize_media_caller(req.headers(), &sha256, query.mt.as_deref(), &state).await {
            MediaAuthResult::Owner(id) => id,
            MediaAuthResult::Http(resp) => return resp,
        };
    match read_storage_v2_media_manifest_internal(&state, &sha256, owner_id).await {
        Ok((canonical_hash, media)) => {
            let mime = media.get("mime_type").and_then(Value::as_str);
            let byte_size = media.get("byte_size").and_then(Value::as_u64).unwrap_or(0) as usize;
            media_blob_response(&canonical_hash, mime, byte_size, None)
        }
        Err(resp) => resp,
    }
}

pub async fn get_browser_media_blob_handler(
    State(state): State<AppState>,
    AxumPath(sha256): AxumPath<String>,
    Query(query): Query<BrowserMediaQuery>,
    req: Request,
) -> Response {
    let owner_id =
        match authorize_media_caller(req.headers(), &sha256, query.mt.as_deref(), &state).await {
            MediaAuthResult::Owner(id) => id,
            MediaAuthResult::Http(resp) => return resp,
        };
    match read_verified_media_bytes_internal(&state, &sha256, owner_id).await {
        Ok((canonical_hash, media, data)) => {
            let mime = media.get("mime_type").and_then(Value::as_str);
            let len = data.len();
            media_blob_response(&canonical_hash, mime, len, Some(data))
        }
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// 5. GET /api/agents/storage/v2/sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct StorageSessionsQuery {
    pub before_last_activity_at: Option<String>,
    pub before_session_id: Option<String>,
    pub project: Option<String>,
    pub provider: Option<String>,
    pub include_test: Option<bool>,
    pub limit: Option<i64>,
}

pub async fn list_storage_v2_sessions_handler(
    State(state): State<AppState>,
    Query(query): Query<StorageSessionsQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };

    if query.before_last_activity_at.is_some() != query.before_session_id.is_some() {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_cursor",
            "Timeline cursor fields must both be omitted or both be supplied.",
        );
    }
    let before_at_iso = match query.before_last_activity_at.as_deref() {
        Some(raw) => match DateTime::parse_from_rfc3339(raw) {
            Ok(dt) => Some(dt.with_timezone(&Utc).to_rfc3339()),
            Err(_) => {
                return storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_cursor",
                    "Timeline cursor timestamp must include a UTC offset.",
                );
            }
        },
        None => None,
    };
    let before_sid = match query.before_session_id.as_deref() {
        Some(raw) => match Uuid::parse_str(raw.trim()) {
            Ok(u) => Some(u.hyphenated().to_string()),
            Err(_) => {
                return storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_cursor",
                    "before_session_id must be a valid UUID.",
                );
            }
        },
        None => None,
    };
    if let Some(ref proj) = query.project {
        if proj.is_empty() || proj.len() > 255 {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
                "project must be 1..=255 characters",
            );
        }
    }
    if let Some(ref prov) = query.provider {
        if prov.is_empty() || prov.len() > 32 {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_request",
                "provider must be 1..=32 characters",
            );
        }
    }
    let limit = query.limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            "limit must be between 1 and 100",
        );
    }

    let result = match state
        .catalog
        .call(
            "storage.session.timeline.list.v2",
            json!({
                "owner_id": principal.owner_id.to_string(),
                "before_last_activity_at": before_at_iso,
                "before_session_id": before_sid,
                "project": query.project,
                "provider": query.provider,
                "include_test": query.include_test.unwrap_or(false),
                "limit": limit,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "The session catalog is temporarily unavailable.",
            );
        }
    };
    let Some(sessions) = result.get("sessions").and_then(Value::as_array) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_response_invalid",
            "The session catalog returned an invalid timeline page.",
        );
    };
    let has_more = result.get("has_more").and_then(Value::as_bool) == Some(true);
    let next_cursor = if has_more && !sessions.is_empty() {
        let Some(last) = sessions.last().and_then(Value::as_object) else {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_response_invalid",
                "The session catalog returned an invalid timeline row.",
            );
        };
        json!({
            "before_last_activity_at": last.get("last_activity_at").cloned().unwrap_or(Value::Null),
            "before_session_id": last.get("session_id").cloned().unwrap_or(Value::Null),
        })
    } else {
        Value::Null
    };

    (
        StatusCode::OK,
        Json(json!({
            "v": 2,
            "sessions": sessions,
            "next_cursor": next_cursor,
            "has_more": has_more,
            "commit_seq": result.get("commit_seq"),
            "observed_at": result.get("observed_at"),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 6. GET /api/agents/storage/v2/sessions/{session_id}/events
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct StorageEventsQuery {
    pub cursor: Option<String>,
    pub anchor: Option<String>,
    pub limit: Option<usize>,
    pub branch_mode: Option<String>,
}

pub async fn read_storage_v2_session_events_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    Query(query): Query<StorageEventsQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Ok(session_id) = Uuid::parse_str(session_id_raw.trim()) else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_session_id",
            "session_id must be a valid UUID.",
        );
    };
    let anchor = query.anchor.as_deref().unwrap_or("start");
    if anchor != "start" && anchor != "tail" {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_anchor",
            "anchor must be start or tail",
        );
    }
    let branch_mode = query.branch_mode.as_deref().unwrap_or("all");
    if branch_mode != "head" && branch_mode != "all" {
        return storage_error(
            StatusCode::BAD_REQUEST,
            "invalid_branch_mode",
            "branch_mode must be one of: head, all",
        );
    }
    let limit = query.limit.unwrap_or(100);
    if !(1..=500).contains(&limit) {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_limit",
            "limit must be between 1 and 500",
        );
    }

    let mut decoded_cursor: Option<RenderDetailCursor> = None;
    let mut generation_id_param: Option<String> = None;
    let mut cursor_edge_key: Option<String> = None;
    if let Some(tok) = query.cursor.as_deref().filter(|s| !s.trim().is_empty()) {
        let cur = match decode_render_detail_cursor_token(tok) {
            Ok(c) => c,
            Err(err) => {
                return storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cursor", &err);
            }
        };
        if cur.session_id != session_id {
            return storage_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_cursor",
                "Render cursor belongs to a different session.",
            );
        }
        generation_id_param = Some(cur.render_generation.to_string());
        let edge_time = if anchor == "start" {
            cur.order_time_us
        } else {
            cur.order_time_us.saturating_add(1)
        };
        cursor_edge_key = serde_json::to_string(&json!([edge_time, "", "", "", "", 0, 0])).ok();
        decoded_cursor = Some(cur);
    }

    let manifest = match state
        .catalog
        .call(
            "storage.session.render_manifest.v2",
            json!({
                "session_id": session_id.to_string(),
                "owner_id": principal.owner_id.to_string(),
                "generation_id": generation_id_param,
                "anchor": anchor,
                "after_order_key": if anchor == "start" { cursor_edge_key.as_deref() } else { None },
                "before_order_key": if anchor == "tail" { cursor_edge_key.as_deref() } else { None },
                "limit": RENDER_MANIFEST_LIMIT,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "The session catalog is temporarily unavailable.",
            );
        }
    };

    if manifest.get("deleted").and_then(Value::as_bool) == Some(true)
        || manifest.get("found").and_then(Value::as_bool) != Some(true)
    {
        return storage_error(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Session was not found.",
        );
    }
    if manifest.get("stale_generation").and_then(Value::as_bool) == Some(true) {
        return storage_error_with(
            StatusCode::CONFLICT,
            "stale_generation",
            "The render generation changed; restart pagination from the current generation.",
            json!({
                "current_generation_id": manifest.get("current_generation_id").cloned().unwrap_or(Value::Null),
            }),
            &[],
        );
    }
    if manifest
        .get("current_generation_id")
        .is_none_or(Value::is_null)
    {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "render_not_ready",
            "Raw history is durable but its render generation is not ready.",
        );
    }
    let (Some(generation), Some(objects)) = (
        manifest.get("generation").and_then(Value::as_object),
        manifest.get("objects").and_then(Value::as_array),
    ) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned an invalid render manifest.",
        );
    };
    let Some(abandoned_i64) = manifest.get("abandoned_events").and_then(Value::as_i64) else {
        return storage_error_with(
            StatusCode::SERVICE_UNAVAILABLE,
            "branch_projection_pending",
            "Abandoned event counts require verified semantic repair of this render generation.",
            json!({}),
            &[("Retry-After", "60".to_string())],
        );
    };
    let Some(gen_uuid) = generation
        .get("generation_id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned an invalid render generation.",
        );
    };
    let Some(total_i64) = generation
        .get("event_count")
        .or_else(|| generation.get("total_events"))
        .and_then(Value::as_i64)
    else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned an invalid render generation.",
        );
    };
    if abandoned_i64 < 0 || abandoned_i64 > total_i64 {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "render_manifest_invalid",
            "The catalog returned invalid abandoned event counts.",
        );
    }
    let first_order_key = generation.get("first_order_key").cloned();
    let objects_truncated =
        manifest.get("objects_truncated").and_then(Value::as_bool) == Some(true);
    let descriptors = objects.clone();
    let objects_root = state.objects_root.clone();

    let decoded_objects = match tokio::task::spawn_blocking(
        move || -> Result<Vec<DecodedRenderObject>, ObjectReadError> {
            let mut out = Vec::with_capacity(descriptors.len());
            let mut total_events = 0usize;
            let mut total_bytes = 0usize;
            for desc in &descriptors {
                let Some(obj_path) = desc.get("object_path").and_then(Value::as_str) else {
                    return Err(ObjectReadError::CorruptPayload(
                        "render descriptor missing object_path".to_string(),
                    ));
                };
                let Some(obj_hash) = desc.get("object_hash").and_then(Value::as_str) else {
                    return Err(ObjectReadError::CorruptPayload(
                        "render descriptor missing object_hash".to_string(),
                    ));
                };
                let decoded = read_render_object(&objects_root, obj_path, obj_hash)?;
                if decoded.spec.session_id != session_id
                    || decoded.spec.render_generation != gen_uuid
                    || decoded.object_hash != obj_hash
                {
                    return Err(ObjectReadError::CorruptPayload(
                        "render object does not match its catalog manifest".to_string(),
                    ));
                }
                total_events = total_events.saturating_add(decoded.spec.records.len());
                for rec in &decoded.spec.records {
                    total_bytes = total_bytes.saturating_add(
                        rec.content_text.as_deref().map_or(0, str::len)
                            + rec.tool_output_text.as_deref().map_or(0, str::len),
                    );
                }
                if total_events > MAX_AGGREGATE_RENDER_EVENTS
                    || total_bytes > MAX_AGGREGATE_RENDER_BYTES
                {
                    return Err(ObjectReadError::SizeExceeded(
                        "aggregate render payload exceeds request memory budget".to_string(),
                    ));
                }
                out.push(decoded);
            }
            Ok(out)
        },
    )
    .await
    {
        Ok(Ok(v)) => v,
        _ => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "render_read_failed",
                "The immutable render generation could not be verified.",
            );
        }
    };

    let page = project_render_events_page(
        session_id,
        gen_uuid,
        &decoded_objects,
        branch_mode,
        PageCut {
            anchor,
            cursor: decoded_cursor.as_ref(),
            limit,
            older_unloaded: objects_truncated && anchor == "tail",
            newer_unloaded: objects_truncated && anchor != "tail",
            ..Default::default()
        },
        total_i64 as usize,
        abandoned_i64 as usize,
        first_order_key.as_ref(),
    );

    (
        StatusCode::OK,
        Json(json!({
            "v": 2,
            "session_id": session_id.to_string(),
            "generation_id": gen_uuid.to_string(),
            "branch_mode": branch_mode,
            "events": page.events(),
            "next_cursor": page.next_cursor,
            "has_more": page.has_more,
            "total": page.total,
            "abandoned_events": page.abandoned_events,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 7. GET /api/agents/storage/v2/sessions/{session_id}/raw
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct StorageRawQuery {
    pub cursor: Option<String>,
    pub max_objects: Option<i64>,
}

pub async fn read_storage_v2_session_raw_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    Query(query): Query<StorageRawQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Ok(session_id) = Uuid::parse_str(session_id_raw.trim()) else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_session_id",
            "session_id must be a valid UUID.",
        );
    };
    let max_objects = query.max_objects.unwrap_or(1);
    if !(1..=64).contains(&max_objects) {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_max_objects",
            "max_objects must be between 1 and 64.",
        );
    }

    let after_source_key = match query.cursor.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(tok) => {
            let after = match decode_raw_export_cursor_token(tok) {
                Ok(c) => c,
                Err(err) => {
                    return storage_error(StatusCode::UNPROCESSABLE_ENTITY, "invalid_cursor", &err);
                }
            };
            if after.session_id != session_id {
                return storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_cursor",
                    "Raw cursor belongs to a different session.",
                );
            }
            serde_json::to_string(&json!([
                after.machine_id,
                after.provider,
                after.opaque_source_id,
                after.source_epoch.to_string(),
                format!("{:020}", after.range_start),
                after.envelope_id,
            ]))
            .ok()
        }
        None => None,
    };

    let manifest = match state
        .catalog
        .call(
            "storage.session.raw_manifest.v2",
            json!({
                "session_id": session_id.to_string(),
                "owner_id": principal.owner_id.to_string(),
                "after_source_key": after_source_key,
                "limit": max_objects,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "The session catalog is temporarily unavailable.",
            );
        }
    };
    if manifest.get("deleted").and_then(Value::as_bool) == Some(true)
        || manifest.get("found").and_then(Value::as_bool) != Some(true)
    {
        return storage_error(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Session was not found.",
        );
    }
    let Some(objects) = manifest.get("objects").and_then(Value::as_array) else {
        return storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "raw_manifest_invalid",
            "The catalog returned an invalid raw manifest.",
        );
    };
    if objects.is_empty() {
        return (
            StatusCode::OK,
            Json(json!({
                "v": 2,
                "session_id": session_id.to_string(),
                "object": Value::Null,
                "objects": [],
                "records": [],
                "next_cursor": Value::Null,
                "has_more": false,
            })),
        )
            .into_response();
    }

    let objects_owned = objects.clone();
    let total_listed = objects_owned.len();
    let objects_truncated =
        manifest.get("objects_truncated").and_then(Value::as_bool) == Some(true);
    let objects_root = state.objects_root.clone();

    let read_res = tokio::task::spawn_blocking(
        move || -> Result<(Vec<Value>, Vec<Value>, Option<RawExportCursor>, usize), String> {
            let mut object_metas = Vec::new();
            let mut exported_records = Vec::new();
            let mut last_cursor: Option<RawExportCursor> = None;
            let mut total_record_bytes = 0usize;
            let mut consumed = 0usize;

            for item in &objects_owned {
                let obj = item
                    .as_object()
                    .ok_or_else(|| "invalid raw-object row".to_string())?;
                let obj_path = obj
                    .get("object_path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing object_path".to_string())?;
                let obj_hash = obj
                    .get("object_hash")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing object_hash".to_string())?;
                let expected_env = obj
                    .get("envelope_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing envelope_id".to_string())?;

                let expected_tenant = obj.get("tenant_id").and_then(Value::as_str);
                let decoded = read_raw_object(&objects_root, obj_path, obj_hash, expected_tenant)
                    .map_err(|e| e.to_string())?;
                let spec = &decoded.spec;
                if spec.session_id != session_id
                    || decoded.envelope_id != expected_env
                    || decoded.object_hash != obj_hash
                {
                    return Err("raw object does not match its catalog manifest".to_string());
                }
                let item_bytes: usize = spec.records.iter().map(|r| r.data.len()).sum();
                if consumed > 0
                    && total_record_bytes.saturating_add(item_bytes) > MAX_RAW_EXPORT_PAGE_BYTES
                {
                    break;
                }
                object_metas.push(json!({
                    "envelope_id": decoded.envelope_id,
                    "machine_id": spec.machine_id,
                    "provider": spec.provider,
                    "opaque_source_id": spec.opaque_source_id,
                    "source_epoch": spec.source_epoch.to_string(),
                    "range_kind": spec.range_kind,
                    "range_start": spec.range_start,
                    "range_end": spec.range_end,
                    "provenance_kind": spec.provenance_kind,
                }));
                for rec in &spec.records {
                    exported_records.push(json!({
                        "source_position": rec.source_position,
                        "opaque_source_id": spec.opaque_source_id,
                        "data_b64": BASE64_STANDARD.encode(&rec.data),
                    }));
                }
                last_cursor = Some(RawExportCursor {
                    session_id,
                    machine_id: spec.machine_id.clone(),
                    provider: spec.provider.clone(),
                    opaque_source_id: spec.opaque_source_id.clone(),
                    source_epoch: spec.source_epoch,
                    range_start: spec.range_start,
                    envelope_id: decoded.envelope_id.clone(),
                });
                total_record_bytes = total_record_bytes.saturating_add(item_bytes);
                consumed += 1;
                if total_record_bytes >= MAX_RAW_EXPORT_PAGE_BYTES {
                    break;
                }
            }
            Ok((object_metas, exported_records, last_cursor, consumed))
        },
    )
    .await;

    let (object_metas, exported_records, last_cursor, consumed) = match read_res {
        Ok(Ok(v)) => v,
        _ => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "raw_read_failed",
                "The immutable raw object could not be verified.",
            );
        }
    };

    let has_more = (consumed < total_listed) || objects_truncated;
    let next_cursor = if has_more {
        last_cursor
            .as_ref()
            .and_then(|c| raw_export_cursor_token(c).ok())
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(json!({
            "v": 2,
            "session_id": session_id.to_string(),
            "object": object_metas.first().cloned().unwrap_or(Value::Null),
            "objects": object_metas,
            "records": exported_records,
            "next_cursor": next_cursor,
            "has_more": has_more,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 8. GET & PUT /api/agents/storage/v2/sessions/{session_id}/native-state
// ---------------------------------------------------------------------------

pub fn normalize_native_state_provider(raw: &str) -> Result<String, String> {
    let cleaned = raw.trim().to_ascii_lowercase();
    if SUPPORTED_NATIVE_STATE_PROVIDERS.contains(&cleaned.as_str()) {
        Ok(cleaned)
    } else {
        let label = if cleaned.is_empty() {
            "<empty>"
        } else {
            &cleaned
        };
        Err(format!("Unsupported native-state provider: {label}"))
    }
}

pub fn validate_native_state_headers(
    provider_raw: &str,
    thread_id_raw: &str,
    sha256_raw: &str,
) -> Result<(String, String, String), String> {
    let provider = normalize_native_state_provider(provider_raw)?;
    let thread_id = Uuid::parse_str(thread_id_raw.trim())
        .map(|u| u.hyphenated().to_string())
        .map_err(|_| "provider_thread_id must be a valid UUID".to_string())?;
    let sha = sha256_raw.trim().to_ascii_lowercase();
    if !is_valid_media_hash(&sha) {
        return Err(
            "X-Longhouse-State-Sha256 must be a 64-character hex SHA-256 digest".to_string(),
        );
    }
    Ok((provider, thread_id, sha))
}

pub(crate) fn native_state_session_dir(
    data_dir: &Path,
    owner_id: i64,
    session_id: Uuid,
) -> PathBuf {
    data_dir
        .join("continuation-state")
        .join(owner_id.to_string())
        .join(session_id.to_string())
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn create_private_temp_file(dir: &Path, prefix: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..8 {
        let candidate = dir.join(format!(".{prefix}.{}.tmp", Uuid::new_v4().simple()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        match opts.open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate private temp file",
    ))
}

fn write_json_atomic(path: &Path, payload: &Value) -> std::io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing parent"))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("meta.json");
    let (tmp_path, mut file) = create_private_temp_file(parent, name)?;
    let write_res = (|| -> std::io::Result<()> {
        let bytes = serde_json::to_vec(payload)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    write_res
}

fn prune_owner_native_state_cache(owner_dir: &Path, keep_session_dir: &Path, budget_bytes: u64) {
    const STALE_TMP_AGE: Duration = Duration::from_secs(600);
    let Ok(rd) = std::fs::read_dir(owner_dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(sym_meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if sym_meta.file_type().is_symlink() || !sym_meta.is_dir() {
            continue;
        }
        let Ok(items) = std::fs::read_dir(&path) else {
            continue;
        };
        let mut has_blob = false;
        let mut has_inflight_tmp = false;
        let mut dir_size: u64 = 0;
        let mut newest = std::time::UNIX_EPOCH;
        for item in items.flatten() {
            let item_path = item.path();
            let Ok(meta) = std::fs::symlink_metadata(&item_path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let fname = item.file_name();
            let fname_str = fname.to_string_lossy();
            if fname_str.ends_with(".tmp") {
                let is_stale = meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .is_some_and(|age| age > STALE_TMP_AGE);
                if is_stale {
                    let _ = std::fs::remove_file(&item_path);
                } else {
                    has_inflight_tmp = true;
                }
                continue;
            }
            if fname_str.ends_with(".db.zst") {
                has_blob = true;
            }
            dir_size = dir_size.saturating_add(meta.len());
            if let Ok(mtime) = meta.modified() {
                if mtime > newest {
                    newest = mtime;
                }
            }
        }
        if !has_blob {
            if !has_inflight_tmp {
                let _ = std::fs::remove_dir(&path);
            }
            continue;
        }
        total_bytes = total_bytes.saturating_add(dir_size);
        if !has_inflight_tmp {
            entries.push((newest, dir_size, path));
        }
    }
    if total_bytes <= budget_bytes {
        return;
    }
    entries.sort_by_key(|(mtime, _, _)| *mtime);
    let keep_canon = std::fs::canonicalize(keep_session_dir).ok();
    for (_, size, dir) in entries {
        if total_bytes <= budget_bytes {
            break;
        }
        if keep_canon
            .as_ref()
            .is_some_and(|k| std::fs::canonicalize(&dir).ok().as_ref() == Some(k))
        {
            continue;
        }
        if let Ok(items) = std::fs::read_dir(&dir) {
            for item in items.flatten() {
                if !item.file_name().to_string_lossy().ends_with(".tmp") {
                    let _ = std::fs::remove_file(item.path());
                }
            }
        }
        let _ = std::fs::remove_dir(&dir);
        total_bytes = total_bytes.saturating_sub(size);
    }
}

async fn verify_owned_session_exists(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
) -> Result<(), Response> {
    let manifest = state
        .catalog
        .call(
            "storage.session.raw_manifest.v2",
            json!({
                "session_id": session_id.to_string(),
                "owner_id": owner_id.to_string(),
                "after_source_key": Value::Null,
                "limit": 1,
            }),
        )
        .await
        .map_err(|_| {
            storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_unavailable",
                "The session catalog is temporarily unavailable.",
            )
        })?;
    if manifest.get("deleted").and_then(Value::as_bool) == Some(true)
        || manifest.get("found").and_then(Value::as_bool) != Some(true)
    {
        return Err(storage_error(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "Session was not found.",
        ));
    }
    Ok(())
}

pub async fn put_storage_v2_session_native_state_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Ok(session_id) = Uuid::parse_str(session_id_raw.trim()) else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_session_id",
            "session_id must be a valid UUID.",
        );
    };
    if let Err(resp) = verify_owned_session_exists(&state, session_id, principal.owner_id).await {
        return resp;
    }

    let run_id = req
        .headers()
        .get("x-longhouse-run-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let provider_hdr = req
        .headers()
        .get("x-longhouse-provider")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let thread_hdr = req
        .headers()
        .get("x-longhouse-provider-thread-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let sha_hdr = req
        .headers()
        .get("x-longhouse-state-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let (provider, provider_thread_id, expected_sha256) =
        match validate_native_state_headers(provider_hdr, thread_hdr, sha_hdr) {
            Ok(v) => v,
            Err(msg) => {
                return storage_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_native_state",
                    &msg,
                );
            }
        };

    // Fast reject if declared Content-Length exceeds 96 MiB.
    if let Some(cl) = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if cl > MAX_NATIVE_STATE_COMPRESSED_BYTES {
            return storage_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "native_state_too_large",
                &format!("Native state upload exceeds {MAX_NATIVE_STATE_COMPRESSED_BYTES} bytes"),
            );
        }
    }

    let session_dir = native_state_session_dir(&state.data_dir, principal.owner_id, session_id);
    let reservation = match state.ingest.budget.reserve(
        state.stored_bytes_ceiling,
        MAX_NATIVE_STATE_COMPRESSED_BYTES as u64,
        0,
        false,
    ) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let blob_dest = session_dir.join(format!("{provider}.db.zst"));
    let meta_dest = session_dir.join(format!("{provider}.meta.json"));

    let session_dir_init = session_dir.clone();
    let provider_prefix = format!("{provider}.db.zst");
    let (tmp_path, mut tmp_file) = match tokio::task::spawn_blocking(move || {
        create_private_dir(&session_dir_init)?;
        create_private_temp_file(&session_dir_init, &provider_prefix)
    })
    .await
    {
        Ok(Ok(pair)) => pair,
        _ => {
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "native_state_storage_failed",
                "Failed to open native state staging file.",
            );
        }
    };

    // Stream request body directly into the temp file while hashing + enforcing the 96 MiB cap.
    let mut stream = req.into_body().into_data_stream();
    let mut hasher = Sha256::new();
    let mut total_bytes: usize = 0;
    let mut magic_prefix = Vec::with_capacity(ZSTD_MAGIC.len());

    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(_) => {
                drop(tmp_file);
                let _ = std::fs::remove_file(&tmp_path);
                return storage_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_native_state",
                    "Failed to read native state upload stream.",
                );
            }
        };
        if chunk.is_empty() {
            continue;
        }
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > MAX_NATIVE_STATE_COMPRESSED_BYTES {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return storage_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "native_state_too_large",
                &format!("Native state upload exceeds {MAX_NATIVE_STATE_COMPRESSED_BYTES} bytes"),
            );
        }
        if magic_prefix.len() < ZSTD_MAGIC.len() {
            let need = ZSTD_MAGIC.len() - magic_prefix.len();
            let take = need.min(chunk.len());
            magic_prefix.extend_from_slice(&chunk[..take]);
        }
        hasher.update(&chunk);
        if tmp_file.write_all(&chunk).is_err() {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return storage_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "native_state_storage_failed",
                "Failed to write native state snapshot.",
            );
        }
    }

    if total_bytes == 0 {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_native_state",
            "Native state upload body is empty",
        );
    }
    if magic_prefix.as_slice() != ZSTD_MAGIC {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_native_state",
            "Native state upload must be a zstd-compressed archive",
        );
    }
    let actual_sha = hex_lower(&hasher.finalize());
    if actual_sha != expected_sha256 {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_native_state",
            "Native state SHA-256 mismatch",
        );
    }

    let origin_device_id = principal
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let meta = json!({
        "session_id": session_id.to_string(),
        "provider": provider,
        "provider_thread_id": provider_thread_id,
        "sha256": actual_sha,
        "compressed_bytes": total_bytes,
        "origin_device_id": origin_device_id,
        "exported_at": Utc::now().to_rfc3339(),
        "run_id": run_id,
    });
    let meta_for_write = meta.clone();

    // Serialize only publication, after streaming. A slow checkpoint from a
    // previous turn must never evict a newer turn's offline resume state.
    static PUBLISH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _publish = PUBLISH.lock().await;
    let current = state.catalog.call(
        "session.shadow_state.read.v2",
        json!({"session_id": session_id.to_string(), "owner_id": principal.owner_id}),
    ).await;
    if !current.is_ok_and(|snapshot| {
        snapshot["found"] == true
            && snapshot.pointer("/legacy_facts/latest_run/id").and_then(Value::as_str)
                == run_id.as_deref().filter(|s| !s.is_empty())
    }) {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return storage_error(
            StatusCode::CONFLICT,
            "stale_native_state",
            "This checkpoint no longer matches the latest turn.",
        );
    }

    let commit_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        tmp_file.flush()?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        std::fs::rename(&tmp_path, &blob_dest)?;
        write_json_atomic(&meta_dest, &meta_for_write)?;
        if let Some(owner_dir) = session_dir.parent() {
            prune_owner_native_state_cache(
                owner_dir,
                &session_dir,
                NATIVE_STATE_CACHE_BUDGET_BYTES,
            );
        }
        Ok(())
    })
    .await;

    match commit_res {
        Ok(Ok(())) => {
            if let Some(p) = reservation {
                p.commit(total_bytes as u64, 0);
            }
            (StatusCode::OK, Json(meta)).into_response()
        }
        _ => storage_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "native_state_storage_failed",
            "Failed to finalize native state snapshot.",
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct GetNativeStateQuery {
    pub provider: Option<String>,
}

pub async fn get_storage_v2_session_native_state_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    Query(query): Query<GetNativeStateQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let Ok(session_id) = Uuid::parse_str(session_id_raw.trim()) else {
        return storage_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_session_id",
            "session_id must be a valid UUID.",
        );
    };
    if let Err(resp) = verify_owned_session_exists(&state, session_id, principal.owner_id).await {
        return resp;
    }

    let provider_req = query.provider.as_deref().unwrap_or("antigravity");
    let Ok(provider) = normalize_native_state_provider(provider_req) else {
        return storage_error(
            StatusCode::NOT_FOUND,
            "native_state_not_found",
            "No native state snapshot is available for this session.",
        );
    };

    let session_dir = native_state_session_dir(&state.data_dir, principal.owner_id, session_id);
    let blob_path = session_dir.join(format!("{provider}.db.zst"));
    let meta_path = session_dir.join(format!("{provider}.meta.json"));
    let expected_provider = provider.clone();

    let found = tokio::task::spawn_blocking(move || -> Option<(Vec<u8>, Value)> {
        if !blob_path.is_file() || !meta_path.is_file() {
            return None;
        }
        let meta_str = std::fs::read_to_string(&meta_path).ok()?;
        let meta: Value = serde_json::from_str(&meta_str).ok()?;
        let meta_provider = meta
            .get("provider")
            .and_then(Value::as_str)?
            .trim()
            .to_ascii_lowercase();
        if meta_provider != expected_provider {
            return None;
        }
        let blob_meta = std::fs::metadata(&blob_path).ok()?;
        if blob_meta.len() as usize > MAX_NATIVE_STATE_COMPRESSED_BYTES {
            return None;
        }
        let bytes = std::fs::read(&blob_path).ok()?;
        Some((bytes, meta))
    })
    .await;

    let (bytes, meta) = match found {
        Ok(Some(v)) => v,
        _ => {
            return storage_error(
                StatusCode::NOT_FOUND,
                "native_state_not_found",
                "No native state snapshot is available for this session.",
            );
        }
    };

    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zstd"),
    );
    let hdr_provider = meta
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(&provider);
    let hdr_thread = meta
        .get("provider_thread_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let hdr_sha = meta.get("sha256").and_then(Value::as_str).unwrap_or("");
    if let Ok(v) = HeaderValue::from_str(hdr_provider) {
        headers.insert(HeaderName::from_static("x-longhouse-provider"), v);
    }
    if let Ok(v) = HeaderValue::from_str(hdr_thread) {
        headers.insert(HeaderName::from_static("x-longhouse-provider-thread-id"), v);
    }
    if let Ok(v) = HeaderValue::from_str(hdr_sha) {
        headers.insert(HeaderName::from_static("x-longhouse-state-sha256"), v);
    }
    resp
}

// ---------------------------------------------------------------------------
// 9. GET /api/agents/ingest-health
// ---------------------------------------------------------------------------

/// Project bounded `storage.health.v2` catalog facts and the shape canary's
/// `unrecognized_shapes` into the public `IngestHealthResponse` contract.
pub fn shape_ingest_health_response(
    facts: &Value,
    now: DateTime<Utc>,
    threshold_hours: f64,
    online_threshold_minutes: i64,
    unrecognized_shapes: Value,
) -> Value {
    let session_count = facts
        .get("session_count")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let media_repair_refs = facts
        .get("media_repair_refs")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let media_repair_bytes = facts
        .get("media_repair_bytes")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let last_session_at = facts
        .get("last_session_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc);
    let last_heartbeat_at = facts
        .get("last_heartbeat_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc);

    let last_session_at_iso = last_session_at.map(|dt| {
        let s = dt.to_rfc3339();
        s.strip_suffix("+00:00")
            .map(|p| format!("{p}Z"))
            .unwrap_or(s)
    });

    let (status_str, gap_hours): (&str, Option<f64>) =
        if session_count == 0 || last_session_at.is_none() {
            ("unknown", None)
        } else if threshold_hours == 0.0 {
            ("ok", None)
        } else {
            let last_dt = last_session_at.unwrap();
            let elapsed_secs = (now - last_dt).num_milliseconds().max(0) as f64 / 1000.0;
            let raw_gap = elapsed_secs / 3600.0;
            let rounded_gap = (raw_gap * 100.0).round() / 100.0;
            if raw_gap < threshold_hours {
                ("ok", Some(rounded_gap))
            } else {
                let cutoff = now - ChronoDuration::minutes(online_threshold_minutes);
                let st = if last_heartbeat_at.is_some_and(|hb| hb >= cutoff) {
                    "stale"
                } else {
                    "device_offline"
                };
                (st, Some(rounded_gap))
            }
        };

    json!({
        "status": status_str,
        "last_session_at": last_session_at_iso,
        "gap_hours": gap_hours,
        "threshold_hours": threshold_hours,
        "session_count": session_count,
        "media_repair_refs": media_repair_refs,
        "media_repair_bytes": media_repair_bytes,
        // The catalogs are compiled in (crate::shape_canary), so the canary is always on.
        "shape_canary": "on",
        "unrecognized_shapes": unrecognized_shapes,
        "fidelity_anomalies": facts.get("fidelity_anomalies").cloned().unwrap_or_else(|| json!([])),
        "fidelity_canary_observed": facts["fidelity_canary_observed"].as_u64().unwrap_or(0),
        "fidelity_canary_overflowed": 0,
    })
}

pub async fn get_ingest_health_handler(State(state): State<AppState>, req: Request) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let facts = match state
        .catalog
        .call(
            "storage.health.v2",
            json!({ "owner_id": principal.owner_id.to_string() }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({
                    "detail": {
                        "code": "catalog_unavailable",
                        "message": "Catalog health is temporarily unavailable.",
                    }
                })),
            )
                .into_response();
        }
    };

    let body = shape_ingest_health_response(
        &facts,
        Utc::now(),
        state.ingest.ingest_stale_threshold_hours,
        state.ingest.device_online_threshold_minutes,
        state.ingest.shape_canary.snapshot(),
    );
    (StatusCode::OK, Json(body)).into_response()
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn mint_test_media_url_token(
        owner_id: i64,
        sha256: &str,
        expires_at: i64,
        secret: &str,
    ) -> String {
        let payload = format!(
            "{MEDIA_URL_TOKEN_VERSION}.{owner_id}.{expires_at}.{}",
            sha256.trim().to_ascii_lowercase()
        );
        let payload_b64 = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(hmac::sign(&key, payload.as_bytes()).as_ref());
        format!("{payload_b64}.{sig}")
    }

    #[test]
    fn route_registration_has_zero_path_conflicts() {
        // Verify our 13 routes register cleanly and merge without conflict alongside the
        // 6 existing routes from `routes_storage.rs`.
        let r: Router<AppState> = Router::new()
            .route(
                "/api/agents/storage/v2/capabilities",
                get(crate::routes_storage::storage_v2_capabilities_handler),
            )
            .route(
                "/api/agents/storage/v2/sources/resume",
                post(crate::routes_storage::storage_v2_source_resume_handler),
            )
            .route(
                "/api/agents/storage/v2/source-epochs/{source_epoch}/manifest",
                get(crate::routes_storage::storage_v2_source_epoch_manifest_handler),
            )
            .route(
                "/api/agents/machine-presence/policy",
                get(crate::routes_storage::machine_presence_policy_handler),
            )
            .route(
                "/api/agents/machine-presence",
                post(crate::routes_storage::machine_presence_update_handler),
            )
            .route(
                "/api/agents/machine-sleeps",
                post(crate::routes_storage::machine_sleeps_handler),
            )
            .merge(router());
        drop(r);
    }

    #[test]
    fn media_hash_validation_accepts_only_64_lowercase_hex() {
        let valid = "a".repeat(64);
        assert!(is_valid_media_hash(&valid));
        assert!(is_valid_media_hash(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        ));
        assert!(!is_valid_media_hash(&"A".repeat(64)));
        assert!(!is_valid_media_hash(&"a".repeat(63)));
        assert!(!is_valid_media_hash(&"a".repeat(65)));
        assert!(!is_valid_media_hash(&format!("{}g", "a".repeat(63))));
        assert!(!is_valid_media_hash(""));
        assert!(!is_valid_media_hash("../etc/passwd"));
    }

    #[test]
    fn content_type_sanitization_and_media_safety_headers() {
        assert_eq!(
            allowed_media_mime_type(Some("image/png")),
            Some("image/png")
        );
        assert_eq!(
            allowed_media_mime_type(Some("IMAGE/JPEG; charset=binary")),
            Some("image/jpeg")
        );
        assert_eq!(
            allowed_media_mime_type(Some("image/webp")),
            Some("image/webp")
        );
        assert_eq!(
            allowed_media_mime_type(Some("image/gif")),
            Some("image/gif")
        );
        // Active content types must never pass the allowlist.
        assert_eq!(allowed_media_mime_type(Some("image/svg+xml")), None);
        assert_eq!(allowed_media_mime_type(Some("text/html")), None);
        assert_eq!(
            allowed_media_mime_type(Some("application/javascript")),
            None
        );
        assert_eq!(allowed_media_mime_type(None), None);

        let (ct_ok, hdrs_ok) = media_safety_headers(Some("image/png; version=1"));
        assert_eq!(ct_ok, "image/png");
        assert!(hdrs_ok.contains(&("X-Content-Type-Options", "nosniff")));
        assert!(hdrs_ok.contains(&("Content-Security-Policy", MEDIA_CONTENT_SECURITY_POLICY)));
        assert!(!hdrs_ok.iter().any(|(k, _)| *k == "Content-Disposition"));

        let (ct_bad, hdrs_bad) = media_safety_headers(Some("image/svg+xml"));
        assert_eq!(ct_bad, "application/octet-stream");
        assert!(hdrs_bad.contains(&("Content-Disposition", "attachment")));
        assert!(hdrs_bad.contains(&("X-Content-Type-Options", "nosniff")));

        let hash = "b".repeat(64);
        let resp = media_blob_response(&hash, Some("image/webp"), 42, None);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "private, max-age=31536000, immutable"
        );
        assert_eq!(
            resp.headers().get("x-content-type-options").unwrap(),
            "nosniff"
        );
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "image/webp"
        );
        assert_eq!(resp.headers().get(header::CONTENT_LENGTH).unwrap(), "42");
        assert_eq!(
            resp.headers().get(header::ETAG).unwrap(),
            &format!("\"{hash}\"")
        );
    }

    #[test]
    fn media_url_token_enforces_owner_hash_signature_and_expiry() {
        let secret = "test-media-token-secret-xyz";
        let hash = "c".repeat(64);
        let other_hash = "d".repeat(64);
        let now = 1_800_000_000_i64;
        let tok = mint_test_media_url_token(7, &hash, now + 3600, secret);

        assert_eq!(parse_media_url_token(&tok, &hash, secret, now), Some(7));
        assert_eq!(parse_media_url_token(&tok, &other_hash, secret, now), None);
        assert_eq!(
            parse_media_url_token(&tok, &hash, "wrong-secret", now),
            None
        );
        assert_eq!(parse_media_url_token(&tok, &hash, secret, now + 3600), None);
        assert_eq!(
            parse_media_url_token(&format!("{tok}tamper"), &hash, secret, now),
            None
        );
    }

    #[test]
    fn native_state_validation_and_size_bounds() {
        let valid_thread = "11111111-1111-4111-8111-111111111111";
        let valid_payload = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x58, 0x00, 0x00, 0x00];
        let valid_sha = sha256_hex_bytes(&valid_payload);

        // Header validation
        let (prov, tid, sha) =
            validate_native_state_headers("AntiGravity", valid_thread, &valid_sha.to_uppercase())
                .unwrap();
        assert_eq!(prov, "antigravity");
        assert_eq!(tid, valid_thread);
        assert_eq!(sha, valid_sha);

        assert!(validate_native_state_headers("claude", valid_thread, &valid_sha).is_err());
        assert!(validate_native_state_headers("antigravity", "not-a-uuid", &valid_sha).is_err());
        assert!(validate_native_state_headers("antigravity", valid_thread, "deadbeef").is_err());

        assert_eq!(MAX_NATIVE_STATE_COMPRESSED_BYTES, 96 * 1024 * 1024);
    }

    #[test]
    fn ingest_health_response_shaping_covers_all_states() {
        let now = DateTime::parse_from_rfc3339("2026-12-14T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // 1. No sessions -> unknown
        let unknown = shape_ingest_health_response(
            &json!({
                "session_count": 0,
                "last_session_at": Value::Null,
                "last_heartbeat_at": Value::Null,
                "media_repair_refs": 0,
                "media_repair_bytes": 0,
            }),
            now,
            4.0,
            15,
            json!([]),
        );
        assert_eq!(unknown["status"], "unknown");
        assert_eq!(unknown["gap_hours"], Value::Null);
        assert_eq!(unknown["threshold_hours"], 4.0);
        assert_eq!(unknown["shape_canary"], "on");
        assert_eq!(unknown["unrecognized_shapes"], json!([]));
        assert_eq!(unknown["fidelity_anomalies"], json!([]));
        assert_eq!(unknown["fidelity_canary_observed"], 0);
        assert_eq!(unknown["fidelity_canary_overflowed"], 0);

        // 2. Fresh session (< threshold_hours) -> ok
        let ok_resp = shape_ingest_health_response(
            &json!({
                "session_count": 12,
                "last_session_at": "2026-12-14T16:30:00Z",
                "last_heartbeat_at": "2026-12-14T17:58:00Z",
                "media_repair_refs": 2,
                "media_repair_bytes": 4096,
            }),
            now,
            4.0,
            15,
            json!([]),
        );
        assert_eq!(ok_resp["status"], "ok");
        assert_eq!(ok_resp["gap_hours"], 1.5);
        assert_eq!(ok_resp["session_count"], 12);
        assert_eq!(ok_resp["media_repair_refs"], 2);
        assert_eq!(ok_resp["media_repair_bytes"], 4096);

        // 3. Stale session + recent heartbeat -> stale
        let stale = shape_ingest_health_response(
            &json!({
                "session_count": 5,
                "last_session_at": "2026-12-14T12:00:00Z",
                "last_heartbeat_at": "2026-12-14T17:50:00Z",
                "media_repair_refs": 0,
                "media_repair_bytes": 0,
            }),
            now,
            4.0,
            15,
            json!([]),
        );
        assert_eq!(stale["status"], "stale");
        assert_eq!(stale["gap_hours"], 6.0);

        // 4. Stale session + old/no heartbeat -> device_offline
        let offline = shape_ingest_health_response(
            &json!({
                "session_count": 5,
                "last_session_at": "2026-12-14T12:00:00Z",
                "last_heartbeat_at": "2026-12-14T17:00:00Z",
                "media_repair_refs": 0,
                "media_repair_bytes": 0,
            }),
            now,
            4.0,
            15,
            json!([]),
        );
        assert_eq!(offline["status"], "device_offline");
        assert_eq!(offline["gap_hours"], 6.0);

        // 5. Disabled threshold (0.0) -> ok with null gap_hours
        let disabled = shape_ingest_health_response(
            &json!({
                "session_count": 5,
                "last_session_at": "2026-12-14T00:00:00Z",
                "last_heartbeat_at": Value::Null,
            }),
            now,
            0.0,
            15,
            json!([]),
        );
        assert_eq!(disabled["status"], "ok");
        assert_eq!(disabled["gap_hours"], Value::Null);
    }

    #[test]
    fn ingest_runtime_state_is_isolated_per_tenant_and_bounds_epochs() {
        let a = IngestRuntimeState::with_config("tenant-a".to_string(), 4, 2, 4.0, 15);
        let b = IngestRuntimeState::with_config("tenant-b".to_string(), 4, 2, 4.0, 15);

        a.remember_source_epoch("ep-1", Some(128));
        assert!(a.epoch_is_known("ep-1"));
        assert!(a.continues_last_commit("ep-1", 128));
        assert!(!a.continues_last_commit("ep-1", 64));
        assert!(!b.epoch_is_known("ep-1"));
    }

    /// An auth-disabled tenant with its catalog in-process under `root`.
    fn open_test_tenant(
        root: &Path,
        host: Arc<crate::context::HostContext>,
    ) -> crate::context::TenantContext {
        use crate::auth::AuthConfig;
        use crate::context::{TenantConfig, TenantContext};

        let objects_root = root.join("objects-v2");
        std::fs::create_dir_all(&objects_root).unwrap();
        let mut cfg = TenantConfig::from_cli_and_env(
            Some(root.join("live.db")),
            None,
            None,
            None,
            None,
            Some(objects_root),
            Some("boot-shape-canary".to_string()),
            AuthConfig {
                auth_disabled: true,
                jwt_secret: None,
                default_owner_id: 1,
                control_plane_auth: false,
            },
        )
        .unwrap();
        cfg.data_dir = root.join("data");
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let tenant = TenantContext::open(host, cfg).unwrap();
        rusqlite::Connection::open(root.join("live.db"))
            .unwrap()
            .execute(
                "INSERT OR IGNORE INTO users (id, email, is_active) VALUES (1, 'test@example.com', 1)",
                [],
            )
            .unwrap();
        tenant
    }

    /// A protocol-v2 envelope carrying `transcript` from byte 0, one record per line.
    fn transcript_envelope(tenant_id: &str, provider: &str, transcript: &str) -> Value {
        let session_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let mut records = Vec::new();
        let mut wire = Vec::new();
        let mut position = 0u64;
        for (ordinal, line) in transcript.split_inclusive('\n').enumerate() {
            wire.push(json!({"source_position": position, "data": line}));
            records.push(EnvelopeRecord {
                ordinal: ordinal as u64,
                source_position: position,
                data: line.as_bytes().to_vec(),
            });
            position += line.len() as u64;
        }
        let source = format!("{session_id}.jsonl");
        let envelope_id = crate::object_store::compute_envelope_id(
            tenant_id,
            "test-mac",
            provider,
            &source,
            epoch,
            "byte_offset",
            0,
            position,
            &records,
        )
        .unwrap();
        json!({
            "protocol_version": 2,
            "tenant_id": tenant_id,
            "machine_id": "test-mac",
            "session_id": session_id.to_string(),
            "provider": provider,
            "opaque_source_id": source,
            "source_epoch": epoch.to_string(),
            "predecessor_source_epoch": null,
            "epoch_opened_at": "2026-12-14T17:00:00Z",
            "range_kind": "byte_offset",
            "range_start": 0,
            "range_end": position,
            "render": null,
            "media": [],
            "session": {
                "environment": "local",
                "project": "longhouse",
                "cwd": "/tmp/longhouse",
                "git_repo": null,
                "git_branch": null,
                "started_at": "2026-12-14T17:00:00Z",
                "last_activity_at": "2026-12-14T17:00:01Z",
                "ended_at": null,
                "origin_kind": null,
                "hidden_from_default_timeline": false,
                "launch_actor": null,
                "launch_surface": null
            },
            "records": wire,
            "expected_envelope_id": envelope_id,
        })
    }

    #[tokio::test]
    async fn stored_ceiling_applies_before_sealing_and_keeps_live_uploads_open_after_import_budget()
    {
        use tower::ServiceExt;
        let root = std::env::temp_dir().join(format!("budget-{}", Uuid::new_v4()));
        let host = Arc::new(crate::context::HostContext::from_env().unwrap());
        let tenant = open_test_tenant(&root, host);
        let mut state = tenant.app_state();
        state.stored_bytes_ceiling = 100;
        let upload = |history: bool| {
            let bytes = b"this payload is more than forty bytes long";
            let mut req = Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/agents/storage/v2/media/{}",
                    sha256_hex_bytes(bytes)
                ))
                .header(header::CONTENT_TYPE, "image/png")
                .header("x-longhouse-storage-lane", "repair");
            if history {
                req = req.header("x-longhouse-import", "history");
            }
            req.body(Body::from(bytes.to_vec())).unwrap()
        };
        let app = router().with_state(state.clone());
        crate::projectors::step_storage_telemetry_once(&state)
            .await
            .unwrap();
        let response = app.clone().oneshot(upload(true)).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()["x-longhouse-storage-admission-state"],
            "import_budget_reached"
        );
        assert_eq!(response.headers()["retry-after"], "900");
        state
            .ingest
            .budget
            .refresh((0, 0), 90, 0, Duration::from_secs(60));
        let response = app.clone().oneshot(upload(false)).await.unwrap();
        assert_eq!(
            response.headers()["x-longhouse-storage-admission-state"],
            "stored_byte_ceiling"
        );
        assert!(!state.objects_root.join("media").exists());
        state
            .ingest
            .budget
            .refresh((0, 0), 0, 0, Duration::from_secs(60));
        assert_eq!(
            app.oneshot(upload(false)).await.unwrap().status(),
            StatusCode::OK
        );
        drop(state);
        drop(tenant);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn exhausted_import_allows_live_and_replays_durable_envelopes_at_capacity() {
        use tower::ServiceExt;
        let root =
            std::env::temp_dir().join(format!("longhouse-limit-{}", Uuid::new_v4().simple()));
        let tenant = open_test_tenant(
            &root,
            Arc::new(crate::context::HostContext::from_env().unwrap()),
        );
        let mut state = tenant.app_state();
        let limit = 1_000_000;
        state.stored_bytes_ceiling = limit;
        let app = router().with_state(state.clone());
        let envelope = transcript_envelope(
            &state.ingest.archive_tenant_id,
            "codex",
            include_str!(
                "../../../../engine/tests/fixtures/adversarial/codex/unknown_payload_type.jsonl"
            ),
        );
        let req = |import: bool| {
            let mut b = Request::builder()
                .method("POST")
                .uri("/api/agents/storage/v2/envelopes")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-longhouse-storage-lane", "live");
            if import {
                b = b.header("x-longhouse-import", "history");
            }
            b.body(Body::from(envelope.to_string())).unwrap()
        };
        let b = &state.ingest.budget;
        b.refresh((0, 0), 0, limit / 2, Duration::from_secs(60));
        let denied = app.clone().oneshot(req(true)).await.unwrap();
        assert_eq!(
            denied.headers()["x-longhouse-storage-admission-state"],
            "import_budget_reached"
        );
        assert!(!state.objects_root.join("raw").exists());
        assert_eq!(
            app.clone().oneshot(req(false)).await.unwrap().status(),
            StatusCode::OK
        );
        b.refresh(b.checkpoint(), limit, limit, Duration::from_secs(60));
        assert_eq!(
            app.oneshot(req(true)).await.unwrap().status(),
            StatusCode::OK
        );
        drop(state);
        drop(tenant);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn native_state_upload_refuses_bad_bytes_and_reads_back_good_ones() {
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!(
            "longhouse-native-state-{}",
            Uuid::new_v4().simple()
        ));
        let host = Arc::new(crate::context::HostContext::from_env().unwrap());
        let tenant = open_test_tenant(&root, host);
        let state = tenant.app_state();
        let app = router().with_state(state.clone());
        let envelope = transcript_envelope(
            &state.ingest.archive_tenant_id,
            "codex",
            include_str!(
                "../../../../engine/tests/fixtures/adversarial/codex/unknown_payload_type.jsonl"
            ),
        );
        let session_id = envelope["session_id"].as_str().unwrap().to_string();
        let uri = format!("/api/agents/storage/v2/sessions/{session_id}/native-state");
        let committed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/agents/storage/v2/envelopes")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-longhouse-storage-lane", "live")
                    .body(Body::from(envelope.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(committed.status(), StatusCode::OK);

        let put = |body: Vec<u8>, sha: String| {
            app.clone().oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(&uri)
                    .header("x-longhouse-provider", "antigravity")
                    .header("x-longhouse-provider-thread-id", &session_id)
                    .header("x-longhouse-state-sha256", sha)
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let good = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x58, 0x00, 0x00, 0x00];
        for (what, body, sha) in [
            ("empty", Vec::new(), sha256_hex_bytes(b"")),
            ("not zstd", b"SQLite format 3".to_vec(), sha256_hex_bytes(b"SQLite format 3")),
            ("wrong digest", good.clone(), sha256_hex_bytes(b"other bytes")),
        ] {
            let refused = put(body, sha).await.unwrap();
            assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY, "{what}");
        }
        let dir = native_state_session_dir(&state.data_dir, 1, Uuid::parse_str(&session_id).unwrap());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "a refused upload left a file");

        let stored = put(good.clone(), sha256_hex_bytes(&good)).await.unwrap();
        assert_eq!(stored.status(), StatusCode::OK);
        let read = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(read.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(read.into_body(), 1024).await.unwrap();
        assert_eq!(bytes.as_ref(), good.as_slice());

        tenant.shutdown_and_join(Duration::from_secs(2)).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn ingest_health_lists_the_unclassified_shapes_ingest_saw_and_only_those() {
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!(
            "longhouse-shape-canary-{}",
            Uuid::new_v4().simple()
        ));
        let host = Arc::new(crate::context::HostContext::from_env().unwrap());
        let tenant = open_test_tenant(&root, host);
        let state = tenant.app_state();
        let app = router().with_state(state.clone());

        // A Codex rollout whose third line is a response_item type the catalog
        // does not know; its other three shapes are classified.
        let envelope = transcript_envelope(
            &state.ingest.archive_tenant_id,
            "codex",
            include_str!(
                "../../../../engine/tests/fixtures/adversarial/codex/unknown_payload_type.jsonl"
            ),
        );
        let committed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/agents/storage/v2/envelopes")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-longhouse-storage-lane", "live")
                    .body(Body::from(envelope.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = committed.status();
        let body = axum::body::to_bytes(committed.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        let health = app
            .oneshot(
                Request::builder()
                    .uri("/api/agents/ingest-health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        let health: Value = serde_json::from_slice(
            &axum::body::to_bytes(health.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(health["shape_canary"], "on");
        let rows = health["unrecognized_shapes"].as_array().unwrap();
        let named: Vec<(&str, &str, &str, u64)> = rows
            .iter()
            .map(|row| {
                (
                    row["provider"].as_str().unwrap(),
                    row["cli_version"].as_str().unwrap(),
                    row["shape"].as_str().unwrap(),
                    row["count"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            named,
            [(
                "codex",
                "0.53.0",
                "response_item/unknown_future_type/system",
                1
            )]
        );
        assert!(rows[0]["first_seen_at"].as_str().unwrap().ends_with('Z'));

        drop(state);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Ingest renders a witnessed Claude envelope even when the image it cites
    /// was uploaded just before it. No reference row names that image until
    /// this envelope commits, so the render reads the uploaded bytes from the
    /// store; asking the catalog who may read them sent every new image
    /// raw-only, off the timeline.
    #[tokio::test]
    async fn ingest_renders_an_envelope_that_introduces_a_new_image() {
        use crate::context::{HostContext, HostContextConfig};
        use crate::normalizer_pool::NormalizerPoolConfig;
        use std::os::unix::fs::PermissionsExt;
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!(
            "longhouse-inline-media-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let line = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"look\"}}\n";
        let generation = json!({
            "generation_id": Uuid::new_v4().to_string(),
            "parser_revision": "engine-parser-v5",
            "ordering_revision": "order-v1",
        });
        let answer = |value: Value| format!("printf '%s\\n' '{value}'");
        let normalizer = root.join("normalizer.sh");
        std::fs::write(
            &normalizer,
            format!(
                "#!/bin/sh\nwhile IFS= read -r line; do\n  {}\n  {}\n  {}\ndone\n",
                answer(json!({"id": "ingest", "begin": true, "revision": "engine-parser-v5+test", "generation": generation})),
                answer(json!({"envelope": {"range_start": 0, "range_end": line.len(), "render": {"records": [{
                    "event_id": "ev-look",
                    "order_time_us": 1_765_731_600_000_000_i64,
                    "source_position": 0,
                    "event_subordinal": 0,
                    "role": "user",
                    "content_text": "look",
                    "raw_record_ordinal": 0,
                }]}}})),
                answer(json!({"id": "ingest", "envelope_count": 1, "elapsed_us": 1, "done": true, "revision": "engine-parser-v5+test", "generation": generation})),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&normalizer, std::fs::Permissions::from_mode(0o755)).unwrap();
        let host = HostContext::new(HostContextConfig {
            normalizer: NormalizerPoolConfig {
                binary_path: Some(normalizer),
                ..Default::default()
            },
            ..HostContextConfig::from_env()
        })
        .unwrap();
        let tenant = open_test_tenant(&root, Arc::new(host));
        let state = tenant.app_state();
        let app = router().with_state(state.clone());

        let image = b"a screenshot pasted into the prompt";
        let image_hash = sha256_hex_bytes(image);
        let uploaded = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri(format!("/api/agents/storage/v2/media/{image_hash}"))
                    .header(header::CONTENT_TYPE, "image/png")
                    .header("x-longhouse-storage-lane", "live")
                    .body(Body::from(image.to_vec()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(uploaded.status(), StatusCode::OK);

        let mut envelope = transcript_envelope(&state.ingest.archive_tenant_id, "claude", line);
        envelope["media"] = json!([{
            "sha256": image_hash,
            "source_position": 0,
            "ref_key": format!("inline_data_url:0:{image_hash}:0"),
            "availability": "available",
        }]);
        envelope["facts"] = json!([{
            "kind": "capture.witness",
            "at": "2026-12-14T17:00:00Z",
            "source_position": 0,
            "payload": {},
        }]);
        let committed = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/agents/storage/v2/envelopes")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-longhouse-storage-lane", "live")
                    .body(Body::from(envelope.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = committed.status();
        let body = axum::body::to_bytes(committed.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

        let db = rusqlite::Connection::open(root.join("live.db")).unwrap();
        let rendered: (String, String) = db
            .query_row(
                "SELECT raw.render_state, render.render_source FROM raw_objects raw \
                 JOIN render_objects render ON render.source_envelope_id = raw.envelope_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rendered, ("ready".to_string(), "host".to_string()));
        assert!(
            state.projectors.take_urgent_shadow_sessions(10).is_empty(),
            "a served render asks the render shadow for nothing"
        );

        drop(state);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A witnessed envelope that commits without a served render (here no
    /// normalizer could render it) asks the render shadow for its session, so the
    /// shadow renders it now rather than on its next sweep, whatever the provider.
    #[tokio::test]
    async fn an_unserved_witnessed_envelope_asks_the_render_shadow_for_its_session() {
        use crate::context::{HostContext, HostContextConfig};
        use crate::normalizer_pool::NormalizerPoolConfig;
        use tower::ServiceExt;

        let root = std::env::temp_dir().join(format!(
            "longhouse-unserved-witness-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let host = HostContext::new(HostContextConfig {
            normalizer: NormalizerPoolConfig {
                binary_path: None,
                ..Default::default()
            },
            ..HostContextConfig::from_env()
        })
        .unwrap();
        let tenant = open_test_tenant(&root, Arc::new(host));
        let state = tenant.app_state();
        let app = router().with_state(state.clone());

        let line = "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n";
        for provider in ["claude", "codex", "antigravity"] {
            let mut envelope = transcript_envelope(&state.ingest.archive_tenant_id, provider, line);
            envelope["facts"] = json!([{
                "kind": "capture.witness",
                "at": "2026-12-14T17:00:00Z",
                "source_position": 0,
                "payload": {},
            }]);
            let committed = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/agents/storage/v2/envelopes")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header("x-longhouse-storage-lane", "live")
                        .body(Body::from(envelope.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(committed.status(), StatusCode::OK);
            assert_eq!(
                state.projectors.take_urgent_shadow_sessions(10),
                [envelope["session_id"].as_str().unwrap().to_string()],
                "{provider}"
            );
        }

        drop(state);
        drop(tenant);
        let _ = std::fs::remove_dir_all(&root);
    }
}
