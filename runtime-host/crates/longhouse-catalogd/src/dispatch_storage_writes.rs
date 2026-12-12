//! RPC handlers for storage-v2 writes: source_epoch.open, media.commit, session.delete, raw.reclaim.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::title::is_path_like_title;
use longhouse_catalog_core::validation::{
    canonical_text, is_bounded_nonempty_str, is_canonical_uuid, is_lower_sha256,
    is_storage_provider, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};
use crate::store_storage_writes::MediaSessionRefInput;
use crate::writer_runtime::WriterExecError;

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

fn require_uuid(val: &Value, field: &str) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!("{field} must be a canonical UUID"));
    };
    if !is_canonical_uuid(s) {
        return Err(format!("{field} must be a canonical UUID"));
    }
    Ok(s.to_string())
}

pub async fn try_dispatch_storage_writes_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "storage.source_epoch.open.v2" => {
            handle_open_source_epoch(ctx, request, deadline_mono_ns).await
        }
        "storage.media.commit.v2" => {
            handle_commit_media_object(ctx, request, deadline_mono_ns).await
        }
        "storage.session.delete.v2" => {
            handle_delete_storage_session(ctx, request, deadline_mono_ns).await
        }
        "storage.raw.reclaim.plan.v2" => {
            handle_plan_retired_raw_reclaim(ctx, request, deadline_mono_ns).await
        }
        "storage.raw.reclaim.mark.v2" => {
            handle_mark_raw_objects_reclaimed(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.complete.v2" => {
            handle_complete_storage_title(ctx, request, deadline_mono_ns).await
        }
        "storage.session.title.fail.v2" => {
            handle_fail_storage_title(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_open_source_epoch(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "machine_id",
            "opaque_source_id",
            "opened_at",
            "predecessor_source_epoch",
            "provider",
            "range_kind",
            "source_epoch",
            "tenant_id",
        ],
        "storage.source_epoch.open.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };

    let tenant_id = match canonical_text(&params["tenant_id"], "tenant_id", 255) {
        Ok(v) => v.to_string(),
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let machine_id = match canonical_text(&params["machine_id"], "machine_id", 255) {
        Ok(v) => v.to_string(),
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let opaque_source_id =
        match canonical_text(&params["opaque_source_id"], "opaque_source_id", 4_096) {
            Ok(v) => v.to_string(),
            Err(e) => return error_response(id, "invalid_request", e.message, false, None),
        };
    let Some(provider_s) = params["provider"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "provider must be canonical lowercase ASCII",
            false,
            None,
        );
    };
    if !is_storage_provider(provider_s) {
        return error_response(
            id,
            "invalid_request",
            "provider must be canonical lowercase ASCII",
            false,
            None,
        );
    }
    let provider = provider_s.to_string();
    let range_kind = match params["range_kind"].as_str() {
        Some(s @ ("byte_offset" | "record_ordinal")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "range_kind must be byte_offset or record_ordinal",
                false,
                None,
            );
        }
    };
    let source_epoch = match require_uuid(&params["source_epoch"], "source_epoch") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let predecessor_source_epoch = if params["predecessor_source_epoch"].is_null() {
        None
    } else {
        match require_uuid(
            &params["predecessor_source_epoch"],
            "predecessor_source_epoch",
        ) {
            Ok(v) => Some(v),
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        }
    };
    let opened_at = match parse_dt(&params["opened_at"], "opened_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "open_source_epoch",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.open_source_epoch(
                    &tenant_id,
                    &machine_id,
                    &provider,
                    &opaque_source_id,
                    &source_epoch,
                    &range_kind,
                    predecessor_source_epoch.as_deref(),
                    opened_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result
        .get("source_epoch_conflict")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        return error_response(
            id,
            "source_epoch_conflict",
            "source epoch identity or replacement boundary conflicts with catalog state",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_commit_media_object(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "storage.media.commit.v2 has invalid parameters",
            false,
            None,
        );
    };
    let required: HashSet<&str> = [
        "media_hash",
        "state",
        "mime_type",
        "byte_size",
        "object_path",
        "session_refs",
        "observed_at",
    ]
    .into_iter()
    .collect();
    let optional: HashSet<&str> = ["thumb_hash", "derived_from", "width", "height"]
        .into_iter()
        .collect();
    let present: HashSet<&str> = params.keys().map(|k| k.as_str()).collect();
    let non_optional: HashSet<&str> = present.difference(&optional).copied().collect();
    if non_optional != required {
        return error_response(
            id,
            "invalid_request",
            "storage.media.commit.v2 has invalid parameters",
            false,
            None,
        );
    }

    let Some(media_hash_s) = params["media_hash"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "media_hash must be lowercase SHA-256 hex",
            false,
            None,
        );
    };
    if !is_lower_sha256(media_hash_s) {
        return error_response(
            id,
            "invalid_request",
            "media_hash must be lowercase SHA-256 hex",
            false,
            None,
        );
    }
    let media_hash = media_hash_s.to_string();

    let state = match params["state"].as_str() {
        Some(s @ ("present" | "missing" | "corrupt" | "deleted")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "media state must be present, missing, corrupt, or deleted",
                false,
                None,
            );
        }
    };

    let mime_type = if params["mime_type"].is_null() {
        None
    } else {
        match is_bounded_nonempty_str(&params["mime_type"], 255) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "mime_type must be null or a bounded non-empty string",
                    false,
                    None,
                );
            }
        }
    };

    let byte_size = if params["byte_size"].is_null() {
        None
    } else {
        match strict_i64(&params["byte_size"]) {
            Some(v) if (0..=64 * 1024 * 1024).contains(&v) => Some(v),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "byte_size must be null or an integer from 0 through 67108864",
                    false,
                    None,
                );
            }
        }
    };

    let thumb_hash = match params.get("thumb_hash") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) if is_lower_sha256(s) => Some(s.to_string()),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "thumb_hash must be lowercase SHA-256 hex",
                    false,
                    None,
                );
            }
        },
    };
    let derived_from = match params.get("derived_from") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_str() {
            Some(s) if is_lower_sha256(s) => Some(s.to_string()),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "derived_from must be lowercase SHA-256 hex",
                    false,
                    None,
                );
            }
        },
    };
    let width = match params.get("width") {
        None | Some(Value::Null) => None,
        Some(v) => match strict_i64(v) {
            Some(n) if (1..=100_000).contains(&n) => Some(n),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "width must be null or an integer from 1 through 100000",
                    false,
                    None,
                );
            }
        },
    };
    let height = match params.get("height") {
        None | Some(Value::Null) => None,
        Some(v) => match strict_i64(v) {
            Some(n) if (1..=100_000).contains(&n) => Some(n),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "height must be null or an integer from 1 through 100000",
                    false,
                    None,
                );
            }
        },
    };

    let object_path = if params["object_path"].is_null() {
        None
    } else {
        let p = match canonical_text(&params["object_path"], "object_path", 2_048) {
            Ok(s) => s,
            Err(e) => return error_response(id, "invalid_request", e.message, false, None),
        };
        let path_obj = Path::new(p);
        let has_parent = path_obj
            .components()
            .any(|c| matches!(c, Component::ParentDir));
        if path_obj.is_absolute() || has_parent || !p.contains(&media_hash) {
            return error_response(
                id,
                "invalid_request",
                "object_path must be a safe content-addressed relative path",
                false,
                None,
            );
        }
        Some(p.to_string())
    };

    if state == "present" && (byte_size.is_none() || object_path.is_none()) {
        return error_response(
            id,
            "invalid_request",
            "present media requires byte_size and object_path",
            false,
            None,
        );
    }
    if state == "missing" && (byte_size.is_some() || object_path.is_some()) {
        return error_response(
            id,
            "invalid_request",
            "missing media cannot claim byte_size or object_path",
            false,
            None,
        );
    }

    let Some(raw_refs) = params["session_refs"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "session_refs must contain at most 100 rows",
            false,
            None,
        );
    };
    if raw_refs.len() > 100 {
        return error_response(
            id,
            "invalid_request",
            "session_refs must contain at most 100 rows",
            false,
            None,
        );
    }
    if state == "deleted" && !raw_refs.is_empty() {
        return error_response(
            id,
            "invalid_request",
            "deleted media cannot add session references",
            false,
            None,
        );
    }

    let mut session_refs = Vec::with_capacity(raw_refs.len());
    let mut seen_keys: HashSet<(String, Option<String>, String)> = HashSet::new();
    for item in raw_refs {
        let obj = match require_exact_keys(
            item,
            &["envelope_id", "ref_key", "session_id"],
            "session ref has invalid fields",
        ) {
            Ok(o) => o,
            Err(e) => return error_response(id, "invalid_request", e.message, false, None),
        };
        let sid = match require_uuid(&obj["session_id"], "session ref session_id") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
        let env = if obj["envelope_id"].is_null() {
            None
        } else {
            match obj["envelope_id"].as_str() {
                Some(s) if is_lower_sha256(s) => Some(s.to_string()),
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "session ref envelope_id must be lowercase SHA-256 hex or null",
                        false,
                        None,
                    );
                }
            }
        };
        let Some(ref_key_s) = is_bounded_nonempty_str(&obj["ref_key"], 255) else {
            return error_response(
                id,
                "invalid_request",
                "session ref ref_key must be a bounded non-empty string",
                false,
                None,
            );
        };
        let ref_key = ref_key_s.to_string();
        if !seen_keys.insert((sid.clone(), env.clone(), ref_key.clone())) {
            return error_response(
                id,
                "invalid_request",
                "session_refs must not contain duplicates",
                false,
                None,
            );
        }
        session_refs.push(MediaSessionRefInput {
            session_id: sid,
            envelope_id: env,
            ref_key,
        });
    }

    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "commit_media_object",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.commit_media_object(
                    &media_hash,
                    &state,
                    mime_type.as_deref(),
                    byte_size,
                    object_path.as_deref(),
                    &session_refs,
                    observed_at,
                    thumb_hash.as_deref(),
                    derived_from.as_deref(),
                    width,
                    height,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("session_deleted").and_then(|v| v.as_bool()) == Some(true) {
        let del_rev = result
            .get("deletion_revision")
            .cloned()
            .unwrap_or(Value::Null);
        return error_response_with_details(
            id,
            "session_deleted",
            "session has a durable deletion fence",
            false,
            None,
            json!({ "deletion_revision": del_rev }),
        );
    }
    if result.get("manifest_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "media manifest conflicts with catalog state",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_delete_storage_session(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["deleted_at", "deletion_id", "reason", "session_id"],
        "storage.session.delete.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let deletion_id = match require_uuid(&params["deletion_id"], "deletion_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let reason = if params["reason"].is_null() {
        None
    } else {
        match is_bounded_nonempty_str(&params["reason"], 64) {
            Some(s) => Some(s.to_string()),
            None => {
                return error_response(
                    id,
                    "invalid_request",
                    "reason must be null or at most 64 characters",
                    false,
                    None,
                );
            }
        }
    };
    let deleted_at = match parse_dt(&params["deleted_at"], "deleted_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "delete_storage_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.delete_storage_session(
                    &session_id,
                    &deletion_id,
                    reason.as_deref(),
                    deleted_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}

async fn handle_plan_retired_raw_reclaim(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["after_source", "max_objects", "retired_before"],
        "storage.raw.reclaim.plan.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let retired_before = match parse_dt(&params["retired_before"], "retired_before") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let after_source: Option<[String; 3]> = if params["after_source"].is_null() {
        None
    } else {
        match params["after_source"].as_array() {
            Some(arr) if arr.len() == 3 => {
                let s0 = arr[0].as_str();
                let s1 = arr[1].as_str();
                let s2 = arr[2].as_str();
                match (s0, s1, s2) {
                    (Some(a), Some(b), Some(c)) => {
                        Some([a.to_string(), b.to_string(), c.to_string()])
                    }
                    _ => {
                        return error_response(
                            id,
                            "invalid_request",
                            "after_source must be null or a 3-string tuple",
                            false,
                            None,
                        );
                    }
                }
            }
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "after_source must be null or a 3-string tuple",
                    false,
                    None,
                );
            }
        }
    };
    let max_objects = match strict_i64(&params["max_objects"]) {
        Some(v) if (1..=50_000).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "max_objects must be between 1 and 50000",
                false,
                None,
            );
        }
    };

    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store.plan_retired_raw_reclaim(
            retired_before,
            after_source.as_ref(),
            max_objects,
            deadline_mono_ns,
        )
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_mark_raw_objects_reclaimed(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["envelope_ids", "proof_envelope_ids", "retired_before"],
        "storage.raw.reclaim.mark.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let retired_before = match parse_dt(&params["retired_before"], "retired_before") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let parse_id_list = |val: &Value, name: &str| -> Result<Vec<String>, String> {
        let Some(arr) = val.as_array() else {
            return Err(format!("{name} must be a list of at most 50000 envelope ids"));
        };
        if arr.len() > 50_000 {
            return Err(format!("{name} must be a list of at most 50000 envelope ids"));
        }
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(s) = item.as_str() else {
                return Err(format!("{name} must be a list of at most 50000 envelope ids"));
            };
            if s.is_empty() || s.len() > 64 {
                return Err(format!("{name} must be a list of at most 50000 envelope ids"));
            }
            out.push(s.to_string());
        }
        Ok(out)
    };

    let envelope_ids = match parse_id_list(&params["envelope_ids"], "envelope_ids") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let proof_envelope_ids =
        match parse_id_list(&params["proof_envelope_ids"], "proof_envelope_ids") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };

    // Mirrors `_run_derived_write_waiting`: retry briefly if the derived queue is temporarily full.
    for attempt in 0..=100 {
        let env_clone = envelope_ids.clone();
        let proof_clone = proof_envelope_ids.clone();
        match ctx
            .writer
            .submit(
                "mark_raw_objects_reclaimed",
                WriterLane::Derived,
                deadline_mono_ns,
                move |store| {
                    store.mark_raw_objects_reclaimed(&env_clone, &proof_clone, retired_before)
                },
            )
            .await
        {
            Ok(r) => return ok_response(id, r),
            Err(WriterExecError::Busy { .. }) if attempt < 100 => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(err) => return map_writer_err(id, err),
        }
    }
    unreachable!()
}

async fn handle_complete_storage_title(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "title completion has invalid parameters",
            false,
            None,
        );
    };
    let required: HashSet<&str> = ["session_id", "title", "completed_at"]
        .into_iter()
        .collect();
    let non_optional: HashSet<&str> = params
        .keys()
        .map(|k| k.as_str())
        .filter(|k| *k != "source")
        .collect();
    if non_optional != required {
        return error_response(
            id,
            "invalid_request",
            "title completion has invalid parameters",
            false,
            None,
        );
    }

    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(title_s) = is_bounded_nonempty_str(&params["title"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "title must be a non-empty string of at most 255 characters",
            false,
            None,
        );
    };
    let title = title_s.to_string();
    if is_path_like_title(&title) {
        return error_response(id, "invalid_request", "path_like_title", false, None);
    }
    let completed_at = match parse_dt(&params["completed_at"], "completed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let source = match params.get("source") {
        None => "ai".to_string(),
        Some(v) => match v.as_str() {
            Some(s @ ("ai" | "provider" | "user")) => s.to_string(),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "title source must be ai, provider, or user",
                    false,
                    None,
                );
            }
        },
    };

    match ctx
        .writer
        .submit(
            "complete_storage_title",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.complete_storage_title(&session_id, &title, completed_at, &source),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_fail_storage_title(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["failed_at", "reason", "session_id"],
        "title failure has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let session_id = match require_uuid(&params["session_id"], "session_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(reason_s) = is_bounded_nonempty_str(&params["reason"], 128) else {
        return error_response(
            id,
            "invalid_request",
            "reason must be a non-empty string of at most 128 characters",
            false,
            None,
        );
    };
    let reason = reason_s.to_string();
    let failed_at = match parse_dt(&params["failed_at"], "failed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    match ctx
        .writer
        .submit(
            "fail_storage_title",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.fail_storage_title(&session_id, &reason, failed_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
