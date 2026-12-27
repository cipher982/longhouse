//! Native Cursor hook commands. Cursor invokes these through hooks.json; they
//! intentionally keep lifecycle evidence best-effort and permission decisions
//! fail-closed when remote authority is enabled.
use chrono::Utc;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

const EVENTS: &[&str] = &[
    "sessionStart",
    "sessionEnd",
    "beforeSubmitPrompt",
    "afterAgentThought",
    "afterAgentResponse",
    "preToolUse",
    "postToolUse",
    "postToolUseFailure",
    "beforeShellExecution",
    "afterShellExecution",
    "beforeMCPExecution",
    "afterMCPExecution",
    "stop",
];

fn home() -> PathBuf {
    std::env::var_os("LONGHOUSE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".longhouse")
        })
}

pub fn configure(cursor_dir: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let dir = cursor_dir.unwrap_or_else(|| {
        PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".cursor")
    });
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("hooks.json");
    let mut config: Value = std::fs::read(&path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({"version":1,"hooks":{}}));
    config["version"] = json!(1);
    let hooks = config["hooks"]
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Cursor hooks must be an object"))?;
    let engine = format!(
        "'{}'",
        std::env::current_exe()?
            .display()
            .to_string()
            .replace('\'', "'\"'\"'")
    );
    for event in EVENTS {
        let entries = hooks
            .entry((*event).to_owned())
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("Cursor hook entries must be arrays"))?;
        entries.retain(|entry| {
            let command = entry.to_string();
            !command.contains("longhouse-cursor-hook.py")
                && !command.contains("longhouse-cursor-permission-hook.py")
                && !command.contains("cursor-lifecycle-hook")
                && !command.contains("cursor-permission-hook")
        });
        entries.push(json!({"command":format!("{engine} cursor-lifecycle-hook {event}"),"timeout":5,"failClosed":false}));
        if matches!(*event, "beforeShellExecution" | "beforeMCPExecution") {
            entries.push(json!({"command":format!("{engine} cursor-permission-hook {event}"),"timeout":125,"failClosed":true}));
        }
    }
    atomic_write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&config)?).as_bytes(),
    )?;
    Ok(path)
}
fn input() -> anyhow::Result<Value> {
    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw)?;
    Ok(serde_json::from_slice(&raw)?)
}
/// Replace a file through a sibling temp file and a rename. The hooks file is
/// the user's: an existing one keeps its mode, a new one is created 0600
/// (the facade's `machine_uninstall::write_atomic` does the same).
pub(crate) fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("cursor-hook"),
        Uuid::new_v4()
    ));
    let existing = std::fs::metadata(path).ok().map(|meta| meta.permissions());
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(bytes)?;
        if let Some(permissions) = existing {
            file.set_permissions(permissions)?;
        }
        Ok(())
    });
    written
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

fn write(path: PathBuf, value: &Value) -> bool {
    atomic_write(&path, value.to_string().as_bytes()).is_ok()
}

fn append_json_line(path: &std::path::Path, value: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&line)
}

fn clear_launch_reservation(root: &std::path::Path, session_id: &str) {
    // The reservation protects the short interval before the first native
    // hook promotes the binding claim. Once that exact observation exists,
    // leaving a process-lifetime reservation would unnecessarily hold
    // unrelated fresh Shadow stores behind this managed owner.
    let _ = std::fs::remove_file(
        root.join("launch-reservations")
            .join(format!("{session_id}.json")),
    );
}

pub fn lifecycle(event: &str) {
    let Ok(payload) = input() else {
        println!("{{}}");
        return;
    };
    let conversation = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    use crate::conversation_lock::ExecutionOwner;
    let Some(owner) = ExecutionOwner::for_process(&home(), "cursor") else {
        // Console publishes only a process identity. Its launch note requires
        // no Helm channel, and this path can neither bind nor mutate a session.
        if event == "sessionStart" && ExecutionOwner::is_managed_process(&home(), "cursor") {
            println!("{}", lifecycle_answer(event, &payload));
        } else {
            println!("{{}}");
        }
        return;
    };
    let answer = lifecycle_answer(event, &payload);
    let session_id = owner.session_id;
    let launch_id = owner.channel["launch_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if session_id.is_empty() || conversation.is_empty() || launch_id.is_empty() {
        println!("{answer}");
        return;
    }
    let root = home().join("managed-local/cursor-helm");
    let claim_path = root
        .join("binding-probes")
        .join(format!("{session_id}.json"));
    let mut claim: Value = std::fs::read(&claim_path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_else(|| json!({}));
    if claim.get("session_id").and_then(Value::as_str) != Some(&session_id)
        || claim.get("launch_id").and_then(Value::as_str) != Some(&launch_id)
    {
        println!("{answer}");
        return;
    }
    let now = Utc::now().to_rfc3339();
    if (owner.native_id != conversation
        || claim.get("conversation_uuid").and_then(Value::as_str) != Some(conversation))
        && (!is_foreground_conversation_rollover(event, &payload)
            || crate::conversation_lock::ExecutionOwner::after_clear(
                &home(),
                "cursor",
                conversation,
            )
            .is_none()
            || !rotate_cursor_conversation(
                &root,
                &claim_path,
                &mut claim,
                &session_id,
                conversation,
                &now,
            ))
    {
        println!("{answer}");
        return;
    }
    let phase = match event {
        "beforeSubmitPrompt"
        | "afterAgentThought"
        | "preToolUse"
        | "beforeShellExecution"
        | "beforeMCPExecution" => Some("active"),
        "sessionStart" | "stop" | "afterAgentResponse" => Some("idle"),
        "sessionEnd" => Some("ended"),
        _ => None,
    };
    // A hook from the exact launched process is the binding observation. Keep
    // the launch fields intact so resume and permission checks retain the same
    // identity; only promote a matching pending reservation.
    let registration_ready = owner.channel["registration_ready"] == true
        || std::fs::read(root.join(format!("{session_id}.json")))
            .ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .is_some_and(|state| {
                state.get("registration").and_then(Value::as_str) == Some("registered")
            });
    if registration_ready && claim.get("status").and_then(Value::as_str) == Some("pending") {
        let mut observed = claim.clone();
        observed["status"] = json!("observed");
        observed["hook_observed_at"] = json!(now);
        if write(claim_path, &observed) {
            clear_launch_reservation(&root, &session_id);
            let _ = std::fs::remove_file(
                root.join("binding-probes")
                    .join(format!("{session_id}.observed-backup.json")),
            );
        }
    }
    let event_path = root
        .join("hook-events")
        .join(format!("{session_id}.ndjson"));
    if let Some(parent) = event_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = append_json_line(
        &event_path,
        &json!({"event":event,"observed_at":now,"session_id":session_id,"conversation_id":conversation,"launch_id":launch_id,"payload":payload}),
    );
    let emit_warp_event = should_emit_warp_event(&root, &session_id, event, &payload);
    if let Some(phase) = phase {
        let _ = write(
            root.join(format!("{session_id}.phase.json")),
            &json!({"session_id":session_id,"conversation_id":conversation,"launch_id":launch_id,"phase":phase,"generation_id":payload.get("generation_id"),"observed_at":now}),
        );
        let state = if phase == "active" {
            if matches!(
                event,
                "preToolUse" | "beforeShellExecution" | "beforeMCPExecution"
            ) {
                "executing"
            } else {
                "thinking"
            }
        } else {
            "idle"
        };
        let mut presence = json!({
            "session_id": session_id,
            "state": state,
            "tool_name": payload.get("tool_name"),
            "cwd": payload.get("cwd"),
            "provider": "cursor",
            "provider_session_id": conversation,
            "control_path": "managed",
        });
        if event == "stop" && payload.get("status").and_then(Value::as_str) == Some("error") {
            let err_msg = payload
                .get("error")
                .and_then(|e| {
                    e.as_str()
                        .or_else(|| e.get("message").and_then(Value::as_str))
                })
                .or_else(|| payload.get("message").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Cursor turn stopped with an error");
            presence["provider_failure"] = json!({
                "error": err_msg,
                "error_type": "provider_error",
                "provider": "cursor",
                "terminal": true,
                "source": "hook",
            });
        }
        let _ = crate::hook_outbox::enqueue_presence(&home(), &presence);
    }
    if matches!(event, "afterAgentResponse" | "stop" | "sessionEnd") {
        wake_transcript(
            &session_id,
            conversation,
            payload.get("generation_id"),
            payload.get("transcript_path").and_then(Value::as_str),
        );
    }
    let cwd_hint = payload.get("cwd").and_then(Value::as_str);
    if emit_warp_event {
        emit_warp_lifecycle_notification(event, &session_id, cwd_hint, &payload);
    }
    println!("{answer}");
}

/// What the hook answers Cursor. A session Longhouse launched, Console or Helm,
/// is told so at its start; a background agent answers its parent, not the user.
fn lifecycle_answer(event: &str, payload: &Value) -> Value {
    if event == "sessionStart"
        && payload.get("is_background_agent").and_then(Value::as_bool) != Some(true)
    {
        return json!({"additional_context": crate::session_note::text()});
    }
    json!({})
}

fn should_emit_warp_event(root: &Path, session_id: &str, event: &str, payload: &Value) -> bool {
    if !matches!(event, "afterAgentResponse" | "stop") {
        return true;
    }
    let Some(generation_id) = payload
        .get("generation_id")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
    else {
        // Without a generation id we cannot prove that two idle observations
        // belong to the same turn. Preserve visibility rather than guessing.
        return true;
    };
    let phase_path = root.join(format!("{session_id}.phase.json"));
    let previous: Value = std::fs::read(&phase_path)
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default();
    let same_generation =
        previous.get("generation_id").and_then(Value::as_str) == Some(generation_id);
    let already_idle = previous.get("phase").and_then(Value::as_str) == Some("idle");
    !(same_generation && already_idle)
}

fn warp_lifecycle_payload(
    event: &str,
    session_id: &str,
    cwd: Option<&str>,
    payload: &Value,
) -> Option<(Option<String>, String)> {
    match event {
        "stop" | "afterAgentResponse" => {
            let osc9 = "Cursor: Task completed".to_string();
            let msg = json!({
                "v": 1,
                "agent": "cursor",
                "event": "stop",
                "session_id": session_id,
                "cwd": cwd,
            });
            let osc777 = format!("\x1b]777;notify;warp://cli-agent;{msg}\x07");
            Some((Some(osc9), osc777))
        }
        "beforeShellExecution" | "beforeMCPExecution" => {
            let tool = payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("command");
            let summary = format!("Cursor needs approval for {tool}");
            let msg = json!({
                "v": 1,
                "agent": "cursor",
                "event": "permission_request",
                "session_id": session_id,
                "cwd": cwd,
                "summary": summary,
            });
            let osc777 = format!("\x1b]777;notify;warp://cli-agent;{msg}\x07");
            Some((Some(summary), osc777))
        }
        "beforeSubmitPrompt" => {
            let msg = json!({
                "v": 1,
                "agent": "cursor",
                "event": "prompt_submit",
                "session_id": session_id,
                "cwd": cwd,
            });
            let osc777 = format!("\x1b]777;notify;warp://cli-agent;{msg}\x07");
            Some((None, osc777))
        }
        _ => None,
    }
}

fn emit_warp_lifecycle_notification(
    event: &str,
    session_id: &str,
    cwd: Option<&str>,
    payload: &Value,
) {
    if !crate::warp_cli_agent::is_warp_terminal() {
        return;
    }
    let Some((osc9_text, osc777)) = warp_lifecycle_payload(event, session_id, cwd, payload) else {
        return;
    };
    let Ok(mut tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") else {
        return;
    };
    use std::io::Write;
    if let Some(text) = osc9_text {
        let osc9 = format!("\x1b]9;{text}\x07");
        let _ = tty.write_all(osc9.as_bytes());
    }
    let _ = tty.write_all(osc777.as_bytes());
    let _ = tty.flush();
}

fn is_foreground_conversation_rollover(event: &str, payload: &Value) -> bool {
    match event {
        "sessionStart" => {
            payload.get("is_background_agent").and_then(Value::as_bool) == Some(false)
        }
        // Cursor 2026.07.23 does not emit sessionStart after `/clear`. Its
        // first event for the replacement top-level conversation is the
        // human prompt, and that foreground payload omits is_background_agent.
        // One cursor-agent Helm process owns one foreground conversation;
        // background hooks explicitly set the flag. Reject those and empty
        // prompts; later thought/tool/response hooks cannot rotate identity.
        "beforeSubmitPrompt" => {
            payload.get("is_background_agent").and_then(Value::as_bool) != Some(true)
                && payload
                    .get("prompt")
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
        }
        _ => false,
    }
}

fn rotate_cursor_conversation(
    root: &std::path::Path,
    claim_path: &std::path::Path,
    claim: &mut Value,
    session_id: &str,
    conversation: &str,
    observed_at: &str,
) -> bool {
    let Some(previous) = claim
        .get("conversation_uuid")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
    else {
        return false;
    };
    let history = claim.as_object_mut().and_then(|object| {
        object
            .entry("previous_conversation_uuids")
            .or_insert_with(|| json!([]))
            .as_array_mut()
    });
    let Some(history) = history else {
        return false;
    };
    // This is ordered transition history, not a set. A -> B -> A -> B must
    // retain A as the final predecessor so the first post-upgrade archive can
    // emit a distinct boundary even before source-epoch identity is populated.
    history.push(Value::String(previous));
    claim["conversation_uuid"] = Value::String(conversation.to_string());
    claim["status"] = Value::String("observed".to_string());
    claim["hook_observed_at"] = Value::String(observed_at.to_string());
    claim["updated_at"] = Value::String(observed_at.to_string());
    if !write(claim_path.to_path_buf(), claim) {
        return false;
    }
    clear_launch_reservation(root, session_id);

    let state_path = root.join(format!("{session_id}.json"));
    let Some(mut state) = std::fs::read(&state_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
    else {
        return true;
    };
    if state.get("session_id").and_then(Value::as_str) == Some(session_id) {
        state["provider_session_id"] = Value::String(conversation.to_string());
        state["updated_at"] = Value::String(observed_at.to_string());
        let _ = write(state_path, &state);
    }
    true
}

fn wake_transcript(
    session_id: &str,
    conversation: &str,
    generation_id: Option<&Value>,
    transcript_path: Option<&str>,
) {
    let explicit = transcript_path
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LONGHOUSE_CURSOR_TRANSCRIPT_PATH").map(PathBuf::from));
    let turn_id = generation_id
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string())
        })
        .unwrap_or_else(|| conversation.to_string());
    crate::cursor_visibility::wake_cursor_transcript(
        session_id,
        conversation,
        &turn_id,
        None,
        explicit.as_deref(),
    );
}
pub fn permission(event: &str) -> anyhow::Result<()> {
    if std::env::var("LONGHOUSE_PERMISSION_HOOK_ENABLED").as_deref() != Ok("1") {
        println!("{{}}");
        return Ok(());
    }
    let deny = |message: &str| {
        println!("{}", json!({"permission":"deny","user_message":message}));
    };
    let payload = match input() {
        Ok(payload) => payload,
        Err(_) => {
            deny("Longhouse received malformed Cursor hook input; command blocked");
            return Ok(());
        }
    };
    let conversation = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(owner) =
        crate::conversation_lock::ExecutionOwner::for_callback(&home(), "cursor", conversation)
    else {
        deny("Longhouse could not verify the Cursor process");
        return Ok(());
    };
    let session_id = owner.session_id;
    let launch_id = owner.channel["launch_id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let root = home().join("managed-local/cursor-helm");
    if session_id.is_empty() || conversation.is_empty() || launch_id.is_empty() {
        deny("Longhouse launch identity is incomplete; command blocked");
        return Ok(());
    }
    let claim: Value = match std::fs::read(
        root.join("binding-probes")
            .join(format!("{session_id}.json")),
    ) {
        Ok(raw) => match serde_json::from_slice(&raw) {
            Ok(claim) => claim,
            Err(_) => {
                deny("Longhouse launch identity could not be verified; command blocked");
                return Ok(());
            }
        },
        Err(_) => {
            deny("Longhouse launch identity could not be verified; command blocked");
            return Ok(());
        }
    };
    let policy = claim.get("permission_policy").and_then(Value::as_str);
    if policy.is_none() {
        println!("{{}}");
        return Ok(());
    }
    let remote_policy = matches!(policy, Some("remote_human" | "remote_approve"));
    let identity_matches = claim.get("session_id").and_then(Value::as_str)
        == Some(session_id.as_str())
        && claim.get("conversation_uuid").and_then(Value::as_str) == Some(conversation)
        && claim.get("launch_id").and_then(Value::as_str) == Some(launch_id.as_str())
        && matches!(
            claim.get("status").and_then(Value::as_str),
            Some("pending" | "observed")
        );
    if !identity_matches {
        deny("Longhouse launch identity or permission policy does not match; command blocked");
        return Ok(());
    }
    if !remote_policy {
        deny("Longhouse launch identity or permission policy does not match; command blocked");
        return Ok(());
    }
    let base = owner.channel["hook_url"].as_str().unwrap_or_default();
    let token = owner.channel["hook_token"].as_str().unwrap_or_default();
    if base.trim().is_empty() || token.trim().is_empty() {
        deny("Longhouse approval service is not configured; command blocked");
        return Ok(());
    }
    let timeout = match std::env::var("LONGHOUSE_PERMISSION_HOOK_TIMEOUT_S") {
        Ok(value) => match value.parse::<f64>() {
            Ok(value) if value.is_finite() => Duration::from_secs_f64(value.clamp(1.0, 120.0)),
            _ => {
                deny("Longhouse approval timeout is invalid; command blocked");
                return Ok(());
            }
        },
        Err(_) => Duration::from_secs(20),
    };
    let string_field = |names: &[&str]| {
        names.iter().find_map(|name| {
            payload
                .get(*name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
    };
    let invocation = string_field(&["tool_call_id", "toolCallId", "invocation_id", "call_id"])
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    let material = format!(
        "{conversation}|{}|{event}|{invocation}|{}",
        string_field(&["generation_id"]).unwrap_or_default(),
        string_field(&["command", "tool_name"]).unwrap_or_default()
    );
    let request_id = format!("{:x}", Sha256::digest(material.as_bytes()));
    let tool_name = if event == "beforeShellExecution" {
        "Shell"
    } else {
        payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("MCP")
    };
    let tool_input = if event == "beforeShellExecution" {
        json!({"command": payload.get("command")})
    } else {
        payload
            .get("tool_input")
            .or_else(|| payload.get("arguments"))
            .cloned()
            .unwrap_or_else(|| json!({}))
    };
    let outcome = crate::permission_gate::remote_decision(
        base.trim_end_matches('/'),
        token.trim(),
        &session_id,
        &request_id,
        tool_name,
        tool_input,
        Some("cursor"),
        timeout,
    );
    match outcome.as_ref().map(|decision| decision.decision.as_str()) {
        Some("allow") => println!("{}", json!({"permission":"allow"})),
        Some("deny") => println!("{}", json!({"permission":"deny"})),
        _ => deny("No human approval was received before the Longhouse deadline; command blocked"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_launched_session_is_told_so_at_its_start_and_a_background_agent_is_not() {
        let start = |background: bool| {
            lifecycle_answer("sessionStart", &json!({"is_background_agent": background}))
        };
        assert_eq!(
            start(false),
            json!({"additional_context": crate::session_note::text()})
        );
        assert_eq!(start(true), json!({}));
        assert_eq!(
            lifecycle_answer("beforeSubmitPrompt", &json!({})),
            json!({})
        );
    }

    #[test]
    fn configure_keeps_the_hooks_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let cursor_dir = temp.path().join(".cursor");
        let hooks = cursor_dir.join("hooks.json");
        let mode = || std::fs::metadata(&hooks).unwrap().permissions().mode() & 0o777;
        configure(Some(cursor_dir.clone())).unwrap();
        assert_eq!(mode(), 0o600, "a new hooks.json is owner-only");
        std::fs::set_permissions(&hooks, std::fs::Permissions::from_mode(0o640)).unwrap();
        configure(Some(cursor_dir.clone())).unwrap();
        assert_eq!(mode(), 0o640);
        let config: Value = serde_json::from_slice(&std::fs::read(&hooks).unwrap()).unwrap();
        assert!(config["hooks"]
            .to_string()
            .contains("cursor-lifecycle-hook"));
    }

    #[test]
    fn conversation_rotation_preserves_history_and_updates_active_state() {
        let temp = tempfile::tempdir().unwrap();
        let claim_path = temp.path().join("binding-probes/session.json");
        let state_path = temp.path().join("session.json");
        let mut claim = json!({
            "session_id": "session",
            "conversation_uuid": "conversation-old",
            "launch_id": "launch",
            "status": "observed"
        });
        write(claim_path.clone(), &claim);
        write(
            state_path.clone(),
            &json!({
                "session_id": "session",
                "provider_session_id": "conversation-old",
                "updated_at": "before"
            }),
        );

        assert!(rotate_cursor_conversation(
            temp.path(),
            &claim_path,
            &mut claim,
            "session",
            "conversation-new",
            "2026-07-31T12:00:00Z",
        ));

        let durable_claim: Value =
            serde_json::from_slice(&std::fs::read(&claim_path).unwrap()).unwrap();
        let durable_state: Value =
            serde_json::from_slice(&std::fs::read(state_path).unwrap()).unwrap();
        assert_eq!(durable_claim["conversation_uuid"], "conversation-new");
        assert_eq!(
            durable_claim["previous_conversation_uuids"],
            json!(["conversation-old"])
        );
        assert_eq!(durable_state["provider_session_id"], "conversation-new");
        assert_eq!(durable_state["updated_at"], "2026-07-31T12:00:00Z");

        assert!(rotate_cursor_conversation(
            temp.path(),
            &claim_path,
            &mut claim,
            "session",
            "conversation-old",
            "2026-07-31T12:01:00Z",
        ));
        assert!(rotate_cursor_conversation(
            temp.path(),
            &claim_path,
            &mut claim,
            "session",
            "conversation-new",
            "2026-07-31T12:02:00Z",
        ));
        let repeated: Value = serde_json::from_slice(&std::fs::read(claim_path).unwrap()).unwrap();
        assert_eq!(
            repeated["previous_conversation_uuids"],
            json!(["conversation-old", "conversation-new", "conversation-old"])
        );
    }

    #[test]
    fn conversation_rotation_requires_explicit_foreground_evidence() {
        assert!(is_foreground_conversation_rollover(
            "sessionStart",
            &json!({"is_background_agent": false})
        ));
        assert!(!is_foreground_conversation_rollover(
            "sessionStart",
            &json!({"is_background_agent": true})
        ));
        assert!(!is_foreground_conversation_rollover(
            "sessionStart",
            &json!({})
        ));
        assert!(is_foreground_conversation_rollover(
            "beforeSubmitPrompt",
            &json!({"prompt": "post-reset prompt"})
        ));
        assert!(!is_foreground_conversation_rollover(
            "beforeSubmitPrompt",
            &json!({"prompt": "background", "is_background_agent": true})
        ));
        assert!(!is_foreground_conversation_rollover(
            "beforeSubmitPrompt",
            &json!({"prompt": ""})
        ));
        assert!(!is_foreground_conversation_rollover(
            "afterAgentThought",
            &json!({})
        ));
    }

    #[test]
    fn warp_lifecycle_payload_formats_expected_sequences() {
        let (osc9, osc777) =
            warp_lifecycle_payload("stop", "test-session", Some("/tmp"), &json!({}))
                .expect("payload for stop");
        assert_eq!(osc9.as_deref(), Some("Cursor: Task completed"));
        assert!(osc777.starts_with("\x1b]777;notify;warp://cli-agent;"));
        assert!(osc777.ends_with('\x07'));
        assert!(osc777.contains(r#""agent":"cursor""#));
        assert!(osc777.contains(r#""event":"stop""#));

        let (osc9, osc777) = warp_lifecycle_payload(
            "beforeShellExecution",
            "test-session",
            Some("/tmp"),
            &json!({"tool_name": "Bash"}),
        )
        .expect("payload for beforeShellExecution");
        assert_eq!(osc9.as_deref(), Some("Cursor needs approval for Bash"));
        assert!(osc777.contains(r#""event":"permission_request""#));
        assert!(osc777.contains(r#""summary":"Cursor needs approval for Bash""#));

        let (osc9, osc777) = warp_lifecycle_payload(
            "beforeSubmitPrompt",
            "test-session",
            Some("/tmp"),
            &json!({}),
        )
        .expect("payload for beforeSubmitPrompt");
        assert!(osc9.is_none());
        assert!(osc777.contains(r#""event":"prompt_submit""#));

        assert!(
            warp_lifecycle_payload("unhandledEvent", "test-session", None, &json!({})).is_none()
        );
    }

    #[test]
    fn warp_stop_is_emitted_once_per_generation() {
        let temp = tempfile::tempdir().unwrap();
        let phase_path = temp.path().join("session.phase.json");
        let active_generation = json!({
            "phase": "active",
            "generation_id": "generation-1"
        });
        write(phase_path.clone(), &active_generation);

        assert!(should_emit_warp_event(
            temp.path(),
            "session",
            "afterAgentResponse",
            &json!({"generation_id": "generation-1"})
        ));

        write(
            phase_path.clone(),
            &json!({
                "phase": "idle",
                "generation_id": "generation-1"
            }),
        );
        assert!(!should_emit_warp_event(
            temp.path(),
            "session",
            "stop",
            &json!({"generation_id": "generation-1"})
        ));

        write(
            phase_path,
            &json!({
                "phase": "active",
                "generation_id": "generation-2"
            }),
        );
        assert!(should_emit_warp_event(
            temp.path(),
            "session",
            "afterAgentResponse",
            &json!({"generation_id": "generation-2"})
        ));
    }
}
