//! Phase 3c in-process read HTTP route handlers for `longhouse-runtime`:
//! - `GET /api/timeline/filters`
//! - `GET /api/timeline/sessions/summary`
//! - `GET /api/agents/machines/{device_id}/workspaces`
//! - `GET /api/timeline/machines/{device_id}/workspaces`
//! - `GET /api/agents/sessions/archive-manifest`
//! - `GET /api/agents/sessions/{session_id}/turn-index`
//! - `GET /api/timeline/sessions/{session_id}/turn-index`

use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use longhouse_catalog_core::turn_index::{
    build_turns, infers_branches_from_parent_links, primary_source, rank_timeline_filters,
};
use longhouse_core::state_projector::project_catalog_session_facts;

use crate::agent_auth::{resolve_device_token_raw, verify_agents_caller, AgentAuthError};
use crate::auth::{authenticate_headers, AuthOutcome};
use crate::{proxy_fallback, AppState};

enum BrowserAuthResult {
    Owner(i64),
    DelegateToUpstream,
    Http(StatusCode, Value),
}

async fn authorize_browser(headers: &axum::http::HeaderMap, state: &AppState) -> BrowserAuthResult {
    match authenticate_headers(headers, &state.auth) {
        AuthOutcome::Authenticated { owner_id } => BrowserAuthResult::Owner(owner_id),
        AuthOutcome::DeviceToken(raw_token) => {
            match resolve_device_token_raw(&raw_token, state).await {
                Ok(principal) => BrowserAuthResult::Owner(principal.owner_id),
                Err((code, body)) => BrowserAuthResult::Http(code, body),
            }
        }
        AuthOutcome::DelegateToUpstream => {
            if state.upstream.is_some() {
                BrowserAuthResult::DelegateToUpstream
            } else {
                BrowserAuthResult::Http(
                    StatusCode::UNAUTHORIZED,
                    json!({"detail": "Browser session authentication required"}),
                )
            }
        }
        AuthOutcome::Unauthorized(reason) => BrowserAuthResult::Http(
            StatusCode::UNAUTHORIZED,
            json!({"detail": format!("Unauthorized: {reason}")}),
        ),
    }
}

#[derive(Debug, Deserialize)]
pub struct FiltersQuery {
    pub days_back: Option<i64>,
    pub include_hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct WorkspacesQuery {
    pub limit: Option<i64>,
    pub days_back: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ArchiveManifestQuery {
    pub include_test: Option<bool>,
    pub hide_autonomous: Option<bool>,
    pub include_automation: Option<bool>,
    pub days_back: Option<i64>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct TurnIndexQuery {
    pub branch_mode: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct SessionsSummaryQuery {
    pub project: Option<String>,
    pub provider: Option<String>,
    pub environment: Option<String>,
    pub include_test: Option<bool>,
    pub device_id: Option<String>,
    pub days_back: Option<i64>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub hide_autonomous: Option<bool>,
    pub include_automation: Option<bool>,
}

pub async fn timeline_filters_handler(
    State(state): State<AppState>,
    Query(query): Query<FiltersQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };
    let days_back = query
        .days_back
        .unwrap_or_else(crate::default_list_days_back);
    if !(1..=3650).contains(&days_back) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "days_back must be between 1 and 3650"})),
        )
            .into_response();
    }
    let include_hidden = query.include_hidden.unwrap_or(false);

    let mut all_rows: Vec<Value> = Vec::new();
    for offset in [0_i64, 100, 200] {
        let rpc_params = json!({
            "project": Value::Null,
            "provider": Value::Null,
            "environment": Value::Null,
            "include_test": include_hidden,
            "hide_autonomous": !include_hidden,
            "include_automation": include_hidden,
            "include_hidden": include_hidden,
            "device_id": Value::Null,
            "days_back": days_back,
            "limit": 100,
            "offset": offset,
            "owner_id": owner_id,
            "include_state_heads": true,
        });
        let snapshot = match state
            .catalog
            .call("session.timeline.list.v2", rpc_params)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"detail": format!("catalogd filters read failed: {err}")})),
                )
                    .into_response();
            }
        };
        let total = snapshot.get("total").and_then(Value::as_i64).unwrap_or(0);
        let page_rows = snapshot
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = page_rows.len() as i64;
        all_rows.extend(page_rows);
        if count == 0 || offset + count >= total {
            break;
        }
    }

    let payload = rank_timeline_filters(&all_rows);
    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    resp
}

async fn workspaces_impl(
    state: AppState,
    owner_id: i64,
    device_id: String,
    query: WorkspacesQuery,
) -> Response {
    let limit = query.limit.unwrap_or(12);
    if !(1..=50).contains(&limit) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be between 1 and 50"})),
        )
            .into_response();
    }
    let days_back = query.days_back.unwrap_or(180);
    if !(1..=180).contains(&days_back) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "days_back must be between 1 and 180"})),
        )
            .into_response();
    }
    match state
        .catalog
        .call(
            "machine.workspace.list.v2",
            json!({
                "owner_id": owner_id,
                "device_id": device_id,
                "limit": limit,
                "days_back": days_back,
            }),
        )
        .await
    {
        Ok(val) => {
            let workspaces = val.get("workspaces").cloned().unwrap_or_else(|| json!([]));
            (
                StatusCode::OK,
                Json(json!({
                    "device_id": device_id,
                    "workspaces": workspaces,
                })),
            )
                .into_response()
        }
        Err(err) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": format!("catalogd workspaces read failed: {err}")})),
        )
            .into_response(),
    }
}

pub async fn agents_machine_workspaces_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Query(query): Query<WorkspacesQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    workspaces_impl(state, principal.owner_id, device_id, query).await
}

pub async fn timeline_machine_workspaces_handler(
    State(state): State<AppState>,
    Path(device_id): Path<String>,
    Query(query): Query<WorkspacesQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };
    workspaces_impl(state, owner_id, device_id, query).await
}

pub async fn archive_manifest_handler(
    State(state): State<AppState>,
    Query(query): Query<ArchiveManifestQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let days_back = query.days_back.unwrap_or(90);
    if !(1..=3650).contains(&days_back) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "days_back must be between 1 and 3650"})),
        )
            .into_response();
    }
    let limit = query.limit.unwrap_or(100);
    if !(1..=200).contains(&limit) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be between 1 and 200"})),
        )
            .into_response();
    }
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "offset must be >= 0"})),
        )
            .into_response();
    }
    let snapshot = match state
        .catalog
        .call(
            "session.timeline.list.v2",
            json!({
                "project": Value::Null,
                "provider": Value::Null,
                "environment": Value::Null,
                "include_test": query.include_test.unwrap_or(false),
                "hide_autonomous": query.hide_autonomous.unwrap_or(false),
                "include_automation": query.include_automation.unwrap_or(false),
                "device_id": Value::Null,
                "days_back": days_back,
                "limit": limit,
                "offset": offset,
                "owner_id": principal.owner_id,
                "include_state_heads": true,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": format!("catalogd archive manifest read failed: {err}")})),
            )
                .into_response();
        }
    };
    let Some(observed_at) = snapshot
        .get("observed_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Failed to list archive manifest"})),
        )
            .into_response();
    };
    let Some(rows) = snapshot.get("rows").and_then(Value::as_array) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "Failed to list archive manifest"})),
        )
            .into_response();
    };
    let commit_seq = snapshot
        .get("commit_seq")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(cat) = row.pointer("/facts/catalog").filter(|v| v.is_object()) else {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"detail": "Failed to list archive manifest"})),
            )
                .into_response();
        };
        let proj = project_catalog_session_facts(row, commit_seq, observed_at);
        let started_at = cat
            .get("started_at")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String(observed_at.to_string()));
        sessions.push(json!({
            "id": cat.get("session_id").and_then(Value::as_str).unwrap_or(""),
            "started_at": started_at,
            "last_activity_at": proj.last_activity_at,
            "transcript_revision": cat.get("transcript_revision").and_then(Value::as_i64).unwrap_or(0),
            "provider": cat.get("provider"),
            "project": cat.get("project"),
            "is_sidechain": cat.get("is_sidechain").and_then(Value::as_bool).unwrap_or(false),
        }));
    }
    let total = snapshot.get("total").and_then(Value::as_i64).unwrap_or(0);
    (
        StatusCode::OK,
        Json(json!({
            "sessions": sessions,
            "total": total,
        })),
    )
        .into_response()
}

async fn turn_index_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: TurnIndexQuery,
    req: Request,
) -> Response {
    if !longhouse_catalog_core::validation::is_canonical_uuid(&session_id) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "session_id must be a valid UUID"})),
        )
            .into_response();
    }
    let limit = query.limit.unwrap_or(500);
    if !(1..=5000).contains(&limit) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be from 1 through 5000"})),
        )
            .into_response();
    }
    let branch_mode = query.branch_mode.unwrap_or_else(|| "head".to_string());
    if branch_mode != "head" && branch_mode != "all" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "branch_mode must be one of: head, all"})),
        )
            .into_response();
    }

    let requested_id = session_id.clone();
    let mut effective_id = session_id;
    let mut index = match state
        .catalog
        .call(
            "storage.session.turn_index.v2",
            json!({"session_id": effective_id, "owner_id": owner_id.to_string()}),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "The session catalog is unavailable."})),
            )
                .into_response();
        }
    };

    let mut found = index.get("found").and_then(Value::as_bool) == Some(true);
    let mut retired = index.get("retired").and_then(Value::as_bool) == Some(true);
    if !found || retired {
        if let Ok(alias) = state
            .catalog
            .call(
                "session.alias.resolve.v2",
                json!({"provider_session_id": effective_id, "owner_id": owner_id}),
            )
            .await
        {
            if alias.get("found").and_then(Value::as_bool) == Some(true) {
                if let Some(resolved) = alias.get("session_id").and_then(Value::as_str) {
                    if resolved != effective_id {
                        effective_id = resolved.to_string();
                        if let Ok(next_idx) = state
                            .catalog
                            .call(
                                "storage.session.turn_index.v2",
                                json!({"session_id": effective_id, "owner_id": owner_id.to_string()}),
                            )
                            .await
                        {
                            index = next_idx;
                            found = index.get("found").and_then(Value::as_bool) == Some(true);
                            retired = index.get("retired").and_then(Value::as_bool) == Some(true);
                        }
                    }
                }
            }
        }
    }

    let focus_session = state
        .catalog
        .call(
            "session.timeline.get.v2",
            json!({
                "session_id": effective_id,
                "owner_id": owner_id,
                "include_state_heads": true,
            }),
        )
        .await
        .ok()
        .filter(|v| v.get("found").and_then(Value::as_bool) == Some(true));

    // Multi-segment continuation sessions require stitching ancestor segments.
    let is_continuation = focus_session
        .as_ref()
        .and_then(|v| v.pointer("/row/facts/catalog/continued_from_session_id"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if is_continuation {
        if state.upstream.is_some() {
            return proxy_fallback(State(state), req).await;
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(
                json!({"detail": "Multi-segment continuation turn index requires upstream decode"}),
            ),
        )
            .into_response();
    }

    if !found || retired {
        // Check if this is an empty Console session (present in live catalog, no transcript rows yet).
        let deleted = index.get("deleted").and_then(Value::as_bool) == Some(true);
        if !retired && !deleted && focus_session.is_some() {
            return (
                StatusCode::OK,
                Json(json!({
                    "session_id": effective_id,
                    "generation_id": Value::Null,
                    "branch_mode": branch_mode,
                    "total_turns": 0,
                    "turns": [],
                    "objects_indexed": 0,
                    "objects_decoded": 0,
                })),
            )
                .into_response();
        }
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Session {requested_id} not found")})),
        )
            .into_response();
    }

    let objects = index
        .get("objects")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_pending = objects
        .iter()
        .any(|o| o.get("user_turns").map(Value::is_null).unwrap_or(true));
    if has_pending {
        if state.upstream.is_some() {
            return proxy_fallback(State(state), req).await;
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Turn index objects are awaiting semantic decode"})),
        )
            .into_response();
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut objects_indexed: usize = 0;
    for obj in &objects {
        if let Some(arr) = obj.get("user_turns").and_then(Value::as_array) {
            objects_indexed += 1;
            entries.extend(arr.iter().cloned());
        }
    }
    let infer_parent_branches = objects
        .iter()
        .any(|o| infers_branches_from_parent_links(o.get("provider").and_then(Value::as_str)));
    let primary = index.get("first_order_key").and_then(primary_source);
    let turns = build_turns(
        &entries,
        infer_parent_branches,
        &branch_mode,
        primary.as_ref(),
    );
    let total_turns = turns.len();
    let slice_start = total_turns.saturating_sub(limit as usize);
    let generation_id = index
        .get("generation_id")
        .filter(|v| !v.is_null())
        .map(|v| {
            v.as_str()
                .map(String::from)
                .unwrap_or_else(|| v.to_string())
        });

    (
        StatusCode::OK,
        Json(json!({
            "session_id": effective_id,
            "generation_id": generation_id,
            "branch_mode": branch_mode,
            "total_turns": total_turns,
            "turns": &turns[slice_start..],
            "objects_indexed": objects_indexed,
            "objects_decoded": 0,
        })),
    )
        .into_response()
}

pub async fn agents_turn_index_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<TurnIndexQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::DelegateToUpstream) => return proxy_fallback(State(state), req).await,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    turn_index_impl(state, principal.owner_id, session_id, query, req).await
}

pub async fn timeline_turn_index_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<TurnIndexQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };
    turn_index_impl(state, owner_id, session_id, query, req).await
}

fn duration_minutes(
    started: Option<&str>,
    ended: Option<&str>,
    last_activity: Option<&str>,
) -> i64 {
    let parse = |s: &str| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&Utc))
    };
    let Some(start_dt) = started.and_then(parse) else {
        return 0;
    };
    let end_dt = ended
        .and_then(parse)
        .or_else(|| last_activity.and_then(parse))
        .unwrap_or(start_dt);
    let secs = (end_dt - start_dt).num_seconds();
    (secs / 60).max(0)
}

pub async fn timeline_sessions_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<SessionsSummaryQuery>,
    req: Request,
) -> Response {
    if query.query.as_deref().is_some_and(|q| !q.trim().is_empty()) {
        if state.upstream.is_some() {
            return proxy_fallback(State(state), req).await;
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "Timeline summary search query requires search backend"})),
        )
            .into_response();
    }
    let owner_id = match authorize_browser(req.headers(), &state).await {
        BrowserAuthResult::Owner(id) => id,
        BrowserAuthResult::DelegateToUpstream => return proxy_fallback(State(state), req).await,
        BrowserAuthResult::Http(code, body) => return (code, Json(body)).into_response(),
    };
    let days_back = query
        .days_back
        .unwrap_or_else(crate::default_list_days_back);
    if !(1..=3650).contains(&days_back) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "days_back must be between 1 and 3650"})),
        )
            .into_response();
    }
    let raw_limit = query.limit.unwrap_or(20);
    if raw_limit < 1 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "limit must be >= 1"})),
        )
            .into_response();
    }
    let effective_limit = raw_limit.min(100);
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": "offset must be >= 0"})),
        )
            .into_response();
    }
    let snapshot = match state
        .catalog
        .call(
            "session.timeline.list.v2",
            json!({
                "project": query.project,
                "provider": query.provider,
                "environment": query.environment,
                "include_test": query.include_test.unwrap_or(false),
                "hide_autonomous": query.hide_autonomous.unwrap_or(true),
                "include_automation": query.include_automation.unwrap_or(false),
                "device_id": query.device_id,
                "days_back": days_back,
                "limit": effective_limit,
                "offset": offset,
                "owner_id": owner_id,
                "include_state_heads": true,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": format!("catalogd summary read failed: {err}")})),
            )
                .into_response();
        }
    };
    let commit_seq = snapshot
        .get("commit_seq")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let observed_at = snapshot
        .get("observed_at")
        .and_then(Value::as_str)
        .map(String::from)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let empty = Vec::new();
    let rows = snapshot
        .get("rows")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let mut summaries = Vec::with_capacity(rows.len());
    for row in rows {
        let proj = project_catalog_session_facts(row, commit_seq, &observed_at);
        let cat = row.pointer("/facts/catalog");
        let card = row.pointer("/facts/card");
        let started_at = cat
            .and_then(|c| c.get("started_at"))
            .and_then(Value::as_str);
        let ended_at = cat.and_then(|c| c.get("ended_at")).and_then(Value::as_str);
        let last_activity_at = proj.last_activity_at.as_deref();
        let last_ai_message = card
            .and_then(|c| c.pointer("/transcript_preview/text"))
            .or_else(|| cat.and_then(|c| c.pointer("/transcript_preview/text")))
            .cloned()
            .unwrap_or(Value::Null);
        summaries.push(json!({
            "id": cat.and_then(|c| c.get("session_id")).and_then(Value::as_str).unwrap_or(""),
            "project": cat.and_then(|c| c.get("project")),
            "provider": cat.and_then(|c| c.get("provider")),
            "cwd": cat.and_then(|c| c.get("cwd")),
            "git_branch": cat.and_then(|c| c.get("git_branch")),
            "started_at": started_at,
            "ended_at": ended_at,
            "duration_minutes": duration_minutes(started_at, ended_at, last_activity_at),
            "turn_count": card.and_then(|c| c.get("user_messages")).or_else(|| cat.and_then(|c| c.get("user_messages"))).and_then(Value::as_i64).unwrap_or(0),
            "last_user_message": card.and_then(|c| c.get("first_user_message_preview")).or_else(|| cat.and_then(|c| c.get("first_user_message_preview"))).cloned().unwrap_or(Value::Null),
            "last_ai_message": last_ai_message,
        }));
    }
    let total = snapshot.get("total").and_then(Value::as_i64).unwrap_or(0);
    let mut resp = (
        StatusCode::OK,
        Json(json!({
            "sessions": summaries,
            "total": total,
        })),
    )
        .into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-limit-cap"),
        HeaderValue::from_static("100"),
    );
    resp
}
