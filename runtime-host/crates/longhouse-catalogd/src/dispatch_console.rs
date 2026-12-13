//! RPC handlers for `session.console.create.v2`, `session.console.turn.starting_for_device.v2`,
//! `session.branch.create.v2`, and `session.continuation.fallback_brief.v2`.

use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use std::sync::Arc;
use uuid::Uuid;

use crate::dispatch::{error_response, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, parse_dt, WriterContext};

pub async fn try_dispatch_console_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "session.console.create.v2" => {
            handle_create_console_session(ctx, request, deadline_mono_ns).await
        }
        "session.console.turn.starting_for_device.v2" => {
            handle_list_starting_console_turns(ctx, request, deadline_mono_ns).await
        }
        "session.branch.create.v2" => {
            handle_create_branch_session(ctx, request, deadline_mono_ns).await
        }
        "session.continuation.fallback_brief.v2" => {
            handle_fallback_continuation_to_brief(ctx, request, deadline_mono_ns).await
        }
        "session.console.turn.enqueue.v2" => {
            handle_enqueue_console_turn(ctx, request, deadline_mono_ns).await
        }
        "session.console.turn.update.v2" => {
            handle_update_console_turn(ctx, request, deadline_mono_ns).await
        }
        "session.console.config.update.v2" => {
            handle_update_console_config(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_create_console_session(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["session"],
        "session.console.create.v2 requires session",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["session"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.console.create.v2 requires session",
            false,
            None,
        );
    };
    for req_key in [
        "session_id",
        "thread_id",
        "owner_id",
        "provider",
        "device_id",
        "cwd",
        "started_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "console session is missing required fields",
                false,
                None,
            );
        }
    }
    for uuid_field in ["session_id", "thread_id"] {
        let valid = obj[uuid_field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .is_some();
        if !valid {
            return error_response(
                id,
                "invalid_request",
                "console session ids must be UUIDs",
                false,
                None,
            );
        }
    }
    let started_at = match parse_dt(&obj["started_at"], "console session.started_at") {
        Ok(dt) => dt,
        Err(_) => {
            return error_response(
                id,
                "invalid_request",
                "console session ids must be UUIDs",
                false,
                None,
            );
        }
    };
    if strict_i64(&obj["owner_id"]).map(|v| v <= 0).unwrap_or(true) {
        return error_response(
            id,
            "invalid_request",
            "console session owner_id must be positive",
            false,
            None,
        );
    }
    for field in ["provider", "device_id", "cwd"] {
        if is_bounded_nonempty_str(&obj[field], 1024).is_none() {
            return error_response(
                id,
                "invalid_request",
                format!("console session {field} is invalid"),
                false,
                None,
            );
        }
    }

    let data = obj.clone();
    match ctx
        .writer
        .submit(
            "create_console_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_console_session(&data, started_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_list_starting_console_turns(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "owner_id"],
        "session.console.turn.starting_for_device.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match strict_i64(&params["owner_id"]) {
        Some(v) if v > 0 => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "console turn device identity is invalid",
                false,
                None,
            );
        }
    };
    let Some(dev_s) = is_bounded_nonempty_str(&params["device_id"], 255) else {
        return error_response(
            id,
            "invalid_request",
            "console turn device identity is invalid",
            false,
            None,
        );
    };
    let device_id = dev_s.to_string();

    let ctx_c = Arc::clone(&ctx);
    match tokio::task::spawn_blocking(move || {
        ctx_c.read_store.list_starting_console_turns_for_device(
            owner_id,
            &device_id,
            deadline_mono_ns,
        )
    })
    .await
    {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(join_err) => error_response(id, "internal", join_err.to_string(), false, None),
    }
}

async fn handle_create_branch_session(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["branch"],
        "session.branch.create.v2 requires branch",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["branch"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.branch.create.v2 requires branch",
            false,
            None,
        );
    };
    for req_key in [
        "parent_session_id",
        "session_id",
        "thread_id",
        "owner_id",
        "message",
        "client_request_id",
        "created_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "branch is missing required fields",
                false,
                None,
            );
        }
    }
    for uuid_field in ["parent_session_id", "session_id", "thread_id"] {
        let valid = obj[uuid_field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .is_some();
        if !valid {
            return error_response(
                id,
                "invalid_request",
                format!("branch.{uuid_field} must be a valid UUID"),
                false,
                None,
            );
        }
    }
    let created_at = match parse_dt(&obj["created_at"], "branch.created_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let data = obj.clone();

    match ctx
        .writer
        .submit(
            "create_branch_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_branch_session(&data, created_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_fallback_continuation_to_brief(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["fallback"],
        "session.continuation.fallback_brief.v2 requires fallback",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["fallback"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.continuation.fallback_brief.v2 requires fallback",
            false,
            None,
        );
    };
    for req_key in [
        "session_id",
        "owner_id",
        "message",
        "provider_prompt_prefix",
        "client_request_id",
        "created_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "fallback is missing required fields",
                false,
                None,
            );
        }
    }
    let Some(owner_id) = strict_i64(&obj["owner_id"]) else {
        return error_response(
            id,
            "invalid_request",
            "fallback.owner_id must be an integer",
            false,
            None,
        );
    };
    let Some(sid) = obj["session_id"].as_str().filter(|s| is_canonical_uuid(s)) else {
        return error_response(
            id,
            "invalid_request",
            "fallback.session_id must be a canonical UUID",
            false,
            None,
        );
    };
    let created_at = match parse_dt(&obj["created_at"], "fallback.created_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let session_id = sid.to_string();
    let message = obj["message"].as_str().unwrap_or("").to_string();
    let provider_prompt_prefix = obj["provider_prompt_prefix"]
        .as_str()
        .unwrap_or("")
        .to_string();
    let client_request_id = obj["client_request_id"].as_str().unwrap_or("").to_string();

    match ctx
        .writer
        .submit(
            "fallback_continuation_to_brief",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.fallback_continuation_to_brief(
                    &session_id,
                    owner_id,
                    &message,
                    &provider_prompt_prefix,
                    &client_request_id,
                    created_at,
                )
            },
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_enqueue_console_turn(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["turn"],
        "session.console.turn.enqueue.v2 requires turn",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["turn"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.console.turn.enqueue.v2 requires turn",
            false,
            None,
        );
    };
    for req_key in [
        "session_id",
        "owner_id",
        "message",
        "client_request_id",
        "created_at",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "console turn is missing required fields",
                false,
                None,
            );
        }
    }
    if let Some(model_val) = obj.get("model") {
        if !model_val.is_null() {
            match model_val.as_str() {
                Some(s) if s.len() <= 255 => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console turn model must be a string of at most 255 characters or null",
                        false,
                        None,
                    );
                }
            }
        }
    }
    if let Some(effort_val) = obj.get("effort") {
        if !effort_val.is_null() {
            match effort_val.as_str() {
                Some(s) if s.len() <= 32 => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console turn effort must be a string of at most 32 characters or null",
                        false,
                        None,
                    );
                }
            }
        }
    }
    let intent = obj.get("intent").and_then(|v| v.as_str()).unwrap_or("auto");
    if !matches!(intent, "auto" | "follow_up") {
        return error_response(
            id,
            "invalid_request",
            "console turn intent must be auto or follow_up",
            false,
            None,
        );
    }
    let valid_sid = obj["session_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_some();
    if !valid_sid {
        return error_response(id, "invalid_request", "invalid session_id", false, None);
    }
    let created_at = match parse_dt(&obj["created_at"], "console turn.created_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if strict_i64(&obj["owner_id"]).map(|v| v <= 0).unwrap_or(true) {
        return error_response(
            id,
            "invalid_request",
            "console turn owner_id must be positive",
            false,
            None,
        );
    }
    let data = obj.clone();

    match ctx
        .writer
        .submit(
            "enqueue_console_turn",
            WriterLane::Interactive,
            deadline_mono_ns,
            move |store| store.enqueue_console_turn(&data, created_at),
        )
        .await
    {
        Ok(Ok(r)) => ok_response(id, r),
        Ok(Err((code, msg))) => error_response(id, code, msg, false, None),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_update_console_turn(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["turn"],
        "session.console.turn.update.v2 requires turn",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["turn"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.console.turn.update.v2 requires turn",
            false,
            None,
        );
    };
    for req_key in [
        "run_id",
        "state",
        "updated_at",
        "owner_id",
        "session_id",
        "thread_id",
        "provider",
        "device_id",
    ] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "console turn update is missing required fields",
                false,
                None,
            );
        }
    }
    let owner_id = match strict_i64(&obj["owner_id"]) {
        Some(v) if v > 0 => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "console turn owner_id must be positive",
                false,
                None,
            );
        }
    };
    let _ = owner_id;
    if let Some(tid_val) = obj.get("turn_id") {
        if !tid_val.is_null()
            && tid_val
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .is_none()
        {
            return error_response(id, "invalid_request", "invalid turn_id", false, None);
        }
    }
    for uuid_field in ["session_id", "thread_id", "run_id"] {
        if obj[uuid_field]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .is_none()
        {
            return error_response(
                id,
                "invalid_request",
                format!("invalid {uuid_field}"),
                false,
                None,
            );
        }
    }
    let updated_at = match parse_dt(&obj["updated_at"], "console turn.updated_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if is_bounded_nonempty_str(&obj["provider"], 64).is_none() {
        return error_response(
            id,
            "invalid_request",
            "console turn provider is invalid",
            false,
            None,
        );
    }
    if is_bounded_nonempty_str(&obj["device_id"], 255).is_none() {
        return error_response(
            id,
            "invalid_request",
            "console turn device_id is invalid",
            false,
            None,
        );
    }
    let state = obj["state"].as_str().unwrap_or("");
    if !matches!(
        state,
        "starting" | "active" | "completed" | "failed" | "cancelled"
    ) {
        return error_response(
            id,
            "invalid_request",
            "console turn state is invalid",
            false,
            None,
        );
    }
    if let Some(exp) = obj.get("expected_state") {
        if !exp.is_null() {
            match exp.as_str() {
                Some("starting" | "active" | "draining") => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console turn expected_state is invalid",
                        false,
                        None,
                    );
                }
            }
        }
    }
    if let Some(ec) = obj.get("error_code") {
        if !ec.is_null() {
            match ec.as_str() {
                Some(s) if !s.trim().is_empty() && s.len() <= 64 => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console turn error_code is invalid",
                        false,
                        None,
                    );
                }
            }
        }
    }

    let data = obj.clone();
    match ctx
        .writer
        .submit(
            "update_console_turn",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.update_console_turn(&data, updated_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}

async fn handle_update_console_config(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["config"],
        "session.console.config.update.v2 requires config",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let Some(obj) = params["config"].as_object() else {
        return error_response(
            id,
            "invalid_request",
            "session.console.config.update.v2 requires config",
            false,
            None,
        );
    };
    for req_key in ["session_id", "owner_id", "updated_at"] {
        if !obj.contains_key(req_key) {
            return error_response(
                id,
                "invalid_request",
                "console config is missing required fields",
                false,
                None,
            );
        }
    }
    if !obj.contains_key("model") && !obj.contains_key("effort") {
        return error_response(
            id,
            "invalid_request",
            "console config requires model or effort",
            false,
            None,
        );
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "session_id" | "owner_id" | "updated_at" | "model" | "effort"
        ) {
            return error_response(
                id,
                "invalid_request",
                format!("console config has unexpected key: {key}"),
                false,
                None,
            );
        }
    }
    let valid_sid = obj["session_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .is_some();
    if !valid_sid {
        return error_response(id, "invalid_request", "invalid session_id", false, None);
    }
    if strict_i64(&obj["owner_id"]).map(|v| v <= 0).unwrap_or(true) {
        return error_response(
            id,
            "invalid_request",
            "console config owner_id must be positive",
            false,
            None,
        );
    }
    let updated_at = match parse_dt(&obj["updated_at"], "console config.updated_at") {
        Ok(dt) => dt,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if let Some(model_val) = obj.get("model") {
        if !model_val.is_null() {
            match model_val.as_str() {
                Some(s) if s.len() <= 255 => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console config model must be a string of at most 255 characters or null",
                        false,
                        None,
                    );
                }
            }
        }
    }
    if let Some(effort_val) = obj.get("effort") {
        if !effort_val.is_null() {
            match effort_val.as_str() {
                Some(s) if s.len() <= 32 => {}
                _ => {
                    return error_response(
                        id,
                        "invalid_request",
                        "console config effort must be a string of at most 32 characters or null",
                        false,
                        None,
                    );
                }
            }
        }
    }

    let data = obj.clone();
    match ctx
        .writer
        .submit(
            "update_console_config",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.update_console_config(&data, updated_at),
        )
        .await
    {
        Ok(r) => ok_response(id, r),
        Err(err) => map_writer_err(id, err),
    }
}
