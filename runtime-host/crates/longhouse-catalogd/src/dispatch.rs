//! LHR2 request validation and dispatch for `longhouse-catalogd --reader`.

use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    as_object, bounded_int, canonical_text, canonical_uuid, is_bounded_nonempty_str,
    is_lower_sha256, is_storage_provider, optional_canonical_uuid, require_empty_params,
    require_exact_keys, revision_i64, validate_hash_batch, validate_purge_cursor,
    validate_raw_manifest_cursor, validate_rebuild_section, validate_render_object_cursor,
    validate_render_order_key, ValidationError, RENDER_OBJECT_ID_PAGE_LIMIT,
    RENDER_OBJECT_READ_LIMIT,
};
use longhouse_catalog_core::{is_reader_method, CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use longhouse_core::catalog_rpc::{
    CatalogRpcErrorBody, CatalogRpcRequest, CatalogRpcResponse, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::store::{CatalogReadStore, StoreError};
use crate::store_control::SourceResumeTarget;

pub fn ok_response(id: String, result: Value) -> CatalogRpcResponse {
    CatalogRpcResponse {
        v: PROTOCOL_VERSION,
        id,
        result: Some(result),
        error: None,
    }
}

pub fn error_response_with_details(
    id: String,
    code: &str,
    message: impl Into<String>,
    retryable: bool,
    retry_after_ms: Option<u64>,
    details: Value,
) -> CatalogRpcResponse {
    CatalogRpcResponse {
        v: PROTOCOL_VERSION,
        id,
        result: None,
        error: Some(CatalogRpcErrorBody {
            code: code.to_string(),
            message: message.into(),
            retryable,
            retry_after_ms,
            details,
        }),
    }
}

pub fn error_response(
    id: String,
    code: &str,
    message: impl Into<String>,
    retryable: bool,
    retry_after_ms: Option<u64>,
) -> CatalogRpcResponse {
    error_response_with_details(id, code, message, retryable, retry_after_ms, json!({}))
}

fn map_validation_err(id: String, err: ValidationError) -> CatalogRpcResponse {
    error_response(id, err.code, err.message, false, None)
}

fn map_store_err(id: String, err: StoreError) -> CatalogRpcResponse {
    match err {
        StoreError::DeadlineExceeded => error_response(
            id,
            "deadline_exceeded",
            "catalog read deadline exceeded",
            true,
            None,
        ),
        StoreError::Busy(msg) => error_response(id, "catalog_unavailable", msg, true, Some(25)),
        StoreError::Sqlite(msg) => error_response(id, "internal", msg, false, None),
    }
}

pub fn handle_ping(
    request: &CatalogRpcRequest,
    catalog_id: &str,
    runtime_boot_id: &str,
) -> CatalogRpcResponse {
    if let Err(err) = require_empty_params(&request.params, "ping.v2 takes no parameters") {
        return map_validation_err(request.id.clone(), err);
    }
    ok_response(
        request.id.clone(),
        json!({
            "role": "reader",
            "catalog_id": catalog_id,
            "schema_generation": CATALOG_SCHEMA_GENERATION,
            "schema_version": CATALOG_SCHEMA_VERSION,
            "pid": std::process::id(),
            "runtime_boot_id": runtime_boot_id,
            "ready": true,
        }),
    )
}

pub fn dispatch_reader_request(
    store: &CatalogReadStore,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let method = request.method.as_str();
    if !is_reader_method(method) {
        return error_response(
            request.id.clone(),
            "unknown_method",
            format!("method {method:?} is not supported by catalogd reader"),
            false,
            None,
        );
    }

    if let Some(resp) = crate::dispatch_session_facts::try_dispatch_session_facts_read(
        store,
        request,
        deadline_mono_ns,
    ) {
        return resp;
    }
    if let Some(resp) = crate::dispatch_session_views::try_dispatch_session_views_read(
        store,
        request,
        deadline_mono_ns,
    ) {
        return resp;
    }
    if let Some(resp) =
        crate::dispatch_timeline::try_dispatch_timeline_reader(store, request, deadline_mono_ns)
    {
        return resp;
    }

    let result = match method {
        "session.input.queued.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["limit"],
                "session.input.queued.list.v2 requires limit",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                100,
                "limit must be an integer from 1 through 100",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_queued_input_sessions(limit, deadline_mono_ns)
        }

        "storage.session.rebuild_inputs.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["session_id"],
                "storage.session.rebuild_inputs.v2 requires session_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_render_rebuild_inputs(&session_id, deadline_mono_ns)
        }

        "storage.session.rebuild_inputs.page.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["session_id", "section", "after", "limit"],
                "storage.session.rebuild_inputs.page.v2 requires session_id, section, after and limit",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let section = match validate_rebuild_section(&map["section"]) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                i64::MAX,
                "limit must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let after_val = &map["after"];
            let after = if after_val.is_null() {
                None
            } else if after_val.is_string() || after_val.as_i64().is_some() {
                Some(after_val)
            } else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "after must be a cursor from the previous page or null",
                    false,
                    None,
                );
            };
            store.read_render_rebuild_page(&session_id, section, after, limit, deadline_mono_ns)
        }

        "render.shadow.candidates.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["limit", "revision"],
                "render.shadow.candidates.v2 requires limit and revision",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(&map["limit"], 1, 100, "limit must be between 1 and 100")
            {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let rev_val = &map["revision"];
            let revision = if rev_val.is_null() {
                None
            } else {
                match rev_val.as_str() {
                    Some(s) if !s.is_empty() && s.chars().count() <= 128 => Some(s),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "revision must be null or a short string",
                            false,
                            None,
                        );
                    }
                }
            };
            store.list_render_shadow_candidates(limit, revision, deadline_mono_ns)
        }

        "render.shadow.summary.v2" => {
            if let Err(e) = require_empty_params(
                &request.params,
                "render.shadow.summary.v2 accepts no parameters",
            ) {
                return map_validation_err(request.id.clone(), e);
            }
            store.render_shadow_summary(20, deadline_mono_ns)
        }

        "storage.session.projector.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["session_id"],
                "storage.session.projector.read.v2 requires session_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_storage_session_for_projector(&session_id, deadline_mono_ns)
        }

        "storage.session.title.candidates.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["limit"],
                "title candidates require limit from 1 through 100",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                100,
                "title candidates require limit from 1 through 100",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_storage_title_candidates(limit, deadline_mono_ns)
        }

        "storage.telemetry.summary.v2" => {
            if let Err(e) = require_empty_params(
                &request.params,
                "storage.telemetry.summary.v2 takes no parameters",
            ) {
                return map_validation_err(request.id.clone(), e);
            }
            store.read_storage_telemetry_summary(deadline_mono_ns)
        }

        "storage.session.projector.raw_manifest.v2" | "storage.session.raw_manifest.v2" => {
            let err_msg = format!("{method} has invalid parameters");
            let map = match require_exact_keys(
                &request.params,
                &["after_source_key", "limit", "owner_id", "session_id"],
                &err_msg,
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let after_cursor = match validate_raw_manifest_cursor(&map["after_source_key"]) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_storage_session_raw_manifest(
                &session_id,
                owner_id,
                after_cursor.as_ref(),
                limit,
                deadline_mono_ns,
            )
        }

        "storage.session.render_objects.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "after_object_id",
                    "generation_id",
                    "limit",
                    "session_id",
                    "snapshot_revision",
                ],
                "storage.session.render_objects.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let generation_id =
                match optional_canonical_uuid(&map["generation_id"], "generation_id", false) {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let snapshot_revision =
                match revision_i64(&map["snapshot_revision"], "snapshot_revision") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let after_object_id = if map["after_object_id"].is_null() {
                None
            } else {
                match map["after_object_id"].as_str() {
                    Some(s) if is_lower_sha256(s) => Some(s),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "after_object_id must be lowercase SHA-256 hex or null",
                            false,
                            None,
                        );
                    }
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_storage_session_render_objects(
                &session_id,
                generation_id.as_deref(),
                snapshot_revision,
                after_object_id,
                limit,
                deadline_mono_ns,
            )
        }

        "storage.session.render_objects.ids.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "after_object_id",
                    "generation_id",
                    "limit",
                    "session_id",
                    "snapshot_revision",
                ],
                "storage.session.render_objects.ids.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let generation_id =
                match optional_canonical_uuid(&map["generation_id"], "generation_id", false) {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let snapshot_revision =
                match revision_i64(&map["snapshot_revision"], "snapshot_revision") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let after_object_id = if map["after_object_id"].is_null() {
                None
            } else {
                match map["after_object_id"].as_str() {
                    Some(s) if is_lower_sha256(s) => Some(s),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "after_object_id must be lowercase SHA-256 hex or null",
                            false,
                            None,
                        );
                    }
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                RENDER_OBJECT_ID_PAGE_LIMIT,
                &format!("limit must be an integer from 1 through {RENDER_OBJECT_ID_PAGE_LIMIT}"),
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_storage_session_render_object_ids(
                &session_id,
                generation_id.as_deref(),
                snapshot_revision,
                after_object_id,
                limit,
                deadline_mono_ns,
            )
        }

        "storage.session.render_objects.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "generation_id",
                    "object_ids",
                    "session_id",
                    "snapshot_revision",
                ],
                "storage.session.render_objects.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let generation_id = match canonical_uuid(&map["generation_id"], "generation_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let snapshot_revision =
                match revision_i64(&map["snapshot_revision"], "snapshot_revision") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let Some(arr) = map["object_ids"].as_array() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    format!("object_ids must be 1 through {RENDER_OBJECT_READ_LIMIT} lowercase SHA-256 hashes"),
                    false,
                    None,
                );
            };
            if arr.is_empty() || arr.len() > RENDER_OBJECT_READ_LIMIT {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    format!("object_ids must be 1 through {RENDER_OBJECT_READ_LIMIT} lowercase SHA-256 hashes"),
                    false,
                    None,
                );
            }
            let mut object_ids = Vec::with_capacity(arr.len());
            for item in arr {
                match item.as_str() {
                    Some(s) if is_lower_sha256(s) => object_ids.push(s.to_string()),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            format!("object_ids must be 1 through {RENDER_OBJECT_READ_LIMIT} lowercase SHA-256 hashes"),
                            false,
                            None,
                        );
                    }
                }
            }
            store.read_storage_session_render_objects(
                &session_id,
                &generation_id,
                snapshot_revision,
                &object_ids,
                deadline_mono_ns,
            )
        }

        "storage.session.purge_manifest.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["after_key", "after_kind", "limit", "session_id"],
                "storage.session.purge_manifest.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let cursor = match validate_purge_cursor(&map["after_kind"], &map["after_key"]) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_session_purge_manifest(
                &session_id,
                cursor.as_ref().map(|(k, v)| (k.as_str(), v.as_str())),
                limit,
                deadline_mono_ns,
            )
        }

        "storage.session.owned.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["after_session_id", "limit", "owner_id"],
                "storage.session.owned.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let after_session_id =
                match optional_canonical_uuid(&map["after_session_id"], "after_session_id", true) {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_owned_sessions(
                owner_id,
                after_session_id.as_deref(),
                limit,
                deadline_mono_ns,
            )
        }

        "storage.render.unserved.health.v2" => {
            if let Err(e) = require_empty_params(
                &request.params,
                "unserved render health takes no parameters",
            ) {
                return map_validation_err(request.id.clone(), e);
            }
            store.read_unserved_render_health(deadline_mono_ns)
        }

        "storage.churn.health.v2" => {
            if let Err(e) =
                require_empty_params(&request.params, "storage churn health takes no parameters")
            {
                return map_validation_err(request.id.clone(), e);
            }
            store.read_storage_churn_health(deadline_mono_ns)
        }

        "auth.owner.get.v2" => {
            if let Err(e) =
                require_empty_params(&request.params, "auth.owner.get.v2 accepts no parameters")
            {
                return map_validation_err(request.id.clone(), e);
            }
            store.get_active_owner(deadline_mono_ns)
        }

        "auth.user.get_cp.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "avatar_url",
                    "cp_user_id",
                    "display_name",
                    "email",
                    "email_verified",
                ],
                "auth.user.get_cp.v2 requires cp_user_id, email, email_verified, display_name, and avatar_url",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let cp_user_id = match bounded_int(
                &map["cp_user_id"],
                1,
                i64::MAX,
                "cp_user_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let email = match is_bounded_nonempty_str(&map["email"], 320) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "email must contain 1 to 320 characters",
                        false,
                        None,
                    );
                }
            };
            let Some(email_verified) = map["email_verified"].as_bool() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "email_verified must be a boolean",
                    false,
                    None,
                );
            };
            let display_name = if map["display_name"].is_null() {
                None
            } else {
                match map["display_name"].as_str() {
                    Some(s) => Some(s),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "display_name must be a string or null",
                            false,
                            None,
                        );
                    }
                }
            };
            let avatar_url = if map["avatar_url"].is_null() {
                None
            } else {
                match map["avatar_url"].as_str() {
                    Some(s) => Some(s),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "avatar_url must be a string or null",
                            false,
                            None,
                        );
                    }
                }
            };
            store.get_cp_user(
                cp_user_id,
                email,
                email_verified,
                display_name,
                avatar_url,
                deadline_mono_ns,
            )
        }

        "storage.source_epoch.manifest.v2" => {
            let Some(map) = request.params.as_object() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.source_epoch.manifest.v2 has invalid parameters",
                    false,
                    None,
                );
            };
            if !map.contains_key("source_epoch")
                || !map.contains_key("after_position")
                || !map.contains_key("limit")
                || !map.keys().all(|k| {
                    matches!(
                        k.as_str(),
                        "after_position" | "limit" | "source_epoch" | "owner_id"
                    )
                })
            {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.source_epoch.manifest.v2 has invalid parameters",
                    false,
                    None,
                );
            }
            let source_epoch = match canonical_uuid(&map["source_epoch"], "source_epoch") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id: Option<i64> = match map.get("owner_id") {
                None | Some(Value::Null) => None,
                Some(Value::Number(n)) => match n.as_i64().filter(|&v| v > 0) {
                    Some(v) => Some(v),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "owner_id must be a positive integer",
                            false,
                            None,
                        );
                    }
                },
                Some(Value::String(s)) => match s.trim().parse::<i64>().ok().filter(|&v| v > 0) {
                    Some(v) => Some(v),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "owner_id must be a positive integer",
                            false,
                            None,
                        );
                    }
                },
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a positive integer",
                        false,
                        None,
                    );
                }
            };
            let after_position = if map["after_position"].is_null() {
                None
            } else {
                match map["after_position"].as_u64() {
                    Some(n) => Some(n),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "after_position must be a non-negative integer or null",
                            false,
                            None,
                        );
                    }
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_source_epoch_manifest(
                &source_epoch,
                after_position,
                limit,
                owner_id,
                deadline_mono_ns,
            )
        }

        "storage.source_resume.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["machine_id", "sources", "tenant_id"],
                "storage.source_resume.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let tenant_id = match canonical_text(&map["tenant_id"], "tenant_id", 255) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let machine_id = match canonical_text(&map["machine_id"], "machine_id", 255) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(arr) = map["sources"].as_array() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "sources must be a list of 1 through 64 source specs",
                    false,
                    None,
                );
            };
            if arr.is_empty() || arr.len() > 64 {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "sources must be a list of 1 through 64 source specs",
                    false,
                    None,
                );
            }
            let mut targets = Vec::with_capacity(arr.len());
            for item in arr {
                let item_map = match require_exact_keys(
                    item,
                    &["opaque_source_id", "provider", "range_kind"],
                    "source spec has invalid fields",
                ) {
                    Ok(m) => m,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
                let provider = match item_map["provider"].as_str() {
                    Some(p) if is_storage_provider(p) => p.to_string(),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "provider must be canonical lowercase ASCII",
                            false,
                            None,
                        );
                    }
                };
                let opaque_source_id = match canonical_text(
                    &item_map["opaque_source_id"],
                    "opaque_source_id",
                    4_096,
                ) {
                    Ok(s) => s.to_string(),
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
                let range_kind = match item_map["range_kind"].as_str() {
                    Some(rk @ ("byte_offset" | "record_ordinal")) => rk.to_string(),
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "range_kind must be byte_offset or record_ordinal",
                            false,
                            None,
                        );
                    }
                };
                targets.push(SourceResumeTarget {
                    provider,
                    opaque_source_id,
                    range_kind,
                });
            }
            store.read_source_resume(tenant_id, machine_id, &targets, deadline_mono_ns)
        }

        "storage.source_epoch.precheck.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "machine_id",
                    "opaque_source_id",
                    "predecessor_source_epoch",
                    "provider",
                    "session_id",
                    "source_epoch",
                    "tenant_id",
                ],
                "storage.source_epoch.precheck.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let tenant_id = match canonical_text(&map["tenant_id"], "tenant_id", 255) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let machine_id = match canonical_text(&map["machine_id"], "machine_id", 255) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let opaque_source_id =
                match canonical_text(&map["opaque_source_id"], "opaque_source_id", 4_096) {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let provider = match map["provider"].as_str() {
                Some(p) if is_storage_provider(p) => p,
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "provider must be canonical lowercase ASCII",
                        false,
                        None,
                    );
                }
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let source_epoch = match canonical_uuid(&map["source_epoch"], "source_epoch") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let predecessor_source_epoch = match optional_canonical_uuid(
                &map["predecessor_source_epoch"],
                "predecessor_source_epoch",
                false,
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            match store.precheck_source_epoch_admission(
                tenant_id,
                machine_id,
                provider,
                opaque_source_id,
                &session_id,
                &source_epoch,
                predecessor_source_epoch.as_deref(),
                deadline_mono_ns,
            ) {
                Ok(val) => {
                    if val.get("source_epoch_conflict").and_then(Value::as_bool) == Some(true) {
                        let details = val
                            .get("conflict_details")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        return error_response_with_details(
                            request.id.clone(),
                            "source_epoch_conflict",
                            "source range overlaps or conflicts with the registered epoch",
                            false,
                            None,
                            details,
                        );
                    }
                    return ok_response(request.id.clone(), val);
                }
                Err(err) => return map_store_err(request.id.clone(), err),
            }
        }

        "deployment.read_consistency.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["observed_at"],
                "deployment.read_consistency.v2 requires observed_at",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let observed_at = match map["observed_at"].as_str().and_then(parse_sqlite_utc) {
                Some(dt) => dt,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "observed_at must be an ISO 8601 timestamp",
                        false,
                        None,
                    );
                }
            };
            store.read_cutover_consistency(observed_at, deadline_mono_ns)
        }

        "storage.raw_object.exists.batch.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["envelope_ids"],
                "storage.raw_object.exists.batch.v2 requires envelope_ids",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let envelope_ids = match validate_hash_batch(&map["envelope_ids"], "envelope_ids") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.raw_objects_exist_batch(&envelope_ids, deadline_mono_ns)
        }

        "storage.render.objects.known.batch.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["object_hashes"],
                "storage.render.objects.known.batch.v2 requires object_hashes",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let object_hashes = match validate_hash_batch(&map["object_hashes"], "object_hashes") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.render_objects_known_batch(&object_hashes, deadline_mono_ns)
        }

        "storage.media.exists.batch.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["media_hashes", "owner_id"],
                "storage.media.exists.batch.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let media_hashes = match validate_hash_batch(&map["media_hashes"], "media_hashes") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            store.media_objects_exist_batch(&media_hashes, owner_id, deadline_mono_ns)
        }

        "storage.media.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["limit", "media_hash", "owner_id", "session_id"],
                "storage.media.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let media_hash = match map["media_hash"].as_str() {
                Some(s) if is_lower_sha256(s) => s,
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "media_hash must be lowercase SHA-256 hex",
                        false,
                        None,
                    );
                }
            };
            let session_id = match optional_canonical_uuid(&map["session_id"], "session_id", false)
            {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_media_object(
                media_hash,
                session_id.as_deref(),
                owner_id,
                limit,
                deadline_mono_ns,
            )
        }

        "auth.device.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["include_revoked", "owner_id"],
                "auth.device.list.v2 requires owner_id and include_revoked",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(include_revoked) = map["include_revoked"].as_bool() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "include_revoked must be a boolean",
                    false,
                    None,
                );
            };
            store.list_devices(owner_id, include_revoked, deadline_mono_ns)
        }

        "machine.presence.policy.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id"],
                "machine.presence.policy.v2 requires owner_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_machine_presence_policy(owner_id, deadline_mono_ns)
        }

        "machine.sleeps.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["device_id", "limit", "owner_id", "since"],
                "machine.sleeps.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let device_id = match is_bounded_nonempty_str(&map["device_id"], 255) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "device_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let since = match map["since"].as_str().and_then(parse_sqlite_utc) {
                Some(dt) => dt,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "since must be an ISO 8601 timestamp",
                        false,
                        None,
                    );
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_machine_sleeps(owner_id, device_id, since, limit, deadline_mono_ns)
        }

        "machine.enrollment.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["include_tokenless", "owner_id"],
                "machine.enrollment.list.v2 requires owner_id and include_tokenless",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(include_tokenless) = map["include_tokenless"].as_bool() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "include_tokenless must be a boolean",
                    false,
                    None,
                );
            };
            store.list_machine_enrollments(owner_id, include_tokenless, deadline_mono_ns)
        }

        "projector.state.list_lag.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["after_session_id", "limit", "projector"],
                "projector.state.list_lag.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let projector = match is_bounded_nonempty_str(&map["projector"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "projector must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let after_session_id = match optional_canonical_uuid(
                &map["after_session_id"],
                "after_session_id",
                false,
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_projector_lag(
                projector,
                after_session_id.as_deref(),
                limit,
                deadline_mono_ns,
            )
        }

        "projector.coverage.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["projector"],
                "projector.coverage.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let projector = match is_bounded_nonempty_str(&map["projector"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "projector must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            store.read_projector_coverage(projector, deadline_mono_ns)
        }

        "session.active.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["days_back", "limit", "observed_at"],
                "session.active.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let days_back = match bounded_int(
                &map["days_back"],
                1,
                90,
                "days_back must be an integer from 1 through 90",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let observed_at = match map["observed_at"].as_str().and_then(parse_sqlite_utc) {
                Some(dt) => dt,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "observed_at must be an ISO 8601 timestamp",
                        false,
                        None,
                    );
                }
            };
            store.list_active_session_ids(limit, days_back, observed_at, deadline_mono_ns)
        }

        "session.alias.resolve.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id", "provider_session_id"],
                "session.alias.resolve.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let provider_session_id = match map["provider_session_id"].as_str() {
                Some(s) if !s.is_empty() && s.chars().count() <= 256 && s == s.trim() => s,
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "provider_session_id must be a trimmed string of 1 to 256 characters",
                        false,
                        None,
                    );
                }
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.resolve_session_alias(provider_session_id, owner_id, deadline_mono_ns)
        }

        "storage.session.canary.lookup.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["max_age_seconds", "observed_at"],
                "storage.session.canary.lookup.v2 requires observed_at and max_age_seconds",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let max_age_seconds = match bounded_int(
                &map["max_age_seconds"],
                1,
                3_600,
                "max_age_seconds must be an integer from 1 through 3600",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let observed_at = match map["observed_at"].as_str().and_then(parse_sqlite_utc) {
                Some(dt) => dt,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "observed_at must be an ISO 8601 timestamp",
                        false,
                        None,
                    );
                }
            };
            store.lookup_storage_canary_session(observed_at, max_age_seconds, deadline_mono_ns)
        }

        "storage.session.raw_neighborhood.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["envelope_id", "owner_id", "session_id"],
                "storage.session.raw_neighborhood.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let envelope_id = match map["envelope_id"].as_str() {
                Some(s) if is_lower_sha256(s) => s,
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "envelope_id must be lowercase SHA-256 hex",
                        false,
                        None,
                    );
                }
            };
            store.read_storage_session_raw_neighborhood(
                &session_id,
                owner_id,
                envelope_id,
                deadline_mono_ns,
            )
        }

        "storage.session.render_manifest.v2" => {
            let map = match as_object(
                &request.params,
                "storage.session.render_manifest.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let required = [
                "session_id",
                "owner_id",
                "generation_id",
                "anchor",
                "after_order_key",
                "before_order_key",
                "limit",
            ];
            let valid_keys = required.iter().all(|k| map.contains_key(*k))
                && map
                    .keys()
                    .all(|k| required.contains(&k.as_str()) || k == "object_cursor" || k == "paths_only")
                && map.get("paths_only").is_none_or(Value::is_boolean);
            if !valid_keys {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.session.render_manifest.v2 has invalid parameters",
                    false,
                    None,
                );
            }
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let generation_id =
                match optional_canonical_uuid(&map["generation_id"], "generation_id", false) {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            let anchor = match map["anchor"].as_str() {
                Some(a @ ("start" | "tail")) => a,
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "anchor must be start or tail",
                        false,
                        None,
                    );
                }
            };
            if !map["after_order_key"].is_null() && !map["before_order_key"].is_null() {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "only one render cursor direction may be set",
                    false,
                    None,
                );
            }
            let after_order_key =
                match validate_render_order_key(&map["after_order_key"], "after_order_key") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let before_order_key =
                match validate_render_order_key(&map["before_order_key"], "before_order_key") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let object_cursor = match validate_render_object_cursor(map.get("object_cursor")) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                1_000,
                "limit must be an integer from 1 through 1000",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.read_storage_session_render_manifest(
                &session_id,
                owner_id,
                generation_id.as_deref(),
                anchor,
                after_order_key.as_ref(),
                before_order_key.as_ref(),
                limit,
                object_cursor.as_ref(),
                map.get("paths_only").and_then(Value::as_bool).unwrap_or(false),
                deadline_mono_ns,
            )
        }

        "storage.session.turn_index.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id", "session_id"],
                "storage.session.turn_index.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match is_bounded_nonempty_str(&map["owner_id"], 64) {
                Some(v) => v,
                None => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "owner_id must be a bounded non-empty string",
                        false,
                        None,
                    );
                }
            };
            store.read_storage_session_turn_index(&session_id, owner_id, deadline_mono_ns)
        }

        "session.prefix.resolve.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id", "prefix"],
                "session.prefix.resolve.v2 requires prefix and owner_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let prefix = match map["prefix"].as_str() {
                Some(s)
                    if !s.is_empty()
                        && s.len() <= 36
                        && s == s.trim()
                        && s.bytes().all(|b| {
                            b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-'
                        }) =>
                {
                    s
                }
                _ => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "prefix must be 1 to 36 lowercase UUID characters",
                        false,
                        None,
                    );
                }
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.resolve_session_prefix(prefix, owner_id, deadline_mono_ns)
        }

        "session.provider_facts.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["session_id"],
                "session.provider_facts.list.v2 requires a canonical session_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_session_provider_facts(&session_id, 200, deadline_mono_ns)
        }

        "session.provider_recency.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["days_back", "owner_id"],
                "session.provider_recency.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let days_back = match bounded_int(
                &map["days_back"],
                1,
                180,
                "days_back must be an integer from 1 through 180",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_provider_recency(owner_id, days_back, deadline_mono_ns)
        }

        "session.provider_versions.summary.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["days_back", "owner_id"],
                "session.provider_versions.summary.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let days_back = match bounded_int(
                &map["days_back"],
                1,
                90,
                "days_back must be an integer from 1 through 90",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.summarize_provider_versions(owner_id, days_back, deadline_mono_ns)
        }

        "auth.device.validate.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["token_hash"],
                "auth.device.validate.v2 requires token_hash",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(token_hash) = map["token_hash"].as_str() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "token_hash must be 64 lowercase hexadecimal characters",
                    false,
                    None,
                );
            };
            if !is_lower_sha256(token_hash) {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "token_hash must be 64 lowercase hexadecimal characters",
                    false,
                    None,
                );
            }
            store.authenticate_device(token_hash, deadline_mono_ns)
        }

        "notification.presence.visible.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id", "threshold"],
                "notification.presence.visible.read.v2 requires owner_id and threshold",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(threshold) = map["threshold"]
                .as_str()
                .and_then(longhouse_catalog_core::time::parse_sqlite_utc)
            else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "threshold must be a valid ISO 8601 timestamp",
                    false,
                    None,
                );
            };
            store.recent_visible_web_presence(owner_id, threshold, deadline_mono_ns)
        }

        "storage.health.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id"],
                "storage.health.v2 requires owner_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(owner_id) = is_bounded_nonempty_str(&map["owner_id"], 64) else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.health.v2 requires owner_id",
                    false,
                    None,
                );
            };
            store.read_storage_health(owner_id, deadline_mono_ns)
        }

        "machine.health.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "device_id",
                    "include_tokenless",
                    "limit",
                    "owner_id",
                    "recent_after",
                ],
                "machine.health.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(include_tokenless) = map["include_tokenless"].as_bool() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "include_tokenless must be a boolean",
                    false,
                    None,
                );
            };
            let device_id = if map["device_id"].is_null() {
                None
            } else {
                match map["device_id"].as_str() {
                    Some(s) if !s.is_empty() && s.chars().count() <= 255 && s == s.trim() => {
                        Some(s)
                    }
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "device_id must be null or a bounded trimmed string",
                            false,
                            None,
                        );
                    }
                }
            };
            let recent_after = if map["recent_after"].is_null() {
                None
            } else {
                match map["recent_after"]
                    .as_str()
                    .and_then(longhouse_catalog_core::time::parse_sqlite_utc)
                {
                    Some(dt) => Some(dt),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "recent_after must be a valid ISO 8601 timestamp",
                            false,
                            None,
                        );
                    }
                }
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                100,
                "limit must be an integer from 1 through 100",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_machine_heartbeats(
                owner_id,
                device_id,
                recent_after,
                limit,
                include_tokenless,
                deadline_mono_ns,
            )
        }

        "storage.session.read.v2" => {
            let Some(map) = request.params.as_object() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.session.read.v2 requires session_id",
                    false,
                    None,
                );
            };
            let keys_ok = (map.len() == 1 && map.contains_key("session_id"))
                || (map.len() == 2 && map.contains_key("session_id") && map.contains_key("scope"));
            if !keys_ok {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "storage.session.read.v2 requires session_id",
                    false,
                    None,
                );
            }
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let scope = match map.get("scope") {
                None => "page",
                Some(v) => match v.as_str() {
                    Some(s @ ("page" | "header" | "session")) => s,
                    _ => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "scope must be page, header or session",
                            false,
                            None,
                        );
                    }
                },
            };
            store.read_storage_session(&session_id, scope, deadline_mono_ns)
        }

        "storage.session.timeline.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &[
                    "before_last_activity_at",
                    "before_session_id",
                    "include_test",
                    "limit",
                    "owner_id",
                    "project",
                    "provider",
                ],
                "storage.session.timeline.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(owner_id) = is_bounded_nonempty_str(&map["owner_id"], 64) else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "owner_id must be a bounded non-empty string",
                    false,
                    None,
                );
            };
            let bt_null = map["before_last_activity_at"].is_null();
            let bsid_null = map["before_session_id"].is_null();
            if bt_null != bsid_null {
                return error_response(
                    request.id.clone(),
                    "invalid_cursor",
                    "timeline cursor fields must both be null or both be set",
                    false,
                    None,
                );
            }
            let before_time = if bt_null {
                None
            } else {
                match map["before_last_activity_at"]
                    .as_str()
                    .and_then(longhouse_catalog_core::time::parse_sqlite_utc)
                {
                    Some(dt) => Some(dt),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_cursor",
                            "before_last_activity_at must be a valid ISO 8601 timestamp",
                            false,
                            None,
                        );
                    }
                }
            };
            let before_sid = if bsid_null {
                None
            } else {
                match canonical_uuid(&map["before_session_id"], "before_session_id") {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return error_response(
                            request.id.clone(),
                            "invalid_cursor",
                            e.message,
                            false,
                            None,
                        );
                    }
                }
            };
            let project = if map["project"].is_null() {
                None
            } else {
                match is_bounded_nonempty_str(&map["project"], 255) {
                    Some(s) => Some(s),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "project must be null or a bounded non-empty string",
                            false,
                            None,
                        );
                    }
                }
            };
            let provider = if map["provider"].is_null() {
                None
            } else {
                match is_bounded_nonempty_str(&map["provider"], 32) {
                    Some(s) => Some(s),
                    None => {
                        return error_response(
                            request.id.clone(),
                            "invalid_request",
                            "provider must be null or a bounded non-empty string",
                            false,
                            None,
                        );
                    }
                }
            };
            let Some(include_test) = map["include_test"].as_bool() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "include_test/limit are invalid",
                    false,
                    None,
                );
            };
            let limit = match bounded_int(&map["limit"], 1, 100, "include_test/limit are invalid") {
                Ok(v) => v as usize,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_storage_sessions(
                owner_id,
                before_time,
                before_sid.as_deref(),
                project,
                provider,
                include_test,
                limit,
                deadline_mono_ns,
            )
        }

        "tenant.funnel.facts.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["owner_id"],
                "tenant.funnel.facts.read.v2 requires a numeric owner_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(owner_s) = map["owner_id"].as_str() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "tenant.funnel.facts.read.v2 requires a numeric owner_id",
                    false,
                    None,
                );
            };
            if owner_s.is_empty()
                || owner_s.len() > 18
                || !owner_s.bytes().all(|b| b.is_ascii_digit())
            {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "tenant.funnel.facts.read.v2 requires a numeric owner_id",
                    false,
                    None,
                );
            }
            store.read_tenant_funnel_facts(owner_s, deadline_mono_ns)
        }

        "machine.models.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["device_id", "limit", "owner_id"],
                "machine.models.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(device_id) = map["device_id"].as_str() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "device_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            };
            if device_id.is_empty() || device_id.len() > 255 {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "device_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            }
            let limit = match bounded_int(
                &map["limit"],
                1,
                50,
                "limit must be an integer from 1 through 50",
            ) {
                Ok(v) => v as usize,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_machine_models(owner_id, device_id, limit, deadline_mono_ns)
        }

        "session.input.receipt.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["client_request_id", "owner_id", "session_id"],
                "session.input.receipt.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(crid) = map["client_request_id"].as_str() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "client_request_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            };
            if crid.is_empty() || crid.len() > 255 {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "client_request_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            }
            store.read_input_receipt(owner_id, &session_id, crid, deadline_mono_ns)
        }

        "session.input.recent.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["session_id"],
                "session.input.recent.list.v2 requires a canonical session_id",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(_) => {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "session.input.recent.list.v2 requires a canonical session_id",
                        false,
                        None,
                    );
                }
            };
            store.list_recent_input_receipts(&session_id, deadline_mono_ns)
        }

        "control.grant.read.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["capability", "device_id", "provider", "session_id"],
                "control.grant.read.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let session_id = match canonical_uuid(&map["session_id"], "session_id") {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(device_id) = map["device_id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 255)
            else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "device_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            };
            let Some(provider) = map["provider"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 64)
            else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "provider must contain 1 to 64 characters",
                    false,
                    None,
                );
            };
            let Some(capability) = map["capability"].as_str() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "capability is not recognized",
                    false,
                    None,
                );
            };
            if !matches!(capability, "send" | "interrupt" | "terminate") {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "capability is not recognized",
                    false,
                    None,
                );
            }
            store.read_control_grant(
                &session_id,
                device_id,
                provider,
                capability,
                deadline_mono_ns,
            )
        }

        "machine.workspace.list.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["days_back", "device_id", "limit", "owner_id"],
                "machine.workspace.list.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "owner_id must be a positive integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(device_id) = map["device_id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 255)
            else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "device_id must contain 1 to 255 characters",
                    false,
                    None,
                );
            };
            let limit = match bounded_int(
                &map["limit"],
                1,
                50,
                "limit must be an integer from 1 through 50",
            ) {
                Ok(v) => v as usize,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let days_back = match bounded_int(
                &map["days_back"],
                1,
                180,
                "days_back must be an integer from 1 through 180",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            store.list_machine_workspaces(owner_id, device_id, limit, days_back, deadline_mono_ns)
        }

        "session.continuation.lookup.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["lookup"],
                "session.continuation.lookup.v2 requires lookup",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(obj) = map["lookup"].as_object() else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "session.continuation.lookup.v2 requires lookup",
                    false,
                    None,
                );
            };
            for req_key in [
                "parent_session_id",
                "owner_id",
                "client_request_id",
                "target_device_id",
                "message",
            ] {
                if !obj.contains_key(req_key) {
                    return error_response(
                        request.id.clone(),
                        "invalid_request",
                        "lookup is missing required fields",
                        false,
                        None,
                    );
                }
            }
            let owner_id = match bounded_int(
                &obj["owner_id"],
                i64::MIN,
                i64::MAX,
                "lookup.owner_id must be an integer",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let parent_session_id =
                match canonical_uuid(&obj["parent_session_id"], "lookup.parent_session_id") {
                    Ok(v) => v,
                    Err(e) => return map_validation_err(request.id.clone(), e),
                };
            let client_request_id = obj["client_request_id"]
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| obj["client_request_id"].to_string());
            let target_device_id = obj["target_device_id"].as_str().unwrap_or("");
            let explicit_cwd = obj.get("target_cwd").and_then(|v| v.as_str());
            let message = obj["message"].as_str().unwrap_or("");
            store.lookup_continuation_by_request_id(
                &parent_session_id,
                owner_id,
                &client_request_id,
                target_device_id,
                explicit_cwd,
                message,
                deadline_mono_ns,
            )
        }

        "session.console.turn.starting_for_device.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["device_id", "owner_id"],
                "session.console.turn.starting_for_device.v2 has invalid parameters",
            ) {
                Ok(m) => m,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let owner_id = match bounded_int(
                &map["owner_id"],
                1,
                i64::MAX,
                "console turn device identity is invalid",
            ) {
                Ok(v) => v,
                Err(e) => return map_validation_err(request.id.clone(), e),
            };
            let Some(device_id) = map["device_id"]
                .as_str()
                .filter(|s| !s.is_empty() && s.len() <= 255)
            else {
                return error_response(
                    request.id.clone(),
                    "invalid_request",
                    "console turn device identity is invalid",
                    false,
                    None,
                );
            };
            store.list_starting_console_turns_for_device(owner_id, device_id, deadline_mono_ns)
        }

        _ => unreachable!("is_reader_method checked above"),
    };

    match result {
        Ok(val) => ok_response(request.id.clone(), val),
        Err(err) => map_store_err(request.id.clone(), err),
    }
}
