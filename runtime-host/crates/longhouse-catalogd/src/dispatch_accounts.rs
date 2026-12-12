//! RPC handlers for accounts, device tokens, refresh sessions, notifications, presence, and sleeps.

use chrono::{DateTime, Utc};
use longhouse_catalog_core::time::parse_sqlite_utc;
use longhouse_catalog_core::validation::{
    is_bounded_nonempty_str, is_canonical_uuid, is_lower_sha256, require_exact_keys, strict_i64,
};
use longhouse_catalog_core::writer_policy::WriterLane;
use longhouse_core::catalog_rpc::{CatalogRpcRequest, CatalogRpcResponse};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use crate::dispatch::{error_response, error_response_with_details, ok_response};
use crate::dispatch_writer::{map_read_err, map_writer_err, WriterContext};

const DEVICE_TOUCH_WAIT_MS: u64 = 200;

fn parse_dt(val: &Value, field: &str) -> Result<DateTime<Utc>, String> {
    let s = val
        .as_str()
        .ok_or_else(|| format!("{field} must be an ISO 8601 timestamp string"))?;
    parse_sqlite_utc(s).ok_or_else(|| format!("{field} must be a valid ISO 8601 timestamp"))
}

fn require_pos_i64(val: &Value, field: &str) -> Result<i64, String> {
    match strict_i64(val) {
        Some(n) if n > 0 => Ok(n),
        _ => Err(format!("{field} must be a positive integer")),
    }
}

fn require_bool(val: &Value, field: &str) -> Result<bool, String> {
    val.as_bool()
        .ok_or_else(|| format!("{field} must be a boolean"))
}

fn require_hash(val: &Value, field: &str) -> Result<String, String> {
    let Some(s) = val.as_str() else {
        return Err(format!(
            "{field} must be 64 lowercase hexadecimal characters"
        ));
    };
    if !is_lower_sha256(s) {
        return Err(format!(
            "{field} must be 64 lowercase hexadecimal characters"
        ));
    }
    Ok(s.to_string())
}

fn require_bounded_str(val: &Value, field: &str, max_len: usize) -> Result<String, String> {
    is_bounded_nonempty_str(val, max_len)
        .map(|s| s.to_string())
        .ok_or_else(|| format!("{field} must contain 1 to {max_len} characters"))
}

fn optional_bounded_str(
    val: &Value,
    field: &str,
    max_len: usize,
) -> Result<Option<String>, String> {
    if val.is_null() {
        return Ok(None);
    }
    require_bounded_str(val, field, max_len).map(Some)
}

fn optional_str(val: &Value, field: &str) -> Result<Option<String>, String> {
    if val.is_null() {
        return Ok(None);
    }
    val.as_str()
        .map(|s| Some(s.to_string()))
        .ok_or_else(|| format!("{field} must be a string or null"))
}

/// Dispatch an accounts/devices/refresh/presence/APNs RPC.
/// Returns `Some(response)` if handled, or `None` if `request.method` belongs to another domain.
pub async fn try_dispatch_accounts_request(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> Option<CatalogRpcResponse> {
    let resp = match request.method.as_str() {
        "auth.device.validate.v2" => {
            handle_authenticate_device(ctx, request, deadline_mono_ns).await
        }
        "auth.device.resolve.v2" => handle_resolve_device(ctx, request, deadline_mono_ns).await,
        "auth.device.create.v2" => handle_create_device(ctx, request, deadline_mono_ns).await,
        "auth.device.revoke.v2" => handle_revoke_device(ctx, request, deadline_mono_ns).await,
        "auth.user.get.v2" => handle_get_user(ctx, request, deadline_mono_ns).await,
        "auth.single_tenant.ensure.v2" => {
            handle_ensure_single_tenant_owner(ctx, request, deadline_mono_ns).await
        }
        "auth.user.resolve_cp.v2" => handle_resolve_cp_user(ctx, request, deadline_mono_ns).await,
        "auth.user.resolve_local.v2" => {
            handle_resolve_local_user(ctx, request, deadline_mono_ns).await
        }
        "auth.user.update.v2" => handle_update_user(ctx, request, deadline_mono_ns).await,
        "auth.refresh.create.v2" => handle_create_refresh(ctx, request, deadline_mono_ns).await,
        "auth.refresh.rotate.v2" => handle_rotate_refresh(ctx, request, deadline_mono_ns).await,
        "auth.refresh.revoke_family.v2" => {
            handle_revoke_refresh_family(ctx, request, deadline_mono_ns).await
        }
        "notification.presence.upsert.v2" => {
            handle_upsert_notification_presence(ctx, request, deadline_mono_ns).await
        }
        "notification.presence.visible.read.v2" => {
            handle_read_visible_notification_presence(ctx, request, deadline_mono_ns).await
        }
        "machine.presence.upsert.v2" => {
            handle_upsert_machine_presence(ctx, request, deadline_mono_ns).await
        }
        "machine.sleeps.record.v2" => {
            handle_record_machine_sleeps(ctx, request, deadline_mono_ns).await
        }
        "notification.apns.device.upsert.v2" => {
            handle_upsert_apns_device(ctx, request, deadline_mono_ns).await
        }
        "notification.apns.live_activity.upsert.v2" => {
            handle_upsert_apns_live_activity(ctx, request, deadline_mono_ns).await
        }
        "notification.apns.live_activity.end.v2" => {
            handle_end_apns_live_activity(ctx, request, deadline_mono_ns).await
        }
        _ => return None,
    };
    Some(resp)
}

async fn handle_authenticate_device(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["token_hash"],
        "auth.device.validate.v2 requires token_hash",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(h) => h,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .authenticate_device(&token_hash, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_get_user(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["touch_last_login", "user_id"],
        "auth.user.get.v2 requires user_id and touch_last_login",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let user_id = match require_pos_i64(&params["user_id"], "user_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let touch = match require_bool(&params["touch_last_login"], "touch_last_login") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let ctx_read = Arc::clone(&ctx);
    let read_res = tokio::task::spawn_blocking(move || {
        ctx_read
            .read_store
            .get_user(user_id, touch, deadline_mono_ns)
    })
    .await;
    let mut result = match read_res {
        Ok(Ok(val)) => val,
        Ok(Err(err)) => return map_read_err(id, err),
        Err(err) => return error_response(id, "internal", err.to_string(), false, None),
    };

    let touch_due = result
        .as_object_mut()
        .and_then(|m| m.remove("touch_due"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if touch_due {
        let stamped = match ctx
            .writer
            .submit(
                "touch_user_login",
                WriterLane::Primary,
                deadline_mono_ns,
                move |store| store.touch_user_login(user_id),
            )
            .await
        {
            Ok(v) => v,
            Err(err) => return map_writer_err(id, err),
        };
        if let (Some(out), Some(st)) = (result.as_object_mut(), stamped.as_object()) {
            if let Some(ch) = st.get("changed") {
                out.insert("changed".into(), ch.clone());
            }
            if let Some(cs) = st.get("commit_seq") {
                out.insert("commit_seq".into(), cs.clone());
            }
            if let Some(u) = st.get("user") {
                out.insert("user".into(), u.clone());
            }
        }
    }

    ok_response(id, result)
}

async fn handle_resolve_device(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["token_hash", "touch_interval_seconds", "touch_last_used"],
        "auth.device.resolve.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(h) => h,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let touch = match require_bool(&params["touch_last_used"], "touch_last_used") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let interval = match strict_i64(&params["touch_interval_seconds"]) {
        Some(v) if (0..=86_400).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "touch_interval_seconds must be an integer from 0 through 86400",
                false,
                None,
            );
        }
    };

    let ctx_read = Arc::clone(&ctx);
    let read_res = tokio::task::spawn_blocking(move || {
        ctx_read
            .read_store
            .resolve_device(&token_hash, touch, interval, deadline_mono_ns)
    })
    .await;
    let mut result = match read_res {
        Ok(Ok(val)) => val,
        Ok(Err(err)) => return map_read_err(id, err),
        Err(err) => return error_response(id, "internal", err.to_string(), false, None),
    };

    let token_id = result
        .as_object_mut()
        .and_then(|m| m.remove("device_token_id"))
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    let touch_due = result
        .as_object_mut()
        .and_then(|m| m.remove("touch_due"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if touch_due {
        if let Some(tid) = token_id {
            // Bounded 200ms wait for the stamp; if writer is busy, let it finish in background.
            let ctx_bg = Arc::clone(&ctx);
            let handle = tokio::spawn(async move {
                ctx_bg
                    .writer
                    .submit("touch_device_token", WriterLane::Primary, None, move |st| {
                        st.touch_device_token(&tid, interval)
                    })
                    .await
                    .ok()
            });
            if let Ok(Ok(Some(stamped))) =
                tokio::time::timeout(Duration::from_millis(DEVICE_TOUCH_WAIT_MS), handle).await
            {
                if let (Some(out), Some(st)) = (result.as_object_mut(), stamped.as_object()) {
                    if let Some(ch) = st.get("changed") {
                        out.insert("changed".into(), ch.clone());
                    }
                    if let Some(cs) = st.get("commit_seq") {
                        out.insert("commit_seq".into(), cs.clone());
                    }
                    if let Some(lu) = st.get("last_used_at").filter(|v| !v.is_null()) {
                        if let Some(tok_obj) = out.get_mut("token").and_then(|v| v.as_object_mut())
                        {
                            tok_obj.insert("last_used_at".into(), lu.clone());
                        }
                    }
                }
            }
        }
    }

    ok_response(id, result)
}

async fn handle_ensure_single_tenant_owner(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["email", "provider", "provider_user_id"],
        "auth.single_tenant.ensure.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let email = match require_bounded_str(&params["email"], "email", 320) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let provider = match require_bounded_str(&params["provider"], "provider", 64) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let provider_user_id =
        match optional_bounded_str(&params["provider_user_id"], "provider_user_id", 255) {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };

    let result = match ctx
        .writer
        .submit(
            "ensure_single_tenant_owner",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.ensure_single_tenant_owner(&email, &provider, provider_user_id.as_deref())
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(conflict) = result.get("conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "single-tenant catalog invariant failed",
            false,
            None,
            json!({ "reason": conflict }),
        );
    }
    ok_response(id, result)
}

async fn handle_resolve_cp_user(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "avatar_url",
            "cp_user_id",
            "display_name",
            "email",
            "email_verified",
        ],
        "auth.user.resolve_cp.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let cp_user_id = match require_pos_i64(&params["cp_user_id"], "cp_user_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let email = match require_bounded_str(&params["email"], "email", 320) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let email_verified = match require_bool(&params["email_verified"], "email_verified") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let display_name = match optional_str(&params["display_name"], "display_name") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let avatar_url = match optional_str(&params["avatar_url"], "avatar_url") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "resolve_cp_user",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.resolve_cp_user(
                    cp_user_id,
                    &email,
                    email_verified,
                    display_name.as_deref(),
                    avatar_url.as_deref(),
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(conflict) = result.get("conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "control-plane identity conflicts with catalog state",
            false,
            None,
            json!({ "reason": conflict }),
        );
    }
    ok_response(id, result)
}

async fn handle_resolve_local_user(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "adopt_existing",
            "email",
            "max_users",
            "promote_role",
            "provider",
            "provider_user_id",
            "require_email_match",
            "role",
        ],
        "auth.user.resolve_local.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let email = match require_bounded_str(&params["email"], "email", 320) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let provider = match require_bounded_str(&params["provider"], "provider", 64) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let provider_user_id =
        match optional_bounded_str(&params["provider_user_id"], "provider_user_id", 255) {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let role = match params["role"].as_str() {
        Some("USER") | Some("ADMIN") => params["role"].as_str().unwrap().to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "role must be USER or ADMIN",
                false,
                None,
            );
        }
    };
    let adopt_existing = match require_bool(&params["adopt_existing"], "adopt_existing") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let require_email_match =
        match require_bool(&params["require_email_match"], "require_email_match") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let promote_role = match require_bool(&params["promote_role"], "promote_role") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let max_users = if params["max_users"].is_null() {
        None
    } else {
        match require_pos_i64(&params["max_users"], "max_users") {
            Ok(v) => Some(v),
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        }
    };

    let result = match ctx
        .writer
        .submit(
            "resolve_local_user",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.resolve_local_user(
                    &email,
                    &provider,
                    provider_user_id.as_deref(),
                    &role,
                    adopt_existing,
                    require_email_match,
                    max_users,
                    promote_role,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(conflict) = result.get("conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "local identity conflicts with catalog state",
            false,
            None,
            json!({ "reason": conflict }),
        );
    }
    ok_response(id, result)
}

async fn handle_update_user(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["avatar_url", "display_name", "prefs", "update_mask", "user_id"],
        "auth.user.update.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let user_id = match require_pos_i64(&params["user_id"], "user_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let display_name = match optional_str(&params["display_name"], "display_name") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let avatar_url = match optional_str(&params["avatar_url"], "avatar_url") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let prefs = if params["prefs"].is_null() {
        None
    } else if params["prefs"].is_object() {
        Some(params["prefs"].clone())
    } else {
        return error_response(
            id,
            "invalid_request",
            "prefs must be an object or null",
            false,
            None,
        );
    };
    let Some(raw_mask) = params["update_mask"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "update_mask must contain unique profile field names",
            false,
            None,
        );
    };
    let mut mask = Vec::with_capacity(raw_mask.len());
    let mut seen = HashSet::with_capacity(raw_mask.len());
    for item in raw_mask {
        let Some(s) = item.as_str() else {
            return error_response(
                id,
                "invalid_request",
                "update_mask must contain unique profile field names",
                false,
                None,
            );
        };
        if !matches!(s, "display_name" | "avatar_url" | "prefs") || !seen.insert(s) {
            return error_response(
                id,
                "invalid_request",
                "update_mask must contain unique profile field names",
                false,
                None,
            );
        }
        mask.push(s.to_string());
    }

    let result = match ctx
        .writer
        .submit(
            "update_user",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.update_user(
                    user_id,
                    display_name.as_deref(),
                    avatar_url.as_deref(),
                    prefs.as_ref(),
                    &mask,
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

async fn handle_create_refresh(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "absolute_expires_at",
            "created_at",
            "family_id",
            "idle_expires_at",
            "parent_id",
            "token_hash",
            "user_id",
        ],
        "auth.refresh.create.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let user_id = match require_pos_i64(&params["user_id"], "user_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let family_id = match require_bounded_str(&params["family_id"], "family_id", 64) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let parent_id = if params["parent_id"].is_null() {
        None
    } else {
        match require_pos_i64(&params["parent_id"], "parent_id") {
            Ok(v) => Some(v),
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        }
    };
    let created_at = match parse_dt(&params["created_at"], "created_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let absolute_expires_at =
        match parse_dt(&params["absolute_expires_at"], "absolute_expires_at") {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
    let idle_expires_at = match parse_dt(&params["idle_expires_at"], "idle_expires_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if !(created_at < idle_expires_at && idle_expires_at <= absolute_expires_at) {
        return error_response(
            id,
            "invalid_request",
            "refresh expiry ordering is invalid",
            false,
            None,
        );
    }

    let result = match ctx
        .writer
        .submit(
            "create_refresh_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.create_refresh_session(
                    user_id,
                    &token_hash,
                    &family_id,
                    parent_id,
                    created_at,
                    absolute_expires_at,
                    idle_expires_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(nf) = result.get("not_found").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "refresh session owner does not exist",
            false,
            None,
            json!({ "reason": format!("{nf}_not_found") }),
        );
    }
    if result.get("created").and_then(|v| v.as_bool()) == Some(false)
        && result.get("exact_replay").and_then(|v| v.as_bool()) == Some(false)
    {
        return error_response_with_details(
            id,
            "conflict",
            "token_hash already exists with different attributes",
            false,
            None,
            json!({ "reason": "token_hash_collision" }),
        );
    }
    ok_response(id, result)
}

async fn handle_rotate_refresh(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "idle_expires_at",
            "next_token_hash",
            "now",
            "reuse_grace_seconds",
            "token_hash",
        ],
        "auth.refresh.rotate.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let next_token_hash = match require_hash(&params["next_token_hash"], "next_token_hash") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if token_hash == next_token_hash {
        return error_response(
            id,
            "invalid_request",
            "next_token_hash must differ from token_hash",
            false,
            None,
        );
    }
    let reuse_grace_seconds = match strict_i64(&params["reuse_grace_seconds"]) {
        Some(v) if (0..=300).contains(&v) => v,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "reuse_grace_seconds must be an integer from 0 through 300",
                false,
                None,
            );
        }
    };
    let now = match parse_dt(&params["now"], "now") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let idle_expires_at = match parse_dt(&params["idle_expires_at"], "idle_expires_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    if idle_expires_at <= now {
        return error_response(
            id,
            "invalid_request",
            "idle_expires_at must be after now",
            false,
            None,
        );
    }

    let result = match ctx
        .writer
        .submit(
            "rotate_refresh_session",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.rotate_refresh_session(
                    &token_hash,
                    &next_token_hash,
                    now,
                    idle_expires_at,
                    reuse_grace_seconds,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if let Some(conflict) = result.get("conflict").and_then(|v| v.as_str()) {
        return error_response_with_details(
            id,
            "conflict",
            "refresh rotation conflicts with catalog state",
            false,
            None,
            json!({ "reason": conflict }),
        );
    }
    ok_response(id, result)
}

async fn handle_revoke_refresh_family(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["now", "token_hash"],
        "auth.refresh.revoke_family.v2 requires token_hash and now",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let now = match parse_dt(&params["now"], "now") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let result = match ctx
        .writer
        .submit(
            "revoke_refresh_family",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.revoke_refresh_family(&token_hash, now),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}

async fn handle_create_device(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "owner_id", "token_hash", "token_id"],
        "auth.device.create.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(token_id_s) = params["token_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "token_id must be a canonical UUID",
            false,
            None,
        );
    };
    if !is_canonical_uuid(token_id_s) {
        return error_response(
            id,
            "invalid_request",
            "token_id must be a canonical UUID",
            false,
            None,
        );
    }
    let token_id = token_id_s.to_string();
    let device_id = match require_bounded_str(&params["device_id"], "device_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let token_hash = match require_hash(&params["token_hash"], "token_hash") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let tid_check = token_id.clone();
    let result = match ctx
        .writer
        .submit(
            "create_device",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.create_device(owner_id, &token_id, &device_id, &token_hash),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };

    if result.get("exact_replay").and_then(|v| v.as_bool()) == Some(false)
        && result.get("token_id").and_then(|v| v.as_str()) == Some(tid_check.as_str())
        && result.get("created").and_then(|v| v.as_bool()) == Some(false)
    {
        return error_response(
            id,
            "conflict",
            "token_id already exists with different attributes",
            false,
            None,
        );
    }
    if result.get("limit_exceeded").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "resource_exhausted",
            "device token limit reached",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_revoke_device(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["owner_id", "token_id"],
        "auth.device.revoke.v2 requires owner_id and token_id",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let token_id = match require_bounded_str(&params["token_id"], "token_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let result = match ctx
        .writer
        .submit(
            "revoke_device",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.revoke_device(owner_id, &token_id),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}

async fn handle_upsert_notification_presence(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "client_id",
            "client_type",
            "observed_at",
            "owner_id",
            "route",
            "session_id",
            "visible",
        ],
        "notification.presence.upsert.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(client_id_s) = params["client_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "client_id must contain 8 to 128 characters",
            false,
            None,
        );
    };
    let cid_len = client_id_s.chars().count();
    if !(8..=128).contains(&cid_len) {
        return error_response(
            id,
            "invalid_request",
            "client_id must contain 8 to 128 characters",
            false,
            None,
        );
    }
    let client_id = client_id_s.to_string();
    if params["client_type"].as_str() != Some("web") {
        return error_response(
            id,
            "invalid_request",
            "client_type is not recognized",
            false,
            None,
        );
    }
    let visible = match require_bool(&params["visible"], "visible") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let route = match optional_str(&params["route"], "route") {
        Ok(Some(s)) if s.chars().count() <= 512 => Some(s),
        Ok(None) => None,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "route must be null or at most 512 characters",
                false,
                None,
            );
        }
    };
    let session_id = match optional_str(&params["session_id"], "session_id") {
        Ok(Some(s)) if s.chars().count() <= 80 => Some(s),
        Ok(None) => None,
        _ => {
            return error_response(
                id,
                "invalid_request",
                "session_id must be null or at most 80 characters",
                false,
                None,
            );
        }
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "upsert_notification_presence",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.upsert_notification_presence(
                    owner_id,
                    &client_id,
                    "web",
                    visible,
                    route.as_deref(),
                    session_id.as_deref(),
                    observed_at,
                )
            },
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    if result.get("idempotency_conflict").and_then(|v| v.as_bool()) == Some(true) {
        return error_response(
            id,
            "conflict",
            "presence identity was reused with different content",
            false,
            None,
        );
    }
    ok_response(id, result)
}

async fn handle_read_visible_notification_presence(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["owner_id", "threshold"],
        "notification.presence.visible.read.v2 requires owner_id and threshold",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let threshold = match parse_dt(&params["threshold"], "threshold") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let res = tokio::task::spawn_blocking(move || {
        ctx.read_store
            .recent_visible_web_presence(owner_id, threshold, deadline_mono_ns)
    })
    .await;
    match res {
        Ok(Ok(val)) => ok_response(id, val),
        Ok(Err(err)) => map_read_err(id, err),
        Err(err) => error_response(id, "internal", err.to_string(), false, None),
    }
}

async fn handle_upsert_machine_presence(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "device_id",
            "idle_seconds",
            "measured_at",
            "owner_id",
            "received_at",
            "source",
            "state",
        ],
        "machine.presence.upsert.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let state = match params["state"].as_str() {
        Some(s @ ("active" | "idle_5m" | "idle_10m" | "locked" | "unknown")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "machine presence state is invalid",
                false,
                None,
            );
        }
    };
    let idle_seconds = if params["idle_seconds"].is_null() {
        None
    } else {
        match strict_i64(&params["idle_seconds"]) {
            Some(v) if (0..=86_400).contains(&v) => Some(v),
            _ => {
                return error_response(
                    id,
                    "invalid_request",
                    "idle_seconds is invalid",
                    false,
                    None,
                );
            }
        }
    };
    let device_id = match require_bounded_str(&params["device_id"], "device_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let source = match require_bounded_str(&params["source"], "source", 64) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let measured_at = match parse_dt(&params["measured_at"], "measured_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let received_at = match parse_dt(&params["received_at"], "received_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "upsert_machine_presence",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.upsert_machine_presence(
                    owner_id,
                    &device_id,
                    &state,
                    &source,
                    idle_seconds,
                    measured_at,
                    received_at,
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

async fn handle_record_machine_sleeps(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["device_id", "owner_id", "received_at", "sleeps"],
        "machine.sleeps.record.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let device_id = match require_bounded_str(&params["device_id"], "device_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let received_at = match parse_dt(&params["received_at"], "received_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let Some(raw_sleeps) = params["sleeps"].as_array() else {
        return error_response(
            id,
            "invalid_request",
            "sleeps must list 1 to 100 sleeps",
            false,
            None,
        );
    };
    if raw_sleeps.is_empty() || raw_sleeps.len() > 100 {
        return error_response(
            id,
            "invalid_request",
            "sleeps must list 1 to 100 sleeps",
            false,
            None,
        );
    }
    let mut sleeps = Vec::with_capacity(raw_sleeps.len());
    for raw in raw_sleeps {
        let Some(obj) = raw.as_object() else {
            return error_response(
                id,
                "invalid_request",
                "each sleep must be an object",
                false,
                None,
            );
        };
        let slept_at = match obj
            .get("slept_at")
            .ok_or_else(|| "slept_at is required".to_string())
            .and_then(|v| parse_dt(v, "slept_at"))
        {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
        let woke_at = match obj
            .get("woke_at")
            .ok_or_else(|| "woke_at is required".to_string())
            .and_then(|v| parse_dt(v, "woke_at"))
        {
            Ok(v) => v,
            Err(m) => return error_response(id, "invalid_request", m, false, None),
        };
        if woke_at <= slept_at {
            return error_response(
                id,
                "invalid_request",
                "woke_at must be after slept_at",
                false,
                None,
            );
        }
        sleeps.push((slept_at, woke_at));
    }

    let result = match ctx
        .writer
        .submit(
            "record_machine_sleeps",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.record_machine_sleeps(owner_id, &device_id, &sleeps, received_at),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}

async fn handle_upsert_apns_device(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "app_build_id",
            "device_token",
            "observed_at",
            "owner_id",
            "platform",
            "push_environment",
            "registration_id",
        ],
        "notification.apns.device.upsert.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let platform = match params["platform"].as_str() {
        Some(s @ ("ios" | "ios_widget")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "APNs platform or environment is invalid",
                false,
                None,
            );
        }
    };
    let push_environment = match params["push_environment"].as_str() {
        Some(s @ ("sandbox" | "production")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "APNs platform or environment is invalid",
                false,
                None,
            );
        }
    };
    let Some(reg_s) = params["registration_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "registration_id must be a canonical UUID",
            false,
            None,
        );
    };
    if !is_canonical_uuid(reg_s) {
        return error_response(
            id,
            "invalid_request",
            "registration_id must be a canonical UUID",
            false,
            None,
        );
    }
    let registration_id = reg_s.to_string();
    let device_token = match require_bounded_str(&params["device_token"], "device_token", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let app_build_id = match optional_bounded_str(&params["app_build_id"], "app_build_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "upsert_apns_device",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.upsert_apns_device(
                    &registration_id,
                    owner_id,
                    &platform,
                    &device_token,
                    &push_environment,
                    app_build_id.as_deref(),
                    observed_at,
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

async fn handle_upsert_apns_live_activity(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &[
            "activity_id",
            "app_build_id",
            "observed_at",
            "owner_id",
            "push_environment",
            "push_token",
            "registration_id",
            "session_id",
        ],
        "notification.apns.live_activity.upsert.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let push_environment = match params["push_environment"].as_str() {
        Some(s @ ("sandbox" | "production")) => s.to_string(),
        _ => {
            return error_response(
                id,
                "invalid_request",
                "APNs environment is invalid",
                false,
                None,
            );
        }
    };
    let Some(reg_s) = params["registration_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "registration_id must be a canonical UUID",
            false,
            None,
        );
    };
    if !is_canonical_uuid(reg_s) {
        return error_response(
            id,
            "invalid_request",
            "registration_id must be a canonical UUID",
            false,
            None,
        );
    }
    let registration_id = reg_s.to_string();
    let Some(sid_s) = params["session_id"].as_str() else {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID",
            false,
            None,
        );
    };
    if !is_canonical_uuid(sid_s) {
        return error_response(
            id,
            "invalid_request",
            "session_id must be a canonical UUID",
            false,
            None,
        );
    }
    let session_id = sid_s.to_string();
    let activity_id = match require_bounded_str(&params["activity_id"], "activity_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let push_token = match require_bounded_str(&params["push_token"], "push_token", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let app_build_id = match optional_bounded_str(&params["app_build_id"], "app_build_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let observed_at = match parse_dt(&params["observed_at"], "observed_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "upsert_apns_live_activity",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| {
                store.upsert_apns_live_activity(
                    &registration_id,
                    owner_id,
                    &session_id,
                    &activity_id,
                    &push_token,
                    &push_environment,
                    app_build_id.as_deref(),
                    observed_at,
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

async fn handle_end_apns_live_activity(
    ctx: Arc<WriterContext>,
    request: &CatalogRpcRequest,
    deadline_mono_ns: Option<u128>,
) -> CatalogRpcResponse {
    let id = request.id.clone();
    let params = match require_exact_keys(
        &request.params,
        &["activity_id", "ended_at", "owner_id"],
        "notification.apns.live_activity.end.v2 has invalid parameters",
    ) {
        Ok(p) => p,
        Err(e) => return error_response(id, "invalid_request", e.message, false, None),
    };
    let owner_id = match require_pos_i64(&params["owner_id"], "owner_id") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let activity_id = match require_bounded_str(&params["activity_id"], "activity_id", 255) {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };
    let ended_at = match parse_dt(&params["ended_at"], "ended_at") {
        Ok(v) => v,
        Err(m) => return error_response(id, "invalid_request", m, false, None),
    };

    let result = match ctx
        .writer
        .submit(
            "end_apns_live_activity",
            WriterLane::Primary,
            deadline_mono_ns,
            move |store| store.end_apns_live_activity(owner_id, &activity_id, ended_at),
        )
        .await
    {
        Ok(r) => r,
        Err(err) => return map_writer_err(id, err),
    };
    ok_response(id, result)
}
