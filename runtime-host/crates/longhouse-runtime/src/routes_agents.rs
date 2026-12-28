//! Phase 3b in-process HTTP route handlers for `longhouse-runtime`:
//! - `POST /api/agents/runtime/events/batch` (device-token authenticated, rate-limited, 0 UDS hops)
//! - `GET  /api/agents/sessions/{session_id}/subagents` (exact `SessionSubagentsResponse` + 404/422)
//! - `GET  /api/agents/search/coverage` (in-process `longhouse-searchd`)

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent_auth::{
    enforce_agents_lane, verify_agents_caller, verify_agents_caller_without_rate_limit,
    AgentAuthError,
};
use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct SubagentsQuery {
    pub limit: Option<i64>,
}

fn is_lifecycle_kind(kind: &str) -> bool {
    matches!(
        kind,
        "terminal_signal"
            | "binding_signal"
            | "pause_request"
            | "pause_resolution"
            | "wake_signal"
            | "invocation_closed"
    )
}

const MAX_RUNTIME_BATCH_DECODED_BYTES: usize = 16 * 1024 * 1024;

pub(crate) fn publish_live_previews(state: &AppState, owner_id: i64, previews: &[Value]) {
    let admitted = state.preview_hub.publish_batch(owner_id, previews.to_vec());
    for preview in admitted {
        let Some(session_id) = preview.get("session_id").and_then(Value::as_str) else {
            continue;
        };
        let seq = preview.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let age_ms = preview.get("age_ms").and_then(Value::as_f64).unwrap_or(0.0);
        let text_len = preview.get("text_len").and_then(Value::as_u64).unwrap_or(0);
        let complete = preview
            .get("complete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // One line per streamed preview: debug, under its own target, so a
        // tenant's log is not almost all previews. Terminal truth's QA host
        // turns it on to count what the host published.
        tracing::debug!(
            target: "live_transcript",
            "live_transcript publish session={} seq={} age_ms={:.1} text_len={} complete={}",
            session_id,
            seq,
            age_ms,
            text_len,
            complete
        );
    }
}

async fn decode_runtime_batch_body(
    content_encoding: &str,
    raw_body: Vec<u8>,
) -> Result<Vec<u8>, Response> {
    decode_runtime_batch_body_with_limit(
        content_encoding,
        raw_body,
        MAX_RUNTIME_BATCH_DECODED_BYTES,
    )
    .await
}

async fn decode_runtime_batch_body_with_limit(
    content_encoding: &str,
    raw_body: Vec<u8>,
    max_bytes: usize,
) -> Result<Vec<u8>, Response> {
    match content_encoding {
        "identity" => {
            if raw_body.len() > max_bytes {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Json(json!({"detail": {"code": "runtime_batch_too_large", "message": "Runtime event batch exceeds 16 MiB limit"}})),
                )
                    .into_response());
            }
            Ok(raw_body)
        }
        "zstd" => match tokio::task::spawn_blocking(move || {
            crate::transcript_render::decompress_zstd_bounded(&raw_body, max_bytes)
        })
        .await
        {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(crate::transcript_render::ObjectReadError::SizeExceeded(_))) => Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": {"code": "runtime_batch_too_large", "message": "Runtime event batch exceeds 16 MiB limit"}})),
            )
                .into_response()),
            Ok(Err(err)) => Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": {"code": "invalid_runtime_batch", "message": format!("invalid zstd runtime batch: {err}")}})),
            )
                .into_response()),
            Err(_) => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": {"code": "runtime_batch_decompression_failed", "message": "Runtime event batch decompression worker failed"}})),
            )
                .into_response()),
        },
        _ => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Json(json!({"detail": {"code": "unsupported_content_encoding", "message": "Runtime event batch accepts zstd or identity content encoding."}})),
        )
            .into_response()),
    }
}

#[cfg(test)]
mod runtime_batch_decode_tests {
    use super::*;

    #[tokio::test]
    async fn decodes_identity_and_zstd_and_rejects_bad_zstd_and_unknown_encoding() {
        let payload = br#"{"events":[]}"#;
        assert_eq!(
            decode_runtime_batch_body("identity", payload.to_vec())
                .await
                .unwrap(),
            payload
        );
        let compressed = zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
        assert_eq!(
            decode_runtime_batch_body("zstd", compressed).await.unwrap(),
            payload
        );
        assert_eq!(
            decode_runtime_batch_body("zstd", b"not-zstd".to_vec())
                .await
                .unwrap_err()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            decode_runtime_batch_body("br", b"x".to_vec())
                .await
                .unwrap_err()
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[tokio::test]
    async fn oversized_identity_and_zstd_bodies_both_return_413() {
        let payload = vec![b' '; 128];
        assert_eq!(
            decode_runtime_batch_body_with_limit("identity", payload.clone(), 64)
                .await
                .unwrap_err()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let compressed = zstd::stream::encode_all(payload.as_slice(), 1).unwrap();
        assert_eq!(
            decode_runtime_batch_body_with_limit("zstd", compressed, 64)
                .await
                .unwrap_err()
                .status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }
}

fn invalid_runtime_batch(message: String) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail": {"code": "invalid_runtime_batch", "message": message}})),
    )
        .into_response()
}

/// Read, decode and parse a runtime batch body into a payload whose `events`
/// is a non-empty list.
async fn read_runtime_batch(req: Request) -> Result<Value, Response> {
    let content_encoding = req
        .headers()
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "identity".to_string());
    let raw_body = axum::body::to_bytes(req.into_body(), MAX_RUNTIME_BATCH_DECODED_BYTES)
        .await
        .map_err(|_| {
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": {"code": "runtime_batch_too_large", "message": "Runtime event batch exceeds 16 MiB limit"}})),
            )
                .into_response()
        })?;
    let body_bytes =
        decode_runtime_batch_body(content_encoding.as_str(), raw_body.to_vec()).await?;
    let payload: Value = serde_json::from_slice(&body_bytes)
        .map_err(|err| invalid_runtime_batch(format!("invalid JSON: {err}")))?;
    match payload.get("events").and_then(Value::as_array) {
        None => Err(invalid_runtime_batch(
            "events must be a non-empty list".to_string(),
        )),
        Some(events) if events.is_empty() => Err(invalid_runtime_batch(
            "events must contain at least 1 item".to_string(),
        )),
        Some(_) => Ok(payload),
    }
}

/// The one rate-limit lane a runtime batch spends. A batch carrying a binding,
/// terminal, pause or wake record spends lifecycle quota; status and any body
/// that fails to parse spend ingest quota. Each request spends exactly one
/// lane, so a flood of status observations never throttles the lifecycle
/// record behind it (ARCHITECTURE.md, "Observations never compete with control").
fn runtime_batch_lane(batch: &Result<Value, Response>) -> &'static str {
    let lifecycle = batch.as_ref().is_ok_and(|payload| {
        payload["events"].as_array().is_some_and(|events| {
            events.iter().any(|ev| {
                ev.get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(is_lifecycle_kind)
            })
        })
    });
    if lifecycle {
        "lifecycle"
    } else {
        "ingest"
    }
}

/// A realtime canary progress event: the producer's sequence and emit time, so
/// `/api/telemetry/canary-stream` can measure ingest-to-SSE delivery. Returns
/// `(runtime_key, session_id, canary_seq, canary_emitted_at_ms)`.
fn canary_runtime_marker(event: &Value) -> Option<(&str, &str, i64, i64)> {
    let text = |key: &str| event.get(key).and_then(Value::as_str).map(str::trim);
    let session_id = text("session_id").filter(|s| !s.is_empty())?;
    let runtime_key = text("runtime_key")?;
    if !text("provider")?.eq_ignore_ascii_case("canary")
        || !text("source")?.eq_ignore_ascii_case("canary_producer")
        || text("kind")? != "progress_signal"
        || runtime_key.strip_prefix("canary:") != Some(session_id)
    {
        return None;
    }
    let payload = event.get("payload")?;
    let canary_seq = payload.get("canary_seq")?.as_i64().filter(|n| *n >= 0)?;
    let emitted_at_ms = payload
        .get("canary_emitted_at_ms")?
        .as_i64()
        .filter(|n| *n > 0)?;
    let occurred_at_ms = chrono::DateTime::parse_from_rfc3339(text("occurred_at")?)
        .ok()?
        .timestamp_millis();
    ((occurred_at_ms - emitted_at_ms).abs() <= 5_000).then_some((
        runtime_key,
        session_id,
        canary_seq,
        emitted_at_ms,
    ))
}

pub async fn runtime_events_batch_handler(State(state): State<AppState>, req: Request) -> Response {
    let principal = match verify_agents_caller_without_rate_limit(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    if !state.admission.is_open() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("Retry-After", "1")],
            Json(json!({"detail": {"code": "runtime_restarting", "message": "Runtime host is restarting"}})),
        )
            .into_response();
    }
    let batch = read_runtime_batch(req).await;
    if let Err(retry_after) =
        enforce_agents_lane(&state, &principal, runtime_batch_lane(&batch)).await
    {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [("Retry-After", retry_after.to_string())],
            Json(json!({"detail": "Rate limit exceeded for agents API token."})),
        )
            .into_response();
    }
    let mut payload = match batch {
        Ok(payload) => payload,
        Err(resp) => return resp,
    };
    // Enforce device binding for device-token callers so a token for machine A cannot
    // spoof runtime events claiming machine B.
    if !state.auth.auth_disabled {
        if let Some(tok_dev) = principal
            .device_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            for ev in payload["events"].as_array_mut().into_iter().flatten() {
                if let Some(obj) = ev.as_object_mut() {
                    let ev_dev = obj
                        .get("device_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    match ev_dev {
                        Some(d) if d != tok_dev => {
                            return (
                                StatusCode::FORBIDDEN,
                                Json(json!({
                                    "detail": {
                                        "code": "device_token_wrong_machine",
                                        "message": "A device token can only report runtime events for its own machine.",
                                    }
                                })),
                            )
                                .into_response();
                        }
                        None => {
                            obj.insert("device_id".to_string(), json!(tok_dev));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("owner_id".to_string(), json!(principal.owner_id));
    }
    let canary_markers: Vec<(String, String, i64, i64)> = payload["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(canary_runtime_marker)
        .map(|(key, session, seq, emitted)| (key.to_string(), session.to_string(), seq, emitted))
        .collect();
    match state
        .catalog
        .call("session.runtime.apply.v2", payload)
        .await
    {
        Ok(val) => {
            if val.get("forbidden").and_then(Value::as_bool) == Some(true) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "detail": {
                            "code": "session_owner_mismatch",
                            "message": val
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Runtime event targets a session owned by a different user."),
                        }
                    })),
                )
                    .into_response();
            }
            if let Some(next_turns) = val.get("console_next_turns").and_then(Value::as_array) {
                if !next_turns.is_empty() {
                    crate::control_dispatch::trigger_console_next_turns(
                        &state,
                        principal.owner_id,
                        next_turns,
                    )
                    .await;
                }
            }
            if let Some(previews) = val.get("live_previews").and_then(Value::as_array) {
                publish_live_previews(&state, principal.owner_id, previews);
            }
            let updated = val.get("updated_runtime_keys").and_then(Value::as_array);
            for (runtime_key, session_id, canary_seq, emitted_at_ms) in canary_markers {
                if updated.is_some_and(|keys| keys.iter().any(|k| k.as_str() == Some(&runtime_key)))
                {
                    state.client_ws_hub.publish_canary_marker(
                        session_id,
                        canary_seq,
                        emitted_at_ms,
                    );
                }
            }
            let (Some(accepted), Some(duplicates), Some(updated_keys), Some(ignored)) = (
                val.get("accepted"),
                val.get("duplicates"),
                val.get("updated_runtime_keys"),
                val.get("ignored"),
            ) else {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": {"code": "catalog_protocol_error", "message": "Malformed catalog runtime response"}})),
                )
                    .into_response();
            };
            let mut body = json!({
                "accepted": accepted,
                "duplicates": duplicates,
                "updated_runtime_keys": updated_keys,
                "ignored": ignored,
            });
            let journal = val.get("journal");
            if let Some(journal) = journal {
                body["journal"] = journal.clone();
            }
            let mut resp = (StatusCode::OK, Json(body)).into_response();
            // One event's receipt also goes in the header, the only place an
            // engine from before journal batches looks for it.
            if let Some((id, [receipt])) = journal.and_then(|journal| {
                Some((
                    journal["id"].as_str()?,
                    journal["receipts"].as_array()?.as_slice(),
                ))
            }) {
                let receipt = format!(
                    "{id}:{}:{}",
                    receipt[0],
                    receipt[1].as_str().unwrap_or_default()
                );
                if let Ok(header) = axum::http::HeaderValue::from_str(&receipt) {
                    resp.headers_mut()
                        .insert("x-longhouse-journal-receipt", header);
                }
            }
            if let Some(seq) = val.get("commit_seq").and_then(|v| {
                v.as_str()
                    .map(String::from)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            }) {
                if let Ok(hv) = axum::http::HeaderValue::from_str(&seq) {
                    resp.headers_mut().insert(
                        axum::http::header::HeaderName::from_static("x-catalog-commit-seq"),
                        hv,
                    );
                }
            }
            resp
        }
        Err(err) => {
            let (status, code) = match err.code.as_str() {
                "invalid_request" => (StatusCode::UNPROCESSABLE_ENTITY, "invalid_runtime_batch"),
                "payload_too_large" => (StatusCode::PAYLOAD_TOO_LARGE, "runtime_batch_too_large"),
                "conflict" => (StatusCode::CONFLICT, "conflict"),
                "not_found" => (StatusCode::NOT_FOUND, "not_found"),
                _ => (StatusCode::SERVICE_UNAVAILABLE, err.code.as_str()),
            };
            (
                status,
                Json(json!({"detail": {"code": code, "message": err.message}})),
            )
                .into_response()
        }
    }
}

pub async fn session_subagents_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<SubagentsQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let owner_id = principal.owner_id;
    if !longhouse_catalog_core::validation::is_canonical_uuid(&session_id) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "session_id must be a valid UUID"})),
        )
            .into_response();
    }
    let mut params = json!({
        "session_id": session_id,
        "owner_id": owner_id.to_string(),
    });
    if let Some(lim) = query.limit {
        params["limit"] = json!(lim.clamp(1, 500));
    }
    match state
        .catalog
        .call("session.subagents.list.v2", params)
        .await
    {
        Ok(val) => {
            if val.get("found").and_then(Value::as_bool) != Some(true) {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({"detail": "Session not found"})),
                )
                    .into_response();
            }
            (
                StatusCode::OK,
                Json(json!({
                    "session_id": session_id,
                    "children": val.get("children").cloned().unwrap_or(json!([])),
                    "child_references": val.get("child_references").cloned().unwrap_or(json!([])),
                })),
            )
                .into_response()
        }
        Err(err) => {
            let status = match err.code.as_str() {
                "invalid_request" => StatusCode::UNPROCESSABLE_ENTITY,
                "not_found" => StatusCode::NOT_FOUND,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            (
                status,
                Json(json!({"detail": {"code": err.code, "message": err.message}})),
            )
                .into_response()
        }
    }
}

pub async fn search_coverage_handler(State(state): State<AppState>, req: Request) -> Response {
    if !state.search.is_enabled() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": {"code": "search_unavailable", "message": "The derived search index is unavailable."}})),
        )
            .into_response();
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let owner_id = principal.owner_id;
    match state
        .search
        .call(
            "search.coverage.v2",
            json!({"owner_id": owner_id.to_string()}),
        )
        .await
    {
        Ok(val) => (StatusCode::OK, Json(val)).into_response(),
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": {"code": "search_unavailable", "message": err.to_string()}})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{header, Request as HttpRequest, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::auth::AuthConfig;
    use crate::build_router;
    use crate::context::{CatalogConfig, HostContext, SearchConfig, TenantConfig, TenantContext};
    use crate::routes_auth::sha256_hex;

    async fn setup_hardening_tenant(
        public_origin_configured: bool,
    ) -> (TenantContext, std::path::PathBuf) {
        setup_tenant_with_rate_limit(public_origin_configured, 600).await
    }

    async fn setup_tenant_with_rate_limit(
        public_origin_configured: bool,
        agents_rate_limit_max_requests: usize,
    ) -> (TenantContext, std::path::PathBuf) {
        let tmp = std::env::temp_dir().join(format!(
            "longhouse-sec-hardening-{}",
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("longhouse.db");
        let objects_root = tmp.join("objects-v2");
        fs::create_dir_all(&objects_root).unwrap();

        let host = Arc::new(HostContext::from_env().unwrap());
        let tenant = TenantContext::open(
            host,
            TenantConfig {
                shares_process: false,
                tenant_id: "sec-test".to_string(),
                stored_bytes_ceiling: 0,
                catalog: CatalogConfig::InProcess {
                    database_path: db_path,
                    runtime_boot_id: Some("sec-boot".to_string()),
                    embedding_projector_id: None,
                    writer_max_depth: 64,
                    writer_derived_max_depth: 16,
                    e2e_reset_enabled: false,
                },
                search: SearchConfig::Disabled,
                objects_root,
                data_dir: tmp.clone(),
                auth: AuthConfig {
                    auth_disabled: false,
                    jwt_secret: Some("unit-test-jwt-secret-0123456789".to_string()),
                    default_owner_id: 1,
                    control_plane_auth: false,
                },
                agents_rate_limit_max_requests,
                default_list_days_back: 14,
                internal_api_secret: Some("unit-internal-secret".to_string()),
                public_origin_configured,
                projectors: crate::projectors::ProjectorsConfig::default(),
                utility: crate::routes_utility::UtilityConfig::default(),
                auth_runtime: crate::routes_auth::AuthRuntimeConfig::default(),
                frontend: crate::routes_frontend::FrontendConfig::default(),
                storage: crate::routes_storage::StorageConfig::default(),
                client_ws_hub: crate::routes_streams::ClientWsHubConfig::default(),
            },
        )
        .unwrap();
        (tenant, tmp)
    }

    #[tokio::test]
    async fn runtime_events_enforce_device_id_and_owner_and_routes_enforce_limits_and_gates() {
        let (tenant, tmp) = setup_hardening_tenant(true).await;
        let state = tenant.app_state();

        // Create two distinct users (owner 1 and owner 2).
        let u1 = state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({
                    "email": "owner1@example.com",
                    "provider": "local",
                    "provider_user_id": "owner-1",
                }),
            )
            .await
            .unwrap();
        let owner1_id = u1["user"]["id"].as_i64().unwrap();

        // Mint a device token for owner 1 bound to machine "mac-a".
        let raw_token = "zdt_sec_test_token_owner1_maca_0123456789";
        state
            .catalog
            .call(
                "auth.device.create.v2",
                json!({
                    "owner_id": owner1_id,
                    "token_id": Uuid::new_v4().hyphenated().to_string(),
                    "device_id": "mac-a",
                    "token_hash": sha256_hex(raw_token),
                }),
            )
            .await
            .unwrap();

        // Insert owner 2 and a session owned by owner 2 directly in catalog SQLite.
        let owner2_sid = Uuid::new_v4().hyphenated().to_string();
        {
            let conn = rusqlite::Connection::open(tmp.join("longhouse.db")).unwrap();
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            conn.execute(
                "INSERT INTO users (email, provider, provider_user_id, display_name, is_active, role, created_at, updated_at) \
                 VALUES ('owner2@example.com', 'google', 'owner-2', 'Owner Two', 1, 'USER', ?1, ?1)",
                rusqlite::params![now],
            )
            .unwrap();
            let owner2_id = conn.last_insert_rowid();
            assert_ne!(owner1_id, owner2_id);
            conn.execute(
                "INSERT INTO sessions \
                 (session_id, tenant_id, owner_id, provider, machine_id, environment, render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
                 VALUES (?1, 'default', ?2, 'codex', 'mac-b', 'development', 'ready', 1, ?3, ?3, 1, ?3, ?3)",
                rusqlite::params![owner2_sid, owner2_id.to_string(), now],
            )
            .unwrap();
        }

        let app = build_router(state, false);

        // 1. Spoofing another device_id in runtime events batch -> 403 device_token_wrong_machine
        let spoof_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/agents/runtime/events/batch")
                    .header("x-agents-token", raw_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "events": [{
                                "runtime_key": "codex:spoof",
                                "kind": "phase_signal",
                                "provider": "codex",
                                "device_id": "mac-b",
                                "phase": "running",
                                "source": "codex_hook",
                                "occurred_at": chrono::Utc::now().to_rfc3339(),
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof_resp.status(), StatusCode::FORBIDDEN);
        let spoof_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(spoof_resp.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(spoof_body["detail"]["code"], "device_token_wrong_machine");

        // 2. Targeting owner 2's session_id with owner 1's device token -> 403 session_owner_mismatch
        let cross_owner_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/agents/runtime/events/batch")
                    .header("x-agents-token", raw_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "events": [{
                                "runtime_key": format!("codex:{owner2_sid}"),
                                "session_id": owner2_sid,
                                "kind": "phase_signal",
                                "provider": "codex",
                                "device_id": "mac-a",
                                "phase": "running",
                                "source": "codex_hook",
                                "dedupe_key": "sec-test-cross-owner-1",
                                "occurred_at": chrono::Utc::now().to_rfc3339(),
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_owner_resp.status(), StatusCode::FORBIDDEN);
        let cross_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(cross_owner_resp.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cross_body["detail"]["code"], "session_owner_mismatch");

        // 3. Machine device token refused on /api/devices/apns-register -> 403
        let apns_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/devices/apns-register")
                    .header(header::AUTHORIZATION, format!("Bearer {raw_token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "device_token": "a".repeat(64),
                            "platform": "ios",
                            "push_environment": "production",
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(apns_resp.status(), StatusCode::FORBIDDEN);

        // 4. Oversized body (> 64 KiB) on /api/auth/password -> 413 PAYLOAD_TOO_LARGE
        let oversized = vec![b'a'; 80 * 1024];
        let auth_big_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/auth/password")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(oversized))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth_big_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        // 5. /_rust/metrics gated when public_origin_configured = true -> 404 without token, 200 with internal token
        let unauth_metrics = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri("/_rust/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_metrics.status(), StatusCode::NOT_FOUND);

        let auth_metrics = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri("/_rust/metrics")
                    .header("x-internal-token", "unit-internal-secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(auth_metrics.status(), StatusCode::OK);

        tenant.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn each_runtime_batch_spends_one_lane_so_status_never_throttles_lifecycle() {
        let (tenant, tmp) = setup_tenant_with_rate_limit(true, 2).await;
        let state = tenant.app_state();
        let user = state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({"email": "lanes@example.com", "provider": "local", "provider_user_id": "lanes"}),
            )
            .await
            .unwrap();
        let raw_token = "zdt_lane_test_token_owner1_maca_0123456789";
        state
            .catalog
            .call(
                "auth.device.create.v2",
                json!({
                    "owner_id": user["user"]["id"].as_i64().unwrap(),
                    "token_id": Uuid::new_v4().hyphenated().to_string(),
                    "device_id": "mac-a",
                    "token_hash": sha256_hex(raw_token),
                }),
            )
            .await
            .unwrap();
        let app = build_router(state, false);
        let post = |body: String| {
            let app = app.clone();
            async move {
                app.oneshot(
                    HttpRequest::builder()
                        .method("POST")
                        .uri("/api/agents/runtime/events/batch")
                        .header("x-agents-token", raw_token)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
            }
        };
        let event = |kind: &str| {
            json!({"events": [{
                "runtime_key": "codex:lanes",
                "kind": kind,
                "provider": "codex",
                "phase": "running",
                "source": "codex_hook",
                "dedupe_key": Uuid::new_v4().to_string(),
                "occurred_at": chrono::Utc::now().to_rfc3339(),
            }]})
            .to_string()
        };

        // A body that does not parse spends ingest quota, never lifecycle quota.
        assert_eq!(
            post("{".to_string()).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(r#"{"events":[]}"#.to_string()).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            post(event("phase_signal")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(post("{".to_string()).await, StatusCode::TOO_MANY_REQUESTS);

        // Status has spent the ingest lane; a lifecycle record still lands.
        assert_ne!(
            post(event("terminal_signal")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_ne!(
            post(event("pause_request")).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            post(event("wake_signal")).await,
            StatusCode::TOO_MANY_REQUESTS
        );

        tenant.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn accepted_canary_progress_publishes_a_canary_stream_marker() {
        let (tenant, tmp) = setup_hardening_tenant(false).await;
        let state = tenant.app_state();
        let user = state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({"email": "canary@example.com", "provider": "local", "provider_user_id": "canary"}),
            )
            .await
            .unwrap();
        let owner_id = user["user"]["id"].as_i64().unwrap();
        let raw_token = "zdt_canary_test_token_owner1_maca_0123456789";
        state
            .catalog
            .call(
                "auth.device.create.v2",
                json!({
                    "owner_id": owner_id,
                    "token_id": Uuid::new_v4().hyphenated().to_string(),
                    "device_id": "mac-a",
                    "token_hash": sha256_hex(raw_token),
                }),
            )
            .await
            .unwrap();
        let session_id = Uuid::new_v4().hyphenated().to_string();
        {
            let conn = rusqlite::Connection::open(tmp.join("longhouse.db")).unwrap();
            let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
            conn.execute(
                "INSERT INTO sessions \
                 (session_id, tenant_id, owner_id, provider, machine_id, environment, render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
                 VALUES (?1, 'default', ?2, 'canary', 'mac-a', 'production', 'ready', 0, ?3, ?3, 1, ?3, ?3)",
                rusqlite::params![session_id, owner_id.to_string(), now],
            )
            .unwrap();
        }
        let mut markers = state.client_ws_hub.subscribe_canary_markers();
        let app = build_router(state, false);
        let emitted = chrono::Utc::now();
        let event = json!({
            "runtime_key": format!("canary:{session_id}"),
            "session_id": session_id,
            "provider": "canary",
            "device_id": "mac-a",
            "source": "canary_producer",
            "kind": "progress_signal",
            "phase": Value::Null,
            "tool_name": Value::Null,
            "occurred_at": emitted.to_rfc3339(),
            "dedupe_key": format!("canary:{session_id}:7"),
            "payload": {"canary_seq": 7, "canary_emitted_at_ms": emitted.timestamp_millis()},
        });
        let resp = app
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/agents/runtime/events/batch")
                    .header("x-agents-token", raw_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"events":[event],"journal":{"id":session_id,"seq":1}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()["x-longhouse-journal-receipt"],
            format!("{session_id}:1:applied")
        );
        let marker = tokio::time::timeout(std::time::Duration::from_secs(2), markers.recv())
            .await
            .expect("an accepted canary event publishes a marker")
            .unwrap();
        assert_eq!(marker.session_id, session_id);
        assert_eq!(marker.canary_seq, 7);
        assert_eq!(marker.canary_emitted_at_ms, emitted.timestamp_millis());

        tenant.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn runtime_events_publish_live_preview_and_persist_workspace_projection() {
        use crate::routes_auth::sha256_hex;
        use std::time::Duration;

        let (tenant, tmp) = setup_hardening_tenant(false).await;
        let state = tenant.app_state();
        let u1 = state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({
                    "email": "preview1@example.com",
                    "provider": "local",
                    "provider_user_id": "preview-1",
                }),
            )
            .await
            .unwrap();
        let owner1_id = u1["user"]["id"].as_i64().unwrap();
        let raw_token = "zdt_preview_test_token_owner1_maca_0123456789";
        state
            .catalog
            .call(
                "auth.device.create.v2",
                json!({
                    "owner_id": owner1_id,
                    "token_id": Uuid::new_v4().hyphenated().to_string(),
                    "device_id": "mac-a",
                    "token_hash": sha256_hex(raw_token),
                }),
            )
            .await
            .unwrap();

        let session_id = Uuid::new_v4().hyphenated().to_string();
        {
            let conn = rusqlite::Connection::open(tmp.join("longhouse.db")).unwrap();
            let now = chrono::Utc::now()
                .format("%Y-%m-%d %H:%M:%S.000000")
                .to_string();
            let thread_id = Uuid::new_v4().hyphenated().to_string();
            let run_id = Uuid::new_v4().hyphenated().to_string();
            conn.execute(
                "INSERT INTO sessions \
                 (session_id, tenant_id, owner_id, provider, machine_id, environment, project, cwd, \
                  render_state, user_messages, started_at, last_activity_at, commit_seq, created_at, updated_at) \
                 VALUES (?1, 'default', ?2, 'codex', 'mac-a', 'production', 'preview', '/work/repo', 'ready', 1, ?3, ?3, 1, ?3, ?3)",
                rusqlite::params![session_id, owner1_id.to_string(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_session_catalog \
                 (session_id, provider, environment, device_id, project, cwd, primary_thread_id, origin_kind, \
                  user_messages, started_at, updated_at, last_activity_at, user_hidden_from_timeline) \
                 VALUES (?1, 'codex', 'production', 'mac-a', 'preview', '/work/repo', ?2, 'managed', 1, ?3, ?3, ?3, 0)",
                rusqlite::params![session_id, thread_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_timeline_cards \
                 (session_id, provider, environment, device_id, project, cwd, parser_revision, \
                  user_messages, started_at, last_activity_at, updated_at) \
                 VALUES (?1, 'codex', 'production', 'mac-a', 'preview', '/work/repo', 'v1', 1, ?2, ?2, ?2)",
                rusqlite::params![session_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_sessions \
                 (session_id, owner_id, provider, device_id, state, started_at, last_seen_at, updated_at) \
                 VALUES (?1, ?2, 'codex', 'mac-a', 'running', ?3, ?3, ?3)",
                rusqlite::params![session_id, owner1_id.to_string(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_session_threads \
                 (id, session_id, provider, device_id, cwd, is_primary, created_at, updated_at) \
                 VALUES (?1, ?2, 'codex', 'mac-a', '/work/repo', 1, ?3, ?3)",
                rusqlite::params![thread_id, session_id, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO live_session_runs \
                 (id, thread_id, provider, host_id, cwd, launch_origin, started_at) \
                 VALUES (?1, ?2, 'codex', 'mac-a', '/work/repo', 'managed', ?3)",
                rusqlite::params![run_id, thread_id, now],
            )
            .unwrap();
        }

        let mut preview_rx = state.preview_hub.subscribe();
        let app = build_router(state.clone(), false);
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("POST")
                    .uri("/api/agents/runtime/events/batch")
                    .header("x-agents-token", raw_token)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "events": [{
                                "runtime_key": format!("codex:{session_id}"),
                                "session_id": session_id,
                                "kind": "progress_signal",
                                "provider": "codex",
                                "device_id": "mac-a",
                                "source": "codex_bridge_live",
                                "payload": {
                                    "progress_kind": "bridge_live_transcript_delta",
                                    "live_text": "Hello from Rust preview",
                                    "seq": 1,
                                },
                                "dedupe_key": "preview-test-1",
                                "occurred_at": chrono::Utc::now().to_rfc3339(),
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let ev = tokio::time::timeout(Duration::from_secs(2), preview_rx.recv())
            .await
            .expect("preview broadcast timed out")
            .expect("preview broadcast channel closed");
        assert_eq!(ev.session_id, session_id);
        assert_eq!(ev.owner_id, owner1_id);
        assert_eq!(
            ev.transcript_preview["text"],
            json!("Hello from Rust preview")
        );
        assert_eq!(ev.transcript_preview["kind"], json!("reply"));

        let workspace_resp = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .method("GET")
                    .uri(format!("/api/agents/sessions/{session_id}/workspace"))
                    .header("x-agents-token", raw_token)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(workspace_resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(workspace_resp.into_body(), 256 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            body["session"]["transcript_preview"]["text"],
            json!("Hello from Rust preview")
        );
        assert_eq!(
            body["session"]["transcript_preview"]["kind"],
            json!("reply")
        );

        tenant.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn no_write_is_taken_from_another_site() {
        for auth_disabled in [false, true] {
            let (tenant, _tmp) = setup_hardening_tenant(true).await;
            let mut state = tenant.app_state();
            state.auth.auth_disabled = auth_disabled;
            let app = build_router(state, false);
            let send = |method: String, path: String, headers: &[(&'static str, &'static str)]| {
                let mut request = HttpRequest::builder()
                    .method(method.as_str())
                    .uri(path.replace(['{', '}'], ""))
                    .header("host", "tenant.example.com")
                    .header(header::CONTENT_TYPE, "text/plain");
                for (name, value) in headers {
                    request = request.header(*name, *value);
                }
                let app = app.clone();
                async move {
                    let response = app
                        .oneshot(request.body(Body::empty()).unwrap())
                        .await
                        .unwrap();
                    let status = response.status();
                    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                        .await
                        .unwrap();
                    status == StatusCode::FORBIDDEN
                        && String::from_utf8_lossy(&body).contains("cross-origin request rejected")
                }
            };
            for route in crate::route_inventory::native_rust_routes().all_routes() {
                if matches!(route.method.as_str(), "GET" | "HEAD" | "WS") {
                    continue;
                }
                let name = format!("{} {}", route.method, route.path);
                for foreign in [
                    [
                        ("origin", "https://evil.example.org"),
                        ("sec-fetch-site", "cross-site"),
                    ],
                    [
                        ("origin", "https://sibling.example.com"),
                        ("sec-fetch-site", "same-site"),
                    ],
                    [("origin", "null"), ("sec-fetch-mode", "no-cors")],
                ] {
                    let refused = send(route.method.clone(), route.path.clone(), &foreign).await;
                    assert!(refused, "{name} took a write from {foreign:?}");
                }
                let own = [
                    ("origin", "http://tenant.example.com"),
                    ("sec-fetch-site", "same-origin"),
                ];
                assert!(
                    !send(route.method.clone(), route.path.clone(), &own).await,
                    "{name}"
                );
                assert!(
                    !send(route.method, route.path, &[]).await,
                    "{name} needs no Origin"
                );
            }
        }
    }

    /// State-changing routes that send no machine a command and start no turn, so
    /// `MachineScope` does not apply. Every other route in the inventory must refuse another
    /// machine's device token, so a new route is refused or gets a line here saying why not.
    const NEVER_REACHES_A_MACHINE: &[&str] = &[
        // Sign-in, the owner's profile and settings, and tokens (owner-only or self only).
        "/api/auth/",
        "/api/devices/",
        "/api/agents/device-token",
        "/api/users/me",
        "/api/users/me/",
        "/api/user-data/",
        "/api/timeline/model-preferences",
        "/api/reports",
        // Its own credential: the control plane's key.
        "/api/internal/",
        // Measurements.
        "/api/telemetry/",
        "/api/ops/",
        // What a machine reports about itself.
        "/api/agents/heartbeat",
        "/api/agents/machine-presence",
        "/api/agents/machine-sleeps",
        "/api/agents/presence",
        "/api/agents/runtime/events/batch",
        "/api/agents/storage/v2/",
        "/api/agents/preview-streams/",
        "/api/agents/sessions/{session_id}/launch-outcome",
        "/api/agents/sessions/{session_id}/coordination-token",
        "/api/sessions/managed-local/this-device",
        // A session's hook token, not a device token.
        "/api/agents/permission-requests",
        "/api/agents/permission-requests/",
        // Peer messages have their own reach: the same machine or the same project.
        "/api/agents/directed-inputs",
        "/api/agents/directed-inputs/",
        // Labels and the next turn's model on the owner's own session.
        "/api/agents/sessions/{session_id}/config",
        "/api/timeline/sessions/{session_id}/config",
        "/api/agents/sessions/{session_id}/preferences",
        "/api/timeline/sessions/{session_id}/preferences",
        // Reads the transcript, as the GET projection route does; the body names held rows.
        "/api/agents/sessions/{session_id}/transcript",
        "/api/timeline/sessions/{session_id}/transcript",
        // Answers with a command for a person to run.
        "/api/agents/sessions/{session_id}/resume-intent",
        "/api/timeline/sessions/{session_id}/resume-intent",
    ];

    #[tokio::test]
    async fn a_device_token_never_acts_on_another_machine() {
        let (tenant, _tmp) = setup_hardening_tenant(true).await;
        let state = tenant.app_state();
        let user = state
            .catalog
            .call(
                "auth.single_tenant.ensure.v2",
                json!({
                    "email": "owner1@example.com",
                    "provider": "local",
                    "provider_user_id": "owner-1",
                }),
            )
            .await
            .unwrap();
        let owner_id = user["user"]["id"].as_i64().unwrap();
        let catalog = state.catalog.clone();
        // Some routes revoke the token that calls them, so every request gets its own.
        let mint = |device: &'static str| {
            let catalog = catalog.clone();
            async move {
                let token = format!("zdt_{}", Uuid::new_v4().simple());
                catalog
                    .call(
                        "auth.device.create.v2",
                        json!({
                            "owner_id": owner_id,
                            "token_id": Uuid::new_v4().hyphenated().to_string(),
                            "device_id": device,
                            "token_hash": sha256_hex(&token),
                        }),
                    )
                    .await
                    .unwrap();
                token
            }
        };
        // Both machines are online and able, so a refusal can only come from the rule.
        let supports = [
            "claude.turn_start",
            "claude.turn_interrupt",
            "claude.sign_in",
            "archive.backlog_control",
            "archive.backlog_control.v2",
        ];
        let registry = state.control_registry.clone();
        let _a = registry
            .connect_fake_machine(owner_id, "mac-a", &supports)
            .await;
        let commands_to_b = registry
            .connect_fake_machine(owner_id, "mac-b", &supports)
            .await;
        let app = build_router(state, false);

        let send = |method: String, uri: String, token: String, body: Value| {
            let app = app.clone();
            // A string is a ready multipart body; anything else is JSON.
            let (content_type, body) = match body {
                Value::String(form) => ("multipart/form-data; boundary=b", form),
                json => ("application/json", json.to_string()),
            };
            async move {
                let response = app
                    .oneshot(
                        HttpRequest::builder()
                            .method(method.as_str())
                            .uri(uri)
                            .header("authorization", format!("Bearer {token}"))
                            .header("x-agents-token", token)
                            .header(header::CONTENT_TYPE, content_type)
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
                )
            }
        };

        let (status, created) = send(
            "POST".into(),
            "/api/sessions/console".into(),
            mint("mac-b").await,
            json!({"device_id": "mac-b", "provider": "claude", "cwd": "/tmp"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let session_on_b = created["session_id"].as_str().unwrap().to_string();

        // Even on its own machine a device token stays automated on the
        // browser URLs. It cannot reopen Done, send to it, or claim a human
        // sent input just by changing headers or attaching a file.
        let (status, other) = send(
            "POST".into(),
            "/api/sessions/console".into(),
            mint("mac-b").await,
            json!({"device_id": "mac-b", "provider": "claude", "cwd": "/tmp"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{other}");
        let done = other["session_id"].as_str().unwrap();
        let (status, result) = send(
            "PATCH".into(),
            format!("/api/agents/sessions/{done}/preferences"),
            mint("mac-b").await,
            json!({"done": true}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{result}");
        for namespace in ["timeline", "agents"] {
            let (status, result) = send(
                "PATCH".into(),
                format!("/api/{namespace}/sessions/{done}/preferences"),
                mint("mac-b").await,
                json!({"done": false}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{namespace} {result}");
        }
        for (endpoint, body) in [
            ("input", json!({"text": "test", "client_request_id": "device-json"})),
            ("inputs-multipart", Value::String(
                "--b\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\ntest\r\n\
                 --b\r\nContent-Disposition: form-data; name=\"client_request_id\"\r\n\r\ndevice-file\r\n\
                 --b\r\nContent-Disposition: form-data; name=\"attachments\"; filename=\"a.gif\"\r\n\
                 Content-Type: image/gif\r\n\r\nGIF89a\r\n--b--\r\n".into())),
            ("send-live", json!({"message": "test"})),
        ] {
            let (status, result) = send(
                "POST".into(),
                format!("/api/sessions/{done}/{endpoint}"),
                mint("mac-b").await,
                body,
            ).await;
            assert_eq!(status, StatusCode::CONFLICT, "{endpoint} {result}");
            assert_eq!(result["detail"]["code"], "session_done", "{endpoint} {result}");
        }
        assert!(commands_to_b.lock().unwrap().is_empty());

        // A turn is running on mac-b, so there is something to interrupt.
        let start_turn = send(
            "POST".into(),
            format!("/api/agents/sessions/{session_on_b}/turns"),
            mint("mac-b").await,
            json!({"message": "hi", "client_request_id": "running"}),
        );
        tokio::spawn(start_turn);
        for _ in 0..500 {
            if !commands_to_b.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(commands_to_b.lock().unwrap().drain(..).count(), 1);

        // One body with every field the machine routes parse, aimed at mac-b.
        let body = json!({
            "device_id": "mac-b", "target_device_id": "mac-b", "provider": "claude",
            "cwd": "/tmp", "target_cwd": "/tmp", "path": "/tmp/a.txt", "message": "hi",
            "text": "hi", "model": "m", "code": "c", "mode": "paused", "lease_seconds": 60,
            "client_request_id": "r1", "session_id": session_on_b, "answer": "yes",
            "decision": "allow",
        });
        let mut unguarded = Vec::new();
        for route in crate::route_inventory::native_rust_routes().all_routes() {
            if matches!(route.method.as_str(), "GET" | "HEAD" | "WS") {
                continue;
            }
            let name = format!("{} {}", route.method, route.path);
            let uri = route
                .path
                .split('/')
                .map(|part| match part {
                    "{session_id}" => session_on_b.clone(),
                    "{device_id}" => "mac-b".to_string(),
                    "{provider}" => "claude".to_string(),
                    p if p.starts_with('{') => Uuid::nil().hyphenated().to_string(),
                    p => p.to_string(),
                })
                .collect::<Vec<_>>()
                .join("/");
            let body = match route.path.as_str() {
                p if p.ends_with("/archive-backlog/control") => {
                    json!({"mode": "paused", "lease_seconds": 60})
                }
                p if p.ends_with("/inputs-multipart") => Value::String(
                    ["text", "client_request_id"]
                        .map(|f| {
                            format!("--b\r\nContent-Disposition: form-data; name=\"{f}\"\r\n\r\nhi\r\n")
                        })
                        .concat()
                        + "--b\r\nContent-Disposition: form-data; name=\"attachments\"; filename=\"a.gif\"\r\n\
                           Content-Type: image/gif\r\n\r\nGIF89a\r\n--b--\r\n",
                ),
                _ => body.clone(),
            };
            let (status, reply) = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                send(route.method.clone(), uri, mint("mac-a").await, body),
            )
            .await
            .unwrap_or((StatusCode::REQUEST_TIMEOUT, json!("no answer")));
            let refused = matches!(
                reply["detail"]["code"].as_str(),
                Some("device_token_wrong_machine" | "device_token_not_allowed")
            );
            let exempt = NEVER_REACHES_A_MACHINE
                .iter()
                .any(|p| route.path == *p || (p.ends_with('/') && route.path.starts_with(p)));
            if !refused && !exempt {
                unguarded.push(format!("{name}: {status} {reply}"));
            }
        }
        assert!(unguarded.is_empty(), "{}", unguarded.join("\n"));
        let commands = commands_to_b.lock().unwrap();
        assert!(commands.is_empty(), "mac-b was sent {commands:?}");
    }
}
