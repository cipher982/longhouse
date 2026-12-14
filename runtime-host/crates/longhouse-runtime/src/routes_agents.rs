//! Phase 3b in-process HTTP route handlers for `longhouse-runtime`:
//! - `POST /api/agents/runtime/events/batch` (device-token authenticated, rate-limited, 0 UDS hops)
//! - `GET  /api/agents/sessions/{session_id}/subagents` (exact `SessionSubagentsResponse` + 404/422)
//! - `GET  /api/agents/search/coverage` (in-process `longhouse-searchd`)

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::{proxy_fallback, AppState};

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

pub async fn runtime_events_batch_handler(State(state): State<AppState>, req: Request) -> Response {
    // In strangler mode (upstream present), Python still owns live SSE/WS pubsub and
    // MachineControlChannelRegistry dispatch for `console_next_turns`; delegate there
    // until Phase 3d ports the control channel into longhouse-runtime.
    if state.upstream.is_some() {
        return proxy_fallback(State(state), req).await;
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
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
    let body_bytes = match axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({"detail": {"code": "runtime_batch_too_large", "message": "Runtime event batch exceeds 16 MiB limit"}})),
            )
                .into_response();
        }
    };
    let payload: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": {"code": "invalid_runtime_batch", "message": format!("invalid JSON: {err}")}})),
            )
                .into_response();
        }
    };
    let Some(events_arr) = payload.get("events").and_then(Value::as_array) else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": {"code": "invalid_runtime_batch", "message": "events must be a non-empty list"}})),
        )
            .into_response();
    };
    if events_arr.is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": {"code": "invalid_runtime_batch", "message": "events must contain at least 1 item"}})),
        )
            .into_response();
    }
    if let Some(ref th) = principal.token_hash {
        let lifecycle = events_arr.iter().any(|ev| {
            ev.get("kind")
                .and_then(Value::as_str)
                .is_some_and(is_lifecycle_kind)
        });
        let lane = if lifecycle { "lifecycle" } else { "ingest" };
        let rate_key = format!("tok:{th}:{lane}");
        if let Err(retry_after) = state.rate_limiter.check(&rate_key).await {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [("Retry-After", retry_after.to_string())],
                Json(json!({"detail": "Rate limit exceeded for agents API token."})),
            )
                .into_response();
        }
    }
    match state
        .catalog
        .call("session.runtime.apply.v2", payload)
        .await
    {
        Ok(val) => {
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
            let mut resp = (
                StatusCode::OK,
                Json(json!({
                    "accepted": accepted,
                    "duplicates": duplicates,
                    "updated_runtime_keys": updated_keys,
                    "ignored": ignored,
                })),
            )
                .into_response();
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
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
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
        return proxy_fallback(State(state), req).await;
    }
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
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
            Json(json!({"detail": {"code": "search_unavailable", "message": err}})),
        )
            .into_response(),
    }
}
