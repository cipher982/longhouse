//! Render object reclamation (`step_render_reclaim_once`) and orphan file sweeping.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::context::TenantCancel;
use crate::object_store::{is_lower_sha256, ImmutableObjectStore, MAX_RENDER_COMPRESSED_BYTES};
use crate::AppState;

use super::{cancel_sleep, race_cancel, RENDER_RECLAIM_MARKER_FILE};

const RENDER_RECLAIM_PAGE_ROWS: i64 = 200;
const RENDER_RECLAIM_KNOWN_BATCH: usize = 1_000;

// ---------------------------------------------------------------------------
// 5. Render Reclaim (`step_render_reclaim_once`)
// ---------------------------------------------------------------------------

/// Execute one safe render-reclaim pass (retired catalog rows first, then orphan
/// render files verified against live catalogd manifests inside `spawn_blocking`).
pub async fn step_render_reclaim_once(state: &AppState) -> Result<Value> {
    let cfg = state.projectors.config();
    let retired_before = Utc::now() - ChronoDuration::days(cfg.render_reclaim_min_age_days.max(1));
    let retired = reclaim_retired_render_rows(state, retired_before).await?;
    let orphans =
        sweep_orphan_render_files_with_age(state, cfg.render_reclaim_orphan_min_age_secs).await?;

    let retired_complete = retired
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let orphans_complete = orphans
        .get("complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cancelled = state.lifecycle.cancel.is_cancelled() || !retired_complete || !orphans_complete;

    let result = json!({
        "retired_before": retired_before.to_rfc3339(),
        "retired": retired,
        "orphans": orphans,
        "complete": !cancelled,
        "finished_at": Utc::now().to_rfc3339(),
    });

    // Only persist the reclaim marker when both phases finished without cancellation,
    // so an interrupted pass does not suppress reclaim for a full interval.
    if !cancelled {
        let marker_root = state.objects_root.clone();
        let marker_json = serde_json::to_vec(&result)?;
        let cancel_chk = state.lifecycle.cancel.clone();
        let _blocking_guard = state.projectors.acquire_task_guard();
        let write_task = tokio::task::spawn_blocking(move || -> Result<()> {
            let _g = _blocking_guard;
            if cancel_chk.is_cancelled() {
                return Ok(());
            }
            fs::create_dir_all(&marker_root)?;
            let marker = marker_root.join(RENDER_RECLAIM_MARKER_FILE);
            let tmp =
                marker_root.join(format!(".render-reclaim.{}.tmp", Uuid::new_v4().simple()));
            fs::write(&tmp, &marker_json)?;
            fs::rename(&tmp, &marker)?;
            Ok(())
        });
        let _ = race_cancel(&state.lifecycle.cancel, write_task).await;
    }

    Ok(result)
}

async fn reclaim_retired_render_rows(
    state: &AppState,
    retired_before: DateTime<Utc>,
) -> Result<Value> {
    let cancel = &state.lifecycle.cancel;
    let mut rows_deleted: u64 = 0;
    let mut files_deleted: u64 = 0;
    let mut bytes_freed: u64 = 0;
    let mut files_missing: u64 = 0;
    let mut files_unverifiable: u64 = 0;
    let mut complete = false;
    let mut after_revision: Value = Value::Null;
    let mut after_rowid: Value = Value::Null;

    loop {
        let Some(page_res) = race_cancel(
            cancel,
            state.catalog.call(
                "storage.render.retired.reclaim.v2",
                json!({
                    "retired_before": retired_before.to_rfc3339(),
                    "limit": RENDER_RECLAIM_PAGE_ROWS,
                    "after_revision": after_revision,
                    "after_rowid": after_rowid,
                }),
            ),
        )
        .await
        else {
            break;
        };
        let page =
            page_res.map_err(|e| anyhow!("storage.render.retired.reclaim.v2 failed: {e}"))?;
        rows_deleted += page
            .get("deleted_rows")
            .and_then(Value::as_u64)
            .unwrap_or(0);

        let items: Vec<(String, String, u64)> = page
            .get("objects")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| {
                        Some((
                            item.get("object_path")?.as_str()?.to_string(),
                            item.get("object_hash")?.as_str()?.to_string(),
                            item.get("compressed_size")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();

        if !items.is_empty() {
            let del = delete_verified_render_files_blocking(state, items).await?;
            files_deleted += del.0;
            bytes_freed += del.1;
            files_missing += del.2;
            files_unverifiable += del.3;
        }

        if let (Some(nr), Some(nid)) = (
            page.get("next_revision").filter(|v| !v.is_null()),
            page.get("next_rowid").filter(|v| !v.is_null()),
        ) {
            after_revision = nr.clone();
            after_rowid = nid.clone();
        }
        if page.get("done").and_then(Value::as_bool) == Some(true) {
            complete = true;
            break;
        }
        if cancel_sleep(cancel, Duration::from_millis(50)).await {
            break;
        }
    }

    Ok(json!({
        "rows_deleted": rows_deleted,
        "files_deleted": files_deleted,
        "bytes_freed": bytes_freed,
        "files_missing": files_missing,
        "files_unverifiable": files_unverifiable,
        "complete": complete,
    }))
}

/// Sweep unreferenced render files under `objects_root/render/v2` older than
/// `min_age_secs` after verifying live catalogd manifests in batches.
pub async fn sweep_orphan_render_files_with_age(
    state: &AppState,
    min_age_secs: u64,
) -> Result<Value> {
    let cancel = &state.lifecycle.cancel;
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(min_age_secs))
        .unwrap_or(UNIX_EPOCH);

    let root = state.objects_root.clone();
    let cancel_walk = cancel.clone();
    let scan_guard = state.projectors.acquire_task_guard();
    let scan_task = tokio::task::spawn_blocking(move || {
        let _g = scan_guard;
        scan_old_render_files(&root, cutoff, &cancel_walk)
    });
    let Some(scan_join) = race_cancel(cancel, scan_task).await else {
        return Ok(json!({
            "files_checked": 0,
            "orphans": 0,
            "files_deleted": 0,
            "bytes_freed": 0,
            "complete": false,
            "cancelled": true,
        }));
    };
    let candidates = scan_join.map_err(|e| anyhow!("render scan join: {e}"))?;

    let mut files_checked: u64 = 0;
    let mut orphans_found: u64 = 0;
    let mut files_deleted: u64 = 0;
    let mut bytes_freed: u64 = 0;
    let mut files_missing: u64 = 0;
    let mut files_unverifiable: u64 = 0;

    for batch in candidates.chunks(RENDER_RECLAIM_KNOWN_BATCH) {
        if cancel.is_cancelled() {
            break;
        }
        let hashes: Vec<&str> = batch.iter().map(|(_, h, _)| h.as_str()).collect();
        let Some(known_res) = race_cancel(
            cancel,
            state.catalog.call(
                "storage.render.objects.known.batch.v2",
                json!({ "object_hashes": hashes }),
            ),
        )
        .await
        else {
            break;
        };
        let known_payload =
            known_res.map_err(|e| anyhow!("storage.render.objects.known.batch.v2 failed: {e}"))?;
        let known: HashSet<String> = known_payload
            .get("known")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let orphans: Vec<(String, String, u64)> = batch
            .iter()
            .filter(|(_, sha, _)| !known.contains(sha))
            .cloned()
            .collect();
        files_checked += batch.len() as u64;
        orphans_found += orphans.len() as u64;

        if !orphans.is_empty() {
            let del = delete_verified_render_files_blocking(state, orphans).await?;
            files_deleted += del.0;
            bytes_freed += del.1;
            files_missing += del.2;
            files_unverifiable += del.3;
        }
    }

    let cancelled = cancel.is_cancelled();
    Ok(json!({
        "files_checked": files_checked,
        "orphans": orphans_found,
        "files_deleted": files_deleted,
        "bytes_freed": bytes_freed,
        "files_missing": files_missing,
        "files_unverifiable": files_unverifiable,
        "complete": !cancelled,
        "cancelled": cancelled,
    }))
}

fn scan_old_render_files(
    objects_root: &Path,
    older_than: SystemTime,
    cancel: &TenantCancel,
) -> Vec<(String, String, u64)> {
    let base = objects_root.join("render").join("v2");
    let Ok(shards) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for shard_entry in shards.flatten() {
        if cancel.is_cancelled() {
            break;
        }
        let Ok(ft) = shard_entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let shard_name = shard_entry.file_name().to_string_lossy().to_string();
        let Ok(files) = fs::read_dir(shard_entry.path()) else {
            continue;
        };
        for entry in files.flatten() {
            if cancel.is_cancelled() {
                break;
            }
            let Ok(eft) = entry.file_type() else {
                continue;
            };
            if !eft.is_file() || eft.is_symlink() {
                continue;
            }
            let fname = entry.file_name().to_string_lossy().to_string();
            let Some(hash) = fname.strip_suffix(".zst") else {
                continue;
            };
            if !is_lower_sha256(hash) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(mtime) = meta.modified() else {
                continue;
            };
            if mtime <= older_than {
                found.push((
                    format!("render/v2/{shard_name}/{fname}"),
                    hash.to_string(),
                    meta.len(),
                ));
            }
        }
    }
    found
}

async fn delete_verified_render_files_blocking(
    state: &AppState,
    items: Vec<(String, String, u64)>,
) -> Result<(u64, u64, u64, u64)> {
    let root = state.objects_root.clone();
    let cancel = state.lifecycle.cancel.clone();
    let handle = tokio::task::spawn_blocking(move || {
        let store = ImmutableObjectStore::new(root);
        let mut deleted = 0u64;
        let mut freed = 0u64;
        let mut missing = 0u64;
        let mut unverifiable = 0u64;
        for (key, sha, size) in items {
            if cancel.is_cancelled() {
                break;
            }
            match store.delete_verified_object(&key, &sha, MAX_RENDER_COMPRESSED_BYTES) {
                Ok(true) => {
                    deleted += 1;
                    freed += size;
                }
                Ok(false) => {
                    missing += 1;
                }
                Err(_) => {
                    unverifiable += 1;
                }
            }
        }
        (deleted, freed, missing, unverifiable)
    });
    match race_cancel(&state.lifecycle.cancel, handle).await {
        Some(Ok(totals)) => Ok(totals),
        Some(Err(e)) => Err(anyhow!("delete render files join: {e}")),
        None => Ok((0, 0, 0, 0)),
    }
}
