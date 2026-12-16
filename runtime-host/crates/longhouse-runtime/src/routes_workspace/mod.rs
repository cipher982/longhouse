//! Workstream 2C: In-process session detail, workspace, transcript projection,
//! event/body/tail/thread/export/archive/raw-object, state-diagnostics,
//! wall/startup-context, preview/file-sandbox, machines directory/summary/health/
//! import-status/models/backlog, and session config/preferences/resume-intent routes.
//!
//! Mounted via `routes_workspace::router()` (or individual `pub async fn` handlers).

mod detail;
pub(crate) use detail::read_session_projection;
mod import;
mod machines;
pub(crate) mod projection;
mod render_cache;
mod timeline;
pub(crate) use timeline::build_timeline_card_from_catalog_row;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use detail::{
    agents_patch_session_config_handler, agents_patch_session_preferences_handler,
    agents_post_session_resume_intent_handler, agents_session_archive_bundle_handler,
    agents_session_detail_handler, agents_session_event_bodies_handler,
    agents_session_events_handler, agents_session_export_handler,
    agents_session_object_fetch_handler, agents_session_objects_manifest_handler,
    agents_session_projection_handler, agents_session_state_diagnostics_handler,
    agents_session_tail_handler, agents_session_thread_handler, agents_session_workspace_handler,
    build_file_sandbox_response, build_session_resume_intent, timeline_file_sandbox_handler,
    timeline_patch_session_config_handler, timeline_patch_session_preferences_handler,
    timeline_post_session_resume_intent_handler, timeline_session_detail_handler,
    timeline_session_event_bodies_handler, timeline_session_events_handler,
    timeline_session_export_handler, timeline_session_mobile_tail_handler,
    timeline_session_preview_handler, timeline_session_projection_handler,
    timeline_session_subagents_handler, timeline_session_thread_handler,
    timeline_session_workspace_handler, AgentTailQuery, ArchiveBundleQuery, EventsQuery,
    ExportQuery, MobileTailQuery, ObjectsManifestQuery, PreviewQuery, ProjectionQuery,
    SubagentsQuery, WorkspaceQuery,
};
#[allow(unused_imports)]
pub use import::{
    agents_machines_import_status_handler, timeline_machines_import_status_handler,
    ImportRateTracker,
};
#[allow(unused_imports)]
pub use machines::{
    agents_machine_archive_backlog_handler, agents_machines_handler,
    agents_machines_health_handler, agents_machines_summary_handler, derive_machine_health,
    timeline_machine_models_handler, timeline_machines_handler, timeline_machines_summary_handler,
    DerivedMachineHealth, MachineModelsQuery, MachinesHealthQuery, MachinesSummaryQuery,
};
pub(crate) use render_cache::load_cached_render_objects;
#[allow(unused_imports)]
pub use render_cache::{
    estimate_decoded_render_object_bytes, resolve_objects_root, RenderObjectCache,
    DEFAULT_RENDER_OBJECT_CACHE_MAX_BYTES, DEFAULT_RENDER_OBJECT_CACHE_MAX_ENTRIES,
};
#[allow(unused_imports)]
pub use timeline::{
    agents_sessions_startup_context_handler, agents_sessions_wall_handler, render_startup_context,
    sanitize_startup_text, timeline_sessions_handler, StartupContextQuery, TimelineSessionsQuery,
    WallQuery,
};

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use longhouse_core::state_projector::{format_utc, parse_dt};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::agent_auth::resolve_device_token_raw;
use crate::auth::{authenticate_headers, AuthOutcome};
use crate::http_util::json_err;
use crate::transcript_render::{DETAIL_FULL, DETAIL_LITE};
use crate::AppState;

pub(super) const MAX_EVENT_BODY_CURSORS: usize = 20;
pub(super) const RENDER_MANIFEST_PAGE_LIMIT: usize = 500;
pub(super) const RAW_MANIFEST_PAGE_LIMIT: usize = 256;
pub(super) const DEFAULT_HEARTBEAT_STALE_SECS: i64 = 180;
pub(super) const IMPORT_RATE_WINDOW_SECS: f64 = 15.0 * 60.0;
pub(super) const IMPORT_RATE_MAX_SAMPLES: usize = 60;

// ---------------------------------------------------------------------------
// Public Router
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        // Static / specific paths first so Axum routes cleanly alongside {session_id}
        .route(
            "/api/timeline/file-sandbox",
            get(timeline_file_sandbox_handler),
        )
        .route("/api/timeline/machines", get(timeline_machines_handler))
        .route(
            "/api/timeline/machines/summary",
            get(timeline_machines_summary_handler),
        )
        .route(
            "/api/timeline/machines/import-status",
            get(timeline_machines_import_status_handler),
        )
        .route(
            "/api/timeline/machines/{device_id}/models",
            get(timeline_machine_models_handler),
        )
        .route("/api/agents/machines", get(agents_machines_handler))
        .route(
            "/api/agents/machines/health",
            get(agents_machines_health_handler),
        )
        .route(
            "/api/agents/machines/summary",
            get(agents_machines_summary_handler),
        )
        .route(
            "/api/agents/machines/import-status",
            get(agents_machines_import_status_handler),
        )
        .route(
            "/api/agents/machines/{device_id}/archive-backlog",
            get(agents_machine_archive_backlog_handler),
        )
        .route(
            "/api/agents/sessions/wall",
            get(agents_sessions_wall_handler),
        )
        .route(
            "/api/agents/sessions/startup-context",
            get(agents_sessions_startup_context_handler),
        )
        // Timeline session read & mutation routes
        .route(
            "/api/timeline/sessions/{session_id}",
            get(timeline_session_detail_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/workspace",
            get(timeline_session_workspace_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/projection",
            get(timeline_session_projection_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/events",
            get(timeline_session_events_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/event-bodies",
            get(timeline_session_event_bodies_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/mobile-tail",
            get(timeline_session_mobile_tail_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/thread",
            get(timeline_session_thread_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/subagents",
            get(timeline_session_subagents_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/export",
            get(timeline_session_export_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/preview",
            get(timeline_session_preview_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/config",
            patch(timeline_patch_session_config_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/preferences",
            patch(timeline_patch_session_preferences_handler),
        )
        .route(
            "/api/timeline/sessions/{session_id}/resume-intent",
            post(timeline_post_session_resume_intent_handler),
        )
        // Agents session read & mutation routes
        .route(
            "/api/agents/sessions/{session_id}",
            get(agents_session_detail_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/workspace",
            get(agents_session_workspace_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/projection",
            get(agents_session_projection_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/events",
            get(agents_session_events_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/event-bodies",
            get(agents_session_event_bodies_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/tail",
            get(agents_session_tail_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/thread",
            get(agents_session_thread_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/export",
            get(agents_session_export_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/archive-bundle",
            get(agents_session_archive_bundle_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/objects/manifest",
            get(agents_session_objects_manifest_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/objects/{envelope_id}",
            get(agents_session_object_fetch_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/state-diagnostics",
            get(agents_session_state_diagnostics_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/config",
            patch(agents_patch_session_config_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/preferences",
            patch(agents_patch_session_preferences_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/resume-intent",
            post(agents_post_session_resume_intent_handler),
        )
}

// ---------------------------------------------------------------------------
// Auth & Objects Root Helpers
// ---------------------------------------------------------------------------

pub(super) enum BrowserAuthResult {
    Owner(i64),
    Http(Response),
}

pub(super) async fn authorize_browser(headers: &HeaderMap, state: &AppState) -> BrowserAuthResult {
    match authenticate_headers(headers, &state.auth) {
        AuthOutcome::Authenticated { owner_id } => BrowserAuthResult::Owner(owner_id),
        AuthOutcome::DeviceToken(raw_token) => {
            match resolve_device_token_raw(&raw_token, state).await {
                Ok(principal) => BrowserAuthResult::Owner(principal.owner_id),
                Err((code, body)) => BrowserAuthResult::Http((code, Json(body)).into_response()),
            }
        }
        AuthOutcome::ControlPlaneAuth => {
            match crate::routes_auth::authenticate_user(headers, None, state, false).await {
                Ok(caller) => BrowserAuthResult::Owner(caller.owner_id),
                Err(resp) => BrowserAuthResult::Http(resp),
            }
        }
        AuthOutcome::Unauthorized(reason) => BrowserAuthResult::Http(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": format!("Unauthorized: {reason}")})),
            )
                .into_response(),
        ),
    }
}

pub(super) fn parse_uuid_or_422(raw: &str, label: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw.trim()).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": format!("Invalid {label} UUID: {raw}")})),
        )
            .into_response()
    })
}

pub(super) fn parse_branch_mode(raw: Option<&str>) -> Result<String, Response> {
    let mode = raw.unwrap_or("head").trim().to_ascii_lowercase();
    if mode == "head" || mode == "all" {
        Ok(mode)
    } else {
        Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "branch_mode must be 'head' or 'all'",
        ))
    }
}

pub(super) fn parse_detail_mode(raw: Option<&str>) -> Result<String, Response> {
    let mode = raw.unwrap_or(DETAIL_FULL).trim().to_ascii_lowercase();
    if mode == DETAIL_FULL || mode == DETAIL_LITE {
        Ok(mode)
    } else {
        Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "detail must be 'full' or 'lite'",
        ))
    }
}

pub(super) fn parse_anchor(raw: Option<&str>, default_anchor: &str) -> Result<String, Response> {
    let anchor = raw.unwrap_or(default_anchor).trim().to_ascii_lowercase();
    if anchor == "start" || anchor == "tail" {
        Ok(anchor)
    } else {
        Err(json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "anchor must be 'start' or 'tail'",
        ))
    }
}

/// Extract repeated query parameters (e.g. `?cursor=a&cursor=b`) directly from raw URI query.
pub fn extract_repeated_query_param(raw_query: Option<&str>, name: &str) -> Vec<String> {
    let Some(q) = raw_query else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if percent_decode(k) == name {
            let decoded = percent_decode(v);
            if !decoded.is_empty() {
                out.push(decoded);
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_val(bytes[i + 1]);
                let lo = hex_val(bytes[i + 2]);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(super) fn normalize_iso_dt(val: Option<&Value>) -> Option<String> {
    let v = val?;
    parse_dt(v, true).map(format_utc)
}

pub(super) fn provider_display_name(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "opencode" => "OpenCode",
        "omp" => "OMP",
        "pi" => "Pi",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        _ => "Agent",
    }
}

pub(super) fn format_age(dt: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - dt).num_seconds().max(0);
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}
