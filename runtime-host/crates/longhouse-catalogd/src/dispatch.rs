//! LHR2 request validation and dispatch for `longhouse-catalogd --reader`.

use longhouse_catalog_core::validation::{
    bounded_int, canonical_uuid, is_bounded_nonempty_str, is_lower_sha256, optional_canonical_uuid,
    require_empty_params, require_exact_keys, revision_i64, validate_purge_cursor,
    validate_raw_manifest_cursor, validate_rebuild_section, ValidationError,
    RENDER_OBJECT_ID_PAGE_LIMIT, RENDER_OBJECT_READ_LIMIT,
};
use longhouse_catalog_core::{is_reader_method, CATALOG_SCHEMA_GENERATION, CATALOG_SCHEMA_VERSION};
use longhouse_core::catalog_rpc::{
    CatalogRpcErrorBody, CatalogRpcRequest, CatalogRpcResponse, PROTOCOL_VERSION,
};
use serde_json::{json, Value};

use crate::store::{CatalogReadStore, StoreError};

pub fn ok_response(id: String, result: Value) -> CatalogRpcResponse {
    CatalogRpcResponse {
        v: PROTOCOL_VERSION,
        id,
        result: Some(result),
        error: None,
    }
}

pub fn error_response(
    id: String,
    code: &str,
    message: impl Into<String>,
    retryable: bool,
    retry_after_ms: Option<u64>,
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
            details: json!({}),
        }),
    }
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

        "storage.session.projector.raw_manifest.v2" => {
            let map = match require_exact_keys(
                &request.params,
                &["after_source_key", "limit", "owner_id", "session_id"],
                "storage.session.projector.raw_manifest.v2 has invalid parameters",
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

        _ => unreachable!("is_reader_method checked above"),
    };

    match result {
        Ok(val) => ok_response(request.id.clone(), val),
        Err(err) => map_store_err(request.id.clone(), err),
    }
}
