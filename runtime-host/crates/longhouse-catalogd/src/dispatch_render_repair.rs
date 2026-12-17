//! RPC dispatcher for Slice 2b-W8k-a (3 storage render/repair RPCs):
//! - `storage.render.host_commit.v2`
//! - `storage.session.render_generation.restore.v2`
//! - `storage.session.semantic_projection.repair.v2`

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use longhouse_catalog_core::render_projection::{
    parse_render_order_key, RENDER_PREVIEW_MAX_BYTES, SEMANTIC_PROJECTION_VERSION,
};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_canonical_uuid, is_lower_sha256, revision_i64, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Map, Value};

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_writer_err, WriterContext};

const TITLE_SOURCE_MAX_BYTES: usize = 32_768;

fn canonical_text(val: Option<&Value>, field: &str, max_bytes: usize) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be a non-empty string"));
    };
    if s.is_empty() || s.trim() != s || s.len() > max_bytes || s.contains('\0') {
        return Err(format!("{field} is invalid"));
    }
    Ok(s.to_string())
}

fn bounded_text(val: Option<&Value>, field: &str, max_bytes: usize) -> Result<String, String> {
    let Some(s) = val.and_then(Value::as_str) else {
        return Err(format!("{field} must be a non-empty string"));
    };
    if s.is_empty() || s.len() > max_bytes {
        return Err(format!("{field} exceeds its bound"));
    }
    Ok(s.to_string())
}

fn validate_user_turns_json(val: Option<&Value>, user_messages: i64) -> Option<String> {
    let arr = val?.as_array()?;
    if arr.len() > 10_000 {
        return None;
    }
    let turn_count = arr
        .iter()
        .filter(|t| t.as_object().and_then(|m| m.get("turn")) == Some(&Value::Bool(true)))
        .count() as i64;
    if turn_count != user_messages {
        return None;
    }
    const FIELDS: &[&str] = &[
        "event_id",
        "order_key",
        "parent_uuid",
        "branch_kind",
        "turn",
        "preview",
    ];
    let expected: HashSet<&str> = FIELDS.iter().copied().collect();
    let mut cleaned: Vec<Value> = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item.as_object()?;
        let actual: HashSet<&str> = obj.keys().map(String::as_str).collect();
        if actual != expected {
            return None;
        }
        let turn_bool = obj.get("turn")?.as_bool()?;
        let ok_arr = obj.get("order_key")?.as_array()?;
        let ok_str = serde_json::to_string(ok_arr).ok()?;
        parse_render_order_key(&ok_str)?;
        let eid = obj.get("event_id")?.as_str()?;
        if eid.is_empty() || eid.len() > 1_024 {
            return None;
        }
        let mut opt_clean: Map<String, Value> = Map::new();
        for (f, max_b) in [
            ("parent_uuid", 1_024usize),
            ("branch_kind", 64),
            ("preview", 2_000),
        ] {
            match obj.get(f) {
                Some(Value::Null) => {
                    opt_clean.insert(f.to_string(), Value::Null);
                }
                Some(Value::String(s)) if s.len() <= max_b * 4 => {
                    if s.is_empty() {
                        opt_clean.insert(f.to_string(), Value::Null);
                    } else {
                        opt_clean.insert(f.to_string(), Value::String(s.clone()));
                    }
                }
                _ => return None,
            }
        }
        cleaned.push(json!({
            "branch_kind": opt_clean["branch_kind"],
            "event_id": eid,
            "order_key": ok_arr,
            "parent_uuid": opt_clean["parent_uuid"],
            "preview": opt_clean["preview"],
            "turn": turn_bool,
        }));
    }
    serde_json::to_string(&cleaned).ok()
}

pub(crate) fn validate_render_manifest(
    raw: &Map<String, Value>,
    render_state: &str,
) -> Result<Map<String, Value>, String> {
    if !matches!(render_state, "ready" | "pending") {
        return Err(
            "render_manifest is allowed only for ready or pending render_state".to_string(),
        );
    }
    const REQUIRED: &[&str] = &[
        "generation_id",
        "parser_revision",
        "ordering_revision",
        "object_id",
        "object_hash",
        "payload_hash",
        "object_path",
        "uncompressed_size",
        "compressed_size",
        "event_count",
        "first_order_key",
        "last_order_key",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "first_user_message_preview",
        "last_visible_text_preview",
    ];
    const OPTIONAL: &[&str] = &[
        "semantic_projection_version",
        "abandoned_events",
        "user_turns",
        "turn_tail",
        "render_source",
        "object_parser_revision",
        "host_generation",
        "first_user_message_title_source",
    ];
    let allowed: HashSet<&str> = REQUIRED.iter().chain(OPTIONAL.iter()).copied().collect();
    if REQUIRED.iter().any(|k| !raw.contains_key(*k))
        || raw.keys().any(|k| !allowed.contains(k.as_str()))
    {
        return Err("render_manifest has invalid fields".to_string());
    }

    let mut result = raw.clone();
    match result.get("render_source") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if matches!(s.as_str(), "host" | "laptop") => {}
        _ => return Err("render_manifest.render_source must be host or laptop".to_string()),
    }
    if let Some(v) = result.get("object_parser_revision") {
        if !v.is_null() {
            let s = canonical_text(Some(v), "object_parser_revision", 128)?;
            result.insert("object_parser_revision".to_string(), Value::String(s));
        }
    }
    match result.get("host_generation") {
        None | Some(Value::Null) | Some(Value::Bool(_)) => {}
        _ => return Err("render_manifest.host_generation must be a boolean".to_string()),
    }
    result
        .entry("semantic_projection_version".to_string())
        .or_insert_with(|| Value::from(0));
    result
        .entry("abandoned_events".to_string())
        .or_insert(Value::Null);

    let gen_id = result
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .ok_or_else(|| "generation_id must be a canonical UUID".to_string())?
        .to_string();
    result.insert("generation_id".to_string(), Value::String(gen_id));

    for field in ["parser_revision", "ordering_revision"] {
        let s = canonical_text(result.get(field), field, 128)?;
        result.insert(field.to_string(), Value::String(s));
    }
    for field in ["object_id", "object_hash", "payload_hash"] {
        let ok = result
            .get(field)
            .and_then(Value::as_str)
            .map(is_lower_sha256)
            .unwrap_or(false);
        if !ok {
            return Err(format!(
                "render_manifest.{field} must be lowercase SHA-256 hex"
            ));
        }
    }
    if result["object_id"] != result["object_hash"] {
        return Err("render_manifest object_id must equal object_hash".to_string());
    }
    let path_str = canonical_text(result.get("object_path"), "render object_path", 2_048)?;
    let p = Path::new(&path_str);
    let obj_hash = result["object_hash"].as_str().unwrap_or("");
    if p.is_absolute()
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || !path_str.contains(obj_hash)
    {
        return Err("render object_path must be safe and content-addressed".to_string());
    }
    result.insert("object_path".to_string(), Value::String(path_str));

    for (field, max_v) in [
        ("uncompressed_size", 4 * 1024 * 1024i64),
        ("compressed_size", 8 * 1024 * 1024),
        ("event_count", 10_000),
        ("user_messages", 10_000),
        ("assistant_messages", 10_000),
        ("tool_calls", 10_000),
    ] {
        let ok = result
            .get(field)
            .and_then(strict_i64)
            .filter(|&n| (0..=max_v).contains(&n))
            .is_some();
        if !ok {
            return Err(format!("render_manifest.{field} exceeds its bound"));
        }
    }
    let event_count = result["event_count"].as_i64().unwrap_or(0);
    let user_messages = result["user_messages"].as_i64().unwrap_or(0);

    if let Some(ab) = result.get("abandoned_events") {
        if !ab.is_null()
            && strict_i64(ab)
                .filter(|&n| (0..=event_count).contains(&n))
                .is_none()
        {
            return Err("render_manifest.abandoned_events exceeds its bound".to_string());
        }
    }
    if result
        .get("semantic_projection_version")
        .and_then(strict_i64)
        .filter(|&n| (0..=SEMANTIC_PROJECTION_VERSION).contains(&n))
        .is_none()
    {
        return Err("render_manifest.semantic_projection_version is invalid".to_string());
    }

    for field in ["first_order_key", "last_order_key"] {
        if let Some(v) = result.get(field) {
            if !v.is_null() {
                let s = canonical_text(Some(v), &format!("render_manifest.{field}"), 4_096)?;
                if parse_render_order_key(&s).is_none() {
                    return Err(format!("render_manifest.{field} is invalid"));
                }
                result.insert(field.to_string(), Value::String(s));
            }
        }
    }
    for field in ["first_user_message_preview", "last_visible_text_preview"] {
        if let Some(v) = result.get(field) {
            if !v.is_null() {
                let s = bounded_text(
                    Some(v),
                    &format!("render_manifest.{field}"),
                    RENDER_PREVIEW_MAX_BYTES,
                )?;
                result.insert(field.to_string(), Value::String(s));
            }
        }
    }
    result
        .entry("first_user_message_title_source".to_string())
        .or_insert(Value::Null);
    if let Some(v) = result.get("first_user_message_title_source") {
        if !v.is_null() {
            let s = bounded_text(
                Some(v),
                "render_manifest.first_user_message_title_source",
                TITLE_SOURCE_MAX_BYTES,
            )?;
            result.insert(
                "first_user_message_title_source".to_string(),
                Value::String(s),
            );
        }
    }

    let ut_json = validate_user_turns_json(result.get("user_turns"), user_messages);
    result.insert(
        "user_turns".to_string(),
        ut_json.map(Value::String).unwrap_or(Value::Null),
    );

    // turn_tail: store as canonical JSON string if object, or keep string if valid JSON object
    let tt_val = match result.get("turn_tail") {
        None | Some(Value::Null) => Value::Null,
        Some(Value::Object(m)) => Value::String(serde_json::to_string(m).unwrap_or_default()),
        Some(Value::String(s)) if !s.is_empty() => Value::String(s.clone()),
        _ => Value::Null,
    };
    result.insert("turn_tail".to_string(), tt_val);

    let has_first = !result["first_order_key"].is_null();
    let has_last = !result["last_order_key"].is_null();
    if event_count == 0 && (has_first || has_last) {
        return Err("empty render object cannot have order keys".to_string());
    }
    if event_count > 0 && (!has_first || !has_last) {
        return Err("non-empty render object requires order keys".to_string());
    }
    Ok(result)
}

pub async fn try_dispatch_render_repair_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let id = request.id.clone();
    match request.method.as_str() {
        "storage.render.host_commit.v2" => {
            Some(handle_commit_host_render_objects(ctx, request, deadline_mono_ns, id).await)
        }
        "storage.session.render_generation.restore.v2" => {
            Some(handle_restore_render_generation(ctx, request, deadline_mono_ns, id).await)
        }
        "storage.session.semantic_projection.repair.v2" => {
            Some(handle_repair_semantic_projection(ctx, request, deadline_mono_ns, id).await)
        }
        _ => None,
    }
}

async fn handle_commit_host_render_objects(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
    id: String,
) -> CatalogRpcResponse {
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "storage.render.host_commit.v2 has invalid parameters",
            false,
            None,
        );
    };
    const EXPECTED: &[&str] = &[
        "generation_id",
        "objects",
        "ordering_revision",
        "parser_revision",
        "promote",
        "session_id",
    ];
    let expected: HashSet<&str> = EXPECTED.iter().copied().collect();
    let actual: HashSet<&str> = params.keys().map(String::as_str).collect();
    if actual != expected {
        return error_response(
            id,
            "invalid_request",
            "storage.render.host_commit.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(session_id) = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let Some(generation_id) = params
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "generation_id must be a canonical UUID",
            false,
            None,
        );
    };
    let parser_revision =
        match canonical_text(params.get("parser_revision"), "parser_revision", 128) {
            Ok(s) => s,
            Err(msg) => return error_response(id, "invalid_request", msg, false, None),
        };
    let ordering_revision =
        match canonical_text(params.get("ordering_revision"), "ordering_revision", 128) {
            Ok(s) => s,
            Err(msg) => return error_response(id, "invalid_request", msg, false, None),
        };
    let Some(promote) = params.get("promote").and_then(Value::as_bool) else {
        return error_response(
            id,
            "invalid_request",
            "promote must be a boolean",
            false,
            None,
        );
    };
    let Some(items) = params.get("objects").and_then(Value::as_array) else {
        return error_response(
            id,
            "invalid_request",
            "objects must hold at most 1000 render manifests",
            false,
            None,
        );
    };
    if items.len() > 1_000 {
        return error_response(
            id,
            "invalid_request",
            "objects must hold at most 1000 render manifests",
            false,
            None,
        );
    }

    let mut validated_objects: Vec<Map<String, Value>> = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            return error_response(
                id,
                "invalid_request",
                "each object needs a source_envelope_id",
                false,
                None,
            );
        };
        let Some(src_env) = obj
            .get("source_envelope_id")
            .and_then(Value::as_str)
            .filter(|s| is_lower_sha256(s))
        else {
            return error_response(
                id,
                "invalid_request",
                "each object needs a source_envelope_id",
                false,
                None,
            );
        };
        let mut manifest = obj.clone();
        manifest.remove("source_envelope_id");
        manifest.insert(
            "generation_id".to_string(),
            Value::String(generation_id.clone()),
        );
        manifest.insert(
            "parser_revision".to_string(),
            Value::String(parser_revision.clone()),
        );
        manifest.insert(
            "ordering_revision".to_string(),
            Value::String(ordering_revision.clone()),
        );
        let mut validated = match validate_render_manifest(&manifest, "ready") {
            Ok(v) => v,
            Err(msg) => return error_response(id, "invalid_request", msg, false, None),
        };
        if validated
            .get("render_source")
            .and_then(Value::as_str)
            .is_none()
        {
            return error_response(
                id,
                "invalid_request",
                "a host commit object names its render_source",
                false,
                None,
            );
        }
        validated.insert(
            "source_envelope_id".to_string(),
            Value::String(src_env.to_string()),
        );
        validated_objects.push(validated);
    }

    let res = ctx
        .writer
        .submit(
            "storage.render.host_commit.v2",
            WriterLane::Derived,
            deadline_mono_ns,
            move |store| {
                store.commit_host_render_objects(
                    &session_id,
                    &generation_id,
                    &parser_revision,
                    &ordering_revision,
                    &validated_objects,
                    promote,
                )
            },
        )
        .await;
    match res {
        Ok(v) => {
            if v.get("session_deleted").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "session_deleted",
                    "session has a durable deletion fence",
                    false,
                    None,
                )
            } else if v.get("not_found").and_then(Value::as_bool) == Some(true) {
                error_response(id, "not_found", "session was not found", false, None)
            } else if v.get("conflict").and_then(Value::as_bool) == Some(true) {
                let reason = v
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("host render commit conflicts with the catalog");
                error_response(id, "conflict", reason, false, None)
            } else {
                ok_response(id, v)
            }
        }
        Err(e) => map_writer_err(id, e),
    }
}

async fn handle_restore_render_generation(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
    id: String,
) -> CatalogRpcResponse {
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "storage.session.render_generation.restore.v2 has invalid parameters",
            false,
            None,
        );
    };
    if params.len() != 3
        || !params.contains_key("session_id")
        || !params.contains_key("generation_id")
        || !params.contains_key("observed_at")
    {
        return error_response(
            id,
            "invalid_request",
            "storage.session.render_generation.restore.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(session_id) = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let Some(generation_id) = params
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "generation_id must be a canonical UUID",
            false,
            None,
        );
    };
    let Some(observed_at) = params
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc)
    else {
        return error_response(
            id,
            "invalid_request",
            "observed_at must be an ISO-8601 timestamp",
            false,
            None,
        );
    };

    let res = ctx
        .writer
        .submit(
            "storage.session.render_generation.restore.v2",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.restore_storage_render_generation(&session_id, &generation_id, observed_at)
            },
        )
        .await;
    match res {
        Ok(v) => {
            if v.get("session_missing").and_then(Value::as_bool) == Some(true)
                || v.get("generation_missing").and_then(Value::as_bool) == Some(true)
            {
                error_response(
                    id,
                    "not_found",
                    "storage session or render generation does not exist",
                    false,
                    None,
                )
            } else if let Some(reason) = v.get("proof_conflict").and_then(Value::as_str) {
                error_response_with_details(
                    id,
                    "conflict",
                    "render generation does not satisfy restore proof",
                    false,
                    None,
                    json!({"reason": reason}),
                )
            } else {
                ok_response(id, v)
            }
        }
        Err(e) => map_writer_err(id, e),
    }
}

async fn handle_repair_semantic_projection(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
    id: String,
) -> CatalogRpcResponse {
    let Some(params) = request.params.as_object() else {
        return error_response(
            id,
            "invalid_request",
            "storage.session.semantic_projection.repair.v2 has invalid parameters",
            false,
            None,
        );
    };
    if params.len() != 6
        || !params.contains_key("session_id")
        || !params.contains_key("generation_id")
        || !params.contains_key("owner_id")
        || !params.contains_key("snapshot_revision")
        || !params.contains_key("objects")
        || !params.contains_key("observed_at")
    {
        return error_response(
            id,
            "invalid_request",
            "storage.session.semantic_projection.repair.v2 has invalid parameters",
            false,
            None,
        );
    }
    let Some(session_id) = params
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let Some(generation_id) = params
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|s| is_canonical_uuid(s))
        .map(str::to_string)
    else {
        return error_response(
            id,
            "invalid_request",
            "generation_id must be a canonical UUID",
            false,
            None,
        );
    };
    let owner_id = match bounded_text(params.get("owner_id"), "owner_id", 64) {
        Ok(s) => s,
        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
    };
    let snapshot_revision = match revision_i64(&params["snapshot_revision"], "snapshot_revision") {
        Ok(n) => n,
        Err(err) => return error_response(id, "invalid_request", &err.message, false, None),
    };
    let Some(observed_at) = params
        .get("observed_at")
        .and_then(Value::as_str)
        .and_then(parse_sqlite_utc)
    else {
        return error_response(
            id,
            "invalid_request",
            "observed_at must be an ISO-8601 timestamp",
            false,
            None,
        );
    };
    let Some(raw_objects) = params.get("objects").and_then(Value::as_array) else {
        return error_response(
            id,
            "invalid_request",
            "objects must contain 0 through 1000 rows",
            false,
            None,
        );
    };
    if raw_objects.len() > 1_000 {
        return error_response(
            id,
            "invalid_request",
            "objects must contain 0 through 1000 rows",
            false,
            None,
        );
    }

    const COUNT_FIELDS: &[&str] = &["object_id", "event_count", "abandoned_events"];
    const FULL_REQUIRED: &[&str] = &[
        "object_id",
        "event_count",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "abandoned_events",
        "first_user_message_preview",
        "last_visible_text_preview",
    ];
    const OPTIONAL: &[&str] = &[
        "user_turns",
        "semantic_projection_version",
        "first_user_message_title_source",
    ];
    let count_set: HashSet<&str> = COUNT_FIELDS.iter().copied().collect();
    let full_req: HashSet<&str> = FULL_REQUIRED.iter().copied().collect();
    let opt_set: HashSet<&str> = OPTIONAL.iter().copied().collect();

    let mut objects: Vec<Map<String, Value>> = Vec::with_capacity(raw_objects.len());
    let mut seen_oids: HashSet<String> = HashSet::new();
    for raw_item in raw_objects {
        let Some(obj) = raw_item.as_object() else {
            return error_response(
                id,
                "invalid_request",
                "semantic repair object must be an object",
                false,
                None,
            );
        };
        let keys: HashSet<&str> = obj.keys().map(String::as_str).collect();
        let minus_opt: HashSet<&str> = keys.difference(&opt_set).copied().collect();
        if keys != count_set && minus_opt != full_req {
            return error_response(
                id,
                "invalid_request",
                "semantic repair object has invalid fields",
                false,
                None,
            );
        }
        let mut item = obj.clone();
        let ver = match item.get("semantic_projection_version") {
            None => 1i64,
            Some(v) => {
                match strict_i64(v).filter(|&n| (1..=SEMANTIC_PROJECTION_VERSION).contains(&n)) {
                    Some(n) => n,
                    None => {
                        return error_response(
                            id,
                            "invalid_request",
                            "semantic repair semantic_projection_version is invalid",
                            false,
                            None,
                        );
                    }
                }
            }
        };
        let _ = ver;
        let Some(oid) = item
            .get("object_id")
            .and_then(Value::as_str)
            .filter(|s| is_lower_sha256(s))
            .map(str::to_string)
        else {
            return error_response(
                id,
                "invalid_request",
                "semantic repair object_id must be lowercase SHA-256 hex",
                false,
                None,
            );
        };
        if !seen_oids.insert(oid) {
            return error_response(
                id,
                "invalid_request",
                "semantic repair objects must be unique",
                false,
                None,
            );
        }
        for field in [
            "event_count",
            "user_messages",
            "assistant_messages",
            "tool_calls",
            "abandoned_events",
        ] {
            if let Some(v) = item.get(field) {
                if strict_i64(v)
                    .filter(|&n| (0..=10_000).contains(&n))
                    .is_none()
                {
                    return error_response(
                        id,
                        "invalid_request",
                        format!("semantic repair {field} exceeds its bound"),
                        false,
                        None,
                    );
                }
            }
        }
        if item["abandoned_events"].as_i64().unwrap_or(0)
            > item["event_count"].as_i64().unwrap_or(0)
        {
            return error_response(
                id,
                "invalid_request",
                "semantic repair abandoned_events exceeds event_count",
                false,
                None,
            );
        }
        for field in ["first_user_message_preview", "last_visible_text_preview"] {
            if let Some(v) = item.get(field) {
                if !v.is_null() {
                    match bounded_text(
                        Some(v),
                        &format!("semantic repair {field}"),
                        RENDER_PREVIEW_MAX_BYTES,
                    ) {
                        Ok(s) => {
                            item.insert(field.to_string(), Value::String(s));
                        }
                        Err(msg) => return error_response(id, "invalid_request", msg, false, None),
                    }
                }
            }
        }
        if let Some(v) = item.get("first_user_message_title_source") {
            if !v.is_null() {
                match bounded_text(
                    Some(v),
                    "semantic repair first_user_message_title_source",
                    TITLE_SOURCE_MAX_BYTES,
                ) {
                    Ok(s) => {
                        item.insert(
                            "first_user_message_title_source".to_string(),
                            Value::String(s),
                        );
                    }
                    Err(msg) => return error_response(id, "invalid_request", msg, false, None),
                }
            }
        }
        if item.contains_key("user_turns") {
            let um = item
                .get("user_messages")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let ut = validate_user_turns_json(item.get("user_turns"), um);
            item.insert(
                "user_turns".to_string(),
                ut.map(Value::String).unwrap_or(Value::Null),
            );
        }
        objects.push(item);
    }

    let res = ctx
        .writer
        .submit(
            "storage.session.semantic_projection.repair.v2",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.repair_storage_semantic_projection(
                    &session_id,
                    &owner_id,
                    &generation_id,
                    snapshot_revision,
                    &objects,
                    observed_at,
                )
            },
        )
        .await;
    match res {
        Ok(v) => {
            if v.get("session_deleted").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "session_deleted",
                    "session has a durable deletion fence",
                    false,
                    None,
                )
            } else if v.get("not_found").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "not_found",
                    "session or current render generation was not found",
                    false,
                    None,
                )
            } else if v.get("conflict").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "conflict",
                    "semantic repair does not match the current render generation",
                    false,
                    None,
                )
            } else if v.get("invalid_request").and_then(Value::as_bool) == Some(true) {
                error_response(
                    id,
                    "invalid_request",
                    "semantic repair request is invalid",
                    false,
                    None,
                )
            } else {
                ok_response(id, v)
            }
        }
        Err(e) => map_writer_err(id, e),
    }
}
