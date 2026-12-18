//! Wave 4B: Native Rust live session chat, Console turns, managed-local launch,
//! multipart image attachments, branches, continuations, per-session locks,
//! pause/permission-gate interactions, and agent-to-agent directed inputs.
//!
//! Wire-parity mirror of:
//! - `server/zerg/routers/session_chat.py`
//! - `server/zerg/routers/session_inputs_attachments.py`
//! - `server/zerg/routers/permission_gate.py`
//! - `server/zerg/routers/agents_sessions.py` (Console `/turns` and `/directed-inputs*`)
//!
//! Architectural invariants (multi-tenant safe):
//! - Zero process-global mutable tenant state: per-session send locks live in
//!   [`SessionChatRuntimeState`] on [`AppState`].
//! - Zero `std::env::var` reads inside handlers: all paths, secrets, and tenant
//!   identifiers come from [`AppState`] (`state.data_dir`, `state.auth`, `state.lifecycle`).
//! - Attachment blobs are written atomically (temp file + `0600` + rename) inside
//!   `0700` directories under `state.data_dir/input-attachments/{owner_id}/{session_id}/`
//!   and validated with canonical path containment checks on every read/delete.
//! - Every Console turn enqueue triggers inline dispatch via
//!   `state.console_dispatcher.dispatch_console_turn(&state, owner_id, &session_id, Some(turn_id))`.
//! - Every route enforces strict owner scoping (fail closed on 401/403/404).

mod attachments;
mod branches;
mod console;
mod input_drain;
mod inputs;
mod interactions;
mod locks;
pub(crate) mod managed_token;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use attachments::{
    attachment_storage_root, fetch_attachment_blob_handler, fetch_input_attachment_preview_handler,
    image_signature_matches, parse_multipart_input, resolve_safe_attachment_path,
    sanitize_upload_filename, validate_uploaded_attachments, write_private_attachment_blob,
    AttachmentPreviewQuery, InputUpload, InputUploads, ParsedMultipartInput,
};
#[allow(unused_imports)]
pub use branches::{
    brief_digest, build_handoff_brief, build_relocation_note, create_session_branch_handler,
    create_session_continuation_handler, estimate_tokens, list_continuation_targets_handler,
    preview_continuation_brief_handler, resolve_default_target_cwd, sanitize_brief_text,
    validate_target_cwd, BriefEvent, SessionBranchCreateRequest, SessionContinuationCreateRequest,
};
#[allow(unused_imports)]
pub use console::{
    create_console_session_handler, create_console_turn_agents_handler,
    interrupt_current_console_turn_agents_handler, interrupt_current_console_turn_handler,
    launch_managed_local_this_device_handler, ConsoleSessionCreateRequest,
    ConsoleTurnCreateRequest, ManagedLocalThisDeviceLaunchRequest,
};
pub use input_drain::spawn_queued_input_recovery;
#[allow(unused_imports)]
pub use inputs::{
    cancel_live_session_input_handler, cancel_session_input_handler,
    create_session_input_agents_handler, create_session_input_handler,
    create_session_input_multipart_handler, interrupt_live_session_agents_handler,
    interrupt_live_session_handler, list_session_inputs_handler,
    send_to_live_session_agents_handler, send_to_live_session_handler,
    terminate_live_session_agents_handler, terminate_live_session_handler, ListInputsQuery,
    SessionInputRequest, SessionMessageRequest,
};
pub(crate) use inputs::{
    input_origins_for_events, list_recent_input_summaries, list_recent_input_summaries_at,
    receipts_signature,
};
#[allow(unused_imports)]
pub use interactions::{
    create_directed_input_handler, describe_directed_input_delivery,
    expire_permission_request_handler, get_permission_decision_handler,
    list_directed_inputs_handler, list_pause_requests_agents_handler, list_pause_requests_handler,
    register_permission_request_handler, render_directed_input_envelope,
    reply_to_directed_input_handler, respond_to_pause_request_agents_handler,
    respond_to_pause_request_handler, shape_permission_decision, DirectedInputCreateRequest,
    DirectedInputReplyRequest, DirectedInputsListQuery, PauseRequestResponseBody,
    PauseRequestsQuery, PermissionDecisionQuery, PermissionExpireIn, PermissionRequestIn,
};
#[allow(unused_imports)]
pub use locks::{
    get_session_lock_handler, release_session_lock_handler, SessionLock, SessionLockInfo,
    SessionLockManager,
};
#[allow(unused_imports)]
pub use managed_token::{
    issue_managed_session_token, validate_managed_session_token, ManagedSessionToken,
};

use std::collections::HashMap;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use chrono::Utc;
use longhouse_core::state_contract::SessionStateFacts;
use longhouse_core::state_projector::project_catalog_session_facts;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::agent_auth::{verify_agents_caller, AgentAuthError, AgentPrincipal};
use crate::http_util::{json_err, str_field};
use crate::routes_auth::AuthenticatedCaller;
use crate::routes_workspace::projection::{
    connected_machines_map_for_facts, inject_console_control_facts,
};
use crate::AppState;

use attachments::input_attachment_url;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

pub const SESSION_INPUT_MAX_CHARS: usize = 64_000;
pub const SESSION_INPUT_MAX_UTF8_BYTES: usize = 256 * 1024;
pub const MAX_QUEUED_PER_SESSION: usize = 50;

pub const MAX_ATTACHMENTS_PER_INPUT: usize = 4;
pub const MAX_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024; // 2 MiB
pub const MAX_MULTIPART_BODY_BYTES: usize = 12 * 1024 * 1024; // 12 MiB
/// Attachment blobs live 24 h. A queued turn whose blob expired must fail at
/// staging, before the provider is invoked: never dispatch the text without the
/// image it refers to.
pub const BLOB_RETENTION_SECS: i64 = 24 * 3600;
pub const ALLOWED_ATTACHMENT_MIMES: &[&str] =
    &["image/png", "image/jpeg", "image/webp", "image/gif"];

pub(super) const MANAGED_LOCAL_HOT_LAUNCH_LEASE_SECS: i64 = 900;
pub(super) const SESSION_LOCK_TTL_SECS: u64 = 300;
pub(super) const CONTROL_COMMAND_TIMEOUT_SECS: u64 = 15;
pub(super) const CONSOLE_CONTROL_REPLY_TIMEOUT_SECS: u64 = 10;
pub(super) const CONSOLE_STEER_REPLY_TIMEOUT_SECS: u64 = 45;
pub(super) const CONSOLE_ANSWER_PAUSE_TIMEOUT_SECS: u64 = 20;
pub(super) const MANAGED_ANSWER_PAUSE_TIMEOUT_SECS: u64 = 30;
pub(super) const NATIVE_STATE_EXPORT_TIMEOUT_SECS: u64 = 60;
// The engine's claim wait must end before the RPC timeout, so its
// withdraw-or-claim answer arrives before the dispatcher gives up. The earlier
// shape had the HTTP deadline (15 s) cancel a send 227 ms before the engine's
// matching 15 s claim wait ended, leaving the receipt `delivering` (2026-11-16).
pub(super) const ANTIGRAVITY_DURABLE_SEND_CLAIM_WAIT_SECS: f64 = 12.0;
pub(super) const ANTIGRAVITY_DURABLE_SEND_RPC_TIMEOUT_SECS: u64 = 25;
pub(super) const ANTIGRAVITY_STEER_CLAIM_WAIT_SECS: f64 = 12.0;
pub(super) const ANTIGRAVITY_STEER_RPC_TIMEOUT_SECS: u64 = 25;

pub(super) const INPUT_INTENT_AUTO: &str = "auto";
pub(super) const INPUT_INTENT_STEER: &str = "steer";
pub(super) const INPUT_INTENT_FOLLOW_UP: &str = "follow_up";

pub(super) const INPUT_STATUS_QUEUED: &str = "queued";
pub(super) const INPUT_STATUS_DELIVERING: &str = "delivering";
pub(super) const INPUT_STATUS_DELIVERED: &str = "delivered";
pub(super) const INPUT_STATUS_FAILED: &str = "failed";
pub(super) const INPUT_STATUS_CANCELLED: &str = "cancelled";

pub(super) const INPUT_FAILED_STATUS: StatusCode = StatusCode::FAILED_DEPENDENCY; // 424
pub(super) const INPUT_OUTCOME_UNKNOWN_STATUS: StatusCode = StatusCode::SERVICE_UNAVAILABLE; // 503

pub(super) const TURN_START_DISPATCHABLE_ACTIVITY_STATES: &[&str] = &["quiescent", "blocked"];
pub(super) const STEERABLE_ACTIVITY_STATES: &[&str] = &["thinking", "executing"];

pub(super) const REPLY_TRANSPORT_CLAUDE_PULL: &str = "claude_pretooluse_pull";
pub(super) const REPLY_TRANSPORT_CURSOR_POLL: &str = "cursor_permission_poll";
pub(super) const REPLY_TRANSPORT_CONSOLE_PUSH: &str = "console_push";
pub(super) const PERMISSION_GATE_SOURCE: &str = "claude_permission_gate";
pub(super) const CURSOR_PERMISSION_GATE_SOURCE: &str = "cursor_permission_gate";

pub(super) const CURRENT_SESSION_HEADER: &str = "x-longhouse-session-id";
pub(super) const CONSOLE_STEER_ATTACHMENTS_CAPABILITY: &str = "console.turn_steer_attachments";
pub(super) const EXPORT_NATIVE_STATE_COMMAND: &str = "session.export_native_state";
pub(super) const ANTIGRAVITY_NATIVE_FORK_CAPABILITY: &str = "antigravity.native_fork";

pub(super) const DIRECTED_INPUT_PROVIDERS: &[&str] = &["claude", "codex", "omp", "opencode", "cursor", "pi"];
// Cross-device continuation picks one explicit mechanism from the provider's
// store format. `native_fork` (the target machine downloads the parent's
// verbatim raw transcript and the provider CLI forks it into a fresh child id)
// is only for providers whose open file fork was probed across directories and
// fresh homes: Claude and Codex. Closed-store providers (Cursor) and providers
// not yet proven (Pi, OMP, OpenCode), or a Claude/Codex parent with no raw
// archive yet, get a `handoff_brief`: a fresh native Console session whose first
// turn carries a bounded brief built from normalized events, with a
// deterministic file/command ledger (never an LLM summary) and a recall pointer
// to the parent session. Antigravity forks through its own exported native
// state (`NATIVE_STATE_FORK_PROVIDERS`). Transcript shipping stays one-way from
// each machine to Longhouse; no two-way sync of provider stores.
pub(super) const CROSS_DEVICE_NATIVE_FORK_PROVIDERS: &[&str] = &["claude", "codex"];
pub(super) const NATIVE_STATE_FORK_PROVIDERS: &[&str] = &["antigravity"];

pub(super) const BRIEF_TOKEN_LIMIT: usize = 32_000;
pub(super) const BRIEF_BYTE_LIMIT: usize = 90_000;
pub(super) const BRIEF_MAX_FILES: usize = 25;
pub(super) const BRIEF_MAX_COMMANDS: usize = 12;
pub(super) const BRIEF_MAX_COMMAND_CHARS: usize = 120;
pub(super) const BRIEF_EVENTS_FETCH_LIMIT: usize = 200;
// Live opens read a median of 2 manifest objects (p90 5, p99 47), so one page
// covers nearly every open and the rest continue by keyset.
pub(super) const RENDER_MANIFEST_PAGE_LIMIT: usize = 64;

pub(super) const MEDIA_URL_TOKEN_TTL_SECS: i64 = 24 * 3600;
pub(super) const MEDIA_URL_TOKEN_VERSION: &str = "1";

pub(super) const MANAGED_CONTROL_COMMAND_PREFIX: &str = "managed-control:";
pub(super) const MANAGED_CONTROL_COMMAND_ID_MAX_CHARS: usize = 96;
pub(super) const MANAGED_CONTROL_COMMAND_SEND_TEXT: &str = "session.send_text";
pub(super) const MANAGED_CONTROL_COMMAND_STEER_TEXT: &str = "session.steer_text";
pub(super) const MANAGED_CONTROL_COMMAND_INTERRUPT: &str = "session.interrupt";
pub(super) const MANAGED_CONTROL_COMMAND_TERMINATE: &str = "session.terminate";
pub(super) const MANAGED_CONTROL_COMMAND_ANSWER_PAUSE: &str = "session.answer_pause";
pub(super) const CONSOLE_TURN_INTERRUPT_COMMAND: &str = "session.turn.interrupt";
pub(super) const CONSOLE_INVOCATION_CLOSE_COMMAND: &str = "session.invocation.close";
pub(super) const CONSOLE_TURN_STEER_COMMAND: &str = "session.turn.steer";
pub(super) const CONSOLE_ANSWER_PAUSE_COMMAND: &str = "session.answer_pause";


/// Per-tenant runtime state for live session chat & lock coordination.
/// Wired into `AppState` as `pub session_chat: Arc<routes_session_chat::SessionChatRuntimeState>`.
#[derive(Debug, Default)]
pub struct SessionChatRuntimeState {
    pub locks: SessionLockManager,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router() -> Router<AppState> {
    Router::new()
        // Console & managed-local creation
        .route(
            "/api/sessions/console",
            post(create_console_session_handler),
        )
        .route(
            "/api/sessions/managed-local/this-device",
            post(launch_managed_local_this_device_handler),
        )
        // Session input & multipart attachments
        .route(
            "/api/sessions/{session_id}/input",
            post(create_session_input_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/input",
            post(create_session_input_agents_handler),
        )
        .route(
            "/api/sessions/{session_id}/inputs-multipart",
            post(create_session_input_multipart_handler).layer(
                axum::extract::DefaultBodyLimit::max(MAX_MULTIPART_BODY_BYTES),
            ),
        )
        .route(
            "/api/sessions/{session_id}/inputs",
            get(list_session_inputs_handler),
        )
        .route(
            "/api/sessions/{session_id}/inputs/{input_id}",
            delete(cancel_session_input_handler),
        )
        .route(
            "/api/sessions/{session_id}/inputs/live/{live_input_id}",
            delete(cancel_live_session_input_handler),
        )
        .route(
            "/api/sessions/{session_id}/input-attachments/{client_request_id}/{index}",
            get(fetch_input_attachment_preview_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/inputs/{input_id}/attachments/{attachment_id}/blob",
            get(fetch_attachment_blob_handler),
        )
        // Explicit live send / interrupt / terminate
        .route(
            "/api/sessions/{session_id}/send-live",
            post(send_to_live_session_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/send-live",
            post(send_to_live_session_agents_handler),
        )
        .route(
            "/api/sessions/{session_id}/interrupt-live",
            post(interrupt_live_session_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/interrupt-live",
            post(interrupt_live_session_agents_handler),
        )
        .route(
            "/api/sessions/{session_id}/terminate-live",
            post(terminate_live_session_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/terminate-live",
            post(terminate_live_session_agents_handler),
        )
        // Console turns & current turn interrupt
        .route(
            "/api/agents/sessions/{session_id}/turns",
            post(create_console_turn_agents_handler),
        )
        .route(
            "/api/sessions/{session_id}/turns/current/interrupt",
            post(interrupt_current_console_turn_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/turns/current/interrupt",
            post(interrupt_current_console_turn_agents_handler),
        )
        // Branches & continuations
        .route(
            "/api/sessions/{session_id}/branches",
            post(create_session_branch_handler),
        )
        .route(
            "/api/sessions/{session_id}/continuation-brief",
            get(preview_continuation_brief_handler),
        )
        .route(
            "/api/sessions/{session_id}/continuation-targets",
            get(list_continuation_targets_handler),
        )
        .route(
            "/api/sessions/{session_id}/continuations",
            post(create_session_continuation_handler),
        )
        // Session lock inspection & release
        .route(
            "/api/sessions/{session_id}/lock",
            get(get_session_lock_handler).delete(release_session_lock_handler),
        )
        // Pause requests (questions & approvals)
        .route(
            "/api/sessions/{session_id}/pause-requests",
            get(list_pause_requests_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/pause-requests",
            get(list_pause_requests_agents_handler),
        )
        .route(
            "/api/sessions/{session_id}/pause-requests/{pause_request_id}/response",
            post(respond_to_pause_request_handler),
        )
        .route(
            "/api/agents/sessions/{session_id}/pause-requests/{pause_request_id}/response",
            post(respond_to_pause_request_agents_handler),
        )
        // Permission-gate hook surface (session-scoped zst_ hook token)
        .route(
            "/api/agents/permission-requests",
            post(register_permission_request_handler),
        )
        .route(
            "/api/agents/permission-decision",
            get(get_permission_decision_handler),
        )
        .route(
            "/api/agents/permission-requests/{pause_request_id}/expire",
            post(expire_permission_request_handler),
        )
        // Agent-to-agent directed inputs (session-scoped zst_ coordination token)
        .route(
            "/api/agents/directed-inputs",
            get(list_directed_inputs_handler).post(create_directed_input_handler),
        )
        .route(
            "/api/agents/directed-inputs/{directed_input_id}/reply",
            post(reply_to_directed_input_handler),
        )
}

// ---------------------------------------------------------------------------
// Small utility helpers
// ---------------------------------------------------------------------------

pub(super) fn sha256_hex_bytes(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

pub(super) fn uuid_v5_namespace_url(name: &str) -> Uuid {
    // RFC 4122 UUIDv5 under NAMESPACE_URL using ring SHA-1 (no extra cargo feature needed).
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(Uuid::NAMESPACE_URL.as_bytes());
    ctx.update(name.as_bytes());
    let digest = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

pub(super) fn control_operation_uuid(command_id: &str) -> String {
    let ns = uuid_v5_namespace_url("https://longhouse.ai/managed-control/operation");
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    ctx.update(ns.as_bytes());
    ctx.update(command_id.as_bytes());
    let digest = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).hyphenated().to_string()
}

pub(super) fn parse_uuid_400(raw: &str, label: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw.trim())
        .map_err(|_| json_err(StatusCode::BAD_REQUEST, format!("Invalid {label}: {raw}")))
}

pub(super) fn parse_uuid_404(raw: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw.trim()).map_err(|_| json_err(StatusCode::NOT_FOUND, "not found"))
}

pub(super) fn ptr_str<'a>(obj: &'a Value, ptr: &str) -> Option<&'a str> {
    obj.pointer(ptr)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn validate_session_input_utf8_size(value: &str) -> Result<(), String> {
    if value.chars().count() > SESSION_INPUT_MAX_CHARS {
        return Err(format!(
            "Message exceeds {SESSION_INPUT_MAX_CHARS} character limit"
        ));
    }
    if value.len() > SESSION_INPUT_MAX_UTF8_BYTES {
        return Err(format!(
            "Message exceeds {} KiB UTF-8 limit",
            SESSION_INPUT_MAX_UTF8_BYTES / 1024
        ));
    }
    Ok(())
}

/// A slash command's name and arguments, or `None` for text and `//`
/// literals. The engine's `longhouse_core::slash_input::classify` decides the
/// same; a test holds the two equal.
pub(crate) fn slash_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim_start().strip_prefix('/')?;
    if rest.starts_with('/') {
        return None;
    }
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let name = &rest[..end];
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.'));
    valid.then(|| (name, rest[end..].trim()))
}

pub fn is_slash_command(text: &str) -> bool {
    slash_command(text).is_some()
}

pub(super) fn shlex_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-' | b'_'
                )
        })
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

pub(crate) fn attachments_supported(provider: &str, mode: &str) -> bool {
    matches!(
        (
            provider.trim().to_ascii_lowercase().as_str(),
            mode.trim().to_ascii_lowercase().as_str()
        ),
        (
            "codex" | "opencode" | "pi" | "omp" | "claude" | "cursor" | "antigravity",
            "helm" | "console"
        )
    )
}

/// The generated provider contract (schemas/managed_providers.yml).
const PROVIDER_CONTRACTS_JSON: &str =
    include_str!("../../../../../server/zerg/config/managed_provider_contracts.json");

/// `slash_commands.runs_mid_turn` per `(provider, mode)`: the commands a
/// provider runs inside a running turn without starting one of its own, as
/// its terminal does (Codex `/goal clear`). A list covers both modes.
fn runs_mid_turn_entries() -> &'static HashMap<(String, String), Vec<String>> {
    static ENTRIES: std::sync::OnceLock<HashMap<(String, String), Vec<String>>> =
        std::sync::OnceLock::new();
    ENTRIES.get_or_init(|| {
        let contract: Value =
            serde_json::from_str(PROVIDER_CONTRACTS_JSON).unwrap_or(Value::Null);
        let strings = |value: Option<&Value>| -> Vec<String> {
            value
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut entries = HashMap::new();
        for item in contract["providers"].as_array().into_iter().flatten() {
            let Some(provider) = item["provider"].as_str() else {
                continue;
            };
            let raw = &item["slash_commands"]["runs_mid_turn"];
            for mode in ["helm", "console"] {
                let listed = if raw.is_object() {
                    strings(raw.get(mode))
                } else {
                    strings(Some(raw))
                };
                if !listed.is_empty() {
                    entries.insert((provider.to_string(), mode.to_string()), listed);
                }
            }
        }
        entries
    })
}

/// Whether a send of `text` in `mode` is a command the provider runs inside a
/// running turn without starting one: it is delivered at once, in any turn
/// state. Every other slash command may start a turn of its own and waits for
/// the turn boundary. Entry grammar (as `slash_runs_mid_turn` in
/// managed_provider_contract_manifest.py): `name` matches any arguments or
/// none, `name *` only with arguments, `name args` only those, in any case.
pub(crate) fn slash_command_runs_mid_turn(provider: &str, mode: &str, text: &str) -> bool {
    let Some((name, args)) = slash_command(text) else {
        return false;
    };
    let key = (provider.trim().to_ascii_lowercase(), mode.to_string());
    let Some(entries) = runs_mid_turn_entries().get(&key) else {
        return false;
    };
    entries.iter().any(|entry| {
        let (entry_name, entry_args) = entry.split_once(' ').unwrap_or((entry, ""));
        entry_name == name
            && (entry_args.is_empty()
                || (entry_args == "*" && !args.is_empty())
                || entry_args.eq_ignore_ascii_case(args))
    })
}

pub(crate) fn provider_supports_helm_steer(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "claude" | "codex" | "opencode" | "antigravity" | "pi" | "omp"
    )
}

pub(crate) fn console_provider_supports_steer(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "claude" | "codex" | "opencode" | "pi" | "omp" | "antigravity"
    )
}

pub(super) fn provider_supports_console(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_lowercase().as_str(),
        "claude" | "codex" | "opencode" | "pi" | "omp" | "cursor" | "antigravity"
    )
}

pub(super) fn provider_supports_coordination_tools(provider: &str) -> bool {
    DIRECTED_INPUT_PROVIDERS.contains(&provider.trim().to_ascii_lowercase().as_str())
}

/// Reasoning effort is chosen by Longhouse at launch, like the model, and is
/// stored in the thread's `provider_config` as `effort`. A provider with no
/// levels refuses one. A level is explicit: nothing is inferred from provider
/// memory (Codex, OMP and Pi keep an effort once one is sent, so "send
/// nothing" cannot mean default). The provider may still clamp it downward; what
/// ran is read from the transcript, not from this value. The same level table
/// is repeated in `control_dispatch.rs` and catalogd `store_console_turns.rs`.
pub(super) fn resolve_console_effort(
    provider: &str,
    raw: Option<&str>,
    allow_clear: bool,
) -> Result<Option<String>, String> {
    let harness = provider.trim().to_ascii_lowercase();
    let allowed: Option<&[&str]> = match harness.as_str() {
        "claude" => Some(&["low", "medium", "high", "xhigh", "max"]),
        "codex" => Some(&[
            "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        "omp" => Some(&[
            "off", "minimal", "low", "medium", "high", "xhigh", "max", "auto",
        ]),
        "pi" => Some(&["off", "minimal", "low", "medium", "high", "xhigh", "max"]),
        "opencode" => Some(&[
            "off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
        ]),
        _ => None,
    };
    let effort = raw
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let Some(levels) = allowed else {
        if effort.is_some() {
            let label = if harness.is_empty() {
                provider
            } else {
                harness.as_str()
            };
            return Err(format!(
                "{label} Console sessions do not take a reasoning effort"
            ));
        }
        return Ok(None);
    };
    let Some(level) = effort else {
        let _ = allow_clear;
        return Ok(None);
    };
    if !levels.contains(&level.as_str()) {
        return Err(format!("effort must be one of: {}", levels.join(", ")));
    }
    Ok(Some(level))
}

pub(super) fn provider_display_name(provider: Option<&str>) -> &'static str {
    match provider.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "opencode" => "OpenCode",
        "omp" => "OMP",
        "pi" => "Pi",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        _ => "The agent",
    }
}

pub(super) fn managed_control_command_id(session_id: &str, command_type: &str, seed: &str) -> String {
    let candidate = format!("{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{seed}");
    if candidate.len() <= MANAGED_CONTROL_COMMAND_ID_MAX_CHARS {
        return candidate;
    }
    let digest = &sha256_hex_bytes(seed.as_bytes())[..20];
    format!("{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{digest}")
}

pub(super) fn console_steer_command_id(run_id: &str, client_request_id: &str) -> String {
    format!("{run_id}:steer:{client_request_id}")
}

pub(super) fn parse_current_session_header(headers: &HeaderMap) -> Result<Option<Uuid>, Response> {
    let Some(raw_val) = headers.get(CURRENT_SESSION_HEADER) else {
        return Ok(None);
    };
    let raw = raw_val.to_str().unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(None);
    }
    Uuid::parse_str(raw).map(Some).map_err(|_| {
        json_err(
            StatusCode::BAD_REQUEST,
            "X-Longhouse-Session-Id must be a valid UUID",
        )
    })
}

pub(super) fn extract_agents_token_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-agents-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) async fn verify_device_agents_caller(
    headers: &HeaderMap,
    state: &AppState,
) -> Result<AgentPrincipal, Response> {
    parse_current_session_header(headers)?;
    match verify_agents_caller(headers, state).await {
        Ok(p) => Ok(p),
        Err(AgentAuthError::Http(code, body)) => Err((code, Json(body)).into_response()),
    }
}

pub(super) fn require_browser_caller_own_device(
    caller: &AuthenticatedCaller,
    session: &LoadedSession,
    action: &str,
) -> Result<(), Response> {
    let Some(ref dc) = caller.device_credential else {
        return Ok(());
    };
    let sess_device = session.device_id.as_deref().unwrap_or("").trim();
    if sess_device.is_empty() || dc.device_id != sess_device {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            json!({
                "code": "device_token_wrong_machine",
                "message": format!("A device token can only {action} for sessions on its own machine."),
            }),
        ));
    }
    Ok(())
}

pub(super) fn require_agent_caller_own_device(
    principal: &AgentPrincipal,
    session: &LoadedSession,
    auth_disabled: bool,
    action: &str,
) -> Result<(), Response> {
    if auth_disabled {
        return Ok(());
    }
    let tok_dev = principal.device_id.as_deref().unwrap_or("").trim();
    let sess_dev = session.device_id.as_deref().unwrap_or("").trim();
    if tok_dev.is_empty() || sess_dev.is_empty() || tok_dev != sess_dev {
        return Err(json_err(
            StatusCode::FORBIDDEN,
            json!({
                "code": "device_token_wrong_machine",
                "message": format!("A device token can only {action} for sessions on its own machine."),
            }),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Owner-scoped session snapshot loading via catalogd
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct LoadedSession {
    pub(super) id: String,
    pub(super) uuid: Uuid,
    pub(super) provider: String,
    pub(super) device_id: Option<String>,
    pub(super) device_name: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) project: Option<String>,
    pub(super) git_repo: Option<String>,
    pub(super) git_branch: Option<String>,
    pub(super) summary_title: Option<String>,
    pub(super) anchor_title: Option<String>,
    pub(super) provider_session_id: Option<String>,
    pub(super) primary_thread_id: Option<String>,
    #[allow(dead_code)]
    pub(super) last_activity_at: Option<String>,
    pub(super) command_family: Option<String>,
    #[allow(dead_code)]
    pub(super) legacy_facts: Value,
    pub(super) session_state: SessionStateFacts,
    pub(super) ancestor_session_ids: Vec<Uuid>,
}

impl LoadedSession {
    fn is_console(&self) -> bool {
        self.command_family.as_deref() == Some("console_turn")
            || self.session_state.mode == "console"
    }

    fn block_reason(&self) -> Option<&'static str> {
        if self.session_state.disposition.state == "closed" {
            return Some("session_closed");
        }
        if let Some(ref run) = self.session_state.run {
            if run.lifecycle == "ended" && !self.is_console() {
                return Some("run_ended");
            }
        }
        None
    }

    /// Machine/device-token input must never resurrect a closed session or a
    /// session the user explicitly marked Done.
    pub(super) fn automated_input_block_reason(&self) -> Option<(&'static str, &'static str)> {
        if self.session_state.disposition.state == "closed" {
            return Some((
                "session_closed",
                "This session is closed. Automated input cannot reopen a closed session.",
            ));
        }
        if self.session_state.done_at.is_some() && self.session_state.working_set != "open" {
            return Some((
                "session_done",
                "This session is marked Done. Automated input cannot reopen a finished session.",
            ));
        }
        None
    }

    fn capability_available(&self, capability: &str) -> bool {
        let Some(ref ctrl) = self.session_state.control else {
            return false;
        };
        match capability {
            "send" => {
                ctrl.actions.send_input.state == "available"
                    || ctrl.actions.start_turn.state == "available"
            }
            "interrupt" => ctrl.actions.interrupt.state == "available",
            "terminate" => ctrl.actions.terminate.state == "available",
            "branch" => ctrl.actions.branch.state == "available",
            _ => false,
        }
    }
}

pub(super) async fn load_owned_session(
    state: &AppState,
    raw_session_id: &str,
    owner_id: i64,
) -> Result<LoadedSession, Response> {
    let session_uuid = parse_uuid_400(raw_session_id, "session id")?;
    let sid = session_uuid.hyphenated().to_string();

    let snapshot = state
        .catalog
        .call(
            "session.shadow_state.read.v2",
            json!({
                "session_id": sid,
                "owner_id": owner_id,
            }),
        )
        .await
        .map_err(|err| {
            json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code": "catalog_unavailable", "message": format!("catalogd session read failed: {err}")}),
            )
        })?;

    let found = snapshot
        .get("found")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && snapshot.get("legacy_facts").is_some_and(|v| !v.is_null());
    if !found {
        return Err(json_err(
            StatusCode::NOT_FOUND,
            format!("Session {raw_session_id} not found"),
        ));
    }

    let mut legacy_facts = snapshot
        .get("legacy_facts")
        .cloned()
        .unwrap_or_else(|| json!({}));

    // Defense-in-depth owner verification against facts["owner_id"] if populated.
    if let Some(bound_owner) = legacy_facts.get("owner_id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    }) {
        if bound_owner != owner_id {
            return Err(json_err(
                StatusCode::NOT_FOUND,
                format!("Session {raw_session_id} not found"),
            ));
        }
    }

    let commit_seq = snapshot
        .get("commit_seq")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let observed_at = str_field(&snapshot, "observed_at")
        .map(String::from)
        .unwrap_or_else(|| Utc::now().to_rfc3339());
    let connected_by_id = connected_machines_map_for_facts(state, owner_id, &legacy_facts).await;
    inject_console_control_facts(&mut legacy_facts, &connected_by_id);
    let row = json!({
        "facts": &legacy_facts,
        "heads_truncated": snapshot.get("heads_truncated").cloned().unwrap_or(json!(false)),
        "heads": snapshot.get("heads").cloned().unwrap_or(json!([])),
    });
    let proj = project_catalog_session_facts(&row, commit_seq, &observed_at);

    let provider = ptr_str(&legacy_facts, "/catalog/provider")
        .unwrap_or("claude")
        .to_ascii_lowercase();
    let device_id = ptr_str(&legacy_facts, "/catalog/device_id").map(String::from);
    let device_name = ptr_str(&legacy_facts, "/catalog/device_name")
        .or_else(|| ptr_str(&legacy_facts, "/catalog/device_id"))
        .map(String::from);
    let cwd = ptr_str(&legacy_facts, "/catalog/cwd").map(String::from);
    let project = ptr_str(&legacy_facts, "/catalog/project").map(String::from);
    let git_repo = ptr_str(&legacy_facts, "/catalog/git_repo").map(String::from);
    let git_branch = ptr_str(&legacy_facts, "/catalog/git_branch").map(String::from);
    let summary_title = ptr_str(&legacy_facts, "/card/summary_title")
        .or_else(|| ptr_str(&legacy_facts, "/catalog/summary_title"))
        .map(String::from);
    let anchor_title = ptr_str(&legacy_facts, "/catalog/anchor_title").map(String::from);
    let primary_thread_id = ptr_str(&legacy_facts, "/catalog/primary_thread_id").map(String::from);

    let provider_session_id = ptr_str(&legacy_facts, "/catalog/provider_session_id")
        .or_else(|| {
            legacy_facts
                .get("aliases")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find_map(|a| {
                        if str_field(a, "alias_kind") == Some("provider_session_id") {
                            str_field(a, "alias_value")
                        } else {
                            None
                        }
                    })
                })
        })
        .map(String::from);

    // Determine command family: console_turn if mode == "console" or origin_kind == "console".
    let origin_kind = ptr_str(&legacy_facts, "/catalog/origin_kind");
    let command_family = if proj.session_state.mode == "console" || origin_kind == Some("console") {
        Some("console_turn".to_string())
    } else {
        None
    };

    let mut ancestor_session_ids = Vec::new();
    if let Some(arr) = legacy_facts
        .pointer("/continuation_lineage/path_session_ids")
        .and_then(Value::as_array)
    {
        for item in arr {
            if let Some(u) = item.as_str().and_then(|s| Uuid::parse_str(s).ok()) {
                ancestor_session_ids.push(u);
            }
        }
    }

    Ok(LoadedSession {
        id: sid,
        uuid: session_uuid,
        provider,
        device_id,
        device_name,
        cwd,
        project,
        git_repo,
        git_branch,
        summary_title,
        anchor_title,
        provider_session_id,
        primary_thread_id,
        last_activity_at: proj.last_activity_at,
        command_family,
        legacy_facts,
        session_state: proj.session_state,
        ancestor_session_ids,
    })
}

pub(super) fn assert_live_session_action_available(
    session: &LoadedSession,
    action: &str,
) -> Result<(), Response> {
    if let Some(reason) = session.block_reason() {
        return Err(json_err(
            StatusCode::CONFLICT,
            json!({
                "error_code": reason,
                "message": if reason == "session_closed" { "This session is closed." } else { "This run has ended." },
            }),
        ));
    }
    if session.capability_available(action) {
        return Ok(());
    }
    Err(json_err(
        StatusCode::CONFLICT,
        "This session does not have a live Longhouse control channel.",
    ))
}

pub(super) fn require_agent_session_open_for_input(session: &LoadedSession) -> Result<(), Response> {
    if let Some((code, message)) = session.automated_input_block_reason() {
        return Err(json_err(
            StatusCode::CONFLICT,
            json!({
                "code": code,
                "error_code": code,
                "message": message,
                "disposition": "rejected",
            }),
        ));
    }
    Ok(())
}

fn sanitize_automated_source(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub(super) fn resolve_automated_input_source(
    explicit_source: Option<&str>,
    headers: &HeaderMap,
    principal: &AgentPrincipal,
) -> String {
    if let Some(clean) = explicit_source.and_then(sanitize_automated_source) {
        return clean;
    }
    if let Some(ua) = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
    {
        let token = ua
            .split_whitespace()
            .next()
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("");
        if let Some(clean) = sanitize_automated_source(token) {
            return clean;
        }
    }
    if let Some(dev) = principal
        .device_id
        .as_deref()
        .and_then(sanitize_automated_source)
    {
        return format!("device:{dev}");
    }
    "automation".to_string()
}

/// Machine/device-token input must never speak in the human user's unattributed
/// voice. Slash commands pass through untouched so provider controls still work.
pub(super) fn wrap_automated_input_text(text: &str, source: &str) -> String {
    if is_slash_command(text) {
        return text.to_string();
    }
    let trimmed = text.trim();
    if trimmed.starts_with("<automated ") && trimmed.ends_with("</automated>") {
        return text.to_string();
    }
    // A `//` literal is unescaped downstream only while it leads the text; once
    // wrapped it no longer does, so drop the escaping slash here.
    let text = match text.trim_start().strip_prefix("//") {
        Some(rest) => format!("/{rest}"),
        None => text.to_string(),
    };
    let safe_source = sanitize_automated_source(source).unwrap_or_else(|| "automation".to_string());
    format!("<automated source=\"{safe_source}\">\n{text}\n</automated>")
}

pub(super) fn stamp_owner_input_soon(state: &AppState, session_id: &str, owner_id: i64) {
    let catalog = state.catalog.clone();
    let sid = session_id.to_string();
    tokio::spawn(async move {
        let now = Utc::now().to_rfc3339();
        let _ = catalog
            .call(
                "session.preferences.update.v2",
                json!({
                    "session_id": sid,
                    "owner_id": owner_id,
                    "observed_at": now,
                    "last_user_input_at": now,
                }),
            )
            .await;
    });
}

// ---------------------------------------------------------------------------
// Input error detail & receipt projection helpers
// ---------------------------------------------------------------------------

pub(super) fn input_error_detail(
    code: &str,
    message: &str,
    disposition: &str,
    delivery_status: Option<&str>,
    client_request_id: Option<&str>,
    live_input_id: Option<&str>,
    turn: Option<Value>,
) -> Value {
    let mut map = Map::new();
    map.insert("code".to_string(), json!(code));
    map.insert("error_code".to_string(), json!(code));
    map.insert("message".to_string(), json!(message));
    map.insert("disposition".to_string(), json!(disposition));
    if let Some(ds) = delivery_status {
        map.insert("delivery_status".to_string(), json!(ds));
    }
    if let Some(crid) = client_request_id {
        map.insert("client_request_id".to_string(), json!(crid));
    }
    if let Some(lid) = live_input_id {
        map.insert("live_input_id".to_string(), json!(lid));
    }
    if let Some(t) = turn {
        map.insert("turn".to_string(), t);
    }
    Value::Object(map)
}

pub(super) fn normalize_failure_code(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "turn_not_steerable" => "turn_ended".to_string(),
        "steer_outcome_unknown" | "provider_unknown" | "provider_delivery_unknown" => {
            "delivery_unknown".to_string()
        }
        "provider_auth_missing" | "provider_auth_invalid" | "provider_auth_helper_failed" => {
            "provider_auth_required".to_string()
        }
        "idempotency_conflict" => "input_conflict".to_string(),
        "cancelled" => "input_cancelled".to_string(),
        "max_delivery_attempts" => "delivery_expired".to_string(),
        "attachment_rejected" => "attachment_store_failed".to_string(),
        "adapter_unavailable" => "provider_unsupported".to_string(),
        "machine_offline" | "device_offline" | "control_disconnected" => {
            "machine_unreachable".to_string()
        }
        "steer_refused" | "dispatch_rejected" | "input_failed" => "steer_failed".to_string(),
        other => other.to_string(),
    }
}

pub(super) fn input_failure_retryable(code: Option<&str>) -> bool {
    let Some(c) = code else {
        return false;
    };
    matches!(
        normalize_failure_code(c).as_str(),
        "provider_auth_required"
            | "provider_launch_failed"
            | "provider_model_unavailable"
            | "provider_not_found"
            | "model_not_found"
            | "cwd_not_found"
            | "send_failed"
            | "pi_native_send_failed"
            | "omp_native_send_failed"
            | "steer_failed"
            | "steer_not_accepted"
    )
}

pub(super) fn input_failure_sentence(
    code: Option<&str>,
    provider: Option<&str>,
    detail: Option<&str>,
) -> String {
    let key = code.map(normalize_failure_code).unwrap_or_default();
    let agent = provider_display_name(provider);
    match key.as_str() {
        "turn_ended" => "The turn finished before your message arrived, so it was not added. Send it again to start a new turn.".to_string(),
        "steer_requires_active_turn" => "Nothing is running to steer right now. Send it again to start a new turn.".to_string(),
        "delivery_unknown" => "Longhouse lost contact with the machine before it confirmed this message. It may still arrive, so check the conversation before sending it again.".to_string(),
        "input_receipt_unknown" => "Longhouse could not confirm this message was saved. Send it again; it will not be sent twice.".to_string(),
        "input_dispatch_in_flight" => "This message is still being sent. Wait a moment before sending it again.".to_string(),
        "delivery_interrupted" => "Longhouse restarted while sending this message, so it was not delivered. Send it again.".to_string(),
        "delivery_expired" => "This message waited too long to be delivered and was dropped. Send it again if you still need it.".to_string(),
        "runtime_draining" => "Longhouse is restarting. Your message will send once it is back.".to_string(),
        "machine_unreachable" => "The machine running this session is offline, so the message was not sent. Send it again once it is back online.".to_string(),
        "attachments_unsupported" => format!("{agent} cannot take images in this session. Remove the image and send again."),
        "attachment_store_failed" => "Longhouse could not save the attached image. Attach it again and resend.".to_string(),
        "input_queue_full" => "Too many messages are already waiting for this session. Wait for the agent to catch up, then send again.".to_string(),
        "input_cancelled" => "This message was cancelled before it was sent.".to_string(),
        "superseded_by_console_turn" => "This queued message was cancelled because the conversation continued from Longhouse. Send it again if you still need it.".to_string(),
        "input_conflict" => "A different message was already sent with this one's ID. Send it again as a new message.".to_string(),
        "input_already_rejected" => "This message was already refused. Send it again as a new message.".to_string(),
        "input_not_claimed" => format!("{agent} did not pick up this message in its terminal. Check that the session is still open on its machine, then send again."),
        "turn_active" => format!("{agent} was busy with another turn and did not take this message. Send it again when the turn ends."),
        _ => detail
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| format!("{agent} could not process this message.")),
    }
}

/// Where one send stands, for every client to draw. A pure function of the
/// receipt's facts, so web and iOS cannot disagree about it. The ladder is
/// the order the web outbox always read a receipt in:
///
/// - `durable_event_id` set: the transcript shows it, so `delivered`.
/// - `failed` with a delivery-unknown code: `unconfirmed`.
/// - A delivery-unknown or runtime-draining code on any other status, or a
///   Console turn still running whose machine has been quiet (`is_fresh` is
///   not true): `waiting_for_machine` if the machine is not connected; for
///   the error code alone `delivered` if the receipt says so, else `sending`;
///   for a quiet turn `stale`, whatever the receipt says. A quiet turn on an
///   already delivered receipt stays `stale`, not `delivered`: web draws that
///   row as "Delivered" with the no-recent-signal caveat, and only `stale`
///   carries the caveat. A client reads the receipt's `status` to tell
///   whether the provider already holds the message.
/// - Console turn `queued`: `queued`.
/// - A fresh Console turn starting, active or draining: `waiting_for_machine`,
///   else by receipt status (`queued`; `starting` while a non-steer message
///   is not held yet, else `sending`; `delivered`; `failed`; a cancelled
///   receipt on a running turn is `unconfirmed`).
/// - Receipt `delivering`: `waiting_for_machine`, else `sending`.
/// - Receipt `queued`: `queued`.
/// - Receipt `delivered`: `failed` if its turn failed before the transcript
///   recorded it, else `delivered`.
/// - Receipt `failed`, or `cancelled` with an error: `failed`.
/// - Anything else (a `cancelled` receipt with no error): `cancelled`.
pub(super) fn receipt_delivery(
    status: &str,
    intent: &str,
    last_error: Option<&str>,
    waiting_for_machine: bool,
    has_durable_event: bool,
    turn_state: Option<&str>,
    turn_is_fresh: bool,
) -> &'static str {
    if has_durable_event {
        return "delivered";
    }
    let error_code = last_error
        .map(|e| e.split(':').next().unwrap_or("").trim().to_ascii_lowercase())
        .unwrap_or_default();
    let provider_unknown = matches!(
        error_code.as_str(),
        "delivery_unknown" | "provider_unknown" | "provider_delivery_unknown" | "input_receipt_unknown"
    );
    if status == INPUT_STATUS_FAILED && provider_unknown {
        return "unconfirmed";
    }
    let unknown_error = provider_unknown || error_code == "runtime_draining";
    let running_turn = matches!(turn_state, Some("queued" | "starting" | "active" | "draining"));
    if unknown_error || (running_turn && !turn_is_fresh) {
        return if waiting_for_machine {
            "waiting_for_machine"
        } else if unknown_error {
            if status == INPUT_STATUS_DELIVERED { "delivered" } else { "sending" }
        } else {
            "stale"
        };
    }
    if turn_state == Some("queued") {
        return "queued";
    }
    if running_turn {
        if waiting_for_machine {
            return "waiting_for_machine";
        }
        return match status {
            INPUT_STATUS_QUEUED => "queued",
            INPUT_STATUS_DELIVERING => {
                if intent != INPUT_INTENT_STEER && matches!(turn_state, Some("starting" | "active")) {
                    "starting"
                } else {
                    "sending"
                }
            }
            INPUT_STATUS_DELIVERED => "delivered",
            INPUT_STATUS_FAILED => "failed",
            _ => "unconfirmed",
        };
    }
    match status {
        INPUT_STATUS_DELIVERING if waiting_for_machine => "waiting_for_machine",
        INPUT_STATUS_DELIVERING => "sending",
        INPUT_STATUS_QUEUED => "queued",
        INPUT_STATUS_DELIVERED if turn_state == Some("failed") => "failed",
        INPUT_STATUS_DELIVERED => "delivered",
        INPUT_STATUS_FAILED => "failed",
        "cancelled" if last_error.is_some() => "failed",
        _ => "cancelled",
    }
}

pub(super) fn project_receipt_summary(receipt: &Value, owner_id: i64, jwt_secret: Option<&str>) -> Value {
    let receipt_id = str_field(receipt, "id");
    let session_id = str_field(receipt, "session_id").unwrap_or("");
    let client_request_id = str_field(receipt, "client_request_id");
    let durable_event_id = str_field(receipt, "durable_event_id");
    let durable_event_at = receipt
        .get("durable_event_at")
        .cloned()
        .unwrap_or(Value::Null);
    let status = str_field(receipt, "status").unwrap_or(INPUT_STATUS_QUEUED);
    let provider = str_field(receipt, "provider");
    let intent_raw = str_field(receipt, "intent").unwrap_or(INPUT_INTENT_AUTO);
    let intent = if matches!(
        intent_raw,
        INPUT_INTENT_AUTO | INPUT_INTENT_STEER | INPUT_INTENT_FOLLOW_UP
    ) {
        intent_raw
    } else {
        INPUT_INTENT_AUTO
    };

    let mut last_error: Option<String> = None;
    let mut last_error_code: Option<String> = None;
    let mut message_part: Option<String> = None;
    if let Some(err_val) = receipt.get("error_json").and_then(Value::as_str) {
        if let Ok(parsed) = serde_json::from_str::<Value>(err_val) {
            if let Some(obj) = parsed.as_object() {
                let c = obj
                    .get("code")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let m = obj
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let r = obj
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                last_error = match (c, m) {
                    (Some(c), Some(m)) => Some(format!("{c}: {m}")),
                    (None, Some(m)) => Some(m.to_string()),
                    (Some(c), None) => Some(c.to_string()),
                    (None, None) => None,
                };
                message_part = m.map(String::from);
                last_error_code = r
                    .filter(|&rv| rv != "transient")
                    .or(c)
                    .map(normalize_failure_code);
            }
        } else if !err_val.trim().is_empty() {
            last_error = Some(err_val.to_string());
        }
    }

    // A saved message whose machine is not connected waits for it and is
    // delivered when it connects (control_dispatch::MACHINE_OFFLINE_CODE). That
    // is a state, not a failure: it carries no error and no failure sentence.
    let waiting_for_machine = matches!(status, INPUT_STATUS_QUEUED | INPUT_STATUS_DELIVERING)
        && last_error_code.as_deref() == Some("machine_unreachable");
    if waiting_for_machine {
        last_error = None;
        last_error_code = None;
        message_part = None;
    }

    let failed_after_delivery =
        status == INPUT_STATUS_FAILED && durable_event_id.is_some() && !durable_event_at.is_null();
    let delivery_status = if failed_after_delivery {
        INPUT_STATUS_DELIVERED
    } else {
        status
    };
    let last_error_retryable =
        durable_event_id.is_none() && input_failure_retryable(last_error_code.as_deref());
    let last_error_message = if failed_after_delivery {
        Some("The provider recorded this message in the transcript.".to_string())
    } else if last_error.is_some() {
        Some(input_failure_sentence(
            last_error_code.as_deref(),
            provider,
            message_part.as_deref().or(last_error.as_deref()),
        ))
    } else {
        None
    };

    let attachments: Vec<Value> = receipt
        .get("attachments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(idx, att)| {
                    json!({
                        "filename": str_field(att, "filename").unwrap_or("image"),
                        "mime_type": str_field(att, "mime_type").unwrap_or("application/octet-stream"),
                        "byte_size": att.get("byte_size").and_then(Value::as_i64).unwrap_or(0),
                        "url": input_attachment_url(session_id, client_request_id, idx, owner_id, jwt_secret),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let turn = receipt
        .get("turn")
        .and_then(Value::as_object)
        .and_then(|t| {
            let tid = t.get("turn_id").and_then(Value::as_str)?;
            Some(json!({
                "turn_id": tid,
                "receipt_id": receipt_id,
                "run_id": t.get("run_id").cloned().unwrap_or(Value::Null),
                "state": t.get("state").and_then(Value::as_str).unwrap_or("queued"),
                "origin": t.get("origin").and_then(Value::as_str).unwrap_or("user"),
                "is_fresh": t.get("is_fresh").cloned().unwrap_or(Value::Null),
                "started_at": t.get("started_at").cloned().unwrap_or(Value::Null),
                "transcript_started_at": t
                    .get("transcript_started_at")
                    .cloned()
                    .unwrap_or(Value::Null),
            }))
        });

    let delivery = receipt_delivery(
        status,
        intent,
        last_error.as_deref(),
        waiting_for_machine,
        durable_event_id.is_some(),
        turn.as_ref().and_then(|t| t["state"].as_str()),
        turn.as_ref().is_some_and(|t| t["is_fresh"] == json!(true)),
    );

    json!({
        "id": receipt.get("archive_session_input_id").cloned().unwrap_or(Value::Null),
        "live_input_id": receipt_id,
        "client_request_id": client_request_id,
        "durable_event_id": durable_event_id,
        "event_at": durable_event_at,
        "text": receipt.get("text").and_then(Value::as_str).unwrap_or(""),
        "origin": str_field(receipt, "origin").unwrap_or("user"),
        "intent": intent,
        "status": status,
        "disposition": "accepted",
        "delivery_status": delivery_status,
        "last_error": last_error,
        "last_error_code": last_error_code,
        "last_error_retryable": last_error_retryable,
        "last_error_message": last_error_message,
        "waiting_for_machine": waiting_for_machine,
        "delivery": delivery,
        "created_at": receipt.get("created_at").cloned().unwrap_or(Value::Null),
        "attachments": attachments,
        "turn": turn,
        "command": receipt.get("command").filter(|v| v.is_object()).cloned().unwrap_or(Value::Null),
    })
}

pub(super) fn console_turn_receipt_json(turn: &Value, receipt_id: Option<&str>) -> Value {
    // A turn created with no active owner starts at once: its run starts at
    // the same committed instant as the turn, while a queued turn's start is
    // only known once it is claimed.
    let started_at = turn
        .get("started_at")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| {
            if matches!(turn.get("state").and_then(Value::as_str), Some("starting"))
                && turn.get("run_id").and_then(Value::as_str).is_some()
            {
                turn.get("created_at").cloned().unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        });
    json!({
        "turn_id": turn.get("turn_id").and_then(Value::as_str).unwrap_or(""),
        "receipt_id": receipt_id.or_else(|| turn.get("receipt_id").and_then(Value::as_str)),
        "run_id": turn.get("run_id").cloned().unwrap_or(Value::Null),
        "state": turn.get("state").and_then(Value::as_str).unwrap_or("queued"),
        "origin": turn.get("origin").and_then(Value::as_str).unwrap_or("user"),
        "is_fresh": turn.get("is_fresh").cloned().unwrap_or(json!(true)),
        "started_at": started_at,
        "transcript_started_at": turn.get("transcript_started_at").cloned().unwrap_or(Value::Null),
    })
}

pub(super) fn console_turn_outcome(state: &str) -> &'static str {
    match state {
        "queued" | "starting" => "queued",
        "active" | "draining" | "completed" => "sent",
        _ => "unknown",
    }
}


// ---------------------------------------------------------------------------
// Machine capability & managed-control dispatch helpers
// ---------------------------------------------------------------------------

pub(super) async fn machine_supports_capability(
    state: &AppState,
    owner_id: i64,
    device_id: &str,
    capability: &str,
) -> bool {
    let Some(machine) = state
        .control_registry
        .get_machine(owner_id, device_id)
        .await
    else {
        return false;
    };
    machine.supports.iter().any(|c| c == capability)
}

pub(super) fn machine_control_capability_for_command(provider: &str, command_type: &str) -> Option<String> {
    let p = provider.trim().to_ascii_lowercase();
    let op = match command_type {
        MANAGED_CONTROL_COMMAND_SEND_TEXT => "send",
        MANAGED_CONTROL_COMMAND_STEER_TEXT => "steer",
        MANAGED_CONTROL_COMMAND_INTERRUPT => "interrupt",
        MANAGED_CONTROL_COMMAND_TERMINATE => "terminate",
        MANAGED_CONTROL_COMMAND_ANSWER_PAUSE => "answer_pause",
        _ => return None,
    };
    if p.is_empty() {
        return None;
    }
    Some(format!("{p}.{op}"))
}

#[derive(Debug)]
pub(super) struct ManagedControlResult {
    pub(super) ok: bool,
    pub(super) data: Value,
    pub(super) error: Option<String>,
    pub(super) failure_reason: Option<String>,
}

pub(super) async fn dispatch_managed_control_command(
    state: &AppState,
    owner_id: i64,
    session: &LoadedSession,
    command_type: &str,
    capability: &str,
    payload: Value,
    seed: &str,
    timeout_secs: u64,
) -> ManagedControlResult {
    let Some(ref device_id) = session.device_id else {
        return ManagedControlResult {
            ok: false,
            data: json!({}),
            error: Some("Session has no owning device_id".to_string()),
            failure_reason: Some("control_unavailable".to_string()),
        };
    };

    let Some(machine) = state
        .control_registry
        .get_machine(owner_id, device_id)
        .await
    else {
        return ManagedControlResult {
            ok: false,
            data: json!({}),
            error: Some(
                "Managed control channel is not connected or does not advertise this capability"
                    .to_string(),
            ),
            failure_reason: Some("machine_offline".to_string()),
        };
    };
    if let Some(cap_str) = machine_control_capability_for_command(&session.provider, command_type) {
        if !machine.supports.iter().any(|s| s == &cap_str) && !machine.supports.is_empty() {
            // Allow when engine advertises provider capability or generic managed_control.
            let has_generic = machine.supports.iter().any(|s| s == command_type);
            if !has_generic {
                return ManagedControlResult {
                    ok: false,
                    data: json!({}),
                    error: Some(format!("Machine Agent does not advertise {cap_str}")),
                    failure_reason: Some("adapter_unavailable".to_string()),
                };
            }
        }
    }

    let command_id = managed_control_command_id(&session.id, command_type, seed);
    let receipt_recorded = matches!(
        command_type,
        MANAGED_CONTROL_COMMAND_SEND_TEXT | MANAGED_CONTROL_COMMAND_STEER_TEXT
    );

    let (operation_id, grant) = if receipt_recorded {
        let grant_res = state
            .catalog
            .call(
                "control.grant.read.v2",
                json!({
                    "session_id": session.id,
                    "device_id": device_id,
                    "provider": session.provider,
                    "capability": capability,
                }),
            )
            .await;
        match grant_res {
            Ok(val) if val.get("allowed").and_then(Value::as_bool) == Some(true) => {
                (None, val.get("grant").cloned().unwrap_or(Value::Null))
            }
            Ok(val) => {
                let reason = str_field(&val, "reason").unwrap_or("control_unavailable");
                return ManagedControlResult {
                    ok: false,
                    data: json!({}),
                    error: Some(format!("Control command refused: {reason}")),
                    failure_reason: Some(reason.to_string()),
                };
            }
            Err(_) => {
                return ManagedControlResult {
                    ok: false,
                    data: json!({}),
                    error: Some("Control grant lookup unavailable".to_string()),
                    failure_reason: Some("control_unavailable".to_string()),
                };
            }
        }
    } else {
        let op_id = control_operation_uuid(&command_id);
        let prep_res = state
            .catalog
            .call(
                "control.command.prepare.v2",
                json!({
                    "operation_id": op_id,
                    "owner_id": owner_id,
                    "session_id": session.id,
                    "device_id": device_id,
                    "provider": session.provider,
                    "command_type": command_type,
                    "command_id": command_id,
                    "capability": capability,
                    "request_payload": {
                        "session_id": session.id,
                        "payload": payload,
                    },
                    "timeout_secs": timeout_secs.clamp(1, 300) as i64,
                }),
            )
            .await;
        match prep_res {
            Ok(val) if val.get("allowed").and_then(Value::as_bool) == Some(true) => {
                let prepared_op = str_field(&val, "operation_id")
                    .map(String::from)
                    .unwrap_or(op_id);
                (
                    Some(prepared_op),
                    val.get("grant").cloned().unwrap_or(Value::Null),
                )
            }
            Ok(val) => {
                let reason = str_field(&val, "reason").unwrap_or("control_unavailable");
                return ManagedControlResult {
                    ok: false,
                    data: json!({}),
                    error: Some(format!("Control command refused: {reason}")),
                    failure_reason: Some(reason.to_string()),
                };
            }
            Err(err) => {
                return ManagedControlResult {
                    ok: false,
                    data: json!({}),
                    error: Some(err.message),
                    failure_reason: Some(err.code),
                };
            }
        }
    };

    let mut wire_payload = payload.as_object().cloned().unwrap_or_default();
    wire_payload.insert("provider".to_string(), json!(session.provider));
    if !grant.is_null() {
        wire_payload.insert("longhouse_control_grant".to_string(), grant);
    }

    let send_res = state
        .control_registry
        .send_command_for_session(
            owner_id,
            device_id,
            command_id.clone(),
            command_type,
            Some(session.id.as_str()),
            Value::Object(wire_payload),
            Some(Duration::from_secs(timeout_secs)),
        )
        .await;

    match send_res {
        Ok(msg) => {
            // Mirror command result to catalogd if an operation row was prepared.
            if let Some(op_id) = operation_id {
                let is_ok = msg.get("ok").and_then(Value::as_bool) == Some(true);
                let _ = state
                    .catalog
                    .call(
                        "control.operation.finish.v2",
                        json!({
                            "operation_id": op_id,
                            "status": if is_ok { "succeeded" } else { "failed" },
                            "result": msg.get("result").cloned().unwrap_or(Value::Null),
                            "error": msg.get("error").cloned().unwrap_or(Value::Null),
                        }),
                    )
                    .await;
            }
            if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                ManagedControlResult {
                    ok: true,
                    data: msg.get("result").cloned().unwrap_or_else(|| json!({})),
                    error: None,
                    failure_reason: None,
                }
            } else {
                let err_obj = msg.get("error").and_then(Value::as_object);
                let code = err_obj
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from);
                let message = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(String::from)
                    .unwrap_or_else(|| "Machine Agent control command failed".to_string());
                let failure_reason = match code.as_deref() {
                    Some(
                        "command_indeterminate" | "delivery_unknown" | "steer_outcome_unknown",
                    ) => Some("indeterminate".to_string()),
                    _ => code,
                };
                ManagedControlResult {
                    ok: false,
                    data: msg.get("result").cloned().unwrap_or_else(|| json!({})),
                    error: Some(message),
                    failure_reason,
                }
            }
        }
        Err(reason) => {
            if let Some(op_id) = operation_id {
                let _ = state
                    .catalog
                    .call(
                        "control.operation.finish.v2",
                        json!({
                            "operation_id": op_id,
                            "status": "failed",
                            "result": Value::Null,
                            "error": json!({"code": reason, "message": reason}),
                        }),
                    )
                    .await;
            }
            let indeterminate = matches!(reason, "command_timeout" | "machine_disconnected");
            ManagedControlResult {
                ok: false,
                data: json!({}),
                error: Some(format!("Control channel delivery failed: {reason}")),
                failure_reason: Some(if indeterminate {
                    "indeterminate".to_string()
                } else {
                    reason.to_string()
                }),
            }
        }
    }
}
