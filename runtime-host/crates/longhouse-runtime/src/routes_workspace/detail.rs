//! Session detail, workspace, projection, events, event bodies, mobile/agent tail,
//! thread/subagents, export/archive, raw objects, state diagnostics, preview,
//! file sandbox, and session metadata mutation handlers.

use std::collections::HashSet;

use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::Utc;
use longhouse_core::state_contract::{
    SessionStateFacts, PRESENTATION_POLICY_VERSION, STATE_CONTRACT_VERSION,
};
use longhouse_core::state_projector::{format_utc, parse_dt};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError};
use crate::http_util::{bool_field, i64_field, json_err, str_field};
use crate::transcript_render::{
    build_projection_value, cut_page_items, decode_raw_export_cursor_token,
    encode_jsonl_b64_gzip, format_transcript_json_export, format_transcript_markdown,
    input_anchor_requests, input_rows, is_lower_sha256, lite_workspace, project_goal,
    project_last_turn, project_page_items, project_recap, project_turn_ends_by_event,
    raw_export_cursor_token, read_raw_object, read_verified_compressed, served_event_id,
    splice_input_rows, strip_noise, InputRow, ObjectReadError, RawExportCursor, RenderPageResult,
    DETAIL_LITE,
};
use crate::AppState;

use super::machines::is_known_effort;
use super::prepared_page::PageRequest;
use super::projection::{
    attach_session_headers, build_machine_session_response, build_session_response_json,
    build_workspace_revision, cursor_run_ended, workspace_transcript_revision, load_machine_sleeps, load_session_hud_extras,
    input_origins_unavailable, input_receipts_unavailable, load_session_input_receipts,
    load_session_input_receipts_at,
    project_session_hud_json,
    resolve_live_session,
};
use super::render_cache::{
    read_storage_v2_event_bodies, read_storage_v2_events_page,
    read_storage_v2_events_page_with_inputs, resolve_objects_root,
};
use super::{
    authorize_browser, extract_repeated_query_param, normalize_iso_dt, parse_anchor,
    parse_branch_mode, parse_detail_mode, parse_uuid_or_422, RAW_MANIFEST_PAGE_LIMIT,
};

// ---------------------------------------------------------------------------
// Query Parameter Structs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct WorkspaceQuery {
    pub limit: Option<usize>,
    pub branch_mode: Option<String>,
    pub detail: Option<String>,
    pub anchor: Option<String>,
    pub cursor: Option<String>,
    pub include_projection: Option<bool>,
    /// `rows`: serve Longhouse inputs as transcript rows (`input_rows`).
    pub inputs: Option<String>,
}

/// The input rows a read serves: none unless the client asked for `inputs=rows`.
pub(super) fn requested_input_rows(
    inputs: Option<&str>,
    receipts: &[Value],
) -> Option<Vec<InputRow>> {
    (inputs == Some("rows")).then(|| input_rows(receipts))
}

pub(super) fn insert_machine_change(items: &mut Vec<Value>, facts: &Value) {
    let catalog = &facts["catalog"];
    let Some(request) = catalog["continuation_request_id"].as_str() else {return;};
    let Some(index) = items.iter().position(|item| {
        item.pointer("/event/input_origin/client_request_id").and_then(Value::as_str) == Some(request)
    }) else {return;};
    let lineage = &facts["continuation_lineage"];
    items.insert(index, json!({
        "kind": "seam",
        "session_id": catalog["session_id"],
        "timestamp": items[index]["timestamp"],
        "continued_from_session_id": catalog["continued_from_session_id"],
        "continuation_kind": "continuation",
        "origin_label": lineage["origin_label"],
        "parent_origin_label": lineage["parent_origin_label"],
    }));
}

/// Splice the requested input rows among the loaded rows, in commit order,
/// then cut the page out.
pub(super) fn with_input_rows(
    items: Vec<Value>,
    rows: Option<&[InputRow]>,
    anchors: &[Value],
    session_id: Uuid,
    page: &RenderPageResult,
) -> Vec<Value> {
    let items = match rows {
        Some(rows) => splice_input_rows(
            items,
            rows,
            anchors,
            &session_id.to_string(),
            page.reaches_oldest,
            page.reaches_newest,
        ),
        None => items,
    };
    cut_page_items(items, page)
}

#[derive(Debug, Deserialize)]
pub struct ProjectionQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub branch_mode: Option<String>,
    pub detail: Option<String>,
    pub anchor: Option<String>,
    pub cursor: Option<String>,
    /// `rows`: serve Longhouse inputs as transcript rows (`input_rows`).
    pub inputs: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventsQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub branch_mode: Option<String>,
    pub anchor: Option<String>,
    pub cursor: Option<String>,
    pub roles: Option<String>,
    pub tool_name: Option<String>,
    pub query: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MobileTailQuery {
    pub limit: Option<usize>,
    pub branch_mode: Option<String>,
    pub cursor: Option<String>,
    pub anchor: Option<String>,
    pub detail: Option<String>,
    /// `rows`: serve Longhouse inputs as transcript rows (`input_rows`).
    pub inputs: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AgentTailQuery {
    pub limit: Option<usize>,
    pub roles: Option<String>,
    pub max_content_chars: Option<usize>,
    pub branch_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExportQuery {
    pub branch_mode: Option<String>,
    pub format: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ArchiveBundleQuery {
    pub branch_mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ObjectsManifestQuery {
    pub limit: Option<usize>,
    pub cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PreviewQuery {
    pub last_n: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SubagentsQuery {
    pub limit: Option<i64>,
}

// ---------------------------------------------------------------------------
// 1. Session Detail Routes
// ---------------------------------------------------------------------------

async fn session_detail_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    is_agents_surface: bool,
) -> Response {
    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (storage, provider_facts, _media_refs, sync_warning) =
        load_session_hud_extras(&state, &resolved, owner_id, !is_agents_surface).await;
    let input_receipts = load_session_input_receipts(&state, &resolved, owner_id).await;
    let provider = resolved
        .legacy_facts
        .pointer("/catalog/provider")
        .and_then(Value::as_str);
    let runtime_meta = resolved
        .legacy_facts
        .get("runtime_meta")
        .unwrap_or(&Value::Null);
    let turn_ends = project_turn_ends_by_event(&provider_facts, &[], true, provider);
    let last_turn = project_last_turn(&provider_facts, &turn_ends);
    let recap = project_recap(&provider_facts);
    let goal = project_goal(&provider_facts);
    let hud = project_session_hud_json(
        &provider_facts,
        runtime_meta,
        provider,
        &resolved.session_state.delegation,
    );

    let full = build_session_response_json(
        &resolved,
        storage.as_ref(),
        sync_warning,
        last_turn,
        recap,
        goal,
        &hud,
        input_receipts,
        None,
    );
    let body = if is_agents_surface {
        build_machine_session_response(&full)
    } else {
        full
    };
    let mut resp = (StatusCode::OK, Json(body)).into_response();
    attach_session_headers(&mut resp, &resolved);
    resp
}

pub async fn timeline_session_detail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_detail_impl(state, owner_id, session_id, false).await
}

pub async fn agents_session_detail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_detail_impl(state, principal.owner_id, session_id, true).await
}

// ---------------------------------------------------------------------------
// 2. Workspace Routes
// ---------------------------------------------------------------------------

async fn session_workspace_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: WorkspaceQuery,
) -> Response {
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let branch_mode = match parse_branch_mode(query.branch_mode.as_deref()) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let detail = match parse_detail_mode(query.detail.as_deref()) {
        Ok(d) => d,
        Err(r) => return r,
    };
    let anchor = match parse_anchor(query.anchor.as_deref(), "tail") {
        Ok(a) => a,
        Err(r) => return r,
    };
    let include_projection = query.include_projection.unwrap_or(true);

    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };

    let (storage, provider_facts, media_refs, sync_warning) =
        load_session_hud_extras(&state, &resolved, owner_id, true).await;
    let (input_receipts, inputs_seq) =
        match load_session_input_receipts_at(&state, &resolved, owner_id).await {
            Some(receipts) => receipts,
            None if include_projection && query.inputs.as_deref() == Some("rows") => {
                return input_receipts_unavailable();
            }
            None => (Vec::new(), None),
        };
    let sleeps = load_machine_sleeps(&state, &resolved, owner_id).await;
    let provider = resolved
        .legacy_facts
        .pointer("/catalog/provider")
        .and_then(Value::as_str);
    let closed = resolved.session_state.disposition.state == "closed";
    let machine_name = resolved
        .legacy_facts
        .pointer("/catalog/device_name")
        .or_else(|| resolved.legacy_facts.pointer("/catalog/device_id"))
        .and_then(Value::as_str);
    let root_id = resolved
        .legacy_facts
        .pointer("/catalog/thread_root_session_id")
        .and_then(Value::as_str)
        .unwrap_or(&resolved.effective_session_id);
    let transcript_rev = Some(
        workspace_transcript_revision(&resolved.legacy_facts)
            .unwrap_or(resolved.session_state.transcript.transcript_revision),
    );

    let (projection_json, latest_event_id, control_only, turn_ends) = if include_projection {
        let rows = requested_input_rows(query.inputs.as_deref(), &input_receipts);
        let anchor_requests = rows
            .as_deref()
            .map(input_anchor_requests)
            .unwrap_or_default();
        let loaded = match read_storage_v2_events_page_with_inputs(
            &state,
            effective_uuid,
            owner_id,
            query.cursor.as_deref(),
            &anchor,
            limit,
            &branch_mode,
            &anchor_requests,
        )
        .await
        {
            Ok(l) => l,
            Err(resp) => return resp,
        };
        let Some(origins) = crate::routes_session_chat::input_origins_for_events(
            &state,
            &resolved.effective_session_id,
            owner_id,
            &loaded.page.loaded,
        )
        .await
        else {
            return input_origins_unavailable();
        };
        let (mut items, turn_ends) = project_page_items(
            effective_uuid,
            provider,
            closed,
            cursor_run_ended(&resolved),
            Some(&loaded.page),
            &provider_facts,
            &media_refs,
            &sleeps,
            machine_name,
            &origins,
        );
        insert_machine_change(&mut items, &resolved.legacy_facts);
        let items = with_input_rows(
            items,
            rows.as_deref(),
            &loaded.input_anchors,
            effective_uuid,
            &loaded.page,
        );
        let mut proj = build_projection_value(
            effective_uuid,
            &branch_mode,
            &anchor,
            query.cursor.as_deref(),
            Some(&loaded.page),
            items,
            root_id,
            &resolved.effective_session_id,
            transcript_rev,
        );
        if rows.is_some() {
            stamp_inputs(&mut proj, inputs_seq, &input_receipts);
        }
        let last_eid = loaded
            .page
            .events()
            .last()
            .map(served_event_id)
            .filter(|s| !s.is_empty());
        let control_only = loaded.page.total == 0 && resolved.session_state.control.is_some();
        (proj, last_eid, control_only, turn_ends)
    } else {
        let proj = build_projection_value(
            effective_uuid,
            &branch_mode,
            &anchor,
            query.cursor.as_deref(),
            None,
            Vec::new(),
            root_id,
            &resolved.effective_session_id,
            transcript_rev,
        );
        let turn_ends = project_turn_ends_by_event(&provider_facts, &[], true, provider);
        (
            proj,
            None,
            resolved.session_state.control.is_some(),
            turn_ends,
        )
    };

    let runtime_meta = resolved
        .legacy_facts
        .get("runtime_meta")
        .unwrap_or(&Value::Null);
    let last_turn = project_last_turn(&provider_facts, &turn_ends);
    let recap = project_recap(&provider_facts);
    let goal = project_goal(&provider_facts);
    let hud = project_session_hud_json(
        &provider_facts,
        runtime_meta,
        provider,
        &resolved.session_state.delegation,
    );

    let session_json = build_session_response_json(
        &resolved,
        storage.as_ref(),
        sync_warning,
        last_turn,
        recap,
        goal,
        &hud,
        input_receipts,
        None,
    );

    let thread_json = json!({
        "root_session_id": session_json.get("thread_root_session_id").cloned().unwrap_or(json!(&resolved.effective_session_id)),
        "head_session_id": session_json["thread_head_session_id"].as_str().unwrap_or(&resolved.effective_session_id),
        "sessions": [session_json.clone()],
    });
    let workspace_revision = build_workspace_revision(&resolved, latest_event_id.as_deref(), 1);

    // Top-level transcript_revision is the contract for include_projection=false:
    // a header-only poll keeps the client's held tail as its projection, so the
    // revision inside this response's projection never reaches the page.
    let full_workspace = json!({
        "session": session_json,
        "thread": thread_json,
        "projection": projection_json,
        "transcript_revision": transcript_rev,
        "workspace_revision": workspace_revision,
        "control_only": control_only,
    });
    let body = if detail == DETAIL_LITE {
        lite_workspace(&full_workspace)
    } else {
        full_workspace
    };

    let mut resp = (StatusCode::OK, Json(body)).into_response();
    attach_session_headers(&mut resp, &resolved);
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn timeline_session_workspace_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<WorkspaceQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_workspace_impl(state, owner_id, session_id, query).await
}

pub async fn agents_session_workspace_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<WorkspaceQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_workspace_impl(state, principal.owner_id, session_id, query).await
}

// ---------------------------------------------------------------------------
// 3. Projection Routes
// ---------------------------------------------------------------------------

pub(crate) async fn read_session_projection(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: ProjectionQuery,
    require_zero_offset: bool,
) -> Result<Value, Response> {
    if require_zero_offset && query.offset.unwrap_or(0) != 0 {
        return Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "offset pagination is not supported on storage-v2; use cursor",
        ));
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let branch_mode = parse_branch_mode(query.branch_mode.as_deref())?;
    let detail = parse_detail_mode(query.detail.as_deref())?;
    let anchor = parse_anchor(query.anchor.as_deref(), "start")?;

    let resolved = resolve_live_session(&state, &session_id, owner_id, true).await?;
    let effective_uuid = parse_uuid_or_422(&resolved.effective_session_id, "session_id")?;
    let ((storage, provider_facts, media_refs, _), sleeps, receipts) = tokio::join!(
        load_session_hud_extras(&state, &resolved, owner_id, false),
        load_machine_sleeps(&state, &resolved, owner_id),
        load_session_input_receipts_at(&state, &resolved, owner_id),
    );
    let inputs = query.inputs.as_deref() == Some("rows");
    let (input_receipts, inputs_seq) = match receipts {
        Some(receipts) => receipts,
        None if inputs => return Err(input_receipts_unavailable()),
        None => (Vec::new(), None),
    };
    let page = PageRequest {
        anchor: &anchor,
        cursor: query.cursor.as_deref(),
        limit,
        branch: &branch_mode,
        detail: &detail,
        adaptive: false,
        inputs,
    }
    .read(
        &state,
        owner_id,
        effective_uuid,
        &resolved,
        storage.as_ref(),
        &provider_facts,
        &media_refs,
        &sleeps,
        &input_receipts,
    )
    .await?;
    let mut projection = page.projection;
    if inputs {
        stamp_inputs(&mut projection, inputs_seq, &input_receipts);
    }
    Ok(projection)
}

/// Input rows carry the catalog commit their receipts were read at. A receipt
/// or turn change does not move the transcript revision, so this is what
/// tells a client which of two reads at one revision is newer. They also
/// carry the receipts' fingerprint (`inputs_sig`), which the workspace stream
/// sends when it attaches: a client whose page has another reads again.
fn stamp_inputs(projection: &mut Value, inputs_seq: Option<i64>, receipts: &[Value]) {
    let Some(obj) = projection.as_object_mut() else {
        return;
    };
    if let Some(seq) = inputs_seq {
        obj.insert("inputs_seq".to_string(), json!(seq));
    }
    obj.insert(
        "inputs_sig".to_string(),
        json!(crate::routes_session_chat::receipts_signature(receipts)),
    );
}

async fn session_projection_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: ProjectionQuery,
    require_zero_offset: bool,
) -> Response {
    match read_session_projection(state, owner_id, session_id, query, require_zero_offset).await {
        Ok(body) => Json(body).into_response(),
        Err(response) => response,
    }
}

pub async fn timeline_session_projection_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ProjectionQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_projection_impl(state, owner_id, session_id, query, false).await
}

pub async fn agents_session_projection_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ProjectionQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_projection_impl(state, principal.owner_id, session_id, query, true).await
}

// ---------------------------------------------------------------------------
// 4. Events Routes
// ---------------------------------------------------------------------------

pub(super) fn filter_events(
    events: Vec<Value>,
    roles: Option<&str>,
    tool_name: Option<&str>,
    query: Option<&str>,
) -> Vec<Value> {
    let allowed_roles: Option<HashSet<String>> = roles.and_then(|raw| {
        let set: HashSet<String> = raw
            .split(',')
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .collect();
        if set.is_empty() {
            None
        } else {
            Some(set)
        }
    });
    let tool_filter = tool_name
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let query_filter = query
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    events
        .into_iter()
        .filter(|ev| {
            if let Some(ref set) = allowed_roles {
                let role = ev
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !set.contains(&role) {
                    return false;
                }
            }
            if let Some(ref tf) = tool_filter {
                let tn = ev
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if tn != *tf {
                    return false;
                }
            }
            if let Some(ref qf) = query_filter {
                let hay_content = ev
                    .get("content_text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let hay_out = ev
                    .get("tool_output_text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let hay_tool = ev
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !hay_content.contains(qf) && !hay_out.contains(qf) && !hay_tool.contains(qf) {
                    return false;
                }
            }
            true
        })
        .collect()
}

async fn session_events_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: EventsQuery,
) -> Response {
    if query.offset.unwrap_or(0) != 0 {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "offset pagination is not supported on storage-v2; use cursor",
        );
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let branch_mode = match parse_branch_mode(query.branch_mode.as_deref()) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let anchor = match parse_anchor(query.anchor.as_deref(), "start") {
        Ok(a) => a,
        Err(r) => return r,
    };
    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let has_filter = query.roles.is_some() || query.tool_name.is_some() || query.query.is_some();
    let fetch_limit = if has_filter {
        (limit * 4).min(2000)
    } else {
        limit
    };
    let loaded = match read_storage_v2_events_page(
        &state,
        effective_uuid,
        owner_id,
        query.cursor.as_deref(),
        &anchor,
        fetch_limit,
        &branch_mode,
    )
    .await
    {
        Ok(l) => l,
        Err(resp) => return resp,
    };

    let filtered = filter_events(
        loaded.page.events().to_vec(),
        query.roles.as_deref(),
        query.tool_name.as_deref(),
        query.query.as_deref(),
    );
    // A page cut to `limit` matches goes on from the last one it returned.
    let truncated = filtered.len() > limit;
    let mut events = filtered;
    let mut next_cursor = loaded.page.next_cursor.clone();
    if truncated {
        let last = if anchor == "tail" {
            events.drain(..events.len() - limit);
            events.first()
        } else {
            events.truncate(limit);
            events.last()
        };
        next_cursor = last.and_then(|event| event["cursor"].as_str()).map(str::to_owned);
    }
    let has_more = loaded.page.has_more || truncated;
    let total = if has_filter {
        events.len()
    } else {
        loaded.page.total
    };

    (
        StatusCode::OK,
        Json(json!({
            "events": events,
            "total": total,
            "branch_mode": branch_mode,
            "abandoned_events": loaded.abandoned_events,
            "generation_id": loaded.generation_id,
            "next_cursor": next_cursor,
            "has_more": has_more,
        })),
    )
        .into_response()
}

pub async fn timeline_session_events_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<EventsQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_events_impl(state, owner_id, session_id, query).await
}

pub async fn agents_session_events_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<EventsQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_events_impl(state, principal.owner_id, session_id, query).await
}

// ---------------------------------------------------------------------------
// 5. Event Bodies Routes (lazy full tool body fetch)
// ---------------------------------------------------------------------------

async fn session_event_bodies_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    cursors: Vec<String>,
) -> Response {
    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    match read_storage_v2_event_bodies(&state, effective_uuid, owner_id, &cursors).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn timeline_session_event_bodies_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let cursors = extract_repeated_query_param(req.uri().query(), "cursor");
    session_event_bodies_impl(state, owner_id, session_id, cursors).await
}

pub async fn agents_session_event_bodies_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let cursors = extract_repeated_query_param(req.uri().query(), "cursor");
    session_event_bodies_impl(state, principal.owner_id, session_id, cursors).await
}

// ---------------------------------------------------------------------------
// 6. Mobile Tail & Agent Tail Routes
// ---------------------------------------------------------------------------

pub async fn timeline_session_mobile_tail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<MobileTailQuery>,
    req: Request,
) -> Response {
    let started = std::time::Instant::now();
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let branch_mode = match parse_branch_mode(query.branch_mode.as_deref()) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let detail = match parse_detail_mode(query.detail.as_deref()) {
        Ok(d) => d,
        Err(r) => return r,
    };
    // A cursor is exclusive in both directions. Only a delta asks for "start".
    let page_anchor = match parse_anchor(query.anchor.as_deref(), "tail") {
        Ok(anchor) => anchor,
        Err(resp) => return resp,
    };

    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };

    let ((storage, provider_facts, media_refs, sync_warning), sleeps, receipts) = tokio::join!(
        load_session_hud_extras(&state, &resolved, owner_id, true),
        load_machine_sleeps(&state, &resolved, owner_id),
        load_session_input_receipts_at(&state, &resolved, owner_id),
    );
    let inputs = query.inputs.as_deref() == Some("rows");
    let (input_receipts, inputs_seq) = match receipts {
        Some(receipts) => receipts,
        None if inputs => return input_receipts_unavailable(),
        None => (Vec::new(), None),
    };
    let request = PageRequest {
        anchor: &page_anchor,
        cursor: query.cursor.as_deref(),
        limit,
        branch: &branch_mode,
        detail: &detail,
        adaptive: detail == DETAIL_LITE
            && limit == 200
            && page_anchor == "tail"
            && query.cursor.is_none(),
        inputs,
    };
    let mut page = match request
        .read(
            &state,
            owner_id,
            effective_uuid,
            &resolved,
            storage.as_ref(),
            &provider_facts,
            &media_refs,
            &sleeps,
            &input_receipts,
        )
        .await
    {
        Ok(page) => page,
        Err(resp) => return resp,
    };
    if inputs {
        stamp_inputs(&mut page.projection, inputs_seq, &input_receipts);
    }
    let provider = resolved
        .legacy_facts
        .pointer("/catalog/provider")
        .and_then(Value::as_str);
    let runtime_meta = resolved
        .legacy_facts
        .get("runtime_meta")
        .unwrap_or(&Value::Null);
    let last_turn = page.last_turn;
    let recap = project_recap(&provider_facts);
    let goal = project_goal(&provider_facts);
    let hud = project_session_hud_json(
        &provider_facts,
        runtime_meta,
        provider,
        &resolved.session_state.delegation,
    );

    let session_json = build_session_response_json(
        &resolved,
        storage.as_ref(),
        sync_warning,
        last_turn,
        recap,
        goal,
        &hud,
        input_receipts,
        None,
    );

    let projection = page.projection;
    let snapshot_event_id = page.snapshot_event_id;
    let latest_event_id = page.latest_event_id;
    let workspace_revision = build_workspace_revision(&resolved, latest_event_id.as_deref(), 1);

    let mut resp = (
        StatusCode::OK,
        Json(json!({
            "session": session_json,
            "projection": projection,
            "snapshot_event_id": snapshot_event_id,
            "workspace_revision": workspace_revision,
            "page_anchor": page_anchor,
        })),
    )
        .into_response();
    attach_session_headers(&mut resp, &resolved);
    let source = if page.reused { "hit" } else { "build" };
    let timing = format!(
        "transcript;dur={:.1};desc={source}",
        started.elapsed().as_secs_f64() * 1000.0
    );
    if let Ok(value) = HeaderValue::from_str(&timing) {
        resp.headers_mut().append("server-timing", value);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn agents_session_tail_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<AgentTailQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let limit = query.limit.unwrap_or(30).clamp(1, 100);
    let max_content_chars = query.max_content_chars.unwrap_or(2000).clamp(100, 50_000);
    let branch_mode = match parse_branch_mode(query.branch_mode.as_deref()) {
        Ok(m) => m,
        Err(r) => return r,
    };

    let resolved = match resolve_live_session(&state, &session_id, principal.owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };

    let scan_window = (limit * 6).clamp(100, 600);
    let loaded = match read_storage_v2_events_page(
        &state,
        effective_uuid,
        principal.owner_id,
        None,
        "tail",
        scan_window,
        &branch_mode,
    )
    .await
    {
        Ok(l) => l,
        Err(resp) => return resp,
    };

    let filtered = filter_events(loaded.page.events().to_vec(), query.roles.as_deref(), None, None);
    let start = filtered.len().saturating_sub(limit);
    let mut events = Vec::with_capacity(filtered.len() - start);
    for mut ev in filtered.into_iter().skip(start) {
        if let Some(obj) = ev.as_object_mut() {
            if let Some(text) = obj
                .get("content_text")
                .and_then(Value::as_str)
                .map(String::from)
            {
                let full_chars = text.chars().count();
                if full_chars > max_content_chars {
                    let truncated: String = text.chars().take(max_content_chars).collect();
                    obj.insert("content_text".to_string(), json!(truncated));
                    obj.insert("_content_truncated".to_string(), json!(true));
                    obj.insert("_content_full_chars".to_string(), json!(full_chars));
                }
            }
            if let Some(text) = obj
                .get("tool_output_text")
                .and_then(Value::as_str)
                .map(String::from)
            {
                let full_chars = text.chars().count();
                if full_chars > max_content_chars {
                    let truncated: String = text.chars().take(max_content_chars).collect();
                    obj.insert("tool_output_text".to_string(), json!(truncated));
                    obj.insert("_output_truncated".to_string(), json!(true));
                    obj.insert("_output_full_chars".to_string(), json!(full_chars));
                }
            }
        }
        events.push(ev);
    }

    (
        StatusCode::OK,
        Json(json!({
            "session_id": resolved.effective_session_id,
            "events": events,
            "total": loaded.page.total,
            "scan_window": scan_window,
            "window_exhausted": loaded.page.has_more && events.len() < limit,
            "branch_mode": branch_mode,
            "generation_id": loaded.generation_id,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 7. Thread & Subagents Routes
// ---------------------------------------------------------------------------

async fn session_thread_impl(state: AppState, owner_id: i64, session_id: String) -> Response {
    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (storage, provider_facts, _media_refs, sync_warning) =
        load_session_hud_extras(&state, &resolved, owner_id, false).await;
    let input_receipts = load_session_input_receipts(&state, &resolved, owner_id).await;
    let provider = resolved
        .legacy_facts
        .pointer("/catalog/provider")
        .and_then(Value::as_str);
    let runtime_meta = resolved
        .legacy_facts
        .get("runtime_meta")
        .unwrap_or(&Value::Null);
    let turn_ends = project_turn_ends_by_event(&provider_facts, &[], true, provider);
    let hud = project_session_hud_json(
        &provider_facts,
        runtime_meta,
        provider,
        &resolved.session_state.delegation,
    );
    let session_json = build_session_response_json(
        &resolved,
        storage.as_ref(),
        sync_warning,
        project_last_turn(&provider_facts, &turn_ends),
        project_recap(&provider_facts),
        project_goal(&provider_facts),
        &hud,
        input_receipts,
        None,
    );
    let root_id = session_json
        .get("thread_root_session_id")
        .and_then(Value::as_str)
        .unwrap_or(&resolved.effective_session_id)
        .to_string();

    (
        StatusCode::OK,
        Json(json!({
            "root_session_id": root_id,
            "head_session_id": session_json["thread_head_session_id"].as_str().unwrap_or(&resolved.effective_session_id),
            "sessions": [session_json],
        })),
    )
        .into_response()
}

pub async fn timeline_session_thread_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_thread_impl(state, owner_id, session_id).await
}

pub async fn agents_session_thread_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_thread_impl(state, principal.owner_id, session_id).await
}

pub async fn timeline_session_subagents_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<SubagentsQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let limit = query.limit.unwrap_or(50);
    if !(1..=500).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 500",
        );
    }
    match state
        .catalog
        .call(
            "session.subagents.list.v2",
            json!({
                "session_id": parsed_id.to_string(),
                "owner_id": owner_id.to_string(),
                "limit": limit,
            }),
        )
        .await
    {
        Ok(val) => {
            if !val.get("found").and_then(Value::as_bool).unwrap_or(false) {
                return json_err(
                    StatusCode::NOT_FOUND,
                    format!("Session {session_id} not found"),
                );
            }
            (
                StatusCode::OK,
                Json(json!({
                    "session_id": parsed_id.to_string(),
                    "children": val.get("children").cloned().unwrap_or_else(|| json!([])),
                    "child_references": val.get("child_references").cloned().unwrap_or_else(|| json!([])),
                })),
            )
                .into_response()
        }
        Err(err) => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("catalogd subagents read failed: {err}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// 8. Export & Archive Bundle Routes
// ---------------------------------------------------------------------------

async fn read_all_raw_jsonl_for_session(
    state: &AppState,
    session_id: Uuid,
    owner_id: i64,
) -> Result<(Vec<u8>, Value), Response> {
    let mut after_source_key: Option<String> = None;
    let mut all_descriptors: Vec<Value> = Vec::new();
    let mut session_meta = Value::Null;

    loop {
        let manifest = state
            .catalog
            .call(
                "storage.session.raw_manifest.v2",
                json!({
                    "session_id": session_id.to_string(),
                    "owner_id": owner_id.to_string(),
                    "after_source_key": after_source_key,
                    "limit": RAW_MANIFEST_PAGE_LIMIT,
                }),
            )
            .await
            .map_err(|err| {
                json_err(
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("catalogd raw manifest read failed: {err}"),
                )
            })?;

        if !manifest
            .get("found")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || manifest
                .get("deleted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            return Err(json_err(
                StatusCode::NOT_FOUND,
                format!("Session {session_id} not found"),
            ));
        }

        if session_meta.is_null() {
            session_meta = manifest.get("session").cloned().unwrap_or(Value::Null);
        }
        let objects = manifest
            .get("objects")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let has_more = manifest
            .get("objects_truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        if let Some(last) = objects.last() {
            let range_start = i64_field(last, "range_start").unwrap_or(0);
            after_source_key = Some(
                serde_json::to_string(&json!([
                    str_field(last, "machine_id").unwrap_or(""),
                    str_field(last, "provider").unwrap_or(""),
                    str_field(last, "opaque_source_id").unwrap_or(""),
                    str_field(last, "source_epoch").unwrap_or(""),
                    format!("{range_start:020}"),
                    str_field(last, "envelope_id").unwrap_or(""),
                ]))
                .unwrap_or_default(),
            );
        }
        all_descriptors.extend(objects);
        if !has_more || all_descriptors.is_empty() {
            break;
        }
    }

    // The export is built in memory. Every record carries 12 framing bytes in
    // its object, so the objects' uncompressed sizes bound the JSONL from above
    // and a session past the budget is refused before any object is read.
    // Archives replicate such a session object by object (/objects/manifest).
    const MAX_AGGREGATE_RAW_EXPORT_BYTES: i64 = 64 * 1024 * 1024;
    let raw_bytes: i64 = all_descriptors
        .iter()
        .filter_map(|desc| i64_field(desc, "uncompressed_size"))
        .sum();
    if raw_bytes > MAX_AGGREGATE_RAW_EXPORT_BYTES {
        return Err(json_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({
                "code": "raw_export_too_large",
                "message": "This session is too large to export in one response. Replicate it with /objects/manifest.",
                "raw_bytes": raw_bytes,
                "limit_bytes": MAX_AGGREGATE_RAW_EXPORT_BYTES,
            }),
        ));
    }
    let objects_root = resolve_objects_root(state);
    let expected_session_id = session_id;
    let jsonl_bytes = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ObjectReadError> {
        let mut buf = Vec::with_capacity(raw_bytes as usize);
        for desc in &all_descriptors {
            let Some(obj_path) = str_field(desc, "object_path") else {
                continue;
            };
            let Some(obj_hash) = str_field(desc, "object_hash") else {
                continue;
            };
            let tenant_id = str_field(desc, "tenant_id");
            let decoded = read_raw_object(&objects_root, obj_path, obj_hash, tenant_id)?;
            if decoded.spec.session_id != expected_session_id {
                return Err(ObjectReadError::CorruptPayload(
                    "raw object session_id does not match requested session".to_string(),
                ));
            }
            for rec in decoded.spec.records {
                if rec.data.is_empty() {
                    continue;
                }
                buf.extend_from_slice(&rec.data);
                if !rec.data.ends_with(b"\n") {
                    buf.push(b'\n');
                }
            }
        }
        Ok(buf)
    })
    .await
    .map_err(|e| {
        json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("raw worker panicked: {e}"),
        )
    })?
    .map_err(|e| {
        json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Transcript raw bytes unavailable for session {session_id}: {e}"),
        )
    })?;

    Ok((jsonl_bytes, session_meta))
}

async fn session_export_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    query: ExportQuery,
    allow_alias: bool,
) -> Response {
    let branch_mode = match parse_branch_mode(query.branch_mode.as_deref()) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let format = query
        .format
        .as_deref()
        .unwrap_or("jsonl")
        .trim()
        .to_ascii_lowercase();
    if !matches!(format.as_str(), "jsonl" | "markdown" | "md" | "json") {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "format must be 'jsonl', 'markdown', or 'json'",
        );
    }

    let resolved = match resolve_live_session(&state, &session_id, owner_id, allow_alias).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let catalog = resolved.legacy_facts.get("catalog").unwrap_or(&Value::Null);

    if format == "markdown" || format == "md" || format == "json" {
        let loaded = match read_storage_v2_events_page(
            &state,
            effective_uuid,
            owner_id,
            None,
            "start",
            10_000,
            &branch_mode,
        )
        .await
        {
            Ok(l) => l,
            Err(resp) => return resp,
        };
        if format == "json" {
            let payload = format_transcript_json_export(catalog, loaded.page.events());
            let mut resp = (StatusCode::OK, Json(payload)).into_response();
            attach_export_headers(
                &mut resp,
                &resolved.effective_session_id,
                catalog,
                &branch_mode,
                "json",
            );
            return resp;
        }
        let md = format_transcript_markdown(catalog, loaded.page.events());
        let mut resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/markdown; charset=utf-8")
            .body(Body::from(md))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        attach_export_headers(
            &mut resp,
            &resolved.effective_session_id,
            catalog,
            &branch_mode,
            "md",
        );
        return resp;
    }

    let (jsonl_bytes, _raw_meta) =
        match read_all_raw_jsonl_for_session(&state, effective_uuid, owner_id).await {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .body(Body::from(jsonl_bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    attach_export_headers(
        &mut resp,
        &resolved.effective_session_id,
        catalog,
        &branch_mode,
        "jsonl",
    );
    resp
}

fn attach_export_headers(
    resp: &mut Response,
    session_id: &str,
    catalog: &Value,
    branch_mode: &str,
    ext: &str,
) {
    let headers = resp.headers_mut();
    if let Ok(hv) = HeaderValue::from_str(&format!(
        "attachment; filename=\"session-{session_id}.{ext}\""
    )) {
        headers.insert(header::CONTENT_DISPOSITION, hv);
    }
    if let Some(cwd) = str_field(catalog, "cwd") {
        if let Ok(hv) = HeaderValue::from_str(cwd) {
            headers.insert(HeaderName::from_static("x-session-cwd"), hv);
        }
    }
    if let Some(provider) = str_field(catalog, "provider") {
        if let Ok(hv) = HeaderValue::from_str(provider) {
            headers.insert(HeaderName::from_static("x-session-provider"), hv);
        }
    }
    if let Some(project) = str_field(catalog, "project") {
        if let Ok(hv) = HeaderValue::from_str(project) {
            headers.insert(HeaderName::from_static("x-session-project"), hv);
        }
    }
    if let Ok(hv) = HeaderValue::from_str(branch_mode) {
        headers.insert(HeaderName::from_static("x-session-branch-mode"), hv);
    }
    headers.insert(
        HeaderName::from_static("x-longhouse-storage"),
        HeaderValue::from_static("v2"),
    );
}

pub async fn timeline_session_export_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ExportQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    session_export_impl(state, owner_id, session_id, query, false).await
}

pub async fn agents_session_export_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ExportQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    session_export_impl(state, principal.owner_id, session_id, query, true).await
}

pub async fn agents_session_archive_bundle_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ArchiveBundleQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let branch_mode = query.branch_mode.as_deref().unwrap_or("head").trim();
    if branch_mode != "head" {
        return json_err(
            StatusCode::BAD_REQUEST,
            "branch_mode must be 'head' for archive bundle export",
        );
    }

    let resolved = match resolve_live_session(&state, &session_id, principal.owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let (jsonl_bytes, raw_meta) =
        match read_all_raw_jsonl_for_session(&state, effective_uuid, principal.owner_id).await {
            Ok(pair) => pair,
            Err(resp) => return resp,
        };
    let (sha256, jsonl_b64_gzip) = encode_jsonl_b64_gzip(&jsonl_bytes);
    let catalog = resolved.legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let card = resolved.legacy_facts.get("card").unwrap_or(&Value::Null);
    let transcript_rev = i64_field(&raw_meta, "transcript_revision")
        .unwrap_or(resolved.session_state.transcript.transcript_revision);

    (
        StatusCode::OK,
        Json(json!({
            "bundle_version": 1,
            "exported_at": format_utc(Utc::now()),
            "session": {
                "id": resolved.effective_session_id,
                "provider": str_field(catalog, "provider").unwrap_or("unknown"),
                "provider_session_id": str_field(catalog, "provider_session_id"),
                "project": str_field(catalog, "project"),
                "device_id": str_field(catalog, "device_id"),
                "device_name": str_field(catalog, "device_name"),
                "cwd": str_field(catalog, "cwd"),
                "git_repo": str_field(catalog, "git_repo"),
                "git_branch": str_field(catalog, "git_branch"),
                "started_at": normalize_iso_dt(catalog.get("started_at")).unwrap_or_else(|| resolved.observed_at.clone()),
                "ended_at": normalize_iso_dt(catalog.get("ended_at")),
                "last_activity_at": resolved.last_activity_at,
                "thread_root_session_id": str_field(catalog, "thread_root_session_id").unwrap_or(&resolved.effective_session_id),
                "continued_from_session_id": str_field(catalog, "continued_from_session_id"),
                "continuation_kind": str_field(catalog, "continuation_kind"),
                "origin_label": str_field(catalog, "origin_label").or_else(|| str_field(catalog, "environment")),
                "execution_home": str_field(catalog, "execution_home"),
                "managed_transport": str_field(catalog, "managed_transport"),
                "summary_title": str_field(card, "summary_title").or_else(|| str_field(catalog, "summary_title")),
                "summary": str_field(card, "summary").or_else(|| str_field(catalog, "summary")),
                "transcript_revision": transcript_rev,
                "summary_revision": i64_field(catalog, "summary_revision").unwrap_or(0),
                "embedding_revision": i64_field(catalog, "embedding_revision").unwrap_or(0),
            },
            "payload": {
                "format": "jsonl_gzip_base64",
                "branch_mode": "head",
                "sha256": sha256,
                "bytes": jsonl_bytes.len(),
                "jsonl_b64_gzip": jsonl_b64_gzip,
            },
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 9. Raw Object Replication Manifest & Fetch Routes
// ---------------------------------------------------------------------------
//
// Contract for a replica (the archive sync reads these; do not weaken it):
//
// - The unit is one immutable object, so per-request work is bounded by a fixed
//   unit, never by session size. The older `archive-bundle` route read every
//   raw object of a session, buffered it and ran SHA-256, gzip and base64 inline
//   on one request: a 1.72 GB session (2,902 objects) took 30.6 s, stalled every
//   route on the tenant for 26.7 s and missed a launch's 2 s registration
//   deadline. Gzip here runs about 44 MB/s, which matches. A cooperative request
//   timeout cannot preempt synchronous work, so it protected nothing.
// - The manifest is metadata only, paged, and reports `deleted` so a replica can
//   drop its copy. The fetch returns the stored zstd bytes after the hash check
//   (corruption is a 503, never served), never decompressed, never exposing the
//   object path. Raw objects are already bounded and self-verifying: the stored
//   `object_hash` is the SHA-256 of the compressed bytes.
// - A missing or deleted object is a plain 404. The tombstone lookup is not
//   owner-scoped, so a distinct "deleted" status would leak another owner's
//   deleted session; replicas learn about deletion from the manifest.
// - There are no tenant-side receipts: the replica's own catalog is the record
//   of what it holds and the audit diffs it against this inventory. Accepting
//   self-reports would add an unverifiable write path into the single writer.
// - A replica publishes a revision as current only when every object of that
//   revision's inventory is durable there; a partial revision counted as current
//   would be skipped forever. The manifest cursor is source-ordered, so an
//   object that sorts before a saved cursor is missed unless the consumer
//   re-lists on revision change and diffs.
// - The decompressed object is not JSONL: it is a magic number, a header and
//   framed records. Session metadata is not in object headers; it comes from
//   the catalog.
// - This is replica freshness, not disaster recovery: object copies do not
//   cover catalog recovery metadata or media.
// - The bundle route was not given a size cap: a 413 is not retryable and the
//   sync withholds its run watermark when any session fails, so a cap would stop
//   all archive progress until the replica moves to these routes.
// - Known gaps: the fetch returns the whole object through the catalog worker
//   (bounded by `MAX_RAW_COMPRESSED_BYTES`, 40 MiB, not streamed), and
//   `/export` still walks a whole session in one request.

pub async fn agents_session_objects_manifest_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<ObjectsManifestQuery>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let limit = query.limit.unwrap_or(256);
    if !(1..=512).contains(&limit) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "limit must be between 1 and 512",
        );
    }

    let mut after_source_key: Option<String> = None;
    if let Some(tok) = query.cursor.as_deref().filter(|s| !s.trim().is_empty()) {
        let cur = match decode_raw_export_cursor_token(tok) {
            Ok(c) => c,
            Err(e) => return json_err(StatusCode::UNPROCESSABLE_ENTITY, e),
        };
        if cur.session_id != parsed_id {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Cursor belongs to a different session",
            );
        }
        after_source_key = Some(
            serde_json::to_string(&json!([
                cur.machine_id,
                cur.provider,
                cur.opaque_source_id,
                cur.source_epoch.to_string(),
                format!("{:020}", cur.range_start),
                cur.envelope_id,
            ]))
            .unwrap_or_default(),
        );
    }

    let manifest = match state
        .catalog
        .call(
            "storage.session.raw_manifest.v2",
            json!({
                "session_id": parsed_id.to_string(),
                "owner_id": principal.owner_id.to_string(),
                "after_source_key": after_source_key,
                "limit": limit,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("The session catalog is temporarily unavailable: {err}"),
            );
        }
    };

    let Some(raw_objects) = manifest.get("objects").and_then(Value::as_array) else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "The catalog returned an invalid raw manifest",
        );
    };
    let has_more = manifest
        .get("objects_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let session = manifest.get("session").unwrap_or(&Value::Null);

    let projected: Vec<Value> = raw_objects
        .iter()
        .filter(|item| item.is_object())
        .map(|item| {
            json!({
                "envelope_id": str_field(item, "envelope_id").unwrap_or(""),
                "object_hash": str_field(item, "object_hash").unwrap_or(""),
                "machine_id": str_field(item, "machine_id").unwrap_or(""),
                "provider": str_field(item, "provider").unwrap_or(""),
                "opaque_source_id": str_field(item, "opaque_source_id").unwrap_or(""),
                "source_epoch": str_field(item, "source_epoch").unwrap_or(""),
                "range_kind": str_field(item, "range_kind").unwrap_or(""),
                "range_start": item.get("range_start").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default(),
                "range_end": item.get("range_end").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default(),
                "record_count": i64_field(item, "record_count").unwrap_or(0),
                "uncompressed_size": i64_field(item, "uncompressed_size").unwrap_or(0),
                "compressed_size": i64_field(item, "compressed_size").unwrap_or(0),
                "provenance_kind": str_field(item, "provenance_kind").unwrap_or(""),
                "commit_seq": item.get("commit_seq").map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default(),
            })
        })
        .collect();

    let next_cursor = if has_more {
        raw_objects.last().and_then(|last| {
            let source_epoch = Uuid::parse_str(str_field(last, "source_epoch")?).ok()?;
            let range_start = i64_field(last, "range_start")? as u64;
            raw_export_cursor_token(&RawExportCursor {
                session_id: parsed_id,
                machine_id: str_field(last, "machine_id")?.to_string(),
                provider: str_field(last, "provider")?.to_string(),
                opaque_source_id: str_field(last, "opaque_source_id")?.to_string(),
                source_epoch,
                range_start,
                envelope_id: str_field(last, "envelope_id")?.to_string(),
            })
            .ok()
        })
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(json!({
            "v": 1,
            "session_id": parsed_id.to_string(),
            "found": manifest.get("found").and_then(Value::as_bool).unwrap_or(false),
            "deleted": manifest.get("deleted").and_then(Value::as_bool).unwrap_or(false),
            "deletion_revision": manifest.get("deletion_revision").cloned().unwrap_or(Value::Null),
            "transcript_revision": session.get("transcript_revision").cloned().unwrap_or(Value::Null),
            "objects": projected,
            "next_cursor": next_cursor,
            "has_more": has_more,
        })),
    )
        .into_response()
}

pub async fn agents_session_object_fetch_handler(
    State(state): State<AppState>,
    Path((session_id, envelope_id)): Path<(String, String)>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    if !is_lower_sha256(&envelope_id) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "envelope_id must be a lowercase SHA-256 digest",
        );
    }

    let neighborhood = match state
        .catalog
        .call(
            "storage.session.raw_neighborhood.v2",
            json!({
                "session_id": parsed_id.to_string(),
                "owner_id": principal.owner_id.to_string(),
                "envelope_id": envelope_id,
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("The session catalog is temporarily unavailable: {err}"),
            );
        }
    };

    if !neighborhood
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("Session {parsed_id} not found"),
        );
    }

    let item = neighborhood
        .get("objects")
        .and_then(Value::as_array)
        .and_then(|rows| {
            rows.iter()
                .find(|r| str_field(r, "envelope_id") == Some(envelope_id.as_str()))
                .cloned()
        });
    let Some(item) = item else {
        return json_err(
            StatusCode::NOT_FOUND,
            format!("Object {envelope_id} is not part of session {parsed_id}"),
        );
    };

    let Some(object_path) = str_field(&item, "object_path").map(String::from) else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "The immutable raw object could not be verified",
        );
    };
    let Some(object_hash) = str_field(&item, "object_hash").map(String::from) else {
        return json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "The immutable raw object could not be verified",
        );
    };
    let expected_tenant_id = str_field(&item, "tenant_id").map(String::from);
    let expected_session_id = parsed_id;
    let objects_root = resolve_objects_root(&state);

    let verified_bytes =
        tokio::task::spawn_blocking(move || -> Result<Vec<u8>, ObjectReadError> {
            let compressed = read_verified_compressed(
                &objects_root,
                &object_path,
                &object_hash,
                crate::transcript_render::MAX_RAW_COMPRESSED_BYTES,
            )?;
            // Verify envelope header session_id and tenant_id match the authorized session.
            let decoded = read_raw_object(
                &objects_root,
                &object_path,
                &object_hash,
                expected_tenant_id.as_deref(),
            )?;
            if decoded.spec.session_id != expected_session_id {
                return Err(ObjectReadError::CorruptPayload(
                    "raw object session_id does not match requested session".to_string(),
                ));
            }
            Ok(compressed)
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE);

    match verified_bytes {
        Ok(Ok(data)) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/zstd")
            .header(header::CACHE_CONTROL, "private, no-store")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        _ => json_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "The immutable raw object could not be verified",
        ),
    }
}

// ---------------------------------------------------------------------------
// 10. State Diagnostics Route
// ---------------------------------------------------------------------------

pub async fn agents_session_state_diagnostics_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };

    let resolved =
        match resolve_live_session(&state, &parsed_id.to_string(), principal.owner_id, false).await
        {
            Ok(r) => r,
            Err(resp) => return resp,
        };

    let head_count = i64_field(&resolved.snapshot, "head_count").unwrap_or_else(|| {
        resolved
            .snapshot
            .get("heads")
            .and_then(Value::as_array)
            .map(|a| a.len() as i64)
            .unwrap_or(0)
    });
    let provider = resolved
        .snapshot
        .get("provider")
        .and_then(Value::as_str)
        .or_else(|| {
            resolved
                .legacy_facts
                .pointer("/catalog/provider")
                .and_then(Value::as_str)
        });
    let catalog = resolved.legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let ss = &resolved.session_state;

    let mut fact_sources = Map::new();
    if let Some(heads) = resolved.snapshot.get("heads").and_then(Value::as_array) {
        for head in heads {
            if let Some(family) = str_field(head, "fact_family") {
                fact_sources.insert(
                    family.to_string(),
                    json!({
                        "fact_family": family,
                        "source_kind": head.get("source_kind").cloned().unwrap_or(Value::Null),
                        "producer_id": head.get("producer_id").cloned().unwrap_or(Value::Null),
                        "observed_at": head.get("observed_at").cloned().unwrap_or(Value::Null),
                        "commit_seq": head.get("commit_seq").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
        }
    }

    let actions = ss
        .control
        .as_ref()
        .map(|c| serde_json::to_value(&c.actions).unwrap_or_else(|_| json!({})))
        .unwrap_or_else(|| json!({}));

    let presentation_keys = json!({
        "primary": ss.presentation.primary.as_ref().map(|b| &b.key),
        "access": ss.presentation.access.as_ref().map(|b| &b.key),
        "transcript": ss.presentation.transcript.as_ref().map(|b| &b.key),
        "signal": &ss.presentation.signal.state,
    });

    // The state facts sit directly under `shadow` (`shadow.control.actions`,
    // `shadow.run`, `shadow.activity`): the QA producers and Terminal Truth read
    // that shape to decide when a Helm session takes input.
    let mut shadow = match serde_json::to_value(ss) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    shadow.insert(
        "heads_truncated".into(),
        resolved
            .snapshot
            .get("heads_truncated")
            .cloned()
            .unwrap_or(json!(false)),
    );
    shadow.insert("fact_sources".into(), Value::Object(fact_sources.clone()));

    (
        StatusCode::OK,
        Json(json!({
            "session_id": parsed_id.to_string(),
            "provider": provider,
            "catalog_commit_seq": resolved.commit_seq,
            "observed_at": resolved.observed_at,
            "head_count": head_count,
            "served_path": "canonical_session_detail",
            "authorization_path": "provider_scoped_canonical_control",
            "canonical_authorization_providers": ["antigravity", "claude", "codex", "cursor", "omp", "opencode", "pi"],
            "shadow": shadow,
            "explain": {
                "commit_seq": resolved.commit_seq,
                "state_contract_version": STATE_CONTRACT_VERSION,
                "presentation_policy_version": PRESENTATION_POLICY_VERSION,
                "presentation_keys": presentation_keys,
                "working_set": ss.working_set,
                "launch_actor": str_field(catalog, "launch_actor"),
                "launch_surface": str_field(catalog, "launch_surface"),
                "origin_kind": str_field(catalog, "origin_kind"),
                "hidden_from_default_timeline": bool_field(catalog, "hidden_from_default_timeline"),
                "user_hidden_from_timeline": bool_field(catalog, "user_hidden_from_timeline"),
                "fact_sources": fact_sources,
                "actions": actions,
                "projection_parity": Value::Null,
            },
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 12. Preview & File Sandbox Routes
// ---------------------------------------------------------------------------

pub async fn timeline_session_preview_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<PreviewQuery>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let last_n = query.last_n.unwrap_or(6);
    if !(2..=20).contains(&last_n) {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "last_n must be between 2 and 20",
        );
    }

    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let effective_uuid = match parse_uuid_or_422(&resolved.effective_session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };

    let loaded = match read_storage_v2_events_page(
        &state,
        effective_uuid,
        owner_id,
        None,
        "tail",
        last_n * 5,
        "head",
    )
    .await
    {
        Ok(l) => l,
        Err(resp) => return resp,
    };

    let mut msgs: Vec<Value> = Vec::new();
    for ev in loaded.page.events() {
        let role = ev.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "user" && role != "assistant" {
            continue;
        }
        let content = ev
            .get("content_text")
            .and_then(Value::as_str)
            .map(strip_noise)
            .unwrap_or_default();
        if content.trim().is_empty() {
            continue;
        }
        let truncated = if content.chars().count() > 500 {
            let cut: String = content.chars().take(497).collect();
            format!("{}...", cut.trim_end())
        } else {
            content
        };
        let ts = ev
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or(&resolved.observed_at);
        msgs.push(json!({
            "role": role,
            "content": truncated,
            "timestamp": ts,
        }));
    }
    let total_messages = msgs.len();
    let start = total_messages.saturating_sub(last_n);
    let tail_msgs = msgs[start..].to_vec();

    (
        StatusCode::OK,
        Json(json!({
            "id": resolved.effective_session_id,
            "messages": tail_msgs,
            "total_messages": total_messages,
        })),
    )
        .into_response()
}

pub fn build_file_sandbox_response() -> Response {
    const SANDBOX_HTML: &str = r#"<!doctype html><meta charset=utf-8><script>
        addEventListener("message", function receive(e) {
          if (e.source !== parent || typeof e.data !== "string") return;
          removeEventListener("message", receive);
          parent.postMessage({ type: "longhouse-sandbox-ack" }, "*");
          document.open();
          document.write(e.data);
          document.close();
        });
        </script>"#;
    const CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; \
        style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; \
        base-uri 'none'; form-action 'none'; connect-src 'none'; frame-ancestors 'self'";

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CONTENT_SECURITY_POLICY, CSP)
        .header(header::X_FRAME_OPTIONS, "SAMEORIGIN")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(HeaderName::from_static("x-dns-prefetch-control"), "off")
        .body(Body::from(SANDBOX_HTML))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub async fn timeline_file_sandbox_handler(
    State(state): State<AppState>,
    req: Request,
) -> Response {
    match authorize_browser(req.headers(), &state).await {
        Ok(_) => build_file_sandbox_response(),
        Err(resp) => resp,
    }
}

// ---------------------------------------------------------------------------
// 14. Session Metadata Mutations: Config, Preferences, Resume-Intent
// ---------------------------------------------------------------------------

async fn parse_json_body(req: Request, max_bytes: usize) -> Result<Value, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), max_bytes)
        .await
        .map_err(|_| json_err(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid JSON body: {e}"),
        )
    })
}

async fn patch_session_config_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
    body: Value,
) -> Response {
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Body must be a JSON object",
        );
    };
    let has_model = obj.contains_key("model");
    let has_effort = obj.contains_key("effort");
    if !has_model && !has_effort {
        return json_err(
            StatusCode::BAD_REQUEST,
            "At least one of model or effort must be provided",
        );
    }

    let mut config_obj = Map::new();
    config_obj.insert("session_id".to_string(), json!(parsed_id.to_string()));
    config_obj.insert("owner_id".to_string(), json!(owner_id));
    config_obj.insert("updated_at".to_string(), json!(format_utc(Utc::now())));

    if has_model {
        let model_clean = obj
            .get("model")
            .and_then(Value::as_str)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(String::from);
        config_obj.insert(
            "model".to_string(),
            model_clean.map(Value::String).unwrap_or(Value::Null),
        );
    }
    if has_effort {
        let effort_clean = obj
            .get("effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        if let Some(ref e) = effort_clean {
            if !is_known_effort(e.as_str()) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    format!("Unsupported reasoning effort: {e}"),
                );
            }
        }
        config_obj.insert(
            "effort".to_string(),
            effort_clean.map(Value::String).unwrap_or(Value::Null),
        );
    }

    let result = match state
        .catalog
        .call(
            "session.console.config.update.v2",
            json!({"config": config_obj}),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Live session catalog is temporarily unavailable: {err}"),
            );
        }
    };

    if !result
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json_err(StatusCode::NOT_FOUND, "Session not found");
    }
    if let Some(unavail) = str_field(&result, "unavailable") {
        let msg = match unavail {
            "session_closed" => "Session is closed",
            "not_console_session" => "Session does not accept Console config overrides",
            "execution_target_missing" => "Session execution target is missing",
            other => other,
        };
        return json_err(StatusCode::CONFLICT, msg);
    }
    if let Some(bad_effort) = str_field(&result, "invalid_effort") {
        return json_err(StatusCode::BAD_REQUEST, bad_effort);
    }

    (
        StatusCode::OK,
        Json(json!({
            "session_id": parsed_id.to_string(),
            "selected_model": result.get("selected_model").or_else(|| result.pointer("/config/model")).cloned().unwrap_or(Value::Null),
            "selected_effort": result.get("selected_effort").or_else(|| result.pointer("/config/effort")).cloned().unwrap_or(Value::Null),
        })),
    )
        .into_response()
}

pub async fn timeline_patch_session_config_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let body = match parse_json_body(req, 64 * 1024).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    patch_session_config_impl(state, owner_id, session_id, body).await
}

pub async fn agents_patch_session_config_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let body = match parse_json_body(req, 64 * 1024).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    patch_session_config_impl(state, principal.owner_id, session_id, body).await
}

async fn patch_session_preferences_impl(
    state: AppState,
    owner_id: i64,
    can_reopen: bool,
    session_id: String,
    body: Value,
) -> Response {
    let parsed_id = match parse_uuid_or_422(&session_id, "session_id") {
        Ok(u) => u,
        Err(r) => return r,
    };
    let Some(obj) = body.as_object() else {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Body must be a JSON object",
        );
    };
    let done = obj.get("done").and_then(Value::as_bool);
    // Neither a machine bearer token on the timeline nor the agent API
    // may reopen a finished session to deliver more automated input.
    if done == Some(false) && !can_reopen {
        return json_err(
            StatusCode::FORBIDDEN,
            "Only the owner can reopen this session from the timeline.",
        );
    }
    let read_through_val = obj.get("read_through").filter(|v| !v.is_null());
    let done_through_val = obj.get("done_through").filter(|v| !v.is_null());
    let hidden = obj.get("hidden").and_then(Value::as_bool);
    let notification_muted = obj.get("notification_muted").and_then(Value::as_bool);

    if done.is_none()
        && read_through_val.is_none()
        && hidden.is_none()
        && notification_muted.is_none()
    {
        return json_err(
            StatusCode::BAD_REQUEST,
            "At least one preference field must be provided",
        );
    }
    if done_through_val.is_some() && done != Some(true) {
        return json_err(StatusCode::BAD_REQUEST, "done_through requires done=true");
    }

    let read_through = match read_through_val {
        Some(v) => match parse_dt(v, true) {
            Some(dt) => Some(format_utc(dt)),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "read_through must be a valid timestamp",
                );
            }
        },
        None => None,
    };
    let done_through = match done_through_val {
        Some(v) => match parse_dt(v, true) {
            Some(dt) => Some(format_utc(dt)),
            None => {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "done_through must be a valid timestamp",
                );
            }
        },
        None => None,
    };

    let mut rpc = Map::new();
    rpc.insert("session_id".to_string(), json!(parsed_id.to_string()));
    rpc.insert("owner_id".to_string(), json!(owner_id));
    rpc.insert("observed_at".to_string(), json!(format_utc(Utc::now())));
    if let Some(d) = done {
        rpc.insert("done".to_string(), json!(d));
    }
    if let Some(version) = obj.get("if_preference_version") {
        if done.is_none() || !version.is_string() {
            return json_err(StatusCode::BAD_REQUEST, "Expected a session version and Done state");
        }
        rpc.insert("if_preference_version".into(), version.clone());
    }
    if let Some(dt) = done_through {
        rpc.insert("done_through".to_string(), json!(dt));
    }
    if let Some(rt) = read_through {
        rpc.insert("last_read_at".to_string(), json!(rt));
    }
    if let Some(h) = hidden {
        rpc.insert("user_hidden_from_timeline".to_string(), json!(h));
    }
    if let Some(m) = notification_muted {
        rpc.insert("notification_muted".to_string(), json!(m));
    }

    let result = match state
        .catalog
        .call("session.preferences.update.v2", Value::Object(rpc))
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("Live session catalog is temporarily unavailable: {err}"),
            );
        }
    };

    if !result
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return json_err(StatusCode::NOT_FOUND, "Session not found");
    }
    if bool_field(&result, "version_changed") {
        return json_err(StatusCode::PRECONDITION_FAILED, "Session changed. Check its current state and try again.");
    }
    if let Some(work) = result.get("live_work").filter(|w| w.is_array()) {
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "code": "session_has_live_work",
                "error_code": "session_has_live_work",
                "message": str_field(&result, "live_work_message")
                    .unwrap_or("This session still has live work. Stop it first, then mark the session Done."),
                "live_work": work,
            }),
        );
    }
    if bool_field(&result, "read_through_rejected") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "read_through must not be newer than the latest observed Console result",
        );
    }

    let prefs = result.get("preferences").unwrap_or(&result);
    (
        StatusCode::OK,
        Json(json!({
            "session_id": parsed_id.to_string(),
            "preference_version": prefs.get("preference_version"),
            "done_at": normalize_iso_dt(prefs.get("done_at")),
            "last_read_at": normalize_iso_dt(prefs.get("last_read_at")),
            "hidden": bool_field(prefs, "user_hidden_from_timeline"),
            "notification_muted": bool_field(prefs, "notification_muted"),
        })),
    )
        .into_response()
}

pub async fn timeline_patch_session_preferences_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let caller = match crate::routes_auth::authenticate_user(req.headers(), &state).await {
        Ok(caller) => caller,
        Err(resp) => return resp,
    };
    let body = match parse_json_body(req, 64 * 1024).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    patch_session_preferences_impl(
        state,
        caller.owner_id,
        caller.device_credential.is_none(),
        session_id,
        body,
    )
    .await
}

pub async fn agents_patch_session_preferences_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    let body = match parse_json_body(req, 64 * 1024).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    patch_session_preferences_impl(state, principal.owner_id, false, session_id, body).await
}

fn shlex_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let safe = arg.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    });
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

pub fn build_session_resume_intent(
    session_id: &str,
    provider: &str,
    device_id: Option<&str>,
    cwd: Option<&str>,
    state: &SessionStateFacts,
) -> Value {
    let machine_label = device_id.map(str::trim).filter(|s| !s.is_empty());
    let resume_action = state.control.as_ref().map(|c| &c.actions.resume);
    let unavailable = |reason: &str| {
        json!({
            "session_id": session_id,
            "provider": provider,
            "machine_id": device_id,
            "machine_label": machine_label,
            "cwd": cwd,
            "available": false,
            "reason": reason,
            "argv": [],
            "command": Value::Null,
            "handoff": "terminal_command",
        })
    };

    let Some(action) = resume_action else {
        return unavailable("control_unknown");
    };
    if action.state != "available" {
        return unavailable(action.reason.as_deref().unwrap_or("control_unknown"));
    }

    let flag = match provider {
        "claude" => "--resume",
        "antigravity" | "codex" | "cursor" | "opencode" | "omp" | "pi" => "--resume-session",
        _ => return unavailable("unsupported"),
    };
    if machine_label.is_none() {
        return unavailable("machine_unknown");
    }
    let Some(cwd_str) = cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return unavailable("workspace_missing");
    };

    let argv = vec![
        "longhouse".to_string(),
        provider.to_string(),
        "--cwd".to_string(),
        cwd_str.to_string(),
        flag.to_string(),
        session_id.to_string(),
    ];
    let command = argv
        .iter()
        .map(|a| shlex_quote(a))
        .collect::<Vec<_>>()
        .join(" ");

    json!({
        "session_id": session_id,
        "provider": provider,
        "machine_id": device_id,
        "machine_label": machine_label,
        "cwd": cwd_str,
        "available": true,
        "reason": Value::Null,
        "argv": argv,
        "command": command,
        "handoff": "terminal_command",
    })
}

async fn post_session_resume_intent_impl(
    state: AppState,
    owner_id: i64,
    session_id: String,
) -> Response {
    let resolved = match resolve_live_session(&state, &session_id, owner_id, true).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let catalog = resolved.legacy_facts.get("catalog").unwrap_or(&Value::Null);
    let provider = str_field(catalog, "provider").unwrap_or("unknown");
    let device_id = str_field(catalog, "device_id");
    let cwd = str_field(catalog, "cwd");
    let intent = build_session_resume_intent(
        &resolved.effective_session_id,
        provider,
        device_id,
        cwd,
        &resolved.session_state,
    );
    (StatusCode::OK, Json(intent)).into_response()
}

pub async fn timeline_post_session_resume_intent_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let owner_id = match authorize_browser(req.headers(), &state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    post_session_resume_intent_impl(state, owner_id, session_id).await
}

pub async fn agents_post_session_resume_intent_handler(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    req: Request,
) -> Response {
    let principal = match verify_agents_caller(req.headers(), &state).await {
        Ok(p) => p,
        Err(AgentAuthError::Http(code, body)) => return (code, Json(body)).into_response(),
    };
    post_session_resume_intent_impl(state, principal.owner_id, session_id).await
}
