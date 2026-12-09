//! Native control adapter for managed OpenCode server-bridge sessions.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Client, Method, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

const DEFAULT_USERNAME: &str = "opencode";
const MAX_READABLE_STATE_SCHEMA_VERSION: u64 = 1;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
pub const OPENCODE_SERVER_BRIDGE_TRANSPORT: &str = "opencode_server_bridge";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeControlResult {
    pub provider_session_id: String,
    /// Set when the owner's text was a slash command: whether it started a
    /// model turn (see [`crate::slash_input::mark_result`]).
    pub command_turn_started: Option<bool>,
    /// The event a message became: Longhouse names its text part's id, so it
    /// knows the row's event id before OpenCode writes it.
    pub transcript_event_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeStopResult {
    pub pid: Option<u32>,
    pub stopped: bool,
}

#[derive(Debug, Clone)]
struct OpenCodeControlState {
    session_id: String,
    run_id: Option<String>,
    provider_session_id: String,
    server_url: String,
    cwd: Option<String>,
    username: String,
    password: String,
    pid: Option<u32>,
    process_start_time: String,
    process_command: String,
}

pub(crate) struct OpenCodeAttachState {
    pub provider_session_id: String,
    pub server_url: String,
    pub cwd: String,
    pub username: String,
    pub password: String,
}

pub(crate) fn read_for_bridge(
    session_id: &str,
    state_dir: Option<&Path>,
) -> Result<OpenCodeAttachState> {
    let state = read_bridge_state(session_id, state_dir)?;
    Ok(OpenCodeAttachState {
        provider_session_id: state.provider_session_id,
        server_url: state.server_url,
        cwd: state
            .cwd
            .context("OpenCode bridge state has no working directory")?,
        username: state.username,
        password: state.password,
    })
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct OpenCodeServerStateFile {
    schema_version: Option<u64>,
    session_id: Option<String>,
    run_id: Option<String>,
    provider_session_id: Option<String>,
    server_url: Option<String>,
    cwd: Option<String>,
    username: Option<String>,
    password: Option<String>,
    pid: Option<u32>,
    log_path: Option<String>,
    config_content_path: Option<String>,
    process_start_time: Option<String>,
    process_command: Option<String>,
    launch_mode: Option<String>,
    owner_wrapper_pid: Option<u32>,
    owner_wrapper_start_time: Option<String>,
}

pub async fn send_text(
    session_id: &str,
    text: &str,
    images: &[crate::input_attachments::StagedAttachment],
) -> Result<OpenCodeControlResult> {
    let state = read_bridge_state(session_id, None)?;
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault::active("opencode_send_noop") {
        // Accept the send and never deliver it: the silent-drop shape a
        // send oracle must catch, since the caller sees success.
        qa_fault::record("opencode_send_noop", &state)?;
        return Ok(OpenCodeControlResult {
            provider_session_id: state.provider_session_id,
            command_turn_started: None,
            transcript_event_id: None,
        });
    }
    if let Some(command) = crate::slash_input::command(text) {
        let turn_started = run_slash_command(&state, text, &command, images).await?;
        return Ok(OpenCodeControlResult {
            provider_session_id: state.provider_session_id,
            command_turn_started: Some(turn_started),
            transcript_event_id: None,
        });
    }
    let text_part =
        post_prompt_async(&state, &crate::slash_input::message_text(text), images).await?;
    Ok(posted_prompt_result(state, text_part))
}

/// A posted prompt's result: it names the row the prompt becomes, from the
/// text part id Longhouse chose, so the receipt links by identity.
fn posted_prompt_result(
    state: OpenCodeControlState,
    text_part: Option<String>,
) -> OpenCodeControlResult {
    OpenCodeControlResult {
        transcript_event_id: text_part.map(|part_id| {
            crate::opencode_db::stable_event_uuid(&state.provider_session_id, &part_id, "text")
        }),
        provider_session_id: state.provider_session_id,
        command_turn_started: None,
    }
}

/// The TUI's own slash commands (not served by `GET /command`), by the
/// command-palette id OpenCode's TUI dispatches for them (opencode 1.18/1.19
/// bundle). Commands that open a dialog are the contract's `pickers` and never
/// get here bare; `rename` and friends open a dialog whatever follows them.
const TUI_COMMANDS: &[(&str, &str)] = &[
    ("new", "session.new"),
    ("clear", "session.new"),
    ("exit", "app.exit"),
    ("quit", "app.exit"),
    ("q", "app.exit"),
    ("compact", "session.compact"),
    ("summarize", "session.compact"),
    ("undo", "session.undo"),
    ("redo", "session.redo"),
    ("fork", "session.fork"),
    ("share", "session.share"),
    ("unshare", "session.unshare"),
    ("copy", "session.copy"),
    ("export", "session.export"),
    ("thinking", "session.toggle.thinking"),
    ("toggle-thinking", "session.toggle.thinking"),
    ("timestamps", "session.toggle.timestamps"),
    ("toggle-timestamps", "session.toggle.timestamps"),
    ("timeline", "session.timeline"),
    ("rename", "session.rename"),
    ("debug", "opencode.debug"),
    ("diff", "diff.open"),
];

/// Is `name` one of the TUI's own commands (as opposed to a server command)?
pub(crate) fn is_tui_command(name: &str) -> bool {
    TUI_COMMANDS.iter().any(|(slash, _)| *slash == name)
}

/// Commands whose TUI action asks the model for something (a summary).
const TUI_COMMANDS_WITH_A_TURN: &[&str] = &["session.compact"];

/// Run the owner's slash command as OpenCode's TUI would on Enter: a server
/// command (built-in templates, custom commands, MCP prompts, skills) through
/// `POST /session/{id}/command`, a TUI command through the TUI's command bus.
/// An unknown name is sent as a prompt, as the TUI sends it. Returns whether
/// a model turn started.
async fn run_slash_command(
    state: &OpenCodeControlState,
    text: &str,
    command: &crate::slash_input::SlashCommand,
    images: &[crate::input_attachments::StagedAttachment],
) -> Result<bool> {
    let listed = request_opencode_value(state, Method::GET, &["command"], None).await?;
    let server_command = listed
        .as_array()
        .map(|items| {
            items
                .iter()
                .any(|item| item.get("name").and_then(Value::as_str) == Some(command.name.as_str()))
        })
        .unwrap_or(false);
    if server_command {
        let mut body = json!({"command": command.name, "arguments": command.args});
        let files: Vec<Value> = prompt_parts("", images)?
            .into_iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("file"))
            .collect();
        if !files.is_empty() {
            body["parts"] = Value::Array(files);
        }
        // The route answers with the reply once the turn is over, so it runs
        // in the background; a refusal (unknown command, bad session) comes
        // back at once and is the owner's to see.
        let state = state.clone();
        let session = state.provider_session_id.clone();
        let request = tokio::spawn(async move {
            request_opencode_value_with_timeout(
                &state,
                Method::POST,
                &["session", &session, "command"],
                Some(body),
                COMMAND_TURN_TIMEOUT,
            )
            .await
        });
        match tokio::time::timeout(COMMAND_REFUSAL_WINDOW, request).await {
            Ok(Ok(Err(error))) => return Err(error),
            Ok(Err(join)) => bail!("OpenCode command request failed: {join}"),
            _ => {}
        }
        return Ok(true);
    }
    let Some((_, palette)) = TUI_COMMANDS.iter().find(|(name, _)| *name == command.name) else {
        // The TUI sends a slash it does not know to the model as text.
        post_prompt_async(state, text, images).await?;
        return Ok(true);
    };
    if *palette == "session.rename" {
        // The TUI's /rename opens a dialog for the new title; the title typed
        // after the command is what that dialog would take.
        request_opencode_value(
            state,
            Method::PATCH,
            &["session", &state.provider_session_id],
            Some(json!({"title": command.args})),
        )
        .await?;
        return Ok(false);
    }
    if *palette == "session.new" {
        // The TUI's own /new only clears its screen: no session exists until
        // the next prompt typed there, so a message from the app would still
        // go to the old one. Create the session and show it, which the bridge
        // follows like a session the TUI created.
        let created =
            request_opencode_value(state, Method::POST, &["session"], Some(json!({}))).await?;
        let id = created
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("OpenCode did not return the new session's id"))?;
        request_opencode_value(
            state,
            Method::POST,
            &["tui", "select-session"],
            Some(json!({"sessionID": id})),
        )
        .await?;
        return Ok(false);
    }
    request_opencode_value(
        state,
        Method::POST,
        &["tui", "publish"],
        Some(json!({"type": "tui.command.execute", "properties": {"command": palette}})),
    )
    .await?;
    Ok(TUI_COMMANDS_WITH_A_TURN.contains(palette))
}

/// How long a server command's request may run (it answers when the turn is over).
const COMMAND_TURN_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How long a refused server command takes to say so.
const COMMAND_REFUSAL_WINDOW: Duration = Duration::from_millis(1500);

async fn request_opencode_value(
    state: &OpenCodeControlState,
    method: Method,
    path: &[&str],
    payload: Option<Value>,
) -> Result<Value> {
    request_opencode_value_with_timeout(state, method, path, payload, REQUEST_TIMEOUT).await
}

/// A request to the session's `opencode serve` at `path` (not session-scoped),
/// answering its JSON body (`null` when empty).
async fn request_opencode_value_with_timeout(
    state: &OpenCodeControlState,
    method: Method,
    path: &[&str],
    payload: Option<Value>,
    timeout: Duration,
) -> Result<Value> {
    let mut url = Url::parse(state.server_url.trim())
        .with_context(|| format!("OpenCode server URL is invalid: {}", state.server_url))?;
    validate_local_server_url(&url)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("OpenCode server URL cannot be used as a base URL"))?;
        segments.clear();
        for segment in path {
            segments.push(segment);
        }
    }
    url.set_fragment(None);
    url.set_query(None);
    if let Some(cwd) = state.cwd.as_deref() {
        url.query_pairs_mut().append_pair("directory", cwd);
    }
    let client = Client::builder()
        .timeout(timeout)
        .build()
        .context("failed to build OpenCode control HTTP client")?;
    let mut request = client
        .request(method, url)
        .basic_auth(&state.username, Some(&state.password))
        .header("Accept", "application/json");
    if let Some(payload) = payload {
        request = request.json(&payload);
    }
    let response = request.send().await.with_context(|| {
        format!(
            "OpenCode server request failed for session {}",
            state.session_id
        )
    })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("OpenCode server response body could not be read")?;
    if !status.is_success() {
        bail!("OpenCode server request failed: HTTP {status}; body={body}");
    }
    if body.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str::<Value>(&body).context("OpenCode server returned invalid JSON")
}

/// Active-turn steer. The delivery is the same request as `send_text`; it is a
/// separate entry point so a QA build can substitute the wrong semantic here
/// and nowhere else.
pub async fn steer_text(
    session_id: &str,
    text: &str,
    images: &[crate::input_attachments::StagedAttachment],
) -> Result<OpenCodeControlResult> {
    let state = read_bridge_state(session_id, None)?;
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault::active("opencode_steer_as_queued_follow_up") {
        qa_fault::wait_until_idle(&state).await?;
        qa_fault::record("opencode_steer_as_queued_follow_up", &state)?;
    }
    // The row the steer becomes is named before it exists, as for a send.
    let text_part = post_prompt_async(&state, text, images).await?;
    Ok(posted_prompt_result(state, text_part))
}

pub async fn interrupt(session_id: &str) -> Result<OpenCodeControlResult> {
    let state = read_bridge_state(session_id, None)?;
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault::active("opencode_abort_noop") {
        qa_fault::record("opencode_abort_noop", &state)?;
        return Ok(OpenCodeControlResult {
            provider_session_id: state.provider_session_id,
            command_turn_started: None,
            transcript_event_id: None,
        });
    }
    post_abort(&state).await?;
    Ok(OpenCodeControlResult {
        provider_session_id: state.provider_session_id,
        command_turn_started: None,
        transcript_event_id: None,
    })
}

/// Negative controls for `zerg.qa.opencode_helm_lifecycle`. Compiled only with
/// the `qa-fault-injection` feature, so the environment variable below has no
/// meaning in a shipped engine. Each fault substitutes a plausible wrong
/// behavior at the real dispatch boundary and appends a receipt proving it
/// fired, so a producer can show its oracle fails for the right reason.
#[cfg(feature = "qa-fault-injection")]
mod qa_fault {
    use super::*;
    use std::io::Write;

    const FAULT_ENV: &str = "LONGHOUSE_QA_FAULT";
    const RECEIPT_ENV: &str = "LONGHOUSE_QA_FAULT_RECEIPT";

    pub(super) fn active(fault: &str) -> bool {
        std::env::var(FAULT_ENV).is_ok_and(|value| value.trim() == fault)
    }

    pub(super) fn record(fault: &str, state: &OpenCodeControlState) -> Result<()> {
        let path = std::env::var(RECEIPT_ENV)
            .with_context(|| format!("{RECEIPT_ENV} is required when {FAULT_ENV} is set"))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("QA fault receipt {path} could not be opened"))?;
        let line = json!({
            "fault": fault,
            "provider": "opencode",
            "session_id": state.session_id,
            "provider_session_id": state.provider_session_id,
            "fired_at_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or_default(),
        });
        // One write per receipt, so concurrent faults cannot interleave a line.
        file.write_all(format!("{line}\n").as_bytes())
            .context("QA fault receipt could not be written")
    }

    /// Hold a steer until the running turn has finished, which is exactly the
    /// queued-follow-up shape a steer oracle must reject.
    pub(super) async fn wait_until_idle(state: &OpenCodeControlState) -> Result<()> {
        let mut url = Url::parse(state.server_url.trim())?;
        validate_local_server_url(&url)?;
        url.set_path("/session/status");
        if let Some(cwd) = state.cwd.as_deref() {
            url.query_pairs_mut().append_pair("directory", cwd);
        }
        let client = Client::builder().timeout(REQUEST_TIMEOUT).build()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(600);
        loop {
            let body: Value = client
                .get(url.clone())
                .basic_auth(&state.username, Some(&state.password))
                .send()
                .await?
                .json()
                .await?;
            let busy = body
                .get(&state.provider_session_id)
                .and_then(|status| status.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|kind| kind != "idle");
            if !busy {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                bail!("QA fault steer_as_queued_follow_up timed out waiting for idle");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

pub async fn permission_reply(
    session_id: &str,
    request_id: &str,
    reply: &str,
    message: Option<&str>,
) -> Result<OpenCodeControlResult> {
    let state = read_bridge_state(session_id, None)?;
    let request_id = request_id.trim();
    if request_id.is_empty() {
        bail!("OpenCode permission request id is required");
    }
    let reply = match reply.trim() {
        "once" | "always" | "reject" => reply.trim(),
        other => bail!("unsupported OpenCode permission reply: {other}"),
    };
    let mut payload = json!({"reply": reply});
    if let Some(message) = message.map(str::trim).filter(|value| !value.is_empty()) {
        payload["message"] = Value::String(message.to_string());
    }
    request_opencode_permission_reply(&state, request_id, payload).await?;
    Ok(OpenCodeControlResult {
        provider_session_id: state.provider_session_id,
        command_turn_started: None,
        transcript_event_id: None,
    })
}

pub async fn stop_server_bridge(session_id: &str) -> Result<OpenCodeStopResult> {
    stop_server_bridge_with_reason(session_id, None, "bridge_stop").await
}

pub async fn stop_server_bridge_with_reason(
    session_id: &str,
    state_dir: Option<&Path>,
    terminal_reason: &str,
) -> Result<OpenCodeStopResult> {
    let state = read_bridge_state(session_id, state_dir)?;
    let pid = state.pid;
    #[cfg(feature = "qa-fault-injection")]
    if qa_fault::active("opencode_terminate_noop") {
        // Report a clean stop while the recorded server keeps running: the
        // shape a terminate oracle must catch, because the caller is told the
        // process is gone and the bridge state is removed underneath it.
        qa_fault::record("opencode_terminate_noop", &state)?;
        return Ok(OpenCodeStopResult { pid, stopped: true });
    }
    let stopped = terminate_recorded_opencode_server(&state).await?;
    if stopped || pid.is_none_or(|pid| !pid_is_running(pid)) {
        let outbox = crate::config::get_longhouse_home()?.join("agent/runtime-events-outbox");
        if enqueue_terminal_event(&state, &outbox, terminal_reason)? {
            if let Some(run_id) = state.run_id.as_deref() {
                crate::status_slot::publisher_for(
                    "opencode",
                    OPENCODE_SERVER_BRIDGE_TRANSPORT,
                    &state.session_id,
                )
                .retire_run(&state.session_id, run_id);
            }
        }
        let directory = state_dir
            .map(Path::to_path_buf)
            .or_else(crate::managed_opencode_scan::default_opencode_server_state_dir)
            .context("OpenCode server bridge state directory could not be resolved")?;
        let path = directory.join(format!("{}.json", normalize_session_id(session_id)?));
        let _ = fs::remove_file(path);
    } else if !stopped {
        bail!(
            "refusing to remove OpenCode bridge state for a live process with unverified identity"
        );
    }
    Ok(OpenCodeStopResult { pid, stopped })
}

fn enqueue_terminal_event(
    state: &OpenCodeControlState,
    outbox: &Path,
    terminal_reason: &str,
) -> Result<bool> {
    let Some(run_id) = state
        .run_id
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(false);
    };
    let runtime_key = format!("opencode:{}", state.session_id);
    let device_id = std::env::var("HOSTNAME").ok();
    let event = crate::managed_terminal::ManagedTerminalEvent {
        runtime_key: &runtime_key,
        session_id: &state.session_id,
        run_id,
        provider: "opencode",
        managed_transport: OPENCODE_SERVER_BRIDGE_TRANSPORT,
        provider_session_id: Some(&state.provider_session_id),
        device_id: device_id.as_deref(),
        source: "opencode_server_bridge",
        dedupe_prefix: "opencode-terminal",
        terminal_state: "session_ended",
        terminal_reason,
        exit_code: None,
    }
    .to_json();
    crate::managed_terminal::enqueue(outbox, &event).context("enqueue OpenCode terminal event")?;
    Ok(true)
}

fn read_bridge_state(session_id: &str, state_dir: Option<&Path>) -> Result<OpenCodeControlState> {
    let normalized_session_id = normalize_session_id(session_id)?;
    let state_dir =
        match state_dir {
            Some(path) => path.to_path_buf(),
            None => crate::managed_opencode_scan::default_opencode_server_state_dir().ok_or_else(
                || anyhow!("OpenCode server bridge state directory could not be resolved"),
            )?,
        };
    read_bridge_state_from_path(
        &normalized_session_id,
        &state_dir.join(format!("{normalized_session_id}.json")),
    )
}

fn normalize_session_id(session_id: &str) -> Result<String> {
    let trimmed = session_id.trim();
    let uuid = Uuid::parse_str(trimmed).context("session_id must be a UUID")?;
    Ok(uuid.to_string())
}

fn read_bridge_state_from_path(
    normalized_session_id: &str,
    path: &Path,
) -> Result<OpenCodeControlState> {
    let bytes = fs::read(path).with_context(|| {
        format!("OpenCode server bridge state not found for {normalized_session_id}")
    })?;
    let payload: OpenCodeServerStateFile = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "OpenCode server bridge state is not valid JSON: {}",
            path.display()
        )
    })?;
    let Some(schema_version) = payload.schema_version else {
        bail!("OpenCode server bridge state is missing schema_version");
    };
    if schema_version > MAX_READABLE_STATE_SCHEMA_VERSION {
        bail!("OpenCode server bridge state schema {schema_version} is newer than this Longhouse build");
    }

    let state_session_id = payload.session_id.unwrap_or_default().trim().to_string();
    if state_session_id != normalized_session_id {
        bail!("OpenCode server bridge state session_id mismatch");
    }
    let provider_session_id = payload
        .provider_session_id
        .unwrap_or_default()
        .trim()
        .to_string();
    let server_url = payload.server_url.unwrap_or_default().trim().to_string();
    let password = payload.password.unwrap_or_default().trim().to_string();
    if provider_session_id.is_empty() || server_url.is_empty() || password.is_empty() {
        bail!("OpenCode server bridge state is incomplete");
    }
    let username = payload
        .username
        .unwrap_or_else(|| DEFAULT_USERNAME.to_string())
        .trim()
        .to_string();
    let username = if username.is_empty() {
        DEFAULT_USERNAME.to_string()
    } else {
        username
    };
    let cwd = payload
        .cwd
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());

    Ok(OpenCodeControlState {
        session_id: state_session_id,
        run_id: payload
            .run_id
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty()),
        provider_session_id,
        server_url,
        cwd,
        username,
        password,
        pid: payload.pid,
        process_start_time: payload
            .process_start_time
            .unwrap_or_default()
            .trim()
            .to_string(),
        process_command: payload
            .process_command
            .unwrap_or_default()
            .trim()
            .to_string(),
    })
}

fn pid_is_running(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        // A terminated child can remain a zombie until its owner reaps it.
        // `kill(pid, 0)` still succeeds for that state, but a zombie server
        return match crate::process_identity::inspect_process_fact(pid) {
            crate::process_identity::ProcessFactLookup::Present(fact) => {
                !fact.stat.starts_with('Z')
            }
            // `kill(pid, 0)` succeeded, but the process may have exited during
            // the probe or its state may be hidden; preserve the prior
            // conservative "still running" result.
            crate::process_identity::ProcessFactLookup::Absent
            | crate::process_identity::ProcessFactLookup::Unavailable => true,
        };
    }
    let err = std::io::Error::last_os_error();
    matches!(err.raw_os_error(), Some(code) if code == libc::EPERM)
}

fn process_identity(pid: u32) -> Option<(String, String)> {
    if pid == 0 {
        return None;
    }
    match crate::process_identity::inspect_process_fact(pid) {
        crate::process_identity::ProcessFactLookup::Present(fact)
            if !fact.lstart.trim().is_empty() && !fact.command.trim().is_empty() =>
        {
            Some((fact.lstart, fact.command))
        }
        crate::process_identity::ProcessFactLookup::Present(_)
        | crate::process_identity::ProcessFactLookup::Absent
        | crate::process_identity::ProcessFactLookup::Unavailable => None,
    }
}

fn pid_matches_strict_opencode_identity(state: &OpenCodeControlState) -> bool {
    let Some(pid) = state.pid else {
        return false;
    };
    if !pid_is_running(pid) {
        return false;
    }
    let recorded_start = state.process_start_time.trim();
    let recorded_cmd = state.process_command.trim();
    if recorded_start.is_empty() || recorded_cmd.is_empty() {
        return false;
    }
    if !(recorded_cmd.contains("opencode") && recorded_cmd.contains(" serve")) {
        return false;
    }
    let Some((live_start, live_cmd)) = process_identity(pid) else {
        return false;
    };
    recorded_start == live_start && recorded_cmd == live_cmd
}

/// Stop the recorded OpenCode server and report whether it is actually gone.
///
/// The return value means *exited*, not *signalled*. `stop_server_bridge_with_reason`
/// removes the bridge state file on the strength of it, and a state file
/// removed while the process still runs makes that process unfindable — which
/// is how an `opencode serve` group becomes a permanent orphan.
async fn terminate_recorded_opencode_server(state: &OpenCodeControlState) -> Result<bool> {
    let Some(pid) = state.pid else {
        return Ok(false);
    };
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(false);
    }
    if !pid_matches_strict_opencode_identity(state) {
        return Ok(false);
    }
    // Only ever signal a group this pid leads. A pid that merely belongs to
    // someone else's group would put SIGTERM into unrelated work.
    let Some(pgid) = crate::process_group::leader_group_for(pid) else {
        return Ok(false);
    };
    let outcome =
        crate::process_group::shutdown_group(pgid, crate::process_group::DEFAULT_GRACE).await;
    Ok(outcome.is_gone())
}

#[cfg(test)]
fn terminate_pid(pid: u32) -> Result<()> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(());
    }
    let pid = pid as i32;
    #[cfg(unix)]
    {
        let group_rc = unsafe { libc::killpg(pid, libc::SIGTERM) };
        if group_rc == 0 {
            return Ok(());
        }
        let group_err = std::io::Error::last_os_error();
        if matches!(group_err.raw_os_error(), Some(code) if code == libc::ESRCH) {
            return Ok(());
        }
    }
    let rc = unsafe { libc::kill(pid, libc::SIGTERM) };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(code) if code == libc::ESRCH) {
        return Ok(());
    }
    Err(err).context("Could not terminate OpenCode server")
}

/// One delivery for both send and steer. OpenCode's prompt loop re-reads the
/// session before every model call, so a prompt posted while a turn runs joins
/// that turn at its next step boundary, and one posted to an idle session
/// starts a turn. `noReply` must stay unset: with it, an idle session stores
/// the message and never answers (verified live against 1.17.20).
///
/// Longhouse names the message and its parts ([`identified_prompt`]), so it
/// returns the text part's id: the row the message becomes.
async fn post_prompt_async(
    state: &OpenCodeControlState,
    text: &str,
    images: &[crate::input_attachments::StagedAttachment],
) -> Result<Option<String>> {
    let (body, text_part) = identified_prompt(prompt_parts(text, images)?);
    request_opencode_json(state, Method::POST, "prompt_async", Some(body)).await?;
    Ok(text_part)
}

/// The prompt body with ids Longhouse picks: `messageID` and each part's `id`.
/// OpenCode (1.19 `session/prompt.ts` `createUserMessage`) stores the message
/// and its parts under the ids a prompt gives, so the text part's id names the
/// row before it exists (`opencode_db::stable_event_uuid`). Returns that id.
fn identified_prompt(parts: Vec<Value>) -> (Value, Option<String>) {
    let message_id = opencode_ascending_id("msg");
    let mut text_part = None;
    let parts: Vec<Value> = parts
        .into_iter()
        .map(|mut part| {
            let id = opencode_ascending_id("prt");
            if text_part.is_none() && part.get("type").and_then(Value::as_str) == Some("text") {
                text_part = Some(id.clone());
            }
            part["id"] = json!(id);
            part
        })
        .collect();
    (json!({"messageID": message_id, "parts": parts}), text_part)
}

/// An id in OpenCode's own ascending form (1.19 `id/id.ts` `create`): the
/// prefix, the low 48 bits of `milliseconds * 0x1000 + counter` as hex, and 14
/// random base62 characters. OpenCode sorts a message's parts by id and its
/// TUI compares ids, so a Longhouse id must sort with OpenCode's own: later
/// ids, later parts.
fn opencode_ascending_id(prefix: &str) -> String {
    use rand::Rng;
    use std::sync::Mutex;
    static CLOCK: Mutex<(u64, u64)> = Mutex::new((0, 0));
    const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let value = {
        let mut clock = CLOCK.lock().unwrap_or_else(|error| error.into_inner());
        // Never behind the last id, even if the wall clock steps back.
        let ms = now_ms.max(clock.0);
        clock.1 = if ms == clock.0 { clock.1 + 1 } else { 1 };
        clock.0 = ms;
        ms.wrapping_mul(0x1000).wrapping_add(clock.1)
    };
    let mut rng = rand::rng();
    let random: String = (0..14)
        .map(|_| BASE62[rng.random_range(0..BASE62.len())] as char)
        .collect();
    format!("{prefix}_{:012x}{random}", value & 0xffff_ffff_ffff)
}

/// OpenCode's message parts: the text (omitted when blank and images are
/// present) followed by one inline `file` part per image, the same shape
/// its own TUI writes for a pasted image.
pub(crate) fn prompt_parts(
    text: &str,
    images: &[crate::input_attachments::StagedAttachment],
) -> Result<Vec<Value>> {
    let mut parts = Vec::with_capacity(images.len() + 1);
    if !text.trim().is_empty() || images.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    for image in images {
        let filename = image
            .path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".to_string());
        parts.push(json!({
            "type": "file",
            "mime": image.mime_type,
            "filename": filename,
            "url": crate::input_attachments::data_url(image)?,
        }));
    }
    Ok(parts)
}

async fn post_abort(state: &OpenCodeControlState) -> Result<()> {
    request_opencode_json(state, Method::POST, "abort", None).await
}

async fn request_opencode_permission_reply(
    state: &OpenCodeControlState,
    request_id: &str,
    payload: Value,
) -> Result<()> {
    let url = opencode_permission_reply_url(state, request_id)?;
    let client = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("failed to build OpenCode control HTTP client")?;
    let response = client
        .post(url)
        .basic_auth(&state.username, Some(&state.password))
        .header("Accept", "application/json")
        .json(&payload)
        .send()
        .await
        .with_context(|| {
            format!(
                "OpenCode permission reply failed for session {}",
                state.session_id
            )
        })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("OpenCode permission reply response body could not be read")?;
    if !status.is_success() {
        bail!("OpenCode permission reply failed: HTTP {status}; body={body}");
    }
    if !body.trim().is_empty() {
        serde_json::from_str::<Value>(&body).context("OpenCode server returned invalid JSON")?;
    }
    Ok(())
}

async fn request_opencode_json(
    state: &OpenCodeControlState,
    method: Method,
    action: &str,
    payload: Option<Value>,
) -> Result<()> {
    let url = opencode_action_url(state, action)?;
    let client = Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .build()
        .context("failed to build OpenCode control HTTP client")?;
    let mut request = client
        .request(method, url)
        .basic_auth(&state.username, Some(&state.password))
        .header("Accept", "application/json");
    if let Some(payload) = payload {
        request = request.json(&payload);
    }
    let response = request.send().await.with_context(|| {
        format!(
            "OpenCode server request failed for session {}",
            state.session_id
        )
    })?;
    let status = response.status();
    let body = response
        .text()
        .await
        .context("OpenCode server response body could not be read")?;
    if !status.is_success() {
        bail!("OpenCode server request failed: HTTP {status}; body={body}");
    }
    if !body.trim().is_empty() {
        serde_json::from_str::<Value>(&body).context("OpenCode server returned invalid JSON")?;
    }
    Ok(())
}

fn opencode_action_url(state: &OpenCodeControlState, action: &str) -> Result<Url> {
    let mut url = Url::parse(state.server_url.trim())
        .with_context(|| format!("OpenCode server URL is invalid: {}", state.server_url))?;
    validate_local_server_url(&url)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("OpenCode server URL cannot be used as a base URL"))?;
        segments
            .clear()
            .push("session")
            .push(&state.provider_session_id)
            .push(action);
    }
    url.set_fragment(None);
    url.set_query(None);
    if let Some(cwd) = state.cwd.as_deref() {
        url.query_pairs_mut().append_pair("directory", cwd);
    }
    Ok(url)
}

fn opencode_permission_reply_url(state: &OpenCodeControlState, request_id: &str) -> Result<Url> {
    let mut url = Url::parse(state.server_url.trim())
        .with_context(|| format!("OpenCode server URL is invalid: {}", state.server_url))?;
    validate_local_server_url(&url)?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow!("OpenCode server URL cannot be used as a base URL"))?;
        segments
            .clear()
            .push("permission")
            .push(request_id)
            .push("reply");
    }
    url.set_fragment(None);
    url.set_query(None);
    Ok(url)
}

fn validate_local_server_url(url: &Url) -> Result<()> {
    if url.scheme() != "http" {
        bail!("OpenCode server URL must use http on localhost");
    }
    match url.host_str() {
        Some("127.0.0.1") | Some("localhost") | Some("::1") | Some("[::1]") => Ok(()),
        _ => bail!("OpenCode server URL must be localhost"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use base64::{engine::general_purpose, Engine as _};
    use tempfile::TempDir;

    #[test]
    fn a_prompt_names_its_message_and_parts_so_the_text_part_is_the_row() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a.png");
        std::fs::write(&path, b"\x89PNG-bytes").unwrap();
        let staged = crate::input_attachments::StagedAttachment {
            path,
            mime_type: "image/png".to_string(),
        };
        let (body, text_part) = super::identified_prompt(
            super::prompt_parts("same words", std::slice::from_ref(&staged)).unwrap(),
        );
        let message = body["messageID"].as_str().unwrap();
        let ids: Vec<&str> = body["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| part["id"].as_str().unwrap())
            .collect();
        assert!(message.starts_with("msg_") && message.len() == 30);
        assert!(ids
            .iter()
            .all(|id| id.starts_with("prt_") && id.len() == 30));
        assert_eq!(text_part.as_deref(), Some(ids[0]));
        // OpenCode sorts parts by id: the text part, then the image.
        assert!(ids[0][..16] < ids[1][..16]);
        // The same words again are another message with another row.
        let (again, again_part) =
            super::identified_prompt(super::prompt_parts("same words", &[]).unwrap());
        assert_ne!(again["messageID"], body["messageID"]);
        assert_ne!(again_part, text_part);
        // An image alone has no text row to name.
        let (_, none) = super::identified_prompt(super::prompt_parts("  ", &[staged]).unwrap());
        assert_eq!(none, None);
    }

    #[test]
    fn opencode_ids_carry_the_time_in_opencodes_own_form() {
        let id = super::opencode_ascending_id("prt");
        let encoded = u64::from_str_radix(&id[4..16], 16).unwrap();
        let now = chrono::Utc::now().timestamp_millis() as u64;
        // OpenCode's Identifier.timestamp reads the millisecond back.
        let ms = (encoded / 0x1000) as i64;
        let expected = ((now.wrapping_mul(0x1000)) & 0xffff_ffff_ffff) / 0x1000;
        assert!((ms - expected as i64).abs() < 5_000, "{ms} vs {expected}");
    }

    #[test]
    fn prompt_parts_inline_staged_images_as_file_parts() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a.png");
        std::fs::write(&path, b"\x89PNG-bytes").unwrap();
        let staged = crate::input_attachments::StagedAttachment {
            path: path.clone(),
            mime_type: "image/png".to_string(),
        };
        let parts = super::prompt_parts("what color", std::slice::from_ref(&staged)).unwrap();
        assert_eq!(
            parts[0],
            serde_json::json!({"type": "text", "text": "what color"})
        );
        assert_eq!(parts[1]["type"], "file");
        assert_eq!(parts[1]["mime"], "image/png");
        assert_eq!(parts[1]["filename"], "a.png");
        assert_eq!(
            parts[1]["url"],
            format!(
                "data:image/png;base64,{}",
                general_purpose::STANDARD.encode(b"\x89PNG-bytes")
            )
        );
        // Image-only input carries no empty text part.
        let image_only = super::prompt_parts("  ", &[staged]).unwrap();
        assert_eq!(image_only.len(), 1);
        assert_eq!(image_only[0]["type"], "file");
        // No images: the plain text part, as before.
        let plain = super::prompt_parts("hi", &[]).unwrap();
        assert_eq!(
            plain,
            vec![serde_json::json!({"type": "text", "text": "hi"})]
        );
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio::time::sleep;

    use super::*;

    const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: String,
    }

    #[tokio::test]
    async fn send_text_posts_prompt_async_with_auth_and_directory() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), &server_url, Some("/tmp/opencode work"));

        let result = send_text_from_state_dir(temp.path(), SESSION_ID, "hello opencode")
            .await
            .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(result.provider_session_id, "ses_test123");
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            "/session/ses_test123/prompt_async?directory=%2Ftmp%2Fopencode+work"
        );
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            &format!(
                "Basic {}",
                general_purpose::STANDARD.encode("opencode:secret-password")
            )
        );
        assert_eq!(
            request.headers.get("content-type").unwrap(),
            "application/json"
        );
        let body = serde_json::from_str::<Value>(&request.body).unwrap();
        assert_eq!(body["parts"][0]["type"], "text");
        assert_eq!(body["parts"][0]["text"], "hello opencode");
        assert!(body["messageID"].as_str().unwrap().starts_with("msg_"));
        // The row the message becomes, named before OpenCode writes it.
        let part_id = body["parts"][0]["id"].as_str().unwrap();
        assert_eq!(
            result.transcript_event_id.as_deref(),
            Some(crate::opencode_db::stable_event_uuid("ses_test123", part_id, "text").as_str())
        );
    }

    #[tokio::test]
    async fn interrupt_posts_abort_with_auth_and_directory() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), &server_url, Some("/tmp/project"));

        let result = interrupt_from_state_dir(temp.path(), SESSION_ID)
            .await
            .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(result.provider_session_id, "ses_test123");
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            "/session/ses_test123/abort?directory=%2Ftmp%2Fproject"
        );
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            &format!(
                "Basic {}",
                general_purpose::STANDARD.encode("opencode:secret-password")
            )
        );
        assert!(request.body.is_empty());
    }

    #[tokio::test]
    async fn permission_reply_posts_exact_request_with_auth() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), &server_url, Some("/tmp/project"));
        let state = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap();

        request_opencode_permission_reply(
            &state,
            "perm/test 123",
            json!({"reply": "once", "message": "Approved by Longhouse"}),
        )
        .await
        .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(request.method, "POST");
        assert_eq!(request.target, "/permission/perm%2Ftest%20123/reply");
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            &format!(
                "Basic {}",
                general_purpose::STANDARD.encode("opencode:secret-password")
            )
        );
        assert_eq!(
            serde_json::from_str::<Value>(&request.body).unwrap(),
            json!({"reply": "once", "message": "Approved by Longhouse"})
        );
    }

    #[tokio::test]
    async fn send_text_omits_directory_query_when_cwd_is_empty() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), &server_url, None);

        send_text_from_state_dir(temp.path(), SESSION_ID, "hello")
            .await
            .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(request.target, "/session/ses_test123/prompt_async");
    }

    #[tokio::test]
    async fn send_text_defaults_missing_username_to_opencode() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        let mut payload = base_state_payload(&server_url, Some("/tmp/project"));
        payload.as_object_mut().unwrap().remove("username");
        write_state_payload(temp.path(), SESSION_ID, payload);

        send_text_from_state_dir(temp.path(), SESSION_ID, "hello")
            .await
            .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(
            request.headers.get("authorization").unwrap(),
            &format!(
                "Basic {}",
                general_purpose::STANDARD.encode("opencode:secret-password")
            )
        );
    }

    #[tokio::test]
    async fn send_text_encodes_provider_session_id_as_path_segment() {
        let (server_url, request_rx) = spawn_single_request_server().await;
        let temp = TempDir::new().unwrap();
        let mut payload = base_state_payload(&server_url, Some("/tmp/project"));
        payload["provider_session_id"] = Value::String("ses/test 123".to_string());
        write_state_payload(temp.path(), SESSION_ID, payload);

        send_text_from_state_dir(temp.path(), SESSION_ID, "hello")
            .await
            .unwrap();
        let request = request_rx.await.unwrap();

        assert_eq!(
            request.target,
            "/session/ses%2Ftest%20123/prompt_async?directory=%2Ftmp%2Fproject"
        );
    }

    #[tokio::test]
    async fn send_text_rejects_non_local_server_url_before_request() {
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), "https://example.com", Some("/tmp/project"));

        let error = send_text_from_state_dir(temp.path(), SESSION_ID, "hello")
            .await
            .unwrap_err();

        assert!(error.to_string().contains("must use http on localhost"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_server_bridge_stops_identity_matched_process_group() {
        let temp = TempDir::new().unwrap();
        let mut child = spawn_fake_opencode_stop_target(temp.path(), true);
        let pid = child.id();
        let (start, command) = wait_process_identity(pid);
        write_stop_state(temp.path(), pid, &start, &command);

        // Unlike production, this target is a child of the *test* process: real
        // `opencode serve` pids come from a state file written by a separate
        // `longhouse opencode` invocation that has since exited, which is why
        // they orphan onto launchd rather than lingering as our zombies. Reap
        // in the background so the stop path sees the same "not my child"
        // shape it sees on a real machine, instead of a zombie that
        // `killpg(pgid, 0)` reports as still alive.
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });

        let result = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();

        assert_eq!(result.pid, Some(pid));
        assert!(result.stopped);
        wait_until_pid_stops(pid).await;
        reaper.join().unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_server_bridge_refuses_missing_or_legacy_identity() {
        let temp = TempDir::new().unwrap();
        write_state_payload(
            temp.path(),
            SESSION_ID,
            base_state_payload("http://127.0.0.1:12345", Some("/tmp/project")),
        );
        let result = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();
        assert_eq!(result.pid, None);
        assert!(!result.stopped);

        let mut child = spawn_fake_opencode_stop_target(temp.path(), true);
        let pid = child.id();
        let _ = wait_process_identity(pid);
        let mut legacy = base_state_payload("http://127.0.0.1:12345", Some("/tmp/project"));
        legacy["pid"] = json!(pid);
        write_state_payload(temp.path(), SESSION_ID, legacy);

        let result = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();

        assert_eq!(result.pid, Some(pid));
        assert!(!result.stopped);
        assert!(
            child.child.try_wait().unwrap().is_none(),
            "refused fixture exited unexpectedly: pid={pid}, status={:?}",
            child.child.try_wait().unwrap()
        );
        terminate_pid(pid).unwrap();
        wait_until_pid_stops(pid).await;
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_server_bridge_refuses_mismatched_recorded_identity() {
        let temp = TempDir::new().unwrap();
        let mut child = spawn_fake_opencode_stop_target(temp.path(), true);
        let pid = child.id();
        let (start, command) = wait_process_identity(pid);

        write_stop_state(temp.path(), pid, "Sun Jan  1 00:00:00 2000", &command);
        let wrong_start = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();
        assert!(!wrong_start.stopped);
        assert!(pid_is_running(pid));

        write_stop_state(
            temp.path(),
            pid,
            &start,
            "opencode serve --hostname 127.0.0.1 --different",
        );
        let wrong_command = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();
        assert!(!wrong_command.stopped);
        assert!(pid_is_running(pid));

        terminate_pid(pid).unwrap();
        wait_until_pid_stops(pid).await;
        let _ = child.wait();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_server_bridge_refuses_non_group_leader_and_non_opencode_recorded_command() {
        let temp = TempDir::new().unwrap();
        let mut child = spawn_fake_opencode_stop_target(temp.path(), false);
        let pid = child.id();
        let (start, command) = wait_process_identity(pid);
        write_stop_state(temp.path(), pid, &start, &command);

        let result = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();

        assert_eq!(result.pid, Some(pid));
        assert!(!result.stopped);
        assert!(pid_is_running(pid));
        child.kill().unwrap();
        let _ = child.wait();

        let mut child = spawn_fake_opencode_stop_target(temp.path(), true);
        let pid = child.id();
        let (start, _command) = wait_process_identity(pid);
        write_stop_state(temp.path(), pid, &start, "sleep 60");
        let result = stop_from_state_dir(temp.path(), SESSION_ID).await.unwrap();
        assert_eq!(result.pid, Some(pid));
        assert!(!result.stopped);
        assert!(pid_is_running(pid));
        terminate_pid(pid).unwrap();
        wait_until_pid_stops(pid).await;
        let _ = child.wait();
    }

    #[test]
    fn read_bridge_state_rejects_mismatched_session_id() {
        let temp = TempDir::new().unwrap();
        write_state_with_session_id(
            temp.path(),
            SESSION_ID,
            "22222222-2222-4222-8222-222222222222",
            "http://127.0.0.1:12345",
            Some("/tmp/project"),
        );

        let error = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap_err();

        assert!(error
            .to_string()
            .contains("OpenCode server bridge state session_id mismatch"));
    }

    #[test]
    fn read_bridge_state_rejects_bad_or_incompatible_state_files() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = TempDir::new().unwrap();

        let mut newer_schema = base_state_payload("http://127.0.0.1:12345", Some("/tmp/project"));
        newer_schema["schema_version"] = Value::Number(2.into());
        write_state_payload(temp.path(), SESSION_ID, newer_schema);
        let error = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap_err();
        assert!(error
            .to_string()
            .contains("state schema 2 is newer than this Longhouse build"));

        let mut missing_schema = base_state_payload("http://127.0.0.1:12345", Some("/tmp/project"));
        missing_schema
            .as_object_mut()
            .unwrap()
            .remove("schema_version");
        write_state_payload(temp.path(), SESSION_ID, missing_schema);
        let error = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap_err();
        assert!(error
            .to_string()
            .contains("OpenCode server bridge state is missing schema_version"));

        let mut incomplete = base_state_payload("http://127.0.0.1:12345", Some("/tmp/project"));
        incomplete.as_object_mut().unwrap().remove("password");
        write_state_payload(temp.path(), SESSION_ID, incomplete);
        let error = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap_err();
        assert!(error
            .to_string()
            .contains("OpenCode server bridge state is incomplete"));

        std::fs::write(temp.path().join(format!("{SESSION_ID}.json")), "{").unwrap();
        let error = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap_err();
        assert!(error
            .to_string()
            .contains("OpenCode server bridge state is not valid JSON"));
    }

    async fn send_text_from_state_dir(
        state_dir: &Path,
        session_id: &str,
        text: &str,
    ) -> Result<OpenCodeControlResult> {
        let state = read_bridge_state(session_id, Some(state_dir))?;
        let text_part = post_prompt_async(&state, text, &[]).await?;
        Ok(posted_prompt_result(state, text_part))
    }

    async fn interrupt_from_state_dir(
        state_dir: &Path,
        session_id: &str,
    ) -> Result<OpenCodeControlResult> {
        let state = read_bridge_state(session_id, Some(state_dir))?;
        post_abort(&state).await?;
        Ok(OpenCodeControlResult {
            provider_session_id: state.provider_session_id,
            command_turn_started: None,
            transcript_event_id: None,
        })
    }

    async fn stop_from_state_dir(state_dir: &Path, session_id: &str) -> Result<OpenCodeStopResult> {
        let state = read_bridge_state(session_id, Some(state_dir))?;
        let pid = state.pid;
        Ok(OpenCodeStopResult {
            pid,
            stopped: terminate_recorded_opencode_server(&state).await?,
        })
    }

    fn write_state(state_dir: &Path, server_url: &str, cwd: Option<&str>) {
        write_state_payload(state_dir, SESSION_ID, base_state_payload(server_url, cwd));
    }

    fn write_state_with_session_id(
        state_dir: &Path,
        filename_session_id: &str,
        state_session_id: &str,
        server_url: &str,
        cwd: Option<&str>,
    ) {
        let mut payload = base_state_payload(server_url, cwd);
        payload["session_id"] = Value::String(state_session_id.to_string());
        write_state_payload(state_dir, filename_session_id, payload);
    }

    fn base_state_payload(server_url: &str, cwd: Option<&str>) -> Value {
        json!({
            "schema_version": 1,
            "session_id": SESSION_ID,
            "run_id": "run-1",
            "provider_session_id": "ses_test123",
            "server_url": server_url,
            "cwd": cwd.unwrap_or(""),
            "username": "opencode",
            "password": "secret-password",
        })
    }

    #[test]
    fn terminal_event_is_durable_before_bridge_state_removal() {
        let temp = TempDir::new().unwrap();
        write_state(temp.path(), "http://127.0.0.1:12345", Some("/tmp/project"));
        let state = read_bridge_state(SESSION_ID, Some(temp.path())).unwrap();
        let outbox = temp.path().join("outbox");

        assert!(enqueue_terminal_event(&state, &outbox, "user_closed").unwrap());
        let event_path = fs::read_dir(&outbox)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let event: Value = serde_json::from_slice(&fs::read(event_path).unwrap()).unwrap();
        assert_eq!(event["session_id"], SESSION_ID);
        assert_eq!(event["run_id"], "run-1");
        assert_eq!(event["payload"]["provider_session_id"], "ses_test123");
        assert_eq!(event["payload"]["terminal_reason"], "user_closed");
        assert_eq!(
            event["payload"]["managed_transport"],
            OPENCODE_SERVER_BRIDGE_TRANSPORT
        );
    }

    #[cfg(unix)]
    fn spawn_fake_opencode_stop_target(root: &Path, new_process_group: bool) -> TestChild {
        // Each process gets its own executable. Rewriting the path used by the
        // previous process can race Linux executable teardown and fail with
        // ETXTBSY even after wait() has returned.
        let script_dir = root.join(format!("stop-bin-{}", Uuid::new_v4()));
        fs::create_dir_all(&script_dir).unwrap();
        let path = script_dir.join("opencode");
        fs::write(
            &path,
            "#!/bin/sh\ntrap 'exit 0' TERM\n: > \"$0.ready\"\nwhile :; do sleep 1; done\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        let ready = path.with_extension("ready");
        let stderr = script_dir.join("stderr");

        let mut command = std::process::Command::new(&path);
        command
            .arg("serve")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(
                fs::File::create(&stderr).unwrap(),
            ));
        if new_process_group {
            use std::os::unix::process::CommandExt;
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        // A parallel test that forks while fs::write above still held its
        // write fd leaves a child briefly holding that fd until its own exec
        // closes it (O_CLOEXEC). Exec during that window fails with ETXTBSY,
        // so retry: the window is microseconds wide.
        let mut attempts = 0;
        let spawned = loop {
            match command.spawn() {
                Err(error)
                    if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 50 =>
                {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                result => break result.unwrap(),
            }
        };
        let mut child = TestChild::new(spawned);
        for _ in 0..30 {
            let status = child.child.try_wait().unwrap();
            assert!(
                status.is_none(),
                "fixture exited before readiness: pid={}, status={status:?}, stderr={}",
                child.id(),
                fs::read_to_string(&stderr).unwrap_or_default()
            );
            if ready.is_file() {
                return child;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!(
            "fixture did not reach readiness: pid={}, stderr={}",
            child.id(),
            fs::read_to_string(&stderr).unwrap_or_default()
        );
    }

    #[cfg(unix)]
    struct TestChild {
        child: std::process::Child,
    }

    #[cfg(unix)]
    impl TestChild {
        fn new(child: std::process::Child) -> Self {
            Self { child }
        }

        fn id(&self) -> u32 {
            self.child.id()
        }

        fn kill(&mut self) -> std::io::Result<()> {
            self.child.kill()
        }

        fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
            self.child.wait()
        }
    }

    #[cfg(unix)]
    impl Drop for TestChild {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn write_stop_state(
        state_dir: &Path,
        pid: u32,
        process_start_time: &str,
        process_command: &str,
    ) {
        let mut payload = base_state_payload("http://127.0.0.1:12345", Some("/tmp/project"));
        payload["pid"] = json!(pid);
        payload["process_start_time"] = json!(process_start_time);
        payload["process_command"] = json!(process_command);
        write_state_payload(state_dir, SESSION_ID, payload);
    }

    fn wait_process_identity(pid: u32) -> (String, String) {
        for _ in 0..30 {
            if let Some(identity) = process_identity(pid) {
                return identity;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("pid {pid} identity was not visible");
    }

    async fn wait_until_pid_stops(pid: u32) {
        for _ in 0..30 {
            if !pid_is_running(pid) {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
        panic!("pid {pid} did not stop");
    }

    fn write_state_payload(state_dir: &Path, filename_session_id: &str, payload: Value) {
        fs::create_dir_all(state_dir).unwrap();
        let path = state_dir.join(format!("{filename_session_id}.json"));
        fs::write(path, serde_json::to_string(&payload).unwrap()).unwrap();
    }

    async fn spawn_single_request_server() -> (String, oneshot::Receiver<RecordedRequest>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let mut chunk = [0u8; 1024];
                let read = stream.read(&mut chunk).await.unwrap();
                if read == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..read]);
                if header_end.is_none() {
                    header_end = find_header_end(&bytes);
                    if let Some(end) = header_end {
                        let head = String::from_utf8_lossy(&bytes[..end]);
                        content_length = parse_content_length(&head);
                    }
                }
                if let Some(end) = header_end {
                    if bytes.len() >= end + 4 + content_length {
                        break;
                    }
                }
            }
            let request = parse_request(&bytes);
            let _ = tx.send(request);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                )
                .await
                .unwrap();
        });
        (format!("http://{addr}"), rx)
    }

    fn find_header_end(bytes: &[u8]) -> Option<usize> {
        bytes.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn parse_content_length(head: &str) -> usize {
        head.lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    }

    fn parse_request(bytes: &[u8]) -> RecordedRequest {
        let text = String::from_utf8_lossy(bytes);
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let mut lines = head.lines();
        let request_line = lines.next().unwrap();
        let mut request_parts = request_line.split_whitespace();
        let method = request_parts.next().unwrap().to_string();
        let target = request_parts.next().unwrap().to_string();
        let headers = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.to_ascii_lowercase(), value.trim().to_string()))
            })
            .collect();
        RecordedRequest {
            method,
            target,
            headers,
            body: body.to_string(),
        }
    }
}
