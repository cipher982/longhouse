//! Console session creation, managed-local launch, turn enqueueing, and
//! console turn interruption handlers.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{Duration as ChronoDuration, Utc};
use longhouse_catalog_core::launch::{
    managed_local_resume_run_id, managed_local_run_id_for_session, provider_control_contract,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::catalog_backend::MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS;
use crate::control_dispatch::MACHINE_OFFLINE_CODE;
use crate::http_util::{json_err, str_field};
use crate::routes_auth::{authenticate_user, MachineScope};
use crate::AppState;

use super::managed_token::{
    issue_managed_session_token, managed_session_audience, MANAGED_SESSION_SCOPE_COORDINATION,
    MANAGED_SESSION_SCOPE_HOOK,
};
use super::{
    load_owned_session, machine_supports_capability, parse_uuid_400,
    provider_supports_coordination_tools, resolve_automated_input_source, resolve_console_effort,
    shlex_quote, validate_session_input_utf8_size, verify_device_agents_caller,
    wrap_automated_input_text, CONSOLE_CONTROL_REPLY_TIMEOUT_SECS,
    CONSOLE_INVOCATION_CLOSE_COMMAND, CONSOLE_TURN_DELIVER_QUEUED_COMMAND, CONSOLE_TURN_INTERRUPT_COMMAND, INPUT_FAILED_STATUS,
    INPUT_INTENT_AUTO, INPUT_OUTCOME_UNKNOWN_STATUS, MANAGED_LOCAL_HOT_LAUNCH_LEASE_SECS,
};

// ---------------------------------------------------------------------------
// 1. POST /api/sessions/console
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ConsoleSessionCreateRequest {
    device_id: String,
    provider: String,
    cwd: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default = "default_web_surface")]
    launch_surface: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    thread_id: Option<String>,
}

pub(super) fn default_web_surface() -> String {
    "web".to_string()
}

pub async fn create_console_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ConsoleSessionCreateRequest>,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let device_id = body.device_id.trim();
    let provider = body.provider.trim().to_ascii_lowercase();
    let cwd = body.cwd.trim();
    if device_id.is_empty() || provider.is_empty() || cwd.is_empty() {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "device_id, provider, and cwd must not be blank",
        );
    }
    if let Err(resp) = caller
        .machine_scope()
        .allow(Some(device_id), "start Console sessions")
    {
        return resp;
    }

    let machine = state
        .control_registry
        .get_machine(caller.owner_id, device_id)
        .await;
    let blocked = crate::control_channel::check_console_launch(machine.as_ref(), &provider).err();
    if body.session_id.is_none() || body.thread_id.is_none() {
        if let Some(response) = blocked {
            return response;
        }
    }

    let effort = match resolve_console_effort(&provider, body.effort.as_deref()) {
        Ok(e) => e,
        Err(msg) => return json_err(StatusCode::BAD_REQUEST, msg),
    };

    let session_id = match body.session_id.as_deref() {
        Some(raw) => match parse_uuid_400(raw, "session_id") {
            Ok(u) => u.hyphenated().to_string(),
            Err(r) => return r,
        },
        None => Uuid::new_v4().hyphenated().to_string(),
    };
    let thread_id = match body.thread_id.as_deref() {
        Some(raw) => match parse_uuid_400(raw, "thread_id") {
            Ok(u) => u.hyphenated().to_string(),
            Err(r) => return r,
        },
        None => Uuid::new_v4().hyphenated().to_string(),
    };

    let mut provider_config = Map::new();
    if let Some(m) = body
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        provider_config.insert("model".to_string(), json!(m));
    }
    if let Some(e) = effort {
        provider_config.insert("effort".to_string(), json!(e));
    }

    let machine_name = machine
        .map(|m| m.machine_name)
        .unwrap_or_else(|| device_id.to_string());

    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "workspace")
                .unwrap_or("console")
                .to_string()
        });

    let res = match state
        .catalog
        .call(
            "session.console.create.v2",
            json!({
                "session": {
                    "session_id": session_id,
                    "replay_only": blocked.is_some(),
                    "thread_id": thread_id,
                    "owner_id": caller.owner_id,
                    "provider": provider,
                    "device_id": device_id,
                    "machine_name": machine_name,
                    "cwd": cwd,
                    "project": project,
                    "display_name": body.display_name,
                    "provider_config": Value::Object(provider_config),
                    "launch_actor": "user",
                    "launch_surface": body.launch_surface,
                    "started_at": Utc::now().to_rfc3339(),
                }
            }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let code = if err.code == "invalid_request" {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            return json_err(code, err.message);
        }
    };

    if let Some(response) = blocked {
        if res.get("exact_replay") != Some(&Value::Bool(true)) {
            return response;
        }
    }
    if res.get("idempotency_conflict").and_then(Value::as_bool) == Some(true) {
        return json_err(
            StatusCode::CONFLICT,
            "Console session id was reused with different attributes",
        );
    }

    (
        StatusCode::CREATED,
        Json(json!({
            "session_id": str_field(&res, "session_id").unwrap_or(&session_id),
            "thread_id": str_field(&res, "thread_id").unwrap_or(&thread_id),
            "created": res.get("created").and_then(Value::as_bool).unwrap_or(true),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 2. POST /api/sessions/managed-local/this-device
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ManagedLocalThisDeviceLaunchRequest {
    cwd: String,
    #[serde(default = "default_claude_provider")]
    provider: String,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    git_repo: Option<String>,
    #[serde(default)]
    git_branch: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    machine_name: Option<String>,
    #[serde(default)]
    native_claude_channels_available: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    claude_launch_env: Option<HashMap<String, String>>,
    #[serde(default = "default_permission_mode")]
    permission_mode: String,
    #[serde(default)]
    provider_config: Option<Value>,
    #[serde(default)]
    launch_actor: Option<String>,
    #[serde(default)]
    launch_surface: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    provider_session_id: Option<String>,
    #[serde(default)]
    resume_attempt_id: Option<String>,
    #[serde(default)]
    provider_thread_id: Option<String>,
}

fn default_claude_provider() -> String {
    "claude".to_string()
}

fn default_permission_mode() -> String {
    "provider_local".to_string()
}

pub(super) fn managed_transport_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("claude_channel_bridge"),
        "codex" => Some("codex_app_server"),
        "opencode" => Some("opencode_server_bridge"),
        "cursor" => Some("cursor_helm"),
        "pi" => Some("pi_helm_channel"),
        "omp" => Some("omp_helm_channel"),
        "antigravity" => Some("antigravity_hook_inbox"),
        _ => None,
    }
}

pub(super) fn build_shell_prelude(required_commands: &[&str]) -> String {
    let path_export = r#"export PATH="$HOME/.local/bin:$HOME/bin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/local/sbin:/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:$PATH""#;
    if required_commands.is_empty() {
        return path_export.to_string();
    }
    let checks = required_commands
        .iter()
        .map(|c| format!("! command -v {} >/dev/null 2>&1", shlex_quote(c)))
        .collect::<Vec<_>>()
        .join(" || ");
    format!("{path_export}; if {checks}; then source ~/.zshrc >/dev/null 2>&1 || true; fi")
}

pub(super) fn build_managed_local_attach_command(
    transport: &str,
    session_id: &str,
    cwd: &str,
) -> String {
    match transport {
        "claude_channel_bridge" => {
            // The launcher checks the retained native conversation, workspace
            // and permission mode, and acquires the execution lock on resume.
            let inner = [
                build_shell_prelude(&["longhouse", "claude"]),
                format!("exec longhouse claude --resume {}", shlex_quote(session_id)),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "codex_app_server" => {
            let inner = [
                build_shell_prelude(&["longhouse-engine", "codex"]),
                r#"engine="$(command -v longhouse-engine || true)""#.to_string(),
                r#"[ -n "$engine" ] || { echo "longhouse-engine is not available" >&2; exit 12; }"#
                    .to_string(),
                format!(
                    r#"exec "$engine" codex-bridge attach --session-id {}"#,
                    shlex_quote(session_id)
                ),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "opencode_server_bridge" => {
            let inner = [
                build_shell_prelude(&["longhouse", "opencode"]),
                format!(
                    "exec longhouse opencode-channel attach --session-id {}",
                    shlex_quote(session_id)
                ),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "cursor_helm" => {
            let inner = [
                build_shell_prelude(&["longhouse", "cursor-agent"]),
                format!(
                    "exec longhouse cursor --resume-session {} --cwd {}",
                    shlex_quote(session_id),
                    shlex_quote(cwd)
                ),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "pi_helm_channel" => {
            let inner = [
                build_shell_prelude(&["longhouse", "pi"]),
                format!(
                    "exec longhouse pi --resume-session {} --cwd {}",
                    shlex_quote(session_id),
                    shlex_quote(cwd)
                ),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "omp_helm_channel" => {
            let inner = [
                build_shell_prelude(&["longhouse", "omp"]),
                format!(
                    "exec longhouse omp --resume-session {} --cwd {}",
                    shlex_quote(session_id),
                    shlex_quote(cwd)
                ),
            ]
            .join("; ");
            format!("zsh -lc {}", shlex_quote(&inner))
        }
        "antigravity_hook_inbox" => String::new(),
        _ => String::new(),
    }
}

pub(super) fn sanitize_managed_session_name(seed: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(seed.len());
    let mut prev_dash = false;
    for ch in seed.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
            cleaned.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            cleaned.push('-');
            prev_dash = true;
        }
    }
    let trimmed = cleaned.trim_matches('-');
    let chosen = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    chosen
        .chars()
        .take(64)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

pub async fn launch_managed_local_this_device_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<ManagedLocalThisDeviceLaunchRequest>,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let mut token_device_id = principal
        .device_id
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let machine_name = body
        .machine_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| token_device_id.clone());
    if token_device_id.is_empty() && state.auth.auth_disabled {
        token_device_id = machine_name.clone();
    }
    if token_device_id.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "Device token is missing device_id");
    }
    if machine_name.is_empty() {
        return json_err(
            StatusCode::GONE,
            "Browser-launched managed-local sessions were removed. Launch from the target machine with `longhouse claude`, `longhouse codex`, `longhouse opencode`, or `longhouse agy`.",
        );
    }

    if body.resume_attempt_id.is_some() != body.provider_thread_id.is_some() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "resume_attempt_id and provider_thread_id must be supplied together",
        );
    }
    if body.resume_attempt_id.is_some() && body.session_id.is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            "managed resume requires session_id",
        );
    }

    let provider = body.provider.trim().to_ascii_lowercase();
    let Some(managed_transport) = managed_transport_for_provider(&provider) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("Unsupported provider '{provider}' for managed local"),
        );
    };
    if provider_control_contract(&provider).is_none() {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("Provider '{provider}' has no managed-local transport in the current phase"),
        );
    }
    if provider == "claude" && body.native_claude_channels_available == Some(false) {
        return json_err(
            StatusCode::PRECONDITION_FAILED,
            "Native Claude channels are unavailable on this machine. Longhouse now requires the local Claude channel bridge.",
        );
    }

    let cwd = body.cwd.trim();
    if cwd.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "cwd is required");
    }

    let session_uuid = match body.session_id.as_deref() {
        Some(raw) => match parse_uuid_400(raw, "session_id") {
            Ok(u) => u,
            Err(r) => return r,
        },
        None => Uuid::new_v4(),
    };
    let session_id = session_uuid.hyphenated().to_string();

    let resume_attempt_uuid = match body.resume_attempt_id.as_deref() {
        Some(raw) => match parse_uuid_400(raw, "resume_attempt_id") {
            Ok(u) => Some(u.hyphenated().to_string()),
            Err(r) => return r,
        },
        None => None,
    };

    let mut permission_mode = match body.permission_mode.trim() {
        "bypass" => "bypass".to_string(),
        "remote_approve" => "remote_approve".to_string(),
        _ => "provider_local".to_string(),
    };
    if matches!(provider.as_str(), "pi" | "omp") {
        if permission_mode == "remote_approve" {
            return json_err(
                StatusCode::BAD_REQUEST,
                format!(
                    "{} Helm does not support remote approval; use provider_local",
                    provider.to_ascii_uppercase()
                ),
            );
        }
        permission_mode = "provider_local".to_string();
    }

    let provider_session_id = body
        .provider_session_id
        .as_deref()
        .or(body.provider_thread_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            if provider == "claude" {
                Some(Uuid::new_v4().hyphenated().to_string())
            } else {
                None
            }
        });

    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            Path::new(cwd)
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "workspace")
                .unwrap_or("managed-local")
                .to_string()
        });
    let display_name = body
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&project)
        .to_string();
    let fallback_name = format!("{provider}-{}", &session_uuid.simple().to_string()[..8]);
    let managed_session_name = sanitize_managed_session_name(&display_name, &fallback_name);
    let attach_command = build_managed_local_attach_command(managed_transport, &session_id, cwd);

    let now = Utc::now();
    let expires_at = now + ChronoDuration::seconds(MANAGED_LOCAL_HOT_LAUNCH_LEASE_SECS);
    let launch_actor = body
        .launch_actor
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let launch_surface = body
        .launch_surface
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let hidden_from_default_timeline: i64 = if launch_actor.as_deref() == Some("automation") {
        1
    } else {
        0
    };

    let rpc_res = if let Some(ref resume_id) = resume_attempt_uuid {
        let p_tid = body.provider_thread_id.as_deref().unwrap_or("").trim();
        state
            .catalog
            .call_with_timeout(
                "session.launch.local.resume.v2",
                json!({
                    "resume": {
                        "owner_id": principal.owner_id,
                        "session_id": session_id,
                        "provider": provider,
                        "provider_thread_id": p_tid,
                        "device_id": token_device_id,
                        "cwd": cwd,
                        "launch_actor": launch_actor,
                        "launch_surface": launch_surface,
                        "environment": "development",
                        "origin_kind": Value::Null,
                        "hidden_from_default_timeline": hidden_from_default_timeline,
                        "resume_attempt_id": resume_id,
                        "started_at": now.to_rfc3339(),
                        "expires_at": expires_at.to_rfc3339(),
                    }
                }),
                Some(Duration::from_secs(MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)),
            )
            .await
    } else {
        state
            .catalog
            .call_with_timeout(
                "session.launch.local.create.v2",
                json!({
                    "launch": {
                        "owner_id": principal.owner_id,
                        "git_repo": body.git_repo,
                        "git_branch": body.git_branch,
                        "started_at": now.to_rfc3339(),
                        "expires_at": expires_at.to_rfc3339(),
                        "plan": {
                            "session_id": session_id,
                            "provider": provider,
                            "provider_session_id": provider_session_id,
                            "device_id": token_device_id,
                            "cwd": cwd,
                            "project": project,
                            "display_name": display_name,
                            "managed_session_name": managed_session_name,
                            "permission_mode": permission_mode,
                            "launch_actor": launch_actor,
                            "launch_surface": launch_surface,
                            "environment": "development",
                            "origin_kind": Value::Null,
                            "hidden_from_default_timeline": hidden_from_default_timeline,
                            "managed_transport": managed_transport,
                            "attach_command": attach_command,
                            "provider_config": body.provider_config.unwrap_or(Value::Null),
                        }
                    }
                }),
                Some(Duration::from_secs(MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS)),
            )
            .await
    };

    let result = match rpc_res {
        Ok(v) => v,
        Err(err) => {
            let status = if err.code == "conflict" {
                StatusCode::CONFLICT
            } else if err.retryable || err.code == "catalog_unavailable" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            return json_err(status, err.message);
        }
    };

    let run_id = str_field(&result, "run_id")
        .map(String::from)
        .unwrap_or_else(|| {
            if let Some(ref rid) = resume_attempt_uuid {
                managed_local_resume_run_id(&session_id, rid)
            } else {
                managed_local_run_id_for_session(&session_id)
            }
        });

    let audience = managed_session_audience(&state);
    let jwt_secret = state.auth.jwt_secret.as_deref().unwrap_or("");
    let hook_token = issue_managed_session_token(
        principal.owner_id,
        &session_id,
        Some(&project),
        Some(&token_device_id),
        MANAGED_SESSION_SCOPE_HOOK,
        &audience,
        jwt_secret,
    );
    let coordination_token = if provider_supports_coordination_tools(&provider) {
        issue_managed_session_token(
            principal.owner_id,
            &session_id,
            Some(&project),
            Some(&token_device_id),
            MANAGED_SESSION_SCOPE_COORDINATION,
            &audience,
            jwt_secret,
        )
    } else {
        None
    };

    (
        StatusCode::OK,
        Json(json!({
            "session_id": session_id,
            "run_id": run_id,
            "provider": provider,
            "provider_session_id": provider_session_id,
            "execution_home": "managed_local",
            "managed_transport": managed_transport,
            "device_id": token_device_id,
            "managed_session_name": managed_session_name,
            "attach_command": attach_command,
            "permission_mode": permission_mode,
            "hook_token": hook_token,
            "coordination_token": coordination_token,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 13 & 14. Console turns (`POST /api/agents/sessions/{id}/turns`, `.../turns/current/interrupt`)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ConsoleTurnCreateRequest {
    message: String,
    client_request_id: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

/// The response for a Console turn whose start failed: an unknown outcome
/// (the caller may retry the same request) or the Machine Agent's reason.
fn console_turn_dispatch_error(turn: &Value) -> Response {
    let err_code = str_field(turn, "error_code").unwrap_or("provider_launch_failed");
    let err_msg = str_field(turn, "error").unwrap_or("Console turn dispatch failed");
    let unknown = matches!(
        err_code,
        "turn_start_ambiguous" | "turn_start_outcome_unknown" | "attachment_stage_outcome_unknown"
    );
    json_err(
        if unknown {
            INPUT_OUTCOME_UNKNOWN_STATUS
        } else {
            INPUT_FAILED_STATUS
        },
        json!({"code": err_code, "message": err_msg}),
    )
}

/// `POST /api/agents/sessions/{session_id}/turns`
pub async fn create_console_turn_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    Json(raw): Json<Value>,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let sid = match parse_uuid_400(&session_id, "session_id") {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let body: ConsoleTurnCreateRequest = match serde_json::from_value(raw.clone()) {
        Ok(b) => b,
        Err(err) => {
            return json_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Invalid Console turn request: {err}"),
            );
        }
    };
    if body.message.trim().is_empty() || body.client_request_id.trim().is_empty() {
        return json_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "message and client_request_id are required",
        );
    }
    let session = match load_owned_session(&state, &sid, principal.owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    if let Err(resp) = principal
        .machine_scope(&state)
        .allow(session.device_id.as_deref(), "start a turn")
    {
        return resp;
    }
    // The catalog refuses a closed or Done session when it admits the turn,
    // after it has looked for a turn this request already created: a retry
    // still gets its first answer.
    let source = resolve_automated_input_source(body.source.as_deref(), &headers, &principal);
    let wrapped_message = wrap_automated_input_text(&body.message, &source);
    if let Err(msg) = validate_session_input_utf8_size(&wrapped_message) {
        return json_err(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }

    let obj = raw.as_object();
    let mut turn_obj = Map::new();
    turn_obj.insert("session_id".to_string(), json!(sid));
    turn_obj.insert("owner_id".to_string(), json!(principal.owner_id));
    turn_obj.insert("message".to_string(), json!(wrapped_message));
    turn_obj.insert(
        "client_request_id".to_string(),
        json!(body.client_request_id.trim()),
    );
    turn_obj.insert("receipt_id".to_string(), Value::Null);
    turn_obj.insert("report_id".to_string(), Value::Null);
    turn_obj.insert("attachments".to_string(), json!([]));
    turn_obj.insert("attachments_digest".to_string(), Value::Null);
    turn_obj.insert("intent".to_string(), json!(INPUT_INTENT_AUTO));
    turn_obj.insert("automated".to_string(), json!(true));
    if obj.is_some_and(|o| o.contains_key("model")) {
        turn_obj.insert(
            "model".to_string(),
            json!(body
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())),
        );
    }
    if obj.is_some_and(|o| o.contains_key("effort")) {
        turn_obj.insert(
            "effort".to_string(),
            json!(body
                .effort
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())),
        );
    }
    turn_obj.insert("created_at".to_string(), json!(Utc::now().to_rfc3339()));

    let res = match state
        .catalog
        .call(
            "session.console.turn.enqueue.v2",
            json!({ "turn": Value::Object(turn_obj) }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            return json_err(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"code": "catalog_unavailable", "message": err.message}),
            );
        }
    };

    if res.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(
            StatusCode::CONFLICT,
            json!({"code": "session_not_found", "message": "Console session was not found"}),
        );
    }
    if let Some(bad_eff) = str_field(&res, "invalid_effort") {
        return json_err(
            StatusCode::BAD_REQUEST,
            json!({"code": "invalid_effort", "message": bad_eff}),
        );
    }
    if let Some(blocked) = res.get("blocked").filter(|b| b.is_object()) {
        let code = str_field(blocked, "code").unwrap_or("input_refused");
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "code": code,
                "error_code": code,
                "message": str_field(blocked, "message").unwrap_or(""),
                "disposition": "rejected",
            }),
        );
    }
    if res.get("idempotency_conflict").and_then(Value::as_bool) == Some(true) {
        return json_err(
            StatusCode::CONFLICT,
            "client_request_id was reused with different text or attachments",
        );
    }
    if res.get("receipt_only").and_then(Value::as_bool) == Some(true) {
        return json_err(
            StatusCode::CONFLICT,
            json!({
                "code": "input_already_steered",
                "message": "This client_request_id was already sent into a running turn; no new turn was started.",
            }),
        );
    }
    if let Some(unavail) = str_field(&res, "unavailable") {
        return json_err(
            StatusCode::CONFLICT,
            json!({"code": unavail, "message": "Console execution target is unavailable"}),
        );
    }

    state.projectors.record_title_enqueue(&sid);

    let mut turn_val = res.get("turn").cloned().unwrap_or_else(|| json!({}));
    let turn_id = str_field(&turn_val, "turn_id").unwrap_or("").to_string();
    let created = res.get("created").and_then(Value::as_bool).unwrap_or(true);
    let mut turn_state = str_field(&turn_val, "state")
        .unwrap_or("queued")
        .to_string();

    // Trigger inline Console turn dispatch via Workstream 4A's ConsoleTurnDispatcher!
    if turn_state == "starting" && !turn_id.is_empty() {
        let dispatched = state
            .console_dispatcher
            .dispatch_console_turn(&state, principal.owner_id, &sid, Some(turn_id.as_str()))
            .await;
        // A turn the Machine Agent refused (a bare picker, a command its
        // headless mode cannot run) ends failed at once and is no longer the
        // session's current turn, so only the dispatch outcome carries why.
        if let Some(refused) = dispatched.ok().filter(|outcome| {
            str_field(outcome, "turn_id") == Some(turn_id.as_str())
                && str_field(outcome, "error_code").is_some_and(|code| code != MACHINE_OFFLINE_CODE)
        }) {
            return console_turn_dispatch_error(&refused);
        }
        if let Ok(cur) = state
            .catalog
            .call(
                "session.console.turn.current.v2",
                json!({ "session_id": sid, "owner_id": principal.owner_id }),
            )
            .await
        {
            if let Some(cur_turn) = cur.get("turn").filter(|v| v.is_object()) {
                if str_field(cur_turn, "turn_id") == Some(turn_id.as_str()) {
                    turn_val = cur_turn.clone();
                    turn_state = str_field(&turn_val, "state")
                        .unwrap_or(&turn_state)
                        .to_string();
                }
            }
        }
    }

    // A turn waiting for its machine is accepted: it starts when the machine connects.
    if str_field(&turn_val, "error_code").is_some_and(|code| code != MACHINE_OFFLINE_CODE) {
        return console_turn_dispatch_error(&turn_val);
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "turn_id": turn_id,
            "run_id": turn_val.get("run_id").cloned().unwrap_or(Value::Null),
            "state": turn_state,
            "created": created,
            "origin": str_field(&turn_val, "origin").unwrap_or("user"),
        })),
    )
        .into_response()
}

async fn interrupt_console_turn_impl(
    state: &AppState,
    owner_id: i64,
    scope: &MachineScope,
    session_id: &str,
) -> Response {
    let sid = match parse_uuid_400(session_id, "session_id") {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let cur = match state
        .catalog
        .call(
            "session.console.turn.current.v2",
            json!({ "session_id": sid, "owner_id": owner_id }),
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return json_err(
                StatusCode::CONFLICT,
                json!({"code": "catalog_unavailable", "message": "Console turn catalog is unavailable"}),
            );
        }
    };
    if cur.get("found").and_then(Value::as_bool) != Some(true) {
        return json_err(
            StatusCode::CONFLICT,
            json!({"code": "session_not_found", "message": "Console session was not found"}),
        );
    }

    // Active turn interrupt vs parked invocation close
    if let Some(turn) = cur.get("turn").filter(|v| v.is_object()) {
        let Some(run_id) = str_field(turn, "run_id") else {
            return json_err(
                StatusCode::CONFLICT,
                json!({"code": "no_active_turn", "message": "Session has no active Console turn"}),
            );
        };
        let provider = str_field(turn, "provider").unwrap_or("");
        let device_id = str_field(turn, "device_id").unwrap_or("");
        if let Err(resp) = scope.allow(Some(device_id), "interrupt a turn") {
            return resp;
        }
        let cap = format!("{provider}.turn_interrupt");
        if !machine_supports_capability(state, owner_id, device_id, &cap).await {
            return json_err(
                StatusCode::CONFLICT,
                json!({"code": "adapter_unavailable", "message": format!("Machine Agent does not advertise {cap}")}),
            );
        }
        let cmd_id = format!("{run_id}:interrupt");
        let cmd_res = state
            .control_registry
            .send_command_with_id(
                owner_id,
                device_id,
                cmd_id,
                CONSOLE_TURN_INTERRUPT_COMMAND,
                json!({
                    "session_id": sid,
                    "provider": provider,
                    "run_id": run_id,
                    "turn_id": str_field(turn, "turn_id").unwrap_or(""),
                    "thread_id": str_field(turn, "thread_id").unwrap_or(""),
                }),
                Duration::from_secs(CONSOLE_CONTROL_REPLY_TIMEOUT_SECS),
            )
            .await;
        match cmd_res {
            Ok(msg) if msg.get("ok").and_then(Value::as_bool) == Some(true) => {
                return (
                    StatusCode::OK,
                    Json(json!({
                        "interrupt_dispatched": true,
                        "confirmed_stopped": false,
                        "session_id": sid,
                        "exit_code": Value::Null,
                        "error": Value::Null,
                        "released_lock": false,
                        "cleanup": Value::Null,
                        "close_note": Value::Null,
                    })),
                )
                    .into_response();
            }
            Ok(msg) => {
                let err_msg = msg
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Console turn interrupt failed");
                return json_err(
                    StatusCode::FAILED_DEPENDENCY,
                    json!({"code": "interrupt_failed", "message": err_msg}),
                );
            }
            Err(reason) => {
                return json_err(
                    StatusCode::FAILED_DEPENDENCY,
                    json!({"code": "interrupt_failed", "message": format!("Console turn interrupt outcome is unknown: {reason}")}),
                );
            }
        }
    }

    // Parked Console invocation close
    if let Some(parked) = cur.get("parked_invocation").filter(|v| v.is_object()) {
        if let (Some(run_id), Some(thread_id), Some(_turn_id)) = (
            str_field(parked, "run_id"),
            str_field(parked, "thread_id"),
            str_field(parked, "turn_id"),
        ) {
            let provider = str_field(parked, "provider").unwrap_or("");
            let device_id = str_field(parked, "device_id").unwrap_or("");
            if let Err(resp) = scope.allow(Some(device_id), "close an invocation") {
                return resp;
            }
            let cap = format!("{provider}.invocation_close");
            if !machine_supports_capability(state, owner_id, device_id, &cap).await {
                return json_err(
                    StatusCode::CONFLICT,
                    json!({"code": "no_active_turn", "message": "Session has no active Console turn"}),
                );
            }
            let cmd_res = state
                .control_registry
                .send_command_with_id(
                    owner_id,
                    device_id,
                    format!("{run_id}:close"),
                    CONSOLE_INVOCATION_CLOSE_COMMAND,
                    json!({
                        "session_id": sid,
                        "provider": provider,
                        "run_id": run_id,
                        "thread_id": thread_id,
                        "reason": "user_stop",
                    }),
                    Duration::from_secs(CONSOLE_CONTROL_REPLY_TIMEOUT_SECS),
                )
                .await;
            match cmd_res {
                Ok(msg) if msg.get("ok").and_then(Value::as_bool) == Some(true) => {
                    let result_obj = msg.get("result").and_then(Value::as_object);
                    if result_obj
                        .and_then(|r| r.get("closed"))
                        .and_then(Value::as_bool)
                        != Some(true)
                    {
                        return json_err(
                            StatusCode::CONFLICT,
                            json!({"code": "no_active_turn", "message": "Session has no parked Console invocation to close"}),
                        );
                    }
                    let cleanup = result_obj
                        .and_then(|r| r.get("cleanup"))
                        .and_then(Value::as_str)
                        .filter(|s| matches!(*s, "complete" | "survivors" | "unverified"));
                    let close_note: Option<String> = result_obj
                        .and_then(|r| r.get("error_note"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(2000).collect());

                    // Record invocation_closed runtime event if engine reported invocation_id + stopped.
                    if let (Some(inv_id), Some(stopped)) = (
                        result_obj
                            .and_then(|r| r.get("invocation_id"))
                            .and_then(Value::as_str),
                        result_obj
                            .and_then(|r| r.get("stopped"))
                            .and_then(Value::as_array),
                    ) {
                        if !inv_id.trim().is_empty() && !stopped.is_empty() {
                            let mut payload = json!({
                                "invocation_id": inv_id,
                                "reason": "user_stop",
                                "stopped": stopped,
                            });
                            if let Some(c) = cleanup {
                                payload["cleanup"] = json!(c);
                            }
                            let _ = state
                                .catalog
                                .call(
                                    "session.runtime.apply.v2",
                                    json!({
                                        "events": [{
                                            "runtime_key": format!("{provider}:{sid}"),
                                            "session_id": sid,
                                            "thread_id": thread_id,
                                            "run_id": run_id,
                                            "provider": provider,
                                            "device_id": if device_id.is_empty() { Value::Null } else { json!(device_id) },
                                            "source": "console_invocation_close",
                                            "kind": "invocation_closed",
                                            "occurred_at": Utc::now().to_rfc3339(),
                                            "dedupe_key": format!("close:{inv_id}"),
                                            "payload": payload,
                                        }]
                                    }),
                                )
                                .await;
                        }
                    }

                    return (
                        StatusCode::OK,
                        Json(json!({
                            "interrupt_dispatched": true,
                            "confirmed_stopped": false,
                            "session_id": sid,
                            "exit_code": Value::Null,
                            "error": Value::Null,
                            "released_lock": false,
                            "cleanup": cleanup,
                            "close_note": close_note,
                        })),
                    )
                        .into_response();
                }
                Ok(msg) => {
                    let err_msg = msg
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Console invocation close failed");
                    return json_err(
                        StatusCode::FAILED_DEPENDENCY,
                        json!({"code": "interrupt_failed", "message": err_msg}),
                    );
                }
                Err(reason) => {
                    return json_err(
                        StatusCode::FAILED_DEPENDENCY,
                        json!({"code": "interrupt_failed", "message": format!("Console invocation close outcome is unknown: {reason}")}),
                    );
                }
            }
        }
    }

    json_err(
        StatusCode::CONFLICT,
        json!({"code": "no_active_turn", "message": "Session has no active Console turn"}),
    )
}

/// `POST /api/sessions/{session_id}/turns/current/deliver-queued`: "Stop and send
/// now". The provider cuts its reply and continues the same run with the messages
/// it already holds, so nothing is sent a second time.
pub async fn deliver_queued_console_input_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let sid = match parse_uuid_400(&session_id, "session_id") {
        Ok(u) => u.hyphenated().to_string(),
        Err(r) => return r,
    };
    let refused = |code: &str, message: &str| {
        json_err(StatusCode::CONFLICT, json!({"code": code, "message": message}))
    };
    let Ok(current) = state
        .catalog
        .call(
            "session.console.turn.current.v2",
            json!({ "session_id": sid, "owner_id": caller.owner_id }),
        )
        .await
    else {
        return refused("catalog_unavailable", "Console turn catalog is unavailable");
    };
    let Some((turn, run_id)) = current
        .get("turn")
        .and_then(|turn| Some((turn, str_field(turn, "run_id")?)))
    else {
        return refused("no_active_turn", "This turn has already ended");
    };
    let device_id = str_field(turn, "device_id").unwrap_or("");
    if let Err(resp) = caller.machine_scope().allow(Some(device_id), "steer a turn") {
        return resp;
    }
    let sent = state
        .control_registry
        .send_command_with_id(
            caller.owner_id,
            device_id,
            // Each press is its own request: the message held now may not be
            // the one an earlier press delivered.
            format!("{run_id}:deliver:{}", Uuid::new_v4()),
            CONSOLE_TURN_DELIVER_QUEUED_COMMAND,
            json!({
                "session_id": sid,
                "provider": str_field(turn, "provider").unwrap_or(""),
                "run_id": run_id,
                "turn_id": str_field(turn, "turn_id").unwrap_or(""),
                "thread_id": str_field(turn, "thread_id").unwrap_or(""),
            }),
            Duration::from_secs(CONSOLE_CONTROL_REPLY_TIMEOUT_SECS),
        )
        .await;
    let failure = match sent {
        Ok(reply) if reply.get("ok").and_then(Value::as_bool) == Some(true) => {
            return (StatusCode::OK, Json(json!({"session_id": sid, "requested": true})))
                .into_response();
        }
        Ok(reply) => reply
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("The agent did not take the message early")
            .to_string(),
        Err(reason) => format!("No answer from the machine: {reason}"),
    };
    json_err(
        StatusCode::FAILED_DEPENDENCY,
        json!({"code": "deliver_queued_failed", "message": failure}),
    )
}

/// `POST /api/sessions/{session_id}/turns/current/interrupt`
pub async fn interrupt_current_console_turn_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let caller = match authenticate_user(&headers, &state).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    interrupt_console_turn_impl(
        &state,
        caller.owner_id,
        &caller.machine_scope(),
        &session_id,
    )
    .await
}

/// `POST /api/agents/sessions/{session_id}/turns/current/interrupt`
pub async fn interrupt_current_console_turn_agents_handler(
    State(state): State<AppState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let principal = match verify_device_agents_caller(&headers, &state).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    interrupt_console_turn_impl(
        &state,
        principal.owner_id,
        &principal.machine_scope(&state),
        &session_id,
    )
    .await
}
