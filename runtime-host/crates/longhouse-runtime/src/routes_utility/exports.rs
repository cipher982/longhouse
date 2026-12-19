//! GDPR export lifecycle, pure-Rust PKZIP stored-entry writer, download & delete.
//!
//! All blocking filesystem I/O, object reads, and ZIP archive writes run inside
//! `tokio::task::spawn_blocking` so async handlers and background export jobs
//! never block the Tokio runtime.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Timelike, Utc};
use serde_json::{json, Value};
use tokio::sync::watch;
use uuid::Uuid;

use crate::http_util::json_err;
use crate::object_store::ImmutableObjectStore;
use crate::routes_auth::{authenticate_user, refuse_device_credential, require_recent_login};
use crate::transcript_render::read_raw_object;
use crate::AppState;

use super::config::{ExportStatus, EXPORT_MAX_MEDIA_BYTES, EXPORT_README, EXPORT_TTL_HOURS};
use super::{
    enforce_account_rate_limit, is_safe_export_id, is_safe_report_filename,
    read_safe_regular_file_under, require_single_tenant_cfg, resolve_safe_regular_file_under,
    write_private_atomic,
};

// ---------------------------------------------------------------------------
// Pure-Rust Standard PKZIP Stored-Entry Writer (CRC-32 + Local + CD + EOCD)
// ---------------------------------------------------------------------------

/// Compute IEEE 802.3 CRC-32 (reflected polynomial `0xEDB88320`).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn dos_datetime(dt: DateTime<Utc>) -> (u16, u16) {
    let year = dt.year().clamp(1980, 2107) as u16;
    let dos_date = ((year - 1980) << 9) | ((dt.month() as u16) << 5) | (dt.day() as u16);
    let dos_time =
        ((dt.hour() as u16) << 11) | ((dt.minute() as u16) << 5) | ((dt.second() as u16) / 2);
    (dos_time, dos_date)
}

struct ZipEntryMeta {
    name: Vec<u8>,
    crc32: u32,
    size: u32,
    local_header_offset: u32,
    dos_time: u16,
    dos_date: u16,
}

/// Pure-Rust PKZIP stored-entry archive writer (zero extra crate dependencies).
pub struct StoredZipWriter {
    buf: Vec<u8>,
    entries: Vec<ZipEntryMeta>,
    dos_time: u16,
    dos_date: u16,
}

impl StoredZipWriter {
    pub fn new(timestamp: DateTime<Utc>) -> Self {
        let (dos_time, dos_date) = dos_datetime(timestamp);
        Self {
            buf: Vec::new(),
            entries: Vec::new(),
            dos_time,
            dos_date,
        }
    }

    pub fn add_file(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        if self.entries.len() >= usize::from(u16::MAX) {
            return Err("ZIP entry count exceeds 65535".to_string());
        }
        let name_bytes = name.as_bytes();
        let name_len = u16::try_from(name_bytes.len())
            .map_err(|_| "ZIP entry filename exceeds 65535 bytes")?;
        let data_len =
            u32::try_from(data.len()).map_err(|_| "ZIP entry exceeds 4 GiB stored limit")?;
        let local_offset =
            u32::try_from(self.buf.len()).map_err(|_| "ZIP archive offset exceeds 4 GiB")?;
        let crc = crc32_ieee(data);

        // Local file header (30 bytes + filename + data)
        self.buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes()); // signature
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // method 0: STORE
        self.buf.extend_from_slice(&self.dos_time.to_le_bytes());
        self.buf.extend_from_slice(&self.dos_date.to_le_bytes());
        self.buf.extend_from_slice(&crc.to_le_bytes());
        self.buf.extend_from_slice(&data_len.to_le_bytes()); // compressed size
        self.buf.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
        self.buf.extend_from_slice(&name_len.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        self.buf.extend_from_slice(name_bytes);
        self.buf.extend_from_slice(data);

        self.entries.push(ZipEntryMeta {
            name: name_bytes.to_vec(),
            crc32: crc,
            size: data_len,
            local_header_offset: local_offset,
            dos_time: self.dos_time,
            dos_date: self.dos_date,
        });
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<u8>, String> {
        let cd_offset = u32::try_from(self.buf.len())
            .map_err(|_| "ZIP central directory offset exceeds 4 GiB")?;
        let entry_count =
            u16::try_from(self.entries.len()).map_err(|_| "ZIP entry count exceeds 65535")?;

        for entry in &self.entries {
            let name_len = entry.name.len() as u16;
            self.buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // CD header sig
            self.buf.extend_from_slice(&0x0314u16.to_le_bytes()); // made by Unix / 2.0
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
            self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // STORE
            self.buf.extend_from_slice(&entry.dos_time.to_le_bytes());
            self.buf.extend_from_slice(&entry.dos_date.to_le_bytes());
            self.buf.extend_from_slice(&entry.crc32.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&entry.size.to_le_bytes());
            self.buf.extend_from_slice(&name_len.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf
                .extend_from_slice(&(0o100644u32 << 16).to_le_bytes()); // external attrs
            self.buf
                .extend_from_slice(&entry.local_header_offset.to_le_bytes());
            self.buf.extend_from_slice(&entry.name);
        }

        let cd_size = u32::try_from(self.buf.len() - (cd_offset as usize))
            .map_err(|_| "ZIP central directory size exceeds 4 GiB")?;

        // End of Central Directory (22 bytes)
        self.buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk with CD
        self.buf.extend_from_slice(&entry_count.to_le_bytes());
        self.buf.extend_from_slice(&entry_count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment length

        Ok(self.buf)
    }
}

// ---------------------------------------------------------------------------
// Section 1: User Data / GDPR Routes (7)
// ---------------------------------------------------------------------------

pub(super) fn exports_root(state: &AppState) -> PathBuf {
    state
        .utility
        .config
        .export_root_override
        .clone()
        .unwrap_or_else(|| state.data_dir.join("exports"))
}

pub(super) fn export_owner_dir(state: &AppState, owner_id: i64) -> PathBuf {
    exports_root(state).join(owner_id.to_string())
}

pub(super) fn export_zip_path(state: &AppState, owner_id: i64, export_id: &str) -> PathBuf {
    export_owner_dir(state, owner_id).join(format!("{export_id}.zip"))
}

pub(super) fn export_status_path(state: &AppState, owner_id: i64, export_id: &str) -> PathBuf {
    export_owner_dir(state, owner_id).join(format!("{export_id}.status.json"))
}

pub(super) fn write_export_status_disk(state: &AppState, status: &ExportStatus) {
    let path = export_status_path(state, status.owner_id, &status.export_id);
    if let Ok(bytes) = serde_json::to_vec(status) {
        let _ = write_private_atomic(&path, &bytes);
    }
}

// A poll may overlap the worker's final write. Resolve progress and liveness
// together, after disk I/O. Never publish a reader's queued/running snapshot
// back into the manager: it could overwrite a completed job.
pub(super) fn normalize_export_status(state: &AppState, mut status: ExportStatus) -> ExportStatus {
    let is_active_task = {
        let guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(current) = guard.records.get(&status.export_id) {
            if current.owner_id == status.owner_id {
                status = current.clone();
            }
        }
        guard.active_cancels.contains_key(&status.export_id)
    };
    let mut changed = false;
    if (status.state == "queued" || status.state == "running") && !is_active_task {
        status.state = "failed".to_string();
        status.error = Some("The export was interrupted by a restart. Start it again.".to_string());
        status.finished_at = Some(Utc::now().to_rfc3339());
        changed = true;
    }
    if status.state == "ready" {
        if let Some(ref exp_raw) = status.expires_at {
            if let Ok(exp_dt) = DateTime::parse_from_rfc3339(exp_raw) {
                if exp_dt.with_timezone(&Utc) <= Utc::now() {
                    let _ =
                        fs::remove_file(export_zip_path(state, status.owner_id, &status.export_id));
                    status.state = "expired".to_string();
                    status.filename = None;
                    changed = true;
                }
            }
        }
    }
    if changed {
        write_export_status_disk(state, &status);
        let mut guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(record) = guard.records.get_mut(&status.export_id) {
            if record.owner_id == status.owner_id {
                *record = status.clone();
            }
        }
    }
    status
}

pub(super) fn load_owner_exports(state: &AppState, owner_id: i64) -> Vec<ExportStatus> {
    let mut by_id: HashMap<String, ExportStatus> = HashMap::new();
    {
        let guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for status in guard.records.values() {
            if status.owner_id == owner_id {
                by_id.insert(status.export_id.clone(), status.clone());
            }
        }
    }

    // Also hydrate any persisted status files from disk (survives restart).
    let owner_dir = export_owner_dir(state, owner_id);
    if let Ok(entries) = fs::read_dir(&owner_dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let Some(name) = fname.to_str() else { continue };
            if !name.ends_with(".status.json") {
                continue;
            }
            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
            }
            if let Ok(raw) = fs::read(entry.path()) {
                if let Ok(status) = serde_json::from_slice::<ExportStatus>(&raw) {
                    if status.owner_id == owner_id
                        && name == format!("{}.status.json", status.export_id)
                        && is_safe_export_id(&status.export_id)
                    {
                        by_id.entry(status.export_id.clone()).or_insert(status);
                    }
                }
            }
        }
    }

    let mut items: Vec<ExportStatus> = by_id
        .into_values()
        .map(|status| normalize_export_status(state, status))
        .collect();
    items.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    items
}

pub(super) fn get_owner_export(
    state: &AppState,
    owner_id: i64,
    export_id: &str,
) -> Option<ExportStatus> {
    if !is_safe_export_id(export_id) {
        return None;
    }
    let cached = state
        .utility
        .exports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .records
        .get(export_id)
        .filter(|r| r.owner_id == owner_id)
        .cloned();
    let status = cached.or_else(|| {
        let bytes = read_safe_regular_file_under(
            &export_owner_dir(state, owner_id),
            &[&format!("{export_id}.status.json")],
        )?;
        let parsed: ExportStatus = serde_json::from_slice(&bytes).ok()?;
        (parsed.owner_id == owner_id && parsed.export_id == export_id).then_some(parsed)
    })?;
    Some(normalize_export_status(state, status))
}

pub(super) fn delete_all_owner_exports(state: &AppState, owner_id: i64) -> Result<usize, String> {
    let mut removed_ids = {
        let mut guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.cancel_owner_exports(owner_id)
    };
    let owner_dir = export_owner_dir(state, owner_id);
    if owner_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&owner_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(stem) = p.file_name().and_then(|n| n.to_str()) {
                    let id = stem
                        .strip_suffix(".zip")
                        .or_else(|| stem.strip_suffix(".status.json"))
                        .unwrap_or(stem);
                    if !removed_ids.iter().any(|x| x == id) {
                        removed_ids.push(id.to_string());
                    }
                }
                if p.is_dir() {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
        let remaining = fs::read_dir(&owner_dir)
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        if remaining > 0 {
            return Err(format!("{remaining} export file(s) could not be removed"));
        }
    }
    Ok(removed_ids.len())
}

pub(super) async fn write_export_status_disk_async(state: &AppState, status: &ExportStatus) {
    let path = export_status_path(state, status.owner_id, &status.export_id);
    if let Ok(bytes) = serde_json::to_vec(status) {
        let _ = tokio::task::spawn_blocking(move || {
            let _ = write_private_atomic(&path, &bytes);
        })
        .await;
    }
}

pub(super) async fn load_owner_exports_async(
    state: &AppState,
    owner_id: i64,
) -> Vec<ExportStatus> {
    let st = state.clone();
    tokio::task::spawn_blocking(move || load_owner_exports(&st, owner_id))
        .await
        .unwrap_or_default()
}

pub(super) async fn get_owner_export_async(
    state: &AppState,
    owner_id: i64,
    export_id: &str,
) -> Option<ExportStatus> {
    let st = state.clone();
    let eid = export_id.to_string();
    tokio::task::spawn_blocking(move || get_owner_export(&st, owner_id, &eid))
        .await
        .ok()
        .flatten()
}

pub(super) async fn delete_all_owner_exports_async(
    state: &AppState,
    owner_id: i64,
) -> Result<usize, String> {
    let st = state.clone();
    tokio::task::spawn_blocking(move || delete_all_owner_exports(&st, owner_id))
        .await
        .map_err(|err| format!("export deletion task failed: {err}"))?
}

async fn zip_add_file_blocking(
    mut zip: StoredZipWriter,
    name: String,
    data: Vec<u8>,
) -> Result<StoredZipWriter, String> {
    tokio::task::spawn_blocking(move || {
        zip.add_file(&name, &data)?;
        Ok::<_, String>(zip)
    })
    .await
    .map_err(|err| format!("zip worker task failed: {err}"))?
}

/// `GET /api/user-data/exports`
pub(super) async fn list_user_exports_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "list exports") {
        return resp;
    }
    let items: Vec<Value> = load_owner_exports_async(&state, caller.owner_id)
        .await
        .into_iter()
        .map(|s| s.to_api_json())
        .collect();
    (StatusCode::OK, Json(Value::Array(items))).into_response()
}

/// `POST /api/user-data/exports`
pub(super) async fn start_user_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "export data") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "export your data") {
        return resp;
    }
    if let Err(resp) = enforce_account_rate_limit(&state, "export-start", caller.owner_id, 5, 3600)
    {
        return resp;
    }

    // Hydrate any persisted exports before atomically checking/creating one active job per owner.
    let _ = load_owner_exports_async(&state, caller.owner_id).await;

    let export_id = Uuid::new_v4().simple().to_string();
    let status = ExportStatus {
        export_id: export_id.clone(),
        owner_id: caller.owner_id,
        state: "queued".to_string(),
        created_at: Utc::now().to_rfc3339(),
        sessions_total: 0,
        sessions_done: 0,
        files_written: 0,
        bytes_written: 0,
        finished_at: None,
        expires_at: None,
        filename: None,
        zip_bytes: None,
        error: None,
    };

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let cancel_tx = Arc::new(cancel_tx);
    {
        let mut guard = state
            .utility
            .exports
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard
            .records
            .values()
            .find(|e| {
                e.owner_id == caller.owner_id && (e.state == "queued" || e.state == "running")
            })
            .cloned()
        {
            return (StatusCode::ACCEPTED, Json(existing.to_api_json())).into_response();
        }
        guard.upsert(status.clone());
        guard
            .active_cancels
            .insert(export_id.clone(), Arc::clone(&cancel_tx));
    }
    write_export_status_disk_async(&state, &status).await;

    let bg_state = state.clone();
    let bg_status = status.clone();
    tokio::spawn(async move {
        run_export_job(bg_state, bg_status, cancel_rx).await;
    });

    (StatusCode::ACCEPTED, Json(status.to_api_json())).into_response()
}

async fn wait_export_cancelled(state: &AppState, mut job_cancel: watch::Receiver<bool>) {
    let tenant_cancel = state.lifecycle.cancel.clone();
    tokio::select! {
        _ = tenant_cancel.cancelled() => {},
        _ = async move {
            if *job_cancel.borrow() {
                return;
            }
            while job_cancel.changed().await.is_ok() {
                if *job_cancel.borrow() {
                    return;
                }
            }
        } => {},
    }
}

async fn run_export_job(
    state: AppState,
    mut status: ExportStatus,
    cancel_rx: watch::Receiver<bool>,
) {
    let export_id = status.export_id.clone();
    let owner_id = status.owner_id;
    let work = build_export_archive(&state, &mut status);

    let outcome = tokio::select! {
        _ = wait_export_cancelled(&state, cancel_rx) => {
            Err(("cancelled", "Export cancelled".to_string()))
        }
        res = work => {
            res.map_err(|e| ("failed", e))
        }
    };

    match outcome {
        Ok(zip_bytes) => {
            let now = Utc::now();
            let filename = format!("longhouse-export-{}.zip", now.format("%Y%m%d-%H%M%S"));
            let zip_path = export_zip_path(&state, owner_id, &export_id);
            let zip_len = zip_bytes.len() as u64;
            let write_res = tokio::task::spawn_blocking(move || {
                write_private_atomic(&zip_path, &zip_bytes)
            })
            .await;
            match write_res {
                Ok(Ok(())) => {
                    status.state = "ready".to_string();
                    status.filename = Some(filename);
                    status.zip_bytes = Some(zip_len);
                    status.finished_at = Some(now.to_rfc3339());
                    status.expires_at =
                        Some((now + ChronoDuration::hours(EXPORT_TTL_HOURS)).to_rfc3339());
                    write_export_status_disk_async(&state, &status).await;
                    if let Ok(mut guard) = state.utility.exports.lock() {
                        guard.active_cancels.remove(&export_id);
                        guard.upsert(status);
                    }
                }
                Ok(Err(err)) => {
                    status.state = "failed".to_string();
                    status.error = Some(format!("Failed writing export zip: {err}"));
                    status.finished_at = Some(now.to_rfc3339());
                    write_export_status_disk_async(&state, &status).await;
                    if let Ok(mut guard) = state.utility.exports.lock() {
                        guard.active_cancels.remove(&export_id);
                        guard.upsert(status);
                    }
                }
                Err(err) => {
                    status.state = "failed".to_string();
                    status.error = Some(format!("Failed writing export zip: {err}"));
                    status.finished_at = Some(now.to_rfc3339());
                    write_export_status_disk_async(&state, &status).await;
                    if let Ok(mut guard) = state.utility.exports.lock() {
                        guard.active_cancels.remove(&export_id);
                        guard.upsert(status);
                    }
                }
            }
        }
        Err(("cancelled", _)) => {
            let zip_path = export_zip_path(&state, owner_id, &export_id);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_file(zip_path);
            })
            .await;
            if let Ok(mut guard) = state.utility.exports.lock() {
                guard.active_cancels.remove(&export_id);
            }
        }
        Err((_, msg)) => {
            let zip_path = export_zip_path(&state, owner_id, &export_id);
            let _ = tokio::task::spawn_blocking(move || {
                let _ = fs::remove_file(zip_path);
            })
            .await;
            status.state = "failed".to_string();
            status.error = Some(msg.chars().take(500).collect());
            status.finished_at = Some(Utc::now().to_rfc3339());
            write_export_status_disk_async(&state, &status).await;
            if let Ok(mut guard) = state.utility.exports.lock() {
                guard.active_cancels.remove(&export_id);
                guard.upsert(status);
            }
        }
    }
}

async fn build_export_archive(
    state: &AppState,
    status: &mut ExportStatus,
) -> Result<Vec<u8>, String> {
    status.state = "running".to_string();
    write_export_status_disk_async(state, status).await;
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.upsert(status.clone());
    }

    let owner = status.owner_id.to_string();
    let mut session_ids: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = state
            .catalog
            .call(
                "storage.session.owned.list.v2",
                json!({
                    "owner_id": owner,
                    "after_session_id": after,
                    "limit": 500,
                }),
            )
            .await
            .map_err(|e| format!("catalog list failed: {e}"))?;
        let rows = page
            .get("sessions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for row in &rows {
            if row.get("deleted").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(sid) = row.get("session_id").and_then(Value::as_str) {
                session_ids.push(sid.to_string());
            }
        }
        if rows.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
        after = rows
            .last()
            .and_then(|r| r.get("session_id"))
            .and_then(Value::as_str)
            .map(String::from);
    }

    status.sessions_total = session_ids.len();
    write_export_status_disk_async(state, status).await;
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.upsert(status.clone());
    }

    let mut zip = StoredZipWriter::new(Utc::now());
    let mut sessions_manifest = Vec::new();
    let mut counts = json!({
        "sessions": 0u64,
        "raw_objects": 0u64,
        "raw_records": 0u64,
        "media_files": 0u64,
        "inputs": 0u64,
        "input_attachments": 0u64,
        "archive_tables": 0u64,
        "archive_files": 0u64,
    });

    const MAX_EXPORT_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

    for (idx, session_id) in session_ids.iter().enumerate() {
        if state.lifecycle.cancel.is_cancelled() {
            return Err("Export cancelled".to_string());
        }
        if status.bytes_written > MAX_EXPORT_ARCHIVE_BYTES {
            return Err("Export archive exceeded 512 MiB ceiling".to_string());
        }
        let prefix = format!("sessions/{session_id}");
        let mut after_key: Option<String> = None;
        let mut wrote_meta = false;
        let mut ordinal = 0usize;
        let mut index_lines: Vec<String> = Vec::new();

        loop {
            let manifest = state
                .catalog
                .call(
                    "storage.session.raw_manifest.v2",
                    json!({
                        "session_id": session_id,
                        "owner_id": owner,
                        "after_source_key": after_key,
                        "limit": 50,
                    }),
                )
                .await
                .map_err(|e| format!("raw_manifest failed for {session_id}: {e}"))?;
            if manifest.get("found").and_then(Value::as_bool) != Some(true) {
                break;
            }
            if !wrote_meta {
                let session_val = manifest.get("session").cloned().unwrap_or(Value::Null);
                let meta_bytes =
                    serde_json::to_vec_pretty(&session_val).map_err(|e| e.to_string())?;
                let meta_len = meta_bytes.len() as u64;
                zip = zip_add_file_blocking(zip, format!("{prefix}/session.json"), meta_bytes)
                    .await?;
                status.files_written += 1;
                status.bytes_written += meta_len;
                wrote_meta = true;
                counts["sessions"] = json!(counts["sessions"].as_u64().unwrap_or(0) + 1);
                sessions_manifest.push(json!({
                    "session_id": session_id,
                    "provider": session_val.get("provider").cloned().unwrap_or(Value::Null),
                }));
            }
            let objects = manifest
                .get("objects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !objects.is_empty() {
                let objects_root = state.objects_root.clone();
                let prefix_owned = prefix.clone();
                let batch_objects = objects.clone();
                let start_ordinal = ordinal;
                let (next_zip, next_ordinal, added_files, added_bytes, added_raw_objs, added_raw_recs, batch_index) =
                    tokio::task::spawn_blocking(move || {
                        let mut z = zip;
                        let mut ord = start_ordinal;
                        let mut files = 0usize;
                        let mut bytes = 0u64;
                        let mut raw_objs = 0u64;
                        let mut raw_recs = 0u64;
                        let mut idx_lines = Vec::new();
                        for item in &batch_objects {
                            ord += 1;
                            let obj_path = item
                                .get("object_path")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let obj_hash = item
                                .get("object_hash")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let tenant = item.get("tenant_id").and_then(Value::as_str);
                            if let Ok(decoded) =
                                read_raw_object(&objects_root, obj_path, obj_hash, tenant)
                            {
                                let mut body = Vec::new();
                                for rec in &decoded.spec.records {
                                    body.extend_from_slice(&rec.data);
                                    if !rec.data.ends_with(b"\n") {
                                        body.push(b'\n');
                                    }
                                }
                                let env_id = item
                                    .get("envelope_id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("env");
                                let short_env: String = env_id.chars().take(16).collect();
                                let rel_file = format!("{ord:06}-{short_env}.jsonl");
                                z.add_file(&format!("{prefix_owned}/raw/{rel_file}"), &body)?;
                                files += 1;
                                bytes += body.len() as u64;
                                raw_objs += 1;
                                raw_recs += decoded.spec.records.len() as u64;
                                idx_lines.push(
                                    json!({
                                        "file": rel_file,
                                        "machine_id": item.get("machine_id"),
                                        "provider": item.get("provider"),
                                        "opaque_source_id": item.get("opaque_source_id"),
                                        "source_epoch": item.get("source_epoch"),
                                        "range_start": item.get("range_start"),
                                        "range_end": item.get("range_end"),
                                        "records": decoded.spec.records.len(),
                                    })
                                    .to_string(),
                                );
                            }
                        }
                        Ok::<_, String>((z, ord, files, bytes, raw_objs, raw_recs, idx_lines))
                    })
                    .await
                    .map_err(|err| format!("raw export worker failed: {err}"))??;
                zip = next_zip;
                ordinal = next_ordinal;
                status.files_written += added_files;
                status.bytes_written += added_bytes;
                counts["raw_objects"] =
                    json!(counts["raw_objects"].as_u64().unwrap_or(0) + added_raw_objs);
                counts["raw_records"] =
                    json!(counts["raw_records"].as_u64().unwrap_or(0) + added_raw_recs);
                index_lines.extend(batch_index);
            }
            if objects.is_empty()
                || manifest.get("objects_truncated").and_then(Value::as_bool) != Some(true)
            {
                break;
            }
            let last = objects.last().unwrap();
            let range_start = last.get("range_start").and_then(Value::as_i64).unwrap_or(0);
            after_key = Some(
                json!([
                    last.get("machine_id"),
                    last.get("provider"),
                    last.get("opaque_source_id"),
                    last.get("source_epoch"),
                    format!("{range_start:020}"),
                    last.get("envelope_id"),
                ])
                .to_string(),
            );
        }

        if !index_lines.is_empty() {
            let idx_bytes = format!("{}\n", index_lines.join("\n")).into_bytes();
            let idx_len = idx_bytes.len() as u64;
            zip = zip_add_file_blocking(zip, format!("{prefix}/raw/index.jsonl"), idx_bytes).await?;
            status.files_written += 1;
            status.bytes_written += idx_len;
        }

        // Media objects
        let mut after_kind: Option<String> = None;
        let mut after_mkey: Option<String> = None;
        loop {
            let page = match state
                .catalog
                .call(
                    "storage.session.purge_manifest.v2",
                    json!({
                        "session_id": session_id,
                        "after_kind": after_kind,
                        "after_key": after_mkey,
                        "limit": 200,
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => break,
            };
            let rows = page
                .get("objects")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !rows.is_empty() {
                let objects_root = state.objects_root.clone();
                let prefix_owned = prefix.clone();
                let batch_rows = rows.clone();
                let (next_zip, added_files, added_bytes, added_media) =
                    tokio::task::spawn_blocking(move || {
                        let store = ImmutableObjectStore::new(objects_root);
                        let mut z = zip;
                        let mut files = 0usize;
                        let mut bytes = 0u64;
                        let mut media = 0u64;
                        for row in &batch_rows {
                            if row.get("kind").and_then(Value::as_str) != Some("media")
                                || row.get("state").and_then(Value::as_str) != Some("present")
                            {
                                continue;
                            }
                            let (Some(obj_path), Some(hash), Some(key)) = (
                                row.get("object_path").and_then(Value::as_str),
                                row.get("object_hash").and_then(Value::as_str),
                                row.get("key").and_then(Value::as_str),
                            ) else {
                                continue;
                            };
                            if let Ok(data) =
                                store.read_verified_bytes(obj_path, hash, EXPORT_MAX_MEDIA_BYTES)
                            {
                                z.add_file(&format!("{prefix_owned}/media/{key}.bin"), &data)?;
                                files += 1;
                                bytes += data.len() as u64;
                                media += 1;
                            }
                        }
                        Ok::<_, String>((z, files, bytes, media))
                    })
                    .await
                    .map_err(|err| format!("media export worker failed: {err}"))??;
                zip = next_zip;
                status.files_written += added_files;
                status.bytes_written += added_bytes;
                counts["media_files"] =
                    json!(counts["media_files"].as_u64().unwrap_or(0) + added_media);
            }
            if rows.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
                break;
            }
            let last = rows.last().unwrap();
            after_kind = last.get("kind").and_then(Value::as_str).map(String::from);
            after_mkey = last.get("key").and_then(Value::as_str).map(String::from);
        }

        // Inputs
        let mut input_lines: Vec<String> = Vec::new();
        let mut after_input: Option<Vec<String>> = None;
        loop {
            let page = match state
                .catalog
                .call(
                    "session.input.export.list.v2",
                    json!({
                        "owner_id": status.owner_id,
                        "session_id": session_id,
                        "after": after_input,
                        "limit": 200,
                    }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => break,
            };
            let receipts = page
                .get("receipts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for r in &receipts {
                let mut obj = r.as_object().cloned().unwrap_or_default();
                obj.remove("owner_id");
                input_lines.push(Value::Object(obj).to_string());
                counts["inputs"] = json!(counts["inputs"].as_u64().unwrap_or(0) + 1);
            }
            if receipts.is_empty() || page.get("has_more").and_then(Value::as_bool) != Some(true) {
                break;
            }
            let last = receipts.last().unwrap();
            after_input = Some(vec![
                last.get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                last.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            ]);
        }
        if !input_lines.is_empty() {
            let bytes = format!("{}\n", input_lines.join("\n")).into_bytes();
            let bytes_len = bytes.len() as u64;
            zip = zip_add_file_blocking(zip, format!("{prefix}/inputs.jsonl"), bytes).await?;
            status.files_written += 1;
            status.bytes_written += bytes_len;
        }

        status.sessions_done = idx + 1;
        write_export_status_disk_async(state, status).await;
        if let Ok(mut guard) = state.utility.exports.lock() {
            guard.upsert(status.clone());
        }
    }

    let manifest = json!({
        "export_id": status.export_id,
        "created_at": status.created_at,
        "owner_id": status.owner_id,
        "counts": counts,
        "sessions": sessions_manifest,
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let readme_len = EXPORT_README.len() as u64;
    let manifest_len = manifest_bytes.len() as u64;
    let finished = tokio::task::spawn_blocking(move || {
        zip.add_file("README.txt", EXPORT_README.as_bytes())?;
        zip.add_file("manifest.json", &manifest_bytes)?;
        zip.finish()
    })
    .await
    .map_err(|err| format!("zip finish worker failed: {err}"))??;
    status.files_written += 2;
    status.bytes_written += readme_len + manifest_len;

    Ok(finished)
}

/// `GET /api/user-data/exports/{export_id}`
pub(super) async fn get_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "inspect an export") {
        return resp;
    }
    let Some(item) = get_owner_export_async(&state, caller.owner_id, &export_id).await else {
        return json_err(StatusCode::NOT_FOUND, "Export not found");
    };
    (StatusCode::OK, Json(item.to_api_json())).into_response()
}

/// `DELETE /api/user-data/exports/{export_id}`
pub(super) async fn delete_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete an export") {
        return resp;
    }
    if get_owner_export_async(&state, caller.owner_id, &export_id)
        .await
        .is_none()
    {
        return json_err(StatusCode::NOT_FOUND, "Export not found");
    }
    if let Ok(mut guard) = state.utility.exports.lock() {
        guard.cancel_export(&export_id);
    }
    let zip_path = export_zip_path(&state, caller.owner_id, &export_id);
    let status_path = export_status_path(&state, caller.owner_id, &export_id);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = fs::remove_file(zip_path);
        let _ = fs::remove_file(status_path);
    })
    .await;
    StatusCode::NO_CONTENT.into_response()
}

/// `GET /api/user-data/exports/{export_id}/download`
pub(super) async fn download_user_export_handler(
    State(state): State<AppState>,
    AxumPath(export_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "download an export") {
        return resp;
    }
    if let Err(resp) =
        enforce_account_rate_limit(&state, "export-download", caller.owner_id, 20, 600)
    {
        return resp;
    }
    let Some(item) = get_owner_export_async(&state, caller.owner_id, &export_id).await else {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    };
    if item.state != "ready" {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    }
    let zip_name = format!("{export_id}.zip");
    let owner_dir = export_owner_dir(&state, caller.owner_id);
    let zip_name_owned = zip_name.clone();
    let zip_path = tokio::task::spawn_blocking(move || {
        resolve_safe_regular_file_under(&owner_dir, &[&zip_name_owned])
    })
    .await
    .ok()
    .flatten();
    let Some(zip_path) = zip_path else {
        return json_err(
            StatusCode::NOT_FOUND,
            "Export not found, not ready, or expired",
        );
    };
    let file = match tokio::fs::File::open(&zip_path).await {
        Ok(f) => f,
        Err(_) => {
            return json_err(
                StatusCode::NOT_FOUND,
                "Export not found, not ready, or expired",
            );
        }
    };
    let file_len = file.metadata().await.ok().map(|m| m.len());
    let stream = futures_util::stream::unfold(file, |mut f| async move {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 64 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(axum::body::Bytes::from(buf)), f))
            }
            Err(err) => Some((Err(err), f)),
        }
    });
    let download_name = item
        .filename
        .as_deref()
        .filter(|n| is_safe_report_filename(n))
        .unwrap_or(&zip_name);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    if let Some(len) = file_len {
        if let Ok(v) = HeaderValue::from_str(&len.to_string()) {
            h.insert(header::CONTENT_LENGTH, v);
        }
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{download_name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    resp
}
