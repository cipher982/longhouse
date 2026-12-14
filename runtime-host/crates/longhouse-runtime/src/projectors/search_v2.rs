//! Search v2 projector (`step_search_v2_once`) and FTS indexing helpers.

use std::collections::HashMap;

use anyhow::{anyhow, Result};
use chrono::{Duration as ChronoDuration, Utc};
use longhouse_catalog_core::visibility::{
    evaluate_origin_visibility, visible_in_test_scope, SessionVisibilityFacts,
};
use longhouse_search_core::budget::format_tool_input_text;
use longhouse_search_core::publish::object_set_hash;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::object_store::is_lower_sha256;
use crate::transcript_render::{read_render_object, ObjectReadError, RenderObjectSpec};
use crate::AppState;

use super::{
    ensure_store_binding, parse_i64_or_str, race_cancel, require_uuid_str, StoreBindingCache,
    SEARCH_PROJECTOR_ID,
};

const SEARCH_OBJECT_PAGE_SIZE: usize = 100;
const SEARCH_ID_PAGE_SIZE: i64 = 20_000;
const SEARCH_REUSE_BATCH_SIZE: usize = 2_000;
const SEARCH_INDEX_BATCH_TEXT_BYTES: usize = 3 * 1024 * 1024;

// ---------------------------------------------------------------------------
// 1. Search v2 Projector (`step_search_v2_once`)
// ---------------------------------------------------------------------------

/// Execute one deterministic claim-and-project batch for `"search-v2"`.
/// Returns the number of claimed sessions processed.
pub async fn step_search_v2_once(
    state: &AppState,
    store_binding: &mut StoreBindingCache,
    limit: i64,
) -> Result<usize> {
    if !state.search.is_enabled() {
        return Ok(0);
    }
    let cancel = &state.lifecycle.cancel;
    if !ensure_store_binding(state, SEARCH_PROJECTOR_ID, store_binding).await? {
        return Ok(0);
    }

    let claim_token = Uuid::new_v4().hyphenated().to_string();
    let worker_id = format!(
        "{SEARCH_PROJECTOR_ID}:{}",
        state.projectors.config().runtime_boot_id
    );
    let lease_secs = state.projectors.config().search_lease_secs;
    let Some(claim_res) = race_cancel(
        cancel,
        state.catalog.call(
            "projector.state.claim.v2",
            json!({
                "projector": SEARCH_PROJECTOR_ID,
                "worker_id": worker_id,
                "claim_token": claim_token,
                "now": Utc::now().to_rfc3339(),
                "lease_seconds": lease_secs,
                "limit": limit.clamp(1, 100),
            }),
        ),
    )
    .await
    else {
        return Ok(0);
    };
    let claim = claim_res.map_err(|e| anyhow!("search-v2 claim failed: {e}"))?;
    let claimed = claim
        .get("claimed")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("catalog returned invalid search-v2 claim"))?;

    for row in claimed {
        if cancel.is_cancelled() {
            break;
        }
        run_search_v2_claim(state, row, &claim_token, store_binding).await;
    }

    Ok(claimed.len())
}

async fn run_search_v2_claim(
    state: &AppState,
    row: &Value,
    claim_token: &str,
    store_binding: &mut StoreBindingCache,
) {
    let cancel = &state.lifecycle.cancel;
    let session_id = match row.get("session_id").and_then(Value::as_str) {
        Some(s) if Uuid::parse_str(s).is_ok() => s.to_string(),
        _ => return,
    };
    let Some(claimed_revision) = parse_i64_or_str(row.get("claimed_revision")) else {
        return;
    };

    match project_search_v2_session(state, &session_id, claimed_revision).await {
        Ok(true) => {
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.complete.v2",
                    json!({
                        "projector": SEARCH_PROJECTOR_ID,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "completed_revision": claimed_revision,
                        "completed_at": Utc::now().to_rfc3339(),
                    }),
                ),
            )
            .await;
        }
        Ok(false) => {
            // Cancelled cleanly mid-flight; do not charge failure.
        }
        Err((code, message)) => {
            store_binding.invalidate();
            let failure_count = row
                .get("failure_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(6) as u32;
            let retry_secs = (5i64 * (1i64 << failure_count)).min(300);
            let failed_at = Utc::now();
            let retry_at = if code.ends_with("_permanent") {
                failed_at
            } else {
                failed_at + ChronoDuration::seconds(retry_secs)
            };
            let truncated_msg: String = message.chars().take(2_048).collect();
            let _ = race_cancel(
                cancel,
                state.catalog.call(
                    "projector.state.fail.v2",
                    json!({
                        "projector": SEARCH_PROJECTOR_ID,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": code,
                        "error_message": truncated_msg,
                        "failed_at": failed_at.to_rfc3339(),
                        "retry_at": retry_at.to_rfc3339(),
                    }),
                ),
            )
            .await;
            tracing::warn!(
                tenant = %state.lifecycle.tenant_id,
                session_id = %session_id,
                code = %code,
                error = %truncated_msg,
                "search-v2 projection failed"
            );
        }
    }
}

async fn project_search_v2_session(
    state: &AppState,
    session_id: &str,
    claimed_revision: i64,
) -> std::result::Result<bool, (&'static str, String)> {
    let cancel = &state.lifecycle.cancel;
    let mut generation_id: Option<String> = None;
    let mut after_object_id: Option<String> = None;
    let mut expected_objects: Option<usize> = None;
    let mut expected_events: Option<usize> = None;
    let mut session_meta: Option<Value> = None;
    let mut object_ids: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    let mut indexed_events: usize = 0;
    let mut reuse_after: Option<String> = None;

    loop {
        let Some(page_res) = race_cancel(
            cancel,
            state.catalog.call(
                "storage.session.render_objects.ids.v2",
                json!({
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "snapshot_revision": claimed_revision,
                    "after_object_id": after_object_id,
                    "limit": SEARCH_ID_PAGE_SIZE,
                }),
            ),
        )
        .await
        else {
            return Ok(false);
        };
        let page = page_res.map_err(|e| ("catalog_error", e.to_string()))?;

        if page.get("deleted").and_then(Value::as_bool) == Some(true)
            || page.get("retired").and_then(Value::as_bool) == Some(true)
        {
            let Some(del_res) = race_cancel(
                cancel,
                state.search.call(
                    "search.session.delete.v2",
                    json!({ "session_id": session_id }),
                ),
            )
            .await
            else {
                return Ok(false);
            };
            del_res.map_err(|e| ("search_error", e.to_string()))?;
            return Ok(true);
        }

        if page.get("found").and_then(Value::as_bool) != Some(true) {
            return Err(("session_missing", "storage session is not available".into()));
        }
        if parse_i64_or_str(page.get("snapshot_revision")) != Some(claimed_revision) {
            return Err(("revision_drift", "catalog changed claimed revision".into()));
        }
        let page_gen = require_uuid_str(page.get("generation_id"), "generation_id")
            .map_err(|e| ("invalid_catalog_response", e.to_string()))?;
        let obj_count = page
            .get("snapshot_object_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                (
                    "invalid_catalog_response",
                    "invalid snapshot_object_count".into(),
                )
            })? as usize;
        let ev_count = page
            .get("snapshot_event_count")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                (
                    "invalid_catalog_response",
                    "invalid snapshot_event_count".into(),
                )
            })? as usize;

        if generation_id.is_none() {
            let sess = page
                .get("session")
                .filter(|v| v.is_object())
                .cloned()
                .ok_or_else(|| {
                    (
                        "invalid_catalog_response",
                        "catalog omitted session facts".into(),
                    )
                })?;
            generation_id = Some(page_gen);
            session_meta = Some(sess);
            expected_objects = Some(obj_count);
            expected_events = Some(ev_count);
        } else {
            if generation_id.as_deref() != Some(page_gen.as_str()) {
                return Err(("generation_drift", "render generation drifted".into()));
            }
            if expected_objects != Some(obj_count) || expected_events != Some(ev_count) {
                return Err(("revision_drift", "snapshot counts drifted".into()));
            }
        }

        let page_ids_raw = page
            .get("object_ids")
            .and_then(Value::as_array)
            .ok_or_else(|| ("invalid_catalog_response", "invalid object_ids list".into()))?;
        let mut page_object_ids = Vec::with_capacity(page_ids_raw.len());
        for raw_id in page_ids_raw {
            let oid = raw_id
                .as_str()
                .filter(|s| is_lower_sha256(s))
                .ok_or_else(|| ("invalid_catalog_response", "invalid object_id hash".into()))?
                .to_string();
            if object_ids.last().is_some_and(|prev| oid <= *prev) {
                return Err((
                    "invalid_catalog_response",
                    "render object page not strictly ordered".into(),
                ));
            }
            object_ids.push(oid.clone());
            page_object_ids.push(oid);
        }

        let final_page = page.get("has_more").and_then(Value::as_bool) != Some(true);
        let gen_ref = generation_id.as_deref().unwrap_or("");
        let mut batches: Vec<Vec<String>> = page_object_ids
            .chunks(SEARCH_REUSE_BATCH_SIZE)
            .map(|c| c.to_vec())
            .collect();
        if batches.is_empty() && final_page {
            batches.push(Vec::new());
        }
        let batch_count = batches.len();
        for (idx, reuse_batch) in batches.into_iter().enumerate() {
            let through_end = final_page && idx + 1 == batch_count;
            let Some(reuse_res) = race_cancel(
                cancel,
                state.search.call(
                    "search.index.objects.reuse.v2",
                    json!({
                        "session_id": session_id,
                        "generation_id": gen_ref,
                        "desired_revision": claimed_revision.to_string(),
                        "object_ids": reuse_batch,
                        "after_object_id": reuse_after,
                        "through_end": through_end,
                    }),
                ),
            )
            .await
            else {
                return Ok(false);
            };
            let reuse = reuse_res.map_err(|e| ("search_error", e.to_string()))?;
            if let Some(last) = reuse_batch.last() {
                reuse_after = Some(last.clone());
            }
            let reused_map = reuse
                .get("reused")
                .and_then(Value::as_object)
                .ok_or_else(|| ("invalid_search_response", "invalid object reuse map".into()))?;
            for oid in reuse_batch {
                if let Some(count) = reused_map.get(&oid).and_then(Value::as_u64) {
                    indexed_events = indexed_events.saturating_add(count as usize);
                } else {
                    missing.push(oid);
                }
            }
        }

        if final_page {
            break;
        }
        if page_object_ids.is_empty() {
            return Err(("invalid_catalog_response", "empty truncated page".into()));
        }
        after_object_id = object_ids.last().cloned();
    }

    let gen_id =
        generation_id.ok_or_else(|| ("invalid_catalog_response", "missing generation".into()))?;
    let session =
        session_meta.ok_or_else(|| ("invalid_catalog_response", "missing session".into()))?;

    for wanted in missing.chunks(SEARCH_OBJECT_PAGE_SIZE) {
        let wanted_vec: Vec<String> = wanted.to_vec();
        let Some(read_res) = race_cancel(
            cancel,
            state.catalog.call(
                "storage.session.render_objects.read.v2",
                json!({
                    "session_id": session_id,
                    "generation_id": gen_id,
                    "snapshot_revision": claimed_revision,
                    "object_ids": wanted_vec,
                }),
            ),
        )
        .await
        else {
            return Ok(false);
        };
        let read = read_res.map_err(|e| ("catalog_error", e.to_string()))?;
        if read.get("deleted").and_then(Value::as_bool) == Some(true)
            || read.get("retired").and_then(Value::as_bool) == Some(true)
        {
            let _ = race_cancel(
                cancel,
                state.search.call(
                    "search.session.delete.v2",
                    json!({ "session_id": session_id }),
                ),
            )
            .await;
            return Ok(true);
        }
        if read.get("found").and_then(Value::as_bool) != Some(true)
            || parse_i64_or_str(read.get("snapshot_revision")) != Some(claimed_revision)
        {
            return Err((
                "revision_drift",
                "snapshot revision drifted during read".into(),
            ));
        }
        if read.get("generation_id").and_then(Value::as_str) != Some(gen_id.as_str()) {
            return Err((
                "generation_drift",
                "render generation drifted during read".into(),
            ));
        }
        let objects = read
            .get("objects")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                (
                    "invalid_catalog_response",
                    "invalid render objects list".into(),
                )
            })?;
        let mut by_id: HashMap<String, &Value> = HashMap::with_capacity(objects.len());
        for m in objects {
            if let Some(oid) = m.get("object_id").and_then(Value::as_str) {
                by_id.insert(oid.to_string(), m);
            }
        }
        if by_id.len() != wanted.len() {
            return Err(("revision_drift", "render snapshot objects changed".into()));
        }

        let mut batch: Vec<Value> = Vec::new();
        let mut batch_bytes: usize = 0;

        for oid in wanted {
            let manifest = by_id
                .get(oid)
                .ok_or_else(|| ("revision_drift", "missing manifest row".into()))?;
            let obj_hash = manifest
                .get("object_hash")
                .and_then(Value::as_str)
                .filter(|s| is_lower_sha256(s))
                .ok_or_else(|| ("invalid_catalog_response", "invalid object_hash".into()))?
                .to_string();
            let obj_path = manifest
                .get("object_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ("invalid_catalog_response", "invalid object_path".into()))?
                .to_string();

            let objects_root = state.objects_root.clone();
            let read_handle = tokio::task::spawn_blocking(move || {
                read_render_object(&objects_root, &obj_path, &obj_hash)
            });
            let Some(join_res) = race_cancel(cancel, read_handle).await else {
                return Ok(false);
            };
            let decoded = join_res
                .map_err(|e| ("projection_failed", format!("spawn_blocking join: {e}")))?
                .map_err(|e| match e {
                    ObjectReadError::CorruptPayload(_)
                    | ObjectReadError::HashMismatch(_)
                    | ObjectReadError::DecompressFailed(_) => {
                        ("render_object_permanent", e.to_string())
                    }
                    other => ("projection_failed", other.to_string()),
                })?;

            let spec = &decoded.spec;
            if spec.session_id.to_string() != session_id
                || spec.render_generation.to_string() != gen_id
                || decoded.object_hash != *oid
            {
                return Err(("render_corrupt", "render object identity mismatch".into()));
            }

            let (obj_payload, est_bytes, rec_count) =
                build_search_index_object_payload(spec, oid, claimed_revision, &session);
            if !batch.is_empty() && batch_bytes + est_bytes > SEARCH_INDEX_BATCH_TEXT_BYTES {
                let to_send = std::mem::take(&mut batch);
                batch_bytes = 0;
                let Some(idx_res) = race_cancel(
                    cancel,
                    state
                        .search
                        .call("search.index.objects.v2", json!({ "objects": to_send })),
                )
                .await
                else {
                    return Ok(false);
                };
                idx_res.map_err(|e| ("search_error", e.to_string()))?;
            }
            batch.push(obj_payload);
            batch_bytes += est_bytes;
            indexed_events = indexed_events.saturating_add(rec_count);
        }

        if !batch.is_empty() {
            let Some(idx_res) = race_cancel(
                cancel,
                state
                    .search
                    .call("search.index.objects.v2", json!({ "objects": batch })),
            )
            .await
            else {
                return Ok(false);
            };
            idx_res.map_err(|e| ("search_error", e.to_string()))?;
        }
    }

    if Some(object_ids.len()) != expected_objects || Some(indexed_events) != expected_events {
        return Err(("projection_lag", "render object coverage mismatch".into()));
    }

    let owner_id = session
        .get("owner_id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .ok_or_else(|| ("owner_missing", "session has no owner_id".into()))?;
    let visibility = evaluate_origin_visibility(&visibility_facts_from_session(&session));
    let Some(pub_res) = race_cancel(
        cancel,
        state.search.call(
            "search.index.publish.v2",
            json!({
                "session_id": session_id,
                "generation_id": gen_id,
                "owner_id": owner_id,
                "desired_revision": claimed_revision.to_string(),
                "object_count": object_ids.len(),
                "object_set_hash": object_set_hash(&object_ids),
                "event_count": indexed_events,
                "project": session.get("project").cloned().unwrap_or(Value::Null),
                "provider": session.get("provider").cloned().unwrap_or(Value::Null),
                "environment": session.get("environment").cloned().unwrap_or(Value::Null),
                "device_id": session.get("device_id").cloned().unwrap_or(Value::Null),
                "cwd": session.get("cwd").cloned().unwrap_or(Value::Null),
                "git_repo": session.get("git_repo").cloned().unwrap_or(Value::Null),
                "started_at": session.get("started_at").cloned().unwrap_or(Value::Null),
                "hidden_from_default_timeline": session.get("hidden_from_default_timeline").and_then(Value::as_bool).unwrap_or(false),
                "test_scope_visible": visible_in_test_scope(&visibility),
                "origin_kind": session.get("origin_kind").cloned().unwrap_or(Value::Null),
                "user_hidden_from_timeline": session.get("user_hidden_from_timeline").and_then(Value::as_bool).unwrap_or(false),
                "source_commit_seq": session.get("commit_seq").and_then(Value::as_i64).unwrap_or(0),
                "tombstoned": false,
            }),
        ),
    )
    .await
    else {
        return Ok(false);
    };
    let published = pub_res.map_err(|e| ("search_error", e.to_string()))?;
    if published.get("published").and_then(Value::as_bool) != Some(true) {
        return Err((
            "projection_lag",
            "searchd did not publish object set".into(),
        ));
    }
    Ok(true)
}

fn build_search_index_object_payload(
    spec: &RenderObjectSpec,
    object_id: &str,
    claimed_revision: i64,
    session: &Value,
) -> (Value, usize, usize) {
    let mut est_bytes: usize = 0;
    let mut records = Vec::with_capacity(spec.records.len());
    for (ordinal, rec) in spec.records.iter().enumerate() {
        let tool_input_text = format_tool_input_text(rec.tool_input_json.as_ref());
        est_bytes += rec.content_text.as_ref().map_or(0, String::len)
            + tool_input_text.as_ref().map_or(0, String::len)
            + rec.tool_output_text.as_ref().map_or(0, String::len)
            + 256;
        records.push(json!({
            "event_id": rec.event_id,
            "record_ordinal": ordinal,
            "order_time_us": rec.order_time_us,
            "source_position": rec.source_position,
            "event_subordinal": rec.event_subordinal,
            "role": rec.role,
            "interaction_kind": rec.interaction_kind,
            "content_text": rec.content_text,
            "tool_name": rec.tool_name,
            "tool_input_text": tool_input_text,
            "tool_output_text": rec.tool_output_text,
            "tool_call_id": rec.tool_call_id,
            "thread_id": rec.thread_id,
            "branch_kind": rec.branch_kind,
        }));
    }
    let rec_count = records.len();
    let payload = json!({
        "session_id": spec.session_id.to_string(),
        "generation_id": spec.render_generation.to_string(),
        "object_id": object_id,
        "desired_revision": claimed_revision.to_string(),
        "provider": spec.provider,
        "machine_id": spec.machine_id,
        "project": session.get("project").cloned().unwrap_or(Value::Null),
        "environment": session.get("environment").cloned().unwrap_or(Value::Null),
        "cwd": session.get("cwd").cloned().unwrap_or(Value::Null),
        "git_repo": session.get("git_repo").cloned().unwrap_or(Value::Null),
        "opaque_source_id": spec.opaque_source_id,
        "source_epoch": spec.source_epoch.to_string(),
        "records": records,
    });
    (payload, est_bytes, rec_count)
}

fn visibility_facts_from_session(session: &Value) -> SessionVisibilityFacts {
    let opt_s = |k: &str| session.get(k).and_then(Value::as_str).map(String::from);
    SessionVisibilityFacts {
        provider: opt_s("provider"),
        project: opt_s("project"),
        environment: opt_s("environment"),
        origin_kind: opt_s("origin_kind"),
        launch_actor: opt_s("launch_actor"),
        launch_surface: opt_s("launch_surface"),
        cwd: opt_s("cwd"),
        machine_id: opt_s("machine_id").or_else(|| opt_s("device_id")),
        primary_thread_is_worker_only: session
            .get("primary_thread_is_worker_only")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_subagent: session
            .get("is_subagent")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}
