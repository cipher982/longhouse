//! GDPR session deletion and full account deletion handlers.

use std::fs;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::http_util::json_err;
use crate::object_store::ImmutableObjectStore;
use crate::routes_auth::{authenticate_user, refuse_device_credential, require_recent_login};
use crate::AppState;

use super::config::{BACKUP_RETENTION_NOTE, DELETE_MAX_OBJECT_BYTES};
use super::exports::delete_all_owner_exports_async;
use super::{enforce_account_rate_limit, require_single_tenant_cfg};

#[derive(Debug, Default)]
struct SessionDeleteReport {
    session_id: String,
    already_deleted: bool,
    raw_objects_deleted: usize,
    render_objects_deleted: usize,
    media_objects_deleted: usize,
    media_objects_retained_shared: usize,
    object_bytes_deleted: u64,
    manifest_rows_retired: usize,
    live_rows_removed: usize,
    search_index_removed: bool,
    archive_rows_deleted: usize,
    archive_files_removed: usize,
    partial: Vec<String>,
}

/// One row per store, so a report can say exactly what is left: `deleted`,
/// `nothing_there`, `incomplete` (named in `partial`), and `ages_out` for backups,
/// which are never reported as deleted. The two archive tiers are always
/// `nothing_there` here: this runtime has no older archive store to purge.
fn build_deletion_tiers(
    live_touched: bool,
    search_touched: bool,
    object_touched: bool,
    media_touched: bool,
    archive_db_touched: bool,
    archive_files_touched: bool,
    partial: &[String],
) -> Vec<Value> {
    let tier = |name: &str, touched: bool, markers: &[&str]| -> Value {
        let notes: Vec<&str> = partial
            .iter()
            .filter(|note| markers.iter().any(|m| note.contains(m)))
            .map(String::as_str)
            .collect();
        if !notes.is_empty() {
            json!({ "name": name, "state": "incomplete", "detail": notes.join("; ") })
        } else {
            json!({
                "name": name,
                "state": if touched { "deleted" } else { "nothing_there" },
                "detail": "",
            })
        }
    };
    vec![
        tier("live_catalog", live_touched, &["catalog"]),
        tier("search_index", search_touched, &["search index"]),
        tier("object_store", object_touched, &["object file"]),
        tier(
            "media_objects",
            media_touched,
            &["media object", "media file"],
        ),
        tier(
            "archive_database",
            archive_db_touched,
            &["archive database", "archive store still holds"],
        ),
        tier(
            "archive_files",
            archive_files_touched,
            &["archive files", "archive media", "directories"],
        ),
        json!({
            "name": "backups",
            "state": "ages_out",
            "detail": BACKUP_RETENTION_NOTE,
        }),
    ]
}

async fn delete_owned_session_impl(
    state: &AppState,
    session_id: &str,
    owner_id: i64,
    already_deleted: bool,
) -> Result<SessionDeleteReport, (StatusCode, String)> {
    let mut report = SessionDeleteReport {
        session_id: session_id.to_string(),
        already_deleted,
        ..Default::default()
    };

    // 1. Fence first via storage.session.delete.v2 so no new objects can attach.
    let fenced = state
        .catalog
        .call(
            "storage.session.delete.v2",
            json!({
                "session_id": session_id,
                "deletion_id": Uuid::new_v4().hyphenated().to_string(),
                "reason": "user_delete",
                "deleted_at": Utc::now().to_rfc3339(),
            }),
        )
        .await
        .map_err(|err| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("storage.session.delete.v2 did not complete: {err}"),
            )
        })?;

    report.manifest_rows_retired = (fenced
        .get("retired_raw_objects")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + fenced
            .get("retired_render_objects")
            .and_then(Value::as_u64)
            .unwrap_or(0)
        + fenced
            .get("retired_render_generations")
            .and_then(Value::as_u64)
            .unwrap_or(0)
        + fenced
            .get("retired_media_refs")
            .and_then(Value::as_u64)
            .unwrap_or(0)) as usize;
    report.live_rows_removed = fenced
        .get("live_rows_removed")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    // 2. Delete from search index & embeddings.
    if !state.search.is_enabled() {
        report.partial.push(
            "the search index and embeddings were not deleted: searchd is not running".to_string(),
        );
    } else {
        match state
            .search
            .call(
                "search.session.delete.v2",
                json!({"session_id": session_id}),
            )
            .await
        {
            Ok(_) => report.search_index_removed = true,
            Err(err) => report.partial.push(format!(
                "the search index and embeddings were not deleted: {err}"
            )),
        }
    }

    // 3. Page the fenced purge manifest and remove raw, render, and unshared media objects.
    let mut raw_objs: Vec<(String, String, u64)> = Vec::new();
    let mut render_objs: Vec<(String, String, u64)> = Vec::new();
    let mut media_rows: Vec<Value> = Vec::new();
    let mut after_kind: Option<String> = None;
    let mut after_key: Option<String> = None;

    loop {
        let page = state
            .catalog
            .call(
                "storage.session.purge_manifest.v2",
                json!({
                    "session_id": session_id,
                    "after_kind": after_kind,
                    "after_key": after_key,
                    "limit": 500,
                }),
            )
            .await
            .map_err(|err| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("storage.session.purge_manifest.v2 did not complete: {err}"),
                )
            })?;
        let Some(rows) = page.get("objects").and_then(Value::as_array) else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let kind = row.get("kind").and_then(Value::as_str).unwrap_or("");
            if kind == "media" {
                media_rows.push(row.clone());
            } else {
                let path = row
                    .get("object_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let hash = row
                    .get("object_hash")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let size = row.get("byte_size").and_then(Value::as_u64).unwrap_or(0);
                if kind == "render" {
                    render_objs.push((path, hash, size));
                } else {
                    raw_objs.push((path, hash, size));
                }
            }
        }
        if page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
        let last = rows.last().unwrap();
        after_kind = last.get("kind").and_then(Value::as_str).map(String::from);
        after_key = last.get("key").and_then(Value::as_str).map(String::from);
    }

    if !raw_objs.is_empty() || !render_objs.is_empty() {
        let objects_root = state.objects_root.clone();
        let (raw_del, render_del, bytes_del, unverifiable) =
            tokio::task::spawn_blocking(move || {
                let store = ImmutableObjectStore::new(objects_root);
                let mut raw_del = 0usize;
                let mut render_del = 0usize;
                let mut bytes_del = 0u64;
                let mut unverifiable = 0usize;
                for (path, hash, size) in &raw_objs {
                    match store.delete_verified_object(path, hash, DELETE_MAX_OBJECT_BYTES) {
                        Ok(true) => {
                            raw_del += 1;
                            bytes_del += *size;
                        }
                        Ok(false) => {}
                        Err(_) => unverifiable += 1,
                    }
                }
                for (path, hash, size) in &render_objs {
                    match store.delete_verified_object(path, hash, DELETE_MAX_OBJECT_BYTES) {
                        Ok(true) => {
                            render_del += 1;
                            bytes_del += *size;
                        }
                        Ok(false) => {}
                        Err(_) => unverifiable += 1,
                    }
                }
                (raw_del, render_del, bytes_del, unverifiable)
            })
            .await
            .unwrap_or((0, 0, 0, 0));
        report.raw_objects_deleted += raw_del;
        report.render_objects_deleted += render_del;
        report.object_bytes_deleted += bytes_del;
        if unverifiable > 0 {
            report.partial.push(format!(
                "{unverifiable} object file(s) did not match their manifest hash and were left in place"
            ));
        }
    }

    if !media_rows.is_empty() {
        let observed_at = Utc::now().to_rfc3339();
        let mut to_delete_media: Vec<(String, String, u64)> = Vec::new();
        for row in &media_rows {
            if row.get("shared").and_then(Value::as_bool) == Some(true) {
                report.media_objects_retained_shared += 1;
                continue;
            }
            let Some(media_hash) = row.get("key").and_then(Value::as_str) else {
                continue;
            };
            match state
                .catalog
                .call(
                    "storage.media.commit.v2",
                    json!({
                        "media_hash": media_hash,
                        "state": "deleted",
                        "mime_type": Value::Null,
                        "byte_size": Value::Null,
                        "object_path": Value::Null,
                        "session_refs": [],
                        "observed_at": observed_at,
                    }),
                )
                .await
            {
                Ok(_) => {}
                Err(err) if err.code == "conflict" => {
                    report.media_objects_retained_shared += 1;
                    continue;
                }
                Err(err) => {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        format!("storage.media.commit.v2 did not complete: {err}"),
                    ));
                }
            }
            if let Some(obj_path) = row.get("object_path").and_then(Value::as_str) {
                let size = row.get("byte_size").and_then(Value::as_u64).unwrap_or(0);
                to_delete_media.push((obj_path.to_string(), media_hash.to_string(), size));
            }
        }
        let (media_del, bytes_del, unverifiable_media) = if to_delete_media.is_empty() {
            (0usize, 0u64, 0usize)
        } else {
            let objects_root = state.objects_root.clone();
            tokio::task::spawn_blocking(move || {
                let store = ImmutableObjectStore::new(objects_root);
                let mut media_del = 0usize;
                let mut bytes_del = 0u64;
                let mut unverifiable_media = 0usize;
                for (obj_path, media_hash, size) in &to_delete_media {
                    match store.delete_verified_object(obj_path, media_hash, DELETE_MAX_OBJECT_BYTES)
                    {
                        Ok(true) => {
                            media_del += 1;
                            bytes_del += *size;
                        }
                        Ok(false) => {}
                        Err(_) => unverifiable_media += 1,
                    }
                }
                (media_del, bytes_del, unverifiable_media)
            })
            .await
            .unwrap_or((0, 0, 0))
        };
        report.media_objects_deleted += media_del;
        report.object_bytes_deleted += bytes_del;
        if report.media_objects_retained_shared > 0 {
            report.partial.push(format!(
                "{} media object(s) are still referenced by another session, so their bytes were kept",
                report.media_objects_retained_shared
            ));
        }
        if unverifiable_media > 0 {
            report.partial.push(format!(
                "{unverifiable_media} media file(s) did not match their content hash and were left in place"
            ));
        }
    }

    // 4. Clean up any cached native-state files for this session.
    let native_dir = state
        .data_dir
        .join("native-state")
        .join(owner_id.to_string());
    let sid_owned = session_id.to_string();
    let native_bytes = tokio::task::spawn_blocking(move || {
        let mut deleted_bytes = 0u64;
        if native_dir.is_dir() {
            if let Ok(entries) = fs::read_dir(&native_dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str() {
                        if name.starts_with(&sid_owned) {
                            if let Ok(meta) = fs::symlink_metadata(entry.path()) {
                                if meta.is_file() {
                                    deleted_bytes += meta.len();
                                    let _ = fs::remove_file(entry.path());
                                }
                            }
                        }
                    }
                }
            }
        }
        deleted_bytes
    })
    .await
    .unwrap_or(0);
    report.object_bytes_deleted += native_bytes;

    Ok(report)
}

/// `DELETE /api/user-data/sessions/{session_id}`
pub(super) async fn delete_user_session_handler(
    State(state): State<AppState>,
    AxumPath(session_id_raw): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete a session") {
        return resp;
    }
    if let Err(resp) =
        enforce_account_rate_limit(&state, "session-delete", caller.owner_id, 120, 60)
    {
        return resp;
    }
    let session_uuid = match Uuid::parse_str(session_id_raw.trim()) {
        Ok(u) => u.hyphenated().to_string(),
        Err(_) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "session_id must be a valid UUID",
            );
        }
    };

    let head = match state
        .catalog
        .call(
            "storage.session.purge_manifest.v2",
            json!({
                "session_id": session_uuid,
                "after_kind": Value::Null,
                "after_key": Value::Null,
                "limit": 1,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("storage.session.purge_manifest.v2 did not complete: {err}"),
            );
        }
    };

    let found = head
        .get("session_found")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let row_owner = head.get("owner_id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    });
    if !found || row_owner != Some(caller.owner_id) {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("Session {session_uuid} not found"),
        );
    }

    let already_deleted = head
        .get("deleted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut report =
        match delete_owned_session_impl(&state, &session_uuid, caller.owner_id, already_deleted)
            .await
        {
            Ok(r) => r,
            Err((code, msg)) => return json_err(code, msg),
        };

    if let Err(err) = delete_all_owner_exports_async(&state, caller.owner_id).await {
        report.partial.push(err);
    }

    let complete = report.partial.is_empty();
    let tiers = build_deletion_tiers(
        report.live_rows_removed > 0 || report.manifest_rows_retired > 0,
        report.search_index_removed,
        report.raw_objects_deleted > 0 || report.render_objects_deleted > 0,
        report.media_objects_deleted > 0,
        report.archive_rows_deleted > 0,
        report.archive_files_removed > 0,
        &report.partial,
    );

    (
        StatusCode::OK,
        Json(json!({
            "session_id": report.session_id,
            "already_deleted": report.already_deleted,
            "complete": complete,
            "partial": report.partial,
            "raw_objects_deleted": report.raw_objects_deleted,
            "render_objects_deleted": report.render_objects_deleted,
            "media_objects_deleted": report.media_objects_deleted,
            "media_objects_retained_shared": report.media_objects_retained_shared,
            "object_bytes_deleted": report.object_bytes_deleted,
            "manifest_rows_retired": report.manifest_rows_retired,
            "live_rows_removed": report.live_rows_removed,
            "search_index_removed": report.search_index_removed,
            "archive_rows_deleted": report.archive_rows_deleted,
            "archive_files_removed": report.archive_files_removed,
            "tiers": tiers,
        })),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct AccountDeletionRequest {
    confirm: bool,
    confirmation: String,
}

/// `DELETE /api/user-data/account`
pub(super) async fn delete_user_account_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AccountDeletionRequest>,
) -> Response {
    if let Err(resp) = require_single_tenant_cfg(&state.utility.config) {
        return resp;
    }
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if let Err(resp) = refuse_device_credential(&caller, "delete the account") {
        return resp;
    }
    if let Err(resp) = require_recent_login(&caller, "delete your account") {
        return resp;
    }
    if let Err(resp) = enforce_account_rate_limit(&state, "account-delete", caller.owner_id, 5, 600)
    {
        return resp;
    }

    if !body.confirm {
        return json_err(
            StatusCode::BAD_REQUEST,
            "confirm must be true to delete your account data",
        );
    }
    let email = caller
        .user
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    if email.is_empty() || body.confirmation.trim().to_lowercase() != email {
        return json_err(
            StatusCode::BAD_REQUEST,
            "Type your account email exactly to confirm.",
        );
    }

    // Order matters. Revoke every device token first (a machine that keeps shipping would
    // re-create what is being deleted), purge every store, delete export archives (each is a
    // full copy), and only when nothing is left ask the control plane to close the tenant.
    // There is no soft delete or grace period: the Privacy copy promises immediacy.
    // 1. Revoke all owner device tokens first so machines stop shipping immediately.
    let mut device_tokens_revoked = 0usize;
    if let Ok(list_res) = state
        .catalog
        .call(
            "auth.device.list.v2",
            json!({"owner_id": caller.owner_id, "include_revoked": false}),
        )
        .await
    {
        if let Some(tokens) = list_res.get("tokens").and_then(Value::as_array) {
            for tok in tokens {
                if tok.get("is_valid").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                if let Some(tid) = tok.get("id").and_then(Value::as_str) {
                    if state
                        .catalog
                        .call(
                            "auth.device.revoke.v2",
                            json!({"owner_id": caller.owner_id, "token_id": tid}),
                        )
                        .await
                        .is_ok()
                    {
                        device_tokens_revoked += 1;
                    }
                }
            }
        }
    }
    state.device_token_cache.clear().await;

    // 2. Page every owned session and delete each one.
    let mut sessions_deleted = 0usize;
    let mut raw_objects_deleted = 0usize;
    let mut render_objects_deleted = 0usize;
    let mut media_objects_deleted = 0usize;
    let mut media_objects_retained_shared = 0usize;
    let mut object_bytes_deleted = 0u64;
    let mut manifest_rows_retired = 0usize;
    let mut live_rows_removed = 0usize;
    let mut search_indexes_removed = 0usize;
    let mut partial: Vec<String> = Vec::new();
    let mut after_session_id: Option<String> = None;

    loop {
        let page = match state
            .catalog
            .call(
                "storage.session.owned.list.v2",
                json!({
                    "owner_id": caller.owner_id.to_string(),
                    "after_session_id": after_session_id,
                    "limit": 500,
                }),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("storage.session.owned.list.v2 did not complete: {err}"),
                );
            }
        };
        let Some(rows) = page.get("sessions").and_then(Value::as_array) else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let row_owner = row.get("owner_id").and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
            });
            if row_owner != Some(caller.owner_id) {
                continue;
            }
            let Some(sid) = row.get("session_id").and_then(Value::as_str) else {
                continue;
            };
            let already = row.get("deleted").and_then(Value::as_bool).unwrap_or(false);
            let sr = match delete_owned_session_impl(&state, sid, caller.owner_id, already).await {
                Ok(r) => r,
                Err((code, msg)) => return json_err(code, msg),
            };
            sessions_deleted += 1;
            raw_objects_deleted += sr.raw_objects_deleted;
            render_objects_deleted += sr.render_objects_deleted;
            media_objects_deleted += sr.media_objects_deleted;
            media_objects_retained_shared += sr.media_objects_retained_shared;
            object_bytes_deleted += sr.object_bytes_deleted;
            manifest_rows_retired += sr.manifest_rows_retired;
            live_rows_removed += sr.live_rows_removed;
            if sr.search_index_removed {
                search_indexes_removed += 1;
            }
            for note in sr.partial {
                if !partial.contains(&note) {
                    partial.push(note);
                }
            }
        }
        after_session_id = rows
            .last()
            .and_then(|r| r.get("session_id"))
            .and_then(Value::as_str)
            .map(String::from);
        if page.get("has_more").and_then(Value::as_bool) != Some(true) {
            break;
        }
    }

    // 3. Remove all exports for this owner.
    let exports_removed = match delete_all_owner_exports_async(&state, caller.owner_id).await {
        Ok(n) => n,
        Err(err) => {
            partial.push(err);
            0
        }
    };

    let complete = partial.is_empty();
    let tiers = build_deletion_tiers(
        live_rows_removed > 0 || manifest_rows_retired > 0,
        search_indexes_removed > 0,
        raw_objects_deleted > 0 || render_objects_deleted > 0,
        media_objects_deleted > 0,
        false,
        false,
        &partial,
    );

    // 4. Request hosted workspace removal if complete and running under a control plane.
    let (workspace_removal, workspace_removal_detail) = if !complete {
        (
            "failed".to_string(),
            "Not requested: some data is still in place. Retry the deletion.".to_string(),
        )
    } else if let (Some(cp_url), Some(tenant), Some(secret)) = (
        state.utility.config.control_plane_url.as_deref(),
        state.utility.config.instance_id.as_deref(),
        state.internal_api_secret.as_deref(),
    ) {
        let url = format!(
            "{}/api/tenant/{tenant}/close-account",
            cp_url.trim_end_matches('/')
        );
        match state
            .http
            .post(&url)
            .header("X-Internal-Token", secret)
            .timeout(Duration::from_secs(20))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => (
                "requested".to_string(),
                "The control plane is removing this workspace and its data directory.".to_string(),
            ),
            Ok(resp) => (
                "failed".to_string(),
                format!("The control plane answered {}", resp.status().as_u16()),
            ),
            Err(err) => (
                "failed".to_string(),
                format!("Could not reach the control plane: {err}"),
            ),
        }
    } else {
        (
            "not_applicable".to_string(),
            "This is not a hosted workspace, so there is no hosted workspace to remove."
                .to_string(),
        )
    };

    (
        StatusCode::OK,
        Json(json!({
            "owner_id": caller.owner_id,
            "sessions_deleted": sessions_deleted,
            "complete": complete,
            "partial": partial,
            "raw_objects_deleted": raw_objects_deleted,
            "render_objects_deleted": render_objects_deleted,
            "media_objects_deleted": media_objects_deleted,
            "media_objects_retained_shared": media_objects_retained_shared,
            "object_bytes_deleted": object_bytes_deleted,
            "manifest_rows_retired": manifest_rows_retired,
            "live_rows_removed": live_rows_removed,
            "search_indexes_removed": search_indexes_removed,
            "archive_rows_deleted": 0,
            "archive_files_removed": 0,
            "tiers": tiers,
            "exports_removed": exports_removed,
            "device_tokens_revoked": device_tokens_revoked,
            "workspace_removal": workspace_removal,
            "workspace_removal_detail": workspace_removal_detail,
        })),
    )
        .into_response()
}
