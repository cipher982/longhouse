//! Claude Console turns through a long-lived `claude --print` stream-json process.
//!
//! Each provider result settles one Longhouse turn. The process stays open
//! while Claude reports pending background work and resumes on user input or
//! a provider-originated wake.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;

use crate::console_adapter::{read_growth, stderr_tail, ClaimLiveness};
use crate::console_lifecycle::{
    ConsoleInput, ConsoleInvocation, IdleOutcome, IdleSignal, InvocationCloseReason,
    InvocationState, PendingItem, TurnBinding, TurnOrigin,
};
use crate::console_rpc::{AppliedSetting, AppliedSettings, RpcControlError};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use uuid::Uuid;

pub const CLAUDE_PRINT_ADAPTER: &str = "claude_print";
/// The levels `claude --effort` accepts. Claude lowers a level a model does
/// not support on its own; the transcript records what each reply ran at.
pub const CLAUDE_EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const CLAUDE_RUNTIME_SOURCE: &str = "claude_console";
/// How long a user send waits for a closed invocation's process to be proven
/// gone before it starts a new one.
const CLOSED_INVOCATION_EXIT_WAIT: Duration = Duration::from_secs(10);
/// How long a parked follow-up waits for Claude to acknowledge an in-process
/// `control_request` (`set_model` / `apply_flag_settings`). Claude 2.1.353
/// validates `set_model` with a live API request before replying.
const CLAUDE_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Makes `claude` emit `system/session_state_changed` on its stream-json output.
const CLAUDE_SESSION_STATE_EVENTS_ENV: &str = "CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS";

fn is_control_response(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("control_response")
}

/// Real Claude emits a synthetic `isReplay` user row carrying
/// `local_command_run: {"command": "model", ...}` right before `control_response`
/// for `set_model`. Other slash commands (such as `/compact`) rely on their own
/// `local_command_run` replay row to acknowledge user input, and user-typed
/// `/model <arg>` emits an `assistant` row (not a `user` `isReplay` row), so
/// filter only synthetic `set_model` user replays here.
fn is_set_model_replay(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("user")
        && event.get("isReplay").and_then(Value::as_bool) == Some(true)
        && event
            .get("local_command_run")
            .and_then(|value| value.get("command"))
            .and_then(Value::as_str)
            == Some("model")
}

async fn apply_requested_claude_settings(
    run_dir: &Path,
    stdout_path: &Path,
    invocation: &ConsoleInvocation,
    config: &ClaudePrintRunConfig,
    fallback_argv: &[String],
) -> Result<()> {
    let stdin_path = run_dir.join(crate::console_rpc::RPC_STDIN);
    let mut current = AppliedSettings::load_or_fallback(run_dir, || {
        AppliedSettings::initial(
            argv_flag_value(fallback_argv, "--model"),
            argv_flag_value(fallback_argv, "--effort"),
        )
    });

    let requested_model = normalized_optional(&config.model);
    if current.model != AppliedSetting::Known(requested_model.clone()) {
        let prev_model = current.model.clone();
        // When resetting back to Default (`None`), honor `~/.claude/settings.json`
        // if configured: Claude's `set_model: "default"` ignores settings.json.
        let wire_model = match requested_model.as_deref() {
            Some(model) => model.to_string(),
            None => crate::provider_models::configured_default("claude")
                .0
                .unwrap_or_else(|| "default".to_string()),
        };
        current.model = AppliedSetting::Unknown;
        let _ = current.save(run_dir);
        match crate::console_rpc::send_claude_control_request(
            &stdin_path,
            stdout_path,
            invocation,
            "set_model",
            json!({
                "subtype": "set_model",
                "model": wire_model,
            }),
            CLAUDE_CONTROL_REQUEST_TIMEOUT,
        )
        .await
        {
            Ok(_) => {
                current.model = AppliedSetting::Known(requested_model);
                let _ = current.save(run_dir);
            }
            Err(RpcControlError::Rejected(message)) => {
                current.model = prev_model;
                let _ = current.save(run_dir);
                anyhow::bail!(message);
            }
            Err(RpcControlError::Uncertain(message)) => {
                anyhow::bail!(message);
            }
        }
    }

    let requested_effort = match normalized_optional(&config.effort) {
        Some(raw) => {
            let level = raw.to_ascii_lowercase();
            anyhow::ensure!(
                CLAUDE_EFFORT_LEVELS.contains(&level.as_str()),
                "Claude does not support reasoning effort {raw:?}"
            );
            Some(level)
        }
        None => None,
    };
    if current.effort != AppliedSetting::Known(requested_effort.clone()) {
        let prev_effort = current.effort.clone();
        // When resetting effort back to Default (`None`), honor `effortLevel`
        // from `~/.claude/settings.json` if present, otherwise send `null`.
        let wire_effort = match requested_effort.as_deref() {
            Some(level) => Value::String(level.to_string()),
            None => match crate::provider_models::configured_default("claude").1 {
                Some(configured) => Value::String(configured),
                None => Value::Null,
            },
        };
        current.effort = AppliedSetting::Unknown;
        let _ = current.save(run_dir);
        match crate::console_rpc::send_claude_control_request(
            &stdin_path,
            stdout_path,
            invocation,
            "apply_flag_settings",
            json!({
                "subtype": "apply_flag_settings",
                "settings": {
                    "effortLevel": wire_effort,
                },
            }),
            CLAUDE_CONTROL_REQUEST_TIMEOUT,
        )
        .await
        {
            Ok(_) => {
                current.effort = AppliedSetting::Known(requested_effort);
                let _ = current.save(run_dir);
            }
            Err(RpcControlError::Rejected(message)) => {
                current.effort = prev_effort;
                let _ = current.save(run_dir);
                anyhow::bail!(message);
            }
            Err(RpcControlError::Uncertain(message)) => {
                anyhow::bail!(message);
            }
        }
    }

    if crate::slash_input::command(&config.prompt).is_some_and(|cmd| cmd.name == "model") {
        current.model = AppliedSetting::Unknown;
        let _ = current.save(run_dir);
    }

    Ok(())
}

fn argv_flag_value(argv: &[String], flag: &str) -> Option<String> {
    argv.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].trim().to_string())
        .filter(|value| !value.is_empty())
}
#[cfg(test)]
pub const DEFAULT_CLAUDE_BIN: &str = "claude";

#[derive(Clone, Debug)]
pub struct ClaudePrintRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub claude_bin: String,
    pub prompt: String,
    pub image_paths: Vec<PathBuf>,
    pub resume_provider_thread_id: Option<String>,
    /// Staged parent transcript `.jsonl` path for cross-device native fork.
    /// Launches Claude with `--resume <path> --fork-session --session-id <fresh_uuid>`.
    pub fork_source_file: Option<PathBuf>,
    pub model: Option<String>,
    /// Reasoning effort Longhouse chose for this session, passed as `--effort`.
    pub effort: Option<String>,
    pub origin: String,
    pub wake_id: Option<String>,
    pub invocation_id: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct ClaudePrintRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: String,
    pub launch_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_group_id: Option<i32>,
    pub stdout_path: String,
    pub stderr_path: String,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct ClaudePrintSink {
    run: ConsoleRun,
    provider_thread_id: String,
    /// Reply text accumulated from `--include-partial-messages` deltas. Shared
    /// by every per-turn clone of the sink so one assistant message keeps one
    /// running text across the events that build it.
    live: Arc<std::sync::Mutex<ClaudeLiveProjection>>,
}

/// Running reply text of the assistant message Claude is streaming.
///
/// `stream_event` lines wrap raw Messages API events. A `message_start` opens a
/// new assistant item, `text_delta` blocks append to its text, and
/// `message_stop` completes it. Thinking and tool-argument deltas are not reply
/// text and never enter `text`.
#[derive(Debug, Default)]
struct ClaudeLiveProjection {
    /// Assistant messages started so far on this sink; names the item.
    message_index: u64,
    open: bool,
    text: String,
}

/// What a `stream_event` adds to the live preview: the accumulated reply text
/// and whether the message just finished.
struct ClaudeLiveUpdate {
    item_index: u64,
    text: String,
    completed: bool,
}

impl ClaudeLiveProjection {
    fn apply(&mut self, event: &Value) -> Option<ClaudeLiveUpdate> {
        if event.get("type").and_then(Value::as_str) != Some("stream_event") {
            return None;
        }
        // Subagent streams carry a parent tool use id; their text is not this
        // session's reply.
        if event
            .get("parent_tool_use_id")
            .is_some_and(|value| !value.is_null())
        {
            return None;
        }
        let inner = event.get("event")?;
        match inner.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.message_index += 1;
                self.open = true;
                self.text.clear();
                None
            }
            Some("content_block_delta") if self.open => {
                let delta = inner.get("delta")?;
                if delta.get("type").and_then(Value::as_str) != Some("text_delta") {
                    return None;
                }
                let text = delta.get("text").and_then(Value::as_str)?;
                if text.is_empty() {
                    return None;
                }
                self.text.push_str(text);
                Some(ClaudeLiveUpdate {
                    item_index: self.message_index,
                    text: self.text.clone(),
                    completed: false,
                })
            }
            Some("message_stop") if self.open => {
                self.open = false;
                (!self.text.is_empty()).then(|| ClaudeLiveUpdate {
                    item_index: self.message_index,
                    text: std::mem::take(&mut self.text),
                    completed: true,
                })
            }
            _ => None,
        }
    }
}

static CLAUDE_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "claude",
    adapter: CLAUDE_PRINT_ADAPTER,
    tag: "claude-print",
    lifetime: "persistent",
};

impl std::ops::Deref for ClaudePrintSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for ClaudePrintSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

#[derive(Default)]
struct StreamProgress {
    seq: u64,
    terminal_from_stream: Option<ProviderTerminalResult>,
    identity_confirmed: bool,
    auth_failure: Option<String>,
    provider_error: Option<String>,
}

impl StreamProgress {
    fn observe(&mut self, event: &Value) -> bool {
        if stream_session_identity(event).is_some() {
            self.identity_confirmed = true;
        }
        if let Some(terminal) = terminal_result_from_event(event) {
            self.terminal_from_stream = Some(terminal);
            if terminal == ProviderTerminalResult::Error {
                if let Some(msg) = provider_error_from_result(event) {
                    self.provider_error = Some(msg);
                }
            }
        }
        if let Some(message) = auth_failure_message(event) {
            self.auth_failure = Some(message.to_string());
            return true;
        }
        if let Some(message) = api_error_assistant_message(event) {
            self.provider_error = Some(message);
        }
        false
    }

    fn begin_turn(&mut self) {
        self.terminal_from_stream = None;
        self.auth_failure = None;
        self.provider_error = None;
    }

    fn failure_detail(&self, stderr_path: &Path) -> Option<String> {
        self.auth_failure
            .clone()
            .or_else(|| self.provider_error.clone())
            .or_else(|| stderr_tail(stderr_path))
    }
}

struct ClaudeInput {
    fifo: PathBuf,
    /// The Longhouse session, for the id a user turn's row gets.
    session_id: String,
}

impl ClaudeInput {
    fn new(fifo: PathBuf, session_id: &str) -> Self {
        Self {
            fifo,
            session_id: session_id.to_string(),
        }
    }

    async fn write_message(&self, text: &str, client_request_id: Option<&str>) -> Result<()> {
        self.send_turn_input(text, &[], client_request_id).await
    }
}

/// The stream-json user message for `text`. With `row_id`, Claude Code writes
/// the row with it as its `uuid`, which Longhouse's parser makes the event id.
fn claude_user_message(text: &str, row_id: Option<String>) -> Value {
    // A slash command goes as the plain-string prompt, the form Claude
    // Code's headless mode reads as a typed command; anything else is a
    // text block (a `//` literal with one slash dropped).
    let command = crate::slash_input::command(text).is_some();
    let content = if command {
        json!(text)
    } else {
        json!([{"type": "text", "text": crate::slash_input::message_text(text)}])
    };
    let mut message = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content
        }
    });
    // A command's rows are the command's, not this message's.
    if let Some(row_id) = row_id.filter(|_| !command) {
        message["uuid"] = json!(row_id);
    }
    message
}

impl ConsoleInput for ClaudeInput {
    fn send_input<'a>(
        &'a self,
        text: &'a str,
        images: &'a [PathBuf],
    ) -> crate::console_lifecycle::InputFuture<'a> {
        self.send_turn_input(text, images, None)
    }

    fn send_turn_input<'a>(
        &'a self,
        text: &'a str,
        _images: &'a [PathBuf],
        client_request_id: Option<&'a str>,
    ) -> crate::console_lifecycle::InputFuture<'a> {
        Box::pin(async move {
            let row_id = client_request_id
                .map(|request| crate::input_identity::input_event_id(&self.session_id, request));
            let message = claude_user_message(text, row_id);
            crate::console_rpc::write_command(&self.fifo, &message).await
        })
    }

    fn close_input(&self) -> crate::console_lifecycle::InputFuture<'_> {
        Box::pin(async move {
            match std::fs::remove_file(&self.fifo) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error).context("closing the Claude Console stdin FIFO"),
            }
        })
    }

    fn echoes_consumed_input(&self) -> bool {
        true
    }
}

pub async fn start_claude_print_turn(
    config: ClaudePrintRunConfig,
) -> Result<ClaudePrintRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    require_claude_lifecycle_hook()?;

    if config.origin == "wake" {
        let invocation_id = config.invocation_id.as_deref().unwrap_or_default();
        let wake_id = config.wake_id.as_deref().unwrap_or_default();
        if let Some(invocation) = crate::console_lifecycle::lookup_launch(invocation_id) {
            match bind_wake_turn(&config, invocation, wake_id, TurnOrigin::Wake).await {
                Ok(summary) => return Ok(summary),
                Err(error) if error.is::<crate::console_lifecycle::WakeTargetGone>() => {}
                Err(error) => return Err(error).context("binding Claude Console wake"),
            }
        }
        if let Some(invocation) =
            crate::console_lifecycle::lookup_retained_wake(invocation_id, wake_id)
        {
            match bind_retained_wake_turn(&config, invocation, wake_id).await {
                Ok(summary) => return Ok(summary),
                Err(error) if error.is::<crate::console_lifecycle::WakeTargetGone>() => {}
                Err(error) => return Err(error).context("binding retained Claude Console wake"),
            }
        }
        return cancel_missing_wake(&config).await;
    }

    let resume_provider_thread_id = normalized_optional(&config.resume_provider_thread_id);
    if let Some(provider_thread_id) = resume_provider_thread_id.as_deref() {
        validate_uuid(provider_thread_id, "resume_provider_thread_id")?;
        crate::console_lifecycle::discard_retained_wakes("claude", provider_thread_id);
        if let Some(invocation) = crate::console_lifecycle::lookup("claude", provider_thread_id) {
            // The invocation's state can move under us (a drain close, a wake
            // the provider just started), so dispatch until it holds still.
            let mut attempts = 0;
            loop {
                attempts += 1;
                match invocation.state() {
                    InvocationState::Parked => {
                        if invocation.reserve_for_user_input() {
                            match adopt_reserved_turn(&config, invocation.clone()).await {
                                Err(error)
                                    if error
                                        .is::<crate::console_lifecycle::InvocationNotParked>()
                                        && attempts < 3 =>
                                {
                                    // Claude started a run of its own under the
                                    // send: bind to it on the next pass.
                                    continue;
                                }
                                result => return result,
                            }
                        }
                        if invocation.state() == InvocationState::Parked || attempts >= 3 {
                            anyhow::bail!(
                                "parked Claude Console invocation is being closed; send again"
                            );
                        }
                    }
                    InvocationState::Closed => {
                        // A close that could not prove its process group gone
                        // never marks the invocation stopped; fail the send
                        // instead of waiting on it forever.
                        if tokio::time::timeout(
                            CLOSED_INVOCATION_EXIT_WAIT,
                            invocation.wait_stopped(),
                        )
                        .await
                        .is_err()
                        {
                            anyhow::bail!(
                                "the previous Claude Console process for this session has not exited"
                            );
                        }
                        crate::console_lifecycle::unregister(&invocation.launch_id);
                        break;
                    }
                    InvocationState::Responding => {
                        let Some(wake_id) = invocation.pending_wake_id() else {
                            break;
                        };
                        match bind_wake_turn(
                            &config,
                            invocation.clone(),
                            &wake_id,
                            TurnOrigin::User,
                        )
                        .await
                        {
                            Ok(summary) => return Ok(summary),
                            Err(error)
                                if error.is::<crate::console_lifecycle::WakeTargetGone>()
                                    && attempts < 3 => {}
                            Err(error) => {
                                return Err(error)
                                    .context("binding user turn to Claude Console response");
                            }
                        }
                    }
                }
            }
        }
    }

    let (provider_thread_id, is_resume) = if config.fork_source_file.is_some() {
        (Uuid::new_v4().to_string(), false)
    } else {
        match resume_provider_thread_id {
            Some(value) => (value, true),
            None => (Uuid::new_v4().to_string(), false),
        }
    };
    let launch_id = Uuid::new_v4().to_string();
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "claude",
            &config.session_id,
            Some(&provider_thread_id),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let run_dir = crate::config::get_agent_dir()?
        .join("claude-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let stdout_path = run_dir.join("stdout.jsonl");
    let stderr_path = run_dir.join("stderr.log");
    let stdin_path = run_dir.join(crate::console_rpc::RPC_STDIN);
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;
    crate::console_rpc::create_fifo(&stdin_path)?;
    let _ = AppliedSettings::initial(
        normalized_optional(&config.model),
        normalized_optional(&config.effort).map(|level| level.to_ascii_lowercase()),
    )
    .save(&run_dir);
    let (args, recorded_args) = build_claude_args(
        &provider_thread_id,
        is_resume,
        config.fork_source_file.as_deref(),
        config.model.as_deref(),
        config.effort.as_deref(),
    );
    let argv = std::iter::once(config.claude_bin.clone())
        .chain(recorded_args)
        .collect::<Vec<_>>();
    let registry = crate::turn_claims::default_registry()?;
    let mut sink = make_sink(&config, &provider_thread_id, &launch_id, None)?;
    let (mut child, mut release) =
        spawn_claude(&config, &args, &stdin_path, stdout_file, stderr_file)
            .with_context(|| format!("spawning `{}` --print", config.claude_bin))?;
    let pid = child.id().context("claude --print returned no pid")?;
    let process_group_id = i32::try_from(pid).context("Claude pid exceeds process-group range")?;
    let input = Arc::new(ClaudeInput::new(stdin_path.clone(), &config.session_id));
    sink.process_group_id = Some(process_group_id);
    let result = spawn_record(
        &config,
        &provider_thread_id,
        &launch_id,
        Some(pid),
        Some(process_group_id),
        &stdout_path,
        &stderr_path,
        &argv,
    );
    if let Err(error) = conversation_lock
        .publish_channel(&config.run_id, pid, json!({}))
        .and_then(|_| {
            registry.mark_spawned_invocation(
                &config.run_id,
                pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                CLAUDE_PRINT_ADAPTER,
                &launch_id,
                Some(&provider_thread_id),
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                result,
            )
        })
    {
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut child,
            Some(process_group_id),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
        }
        return Err(error).context("persisting Claude Console spawn identity");
    }
    if let Err(error) = registry
        .record_invocation_turn(&config.run_id, TurnOrigin::User.as_str(), false)
        .and_then(|_| {
            // A nonblocking write to the input FIFO would race the first
            // open. Require the child to prove it has the read end first.
            release.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut ready = [0_u8; 1];
            std::io::Read::read_exact(&mut release, &mut ready)
                .context("open Claude input pipe")?;
            anyhow::ensure!(ready == *b"1", "invalid Claude readiness byte");
            std::io::Write::write_all(&mut release, b"go\n")
                .context("release claimed Claude provider")
        })
    {
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut child,
            Some(process_group_id),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
        }
        return Err(error).context("recording Claude Console turn origin");
    }
    let binding = turn_binding(&config, TurnOrigin::User);
    let invocation = Arc::new(ConsoleInvocation::new(
        "claude",
        provider_thread_id.clone(),
        launch_id.clone(),
        pid,
        process_group_id,
        binding,
        input.clone(),
    ));
    invocation.set_self_starting(crate::console_lifecycle::SelfStart::AfterIdle);
    if let Err(error) = crate::console_lifecycle::register(invocation.clone()) {
        input.close_input().await.ok();
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut child,
            Some(process_group_id),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
        }
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error);
    }
    if let Err(error) = registry.record_prompt_write_intended(&config.run_id) {
        invocation.take_active_turn();
        let _ = registry.record_invocation_state(&config.run_id, "closed", 0);
        invocation.close_input().await.ok();
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut child,
            Some(process_group_id),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
            let _ = registry.record_shutdown_survived(&config.run_id, invocation.pending_count());
        }
        drop(conversation_lock);
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        return Err(error).context("persisting Claude pre-write delivery fence");
    }
    sink.post_phase("thinking", None).await;
    invocation.expect_input_ack();
    if let Err(error) = input
        .write_message(&config.prompt, config.client_request_id.as_deref())
        .await
    {
        invocation.take_active_turn();
        let _ = registry.record_invocation_state(&config.run_id, "closed", 0);
        invocation.close_input().await.ok();
        let shutdown = crate::process_group::shutdown_owned_child(
            &mut child,
            Some(process_group_id),
            crate::process_group::DEFAULT_GRACE,
        )
        .await;
        if !shutdown.is_gone() {
            conversation_lock.handoff_for_restart();
            let _ = registry.record_shutdown_survived(&config.run_id, invocation.pending_count());
        }
        drop(conversation_lock);
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        return Err(error).context("writing Claude Console input");
    }
    let _ = registry.record_prompt_accepted(&config.run_id);
    let monitor = crate::turn_claims::register_monitor(&config.run_id);

    let summary = ClaudePrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id,
        launch_id: launch_id.clone(),
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        argv,
    };
    #[cfg(test)]
    let test_monitor_launch_id = launch_id.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    invocation.hold_conversation_lock(conversation_lock);
    crate::console_lifecycle::clear_stale_unmanaged_binding(
        config.local_db_path.as_deref(),
        "claude",
        pid,
    );
    let monitor_task = tokio::spawn(async move {
        monitor_claude_print(child, stdout_path, stderr_path, sink, invocation).await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);
    Ok(summary)
}
fn turn_binding(config: &ClaudePrintRunConfig, origin: TurnOrigin) -> TurnBinding {
    TurnBinding {
        run_id: config.run_id.clone(),
        turn_id: config.turn_id.clone(),
        client_request_id: config.client_request_id.clone(),
        origin,
    }
}

fn make_sink(
    config: &ClaudePrintRunConfig,
    provider_thread_id: &str,
    launch_id: &str,
    process_group_id: Option<i32>,
) -> Result<ClaudePrintSink> {
    Ok(ClaudePrintSink {
        run: ConsoleRun {
            provider: &CLAUDE_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.to_string(),
            process_group_id,
            machine_name: config.machine_name.clone(),
            local_db_path: config.local_db_path.clone(),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        provider_thread_id: provider_thread_id.to_string(),
        live: Default::default(),
    })
}

/// Write a user turn into a parked invocation already reserved for it, and
/// give the reservation back if the turn never binds.
async fn adopt_reserved_turn(
    config: &ClaudePrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<ClaudePrintRunSummary> {
    let result = adopt_parked_turn(config, invocation.clone()).await;
    if result.is_err() {
        invocation.release_input_reservation();
    }
    result
}

async fn adopt_parked_turn(
    config: &ClaudePrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<ClaudePrintRunSummary> {
    let registry = crate::turn_claims::default_registry()?;
    let previous = registry.read(&invocation.latest_turn().run_id)?;
    let stdout_path = previous
        .stdout_path
        .as_deref()
        .context("parked Claude invocation has no stdout path")?;
    let stderr_path = previous
        .stderr_path
        .as_deref()
        .context("parked Claude invocation has no stderr path")?;
    let (pid, process_group_id) = invocation.process_identity();
    let argv = previous
        .result
        .as_ref()
        .and_then(|result| result.get("argv"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let run_dir = Path::new(stdout_path)
        .parent()
        .context("parked Claude invocation stdout has no run directory")?;
    apply_requested_claude_settings(run_dir, Path::new(stdout_path), &invocation, config, &argv)
        .await?;
    let sink = make_sink(
        config,
        &invocation.provider_thread_id,
        &invocation.launch_id,
        Some(process_group_id),
    )?;
    let result = spawn_record(
        config,
        &invocation.provider_thread_id,
        &invocation.launch_id,
        Some(pid),
        Some(process_group_id),
        Path::new(stdout_path),
        Path::new(stderr_path),
        &argv,
    );
    registry.mark_spawned_invocation(
        &config.run_id,
        pid,
        process_group_id,
        crate::turn_claims::process_start_time_for_pid(Some(pid)),
        CLAUDE_PRINT_ADAPTER,
        &invocation.launch_id,
        Some(&invocation.provider_thread_id),
        stdout_path,
        stderr_path,
        result,
    )?;
    registry.record_invocation_turn(&config.run_id, TurnOrigin::User.as_str(), true)?;
    registry.mark_provider_binding(&config.run_id, &invocation.provider_thread_id, None)?;
    sink.post_phase("thinking", None).await;
    if let Err(error) = invocation
        .send_user_input_with_fence(
            turn_binding(config, TurnOrigin::User),
            &config.prompt,
            &config.image_paths,
            || {
                registry
                    .record_prompt_write_intended(&config.run_id)
                    .context("persisting Claude parked pre-write delivery fence")?;
                Ok(())
            },
        )
        .await
    {
        // Not parked any more means nothing was written and the process is
        // live (it started a run of its own): leave its input alone.
        if !error.is::<crate::console_lifecycle::InvocationNotParked>() {
            invocation.close_input().await.ok();
        }
        return Err(error).context("writing user input to parked Claude invocation");
    }
    let _ = registry.record_prompt_accepted(&config.run_id);
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let monitored_invocation = invocation.clone();
    tokio::spawn(async move {
        if monitored_invocation.state() != InvocationState::Closed {
            monitored_invocation.wait_stopped().await;
        }
        drop(monitor);
    });
    Ok(ClaudePrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: invocation.provider_thread_id.clone(),
        launch_id: invocation.launch_id.clone(),
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        stdout_path: stdout_path.to_string(),
        stderr_path: stderr_path.to_string(),
        argv,
    })
}

async fn bind_wake_turn(
    config: &ClaudePrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
    wake_id: &str,
    origin: TurnOrigin,
) -> Result<ClaudePrintRunSummary> {
    let latest_run = invocation.latest_turn().run_id;
    let claims = crate::turn_claims::default_registry()?;
    let previous = claims.read(&latest_run)?;
    let stdout_path = previous
        .stdout_path
        .as_deref()
        .context("parked Claude invocation has no stdout path")?;
    let stderr_path = previous
        .stderr_path
        .as_deref()
        .context("parked Claude invocation has no stderr path")?;
    let (pid, process_group_id) = invocation.process_identity();
    let argv = previous
        .result
        .as_ref()
        .and_then(|result| result.get("argv"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let is_user_turn = origin == TurnOrigin::User;
    if is_user_turn {
        let run_dir = Path::new(stdout_path)
            .parent()
            .context("parked Claude invocation stdout has no run directory")?;
        apply_requested_claude_settings(
            run_dir,
            Path::new(stdout_path),
            &invocation,
            config,
            &argv,
        )
        .await?;
    }
    let sink = make_sink(
        config,
        &invocation.provider_thread_id,
        &invocation.launch_id,
        Some(process_group_id),
    )?;
    let result = spawn_record(
        config,
        &invocation.provider_thread_id,
        &invocation.launch_id,
        Some(pid),
        Some(process_group_id),
        Path::new(stdout_path),
        Path::new(stderr_path),
        &argv,
    );
    let binding = turn_binding(config, origin.clone());
    let wake = invocation.bind_wake(&invocation.launch_id, wake_id, binding, || {
        claims.mark_spawned_invocation(
            &config.run_id,
            pid,
            process_group_id,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
            CLAUDE_PRINT_ADAPTER,
            &invocation.launch_id,
            Some(&invocation.provider_thread_id),
            stdout_path,
            stderr_path,
            result,
        )?;
        claims.record_invocation_turn(&config.run_id, origin.as_str(), true)?;
        claims.mark_provider_binding(&config.run_id, &invocation.provider_thread_id, None)?;
        Ok(())
    })?;
    sink.post_phase("thinking", None).await;
    for (seq, event) in coalesce_stream_events_for_sink(
        wake.buffered_events
            .into_iter()
            .map(|event| (event.sequence, event.value))
            .collect(),
    ) {
        sink.post_stream_event(seq, event).await;
    }
    if let Some((_, snapshot)) = invocation.delegation_snapshot() {
        sink.post_delegation_snapshot(snapshot).await;
    }
    if is_user_turn {
        if let Err(error) = claims
            .record_prompt_write_intended(&config.run_id)
            .context("persisting Claude wake pre-write delivery fence")
        {
            invocation.close_input().await.ok();
            return Err(error);
        }
        if let Err(error) = invocation
            .write_turn_input(
                &config.prompt,
                &config.image_paths,
                config.client_request_id.as_deref(),
            )
            .await
        {
            invocation.close_input().await.ok();
            return Err(error).context("writing user input to Claude Console response");
        }
        let _ = claims.record_prompt_accepted(&config.run_id);
        if let Some(outcome) = invocation.finish_pending_user_input() {
            let closed = complete_idle(&invocation, &sink, outcome).await;
            if closed {
                invocation.close_input().await.ok();
            }
        }
    } else if let Some(outcome) = wake.deferred_idle {
        let closed = complete_idle(&invocation, &sink, outcome).await;
        if closed {
            invocation.close_input().await.ok();
        }
    }
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let monitored_invocation = invocation.clone();
    tokio::spawn(async move {
        if monitored_invocation.state() != InvocationState::Closed {
            monitored_invocation.wait_stopped().await;
        }
        drop(monitor);
    });
    Ok(ClaudePrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: invocation.provider_thread_id.clone(),
        launch_id: invocation.launch_id.clone(),
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        stdout_path: stdout_path.to_string(),
        stderr_path: stderr_path.to_string(),
        argv,
    })
}

async fn bind_retained_wake_turn(
    config: &ClaudePrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
    wake_id: &str,
) -> Result<ClaudePrintRunSummary> {
    let latest_run = invocation.latest_turn().run_id;
    let claims = crate::turn_claims::default_registry()?;
    let previous = claims.read(&latest_run)?;
    let stdout_path = previous
        .stdout_path
        .as_deref()
        .context("retained Claude wake has no stdout path")?;
    let stderr_path = previous
        .stderr_path
        .as_deref()
        .context("retained Claude wake has no stderr path")?;
    let argv = previous
        .result
        .as_ref()
        .and_then(|result| result.get("argv"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let (pid, process_group_id) = invocation.process_identity();
    let sink = make_sink(
        config,
        &invocation.provider_thread_id,
        &invocation.launch_id,
        None,
    )?;
    let binding = turn_binding(config, TurnOrigin::Wake);
    let wake =
        invocation.bind_retained_wake(&invocation.launch_id, wake_id, binding, |source_state| {
            if source_state == InvocationState::Parked {
                let result = spawn_record(
                    config,
                    &invocation.provider_thread_id,
                    &invocation.launch_id,
                    Some(pid),
                    Some(process_group_id),
                    Path::new(stdout_path),
                    Path::new(stderr_path),
                    &argv,
                );
                claims.mark_spawned_invocation(
                    &config.run_id,
                    pid,
                    process_group_id,
                    crate::turn_claims::process_start_time_for_pid(Some(pid)),
                    CLAUDE_PRINT_ADAPTER,
                    &invocation.launch_id,
                    Some(&invocation.provider_thread_id),
                    stdout_path,
                    stderr_path,
                    result,
                )?;
            } else {
                let result = spawn_record(
                    config,
                    &invocation.provider_thread_id,
                    &invocation.launch_id,
                    None,
                    None,
                    Path::new(stdout_path),
                    Path::new(stderr_path),
                    &argv,
                );
                claims.mark_spawned(
                    &config.run_id,
                    None,
                    None,
                    None,
                    CLAUDE_PRINT_ADAPTER,
                    result,
                )?;
            }
            claims.record_invocation_turn(&config.run_id, TurnOrigin::Wake.as_str(), true)?;
            claims.mark_provider_binding(&config.run_id, &invocation.provider_thread_id, None)?;
            Ok(())
        })?;
    sink.post_phase("thinking", None).await;
    for (seq, event) in coalesce_stream_events_for_sink(
        wake.buffered_events
            .into_iter()
            .map(|event| (event.sequence, event.value))
            .collect(),
    ) {
        sink.post_stream_event(seq, event).await;
    }
    if let Some((_, snapshot)) = invocation.delegation_snapshot() {
        sink.post_delegation_snapshot(snapshot).await;
    }
    if let Some(outcome) = wake.deferred_idle {
        let closed = complete_idle(&invocation, &sink, outcome).await;
        if closed {
            invocation.close_input().await.ok();
        }
    }
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let monitored_invocation = invocation.clone();
    tokio::spawn(async move {
        if monitored_invocation.state() != InvocationState::Closed {
            monitored_invocation.wait_stopped().await;
        }
        drop(monitor);
    });
    let process_active = invocation.state() == InvocationState::Parked;
    Ok(ClaudePrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: invocation.provider_thread_id.clone(),
        launch_id: invocation.launch_id.clone(),
        pid: process_active.then_some(pid),
        process_group_id: process_active.then_some(process_group_id),
        stdout_path: stdout_path.to_string(),
        stderr_path: stderr_path.to_string(),
        argv,
    })
}

async fn cancel_missing_wake(config: &ClaudePrintRunConfig) -> Result<ClaudePrintRunSummary> {
    let launch_id = config.invocation_id.as_deref().unwrap_or_default();
    let provider_thread_id =
        normalized_optional(&config.resume_provider_thread_id).unwrap_or_default();
    let sink = make_sink(config, &provider_thread_id, launch_id, None)?;
    sink.post_terminal_with_lifecycle(
        "run_cancelled",
        None,
        Some("wake target is gone or wake_id is unknown".to_string()),
        Some("closed"),
        Some(0),
        Some("wake_target_gone"),
    )
    .await;
    Ok(ClaudePrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id,
        launch_id: launch_id.to_string(),
        pid: None,
        process_group_id: None,
        stdout_path: String::new(),
        stderr_path: String::new(),
        argv: Vec::new(),
    })
}

async fn complete_idle(
    invocation: &ConsoleInvocation,
    sink: &ClaudePrintSink,
    outcome: IdleOutcome,
) -> bool {
    let _ = invocation.persist_pending_claim();
    let turn_sink = sink.for_binding(&outcome.binding);
    if outcome.has_active_turn {
        turn_sink
            .post_terminal_with_lifecycle(
                &outcome.signal.terminal_state,
                outcome.signal.exit_code,
                outcome.signal.stderr,
                Some(outcome.invocation_state.as_str()),
                Some(outcome.pending_count),
                None,
            )
            .await;
    } else if let Ok(claims) = crate::turn_claims::default_registry() {
        let _ = claims.record_invocation_state(
            &outcome.binding.run_id,
            outcome.invocation_state.as_str(),
            outcome.pending_count,
        );
    }
    if outcome.invocation_state == InvocationState::Parked {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            sink.for_binding(&binding)
                .post_delegation_snapshot(snapshot)
                .await;
        }
    }
    if outcome.invocation_state == InvocationState::Closed {
        let _ = invocation.close_input().await;
        true
    } else {
        false
    }
}

pub async fn close_parked_claude_invocation(
    claim: &crate::turn_claims::TurnClaim,
    invocation: Arc<ConsoleInvocation>,
    machine_name: &str,
) -> Result<Option<crate::console_lifecycle::InvocationCloseOutcome>> {
    crate::console_lifecycle::close_parked_invocation(
        &invocation,
        claim,
        machine_name,
        CLAUDE_RUNTIME_SOURCE,
        crate::config::get_agent_runtime_events_outbox_dir(),
    )
    .await
}

pub async fn recover_claude_print_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    let outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
    // List claims BEFORE collecting the process inventory so a process spawned
    // concurrently cannot appear missing from the inventory.
    let claims = registry.list_all()?;
    let Some(inventory) = crate::process_identity::try_collect_process_facts_by_pid() else {
        tracing::warn!("Process inventory unavailable; leaving Claude Console claims untouched");
        return Ok(0);
    };
    let mut seen_launches = std::collections::HashSet::new();
    let mut recovered = 0;
    for claim in claims.into_iter().rev() {
        if claim.adapter.as_deref() != Some(CLAUDE_PRINT_ADAPTER) {
            continue;
        }
        let Some(launch_id) = claim.launch_id.as_deref() else {
            continue;
        };
        if !seen_launches.insert(launch_id.to_string())
            || crate::console_lifecycle::lookup_launch(launch_id).is_some()
        {
            continue;
        }
        let active = claim.state == "spawned";
        let parked = claim.invocation_state.as_deref() == Some("parked");
        if !active && !parked {
            continue;
        }
        match crate::console_adapter::claim_liveness(&claim, Some(&inventory)) {
            ClaimLiveness::Unknown => {
                tracing::warn!(
                    run_id = %claim.run_id,
                    "Could not prove the Claude process identity during recovery"
                );
                continue;
            }
            ClaimLiveness::Gone => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                settle_recovered_dead_claude_claim(
                    &registry,
                    &outbox_dir,
                    &claim,
                    machine_name,
                    local_db_path.clone(),
                )
                .await?;
            }
            ClaimLiveness::Live => {
                let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
                    tracing::warn!(
                        run_id = %claim.run_id,
                        "Leaving live Claude Console claim without a stdout path untouched"
                    );
                    continue;
                };
                let Some(run_dir) = stdout_path.parent() else {
                    continue;
                };
                let stdin_path = run_dir.join(crate::console_rpc::RPC_STDIN);
                if !stdin_path.try_exists().unwrap_or(false) {
                    tracing::warn!(
                        run_id = %claim.run_id,
                        "Leaving live Claude Console claim without its input FIFO untouched"
                    );
                    continue;
                }
                let stderr_path = claim
                    .stderr_path
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
                let sink = claude_sink_for_claim(&claim, machine_name, local_db_path.clone())?;
                let input = Arc::new(ClaudeInput::new(stdin_path, &claim.session_id));
                let invocation = match ConsoleInvocation::from_claim(&claim, input) {
                    Ok(invocation) => {
                        invocation
                            .set_self_starting(crate::console_lifecycle::SelfStart::AfterIdle);
                        // The replay resumes past Claude's last busy report, so
                        // read it back: a Claude that was busy at the restart
                        // (a notification queued) must not be judged idle.
                        if let Some(busy) = last_reported_busy(&stdout_path) {
                            invocation.provider_reported_busy(busy);
                        }
                        Arc::new(invocation)
                    }
                    Err(error) => {
                        tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt Claude Console invocation");
                        continue;
                    }
                };
                if let Err(error) = crate::console_lifecycle::adopt_recovered_invocation(
                    "claude",
                    &claim,
                    claim.provider_thread_id.as_deref(),
                    &invocation,
                    Some(&inventory),
                    local_db_path.as_deref(),
                    Some(json!({})),
                ) {
                    tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Claude Console ownership");
                    continue;
                }
                let mut stream = StreamProgress {
                    seq: claim.projected_seq,
                    identity_confirmed: claim.provider_identity_confirmed,
                    ..StreamProgress::default()
                };
                if parked {
                    stream.begin_turn();
                }
                let monitor = crate::turn_claims::register_monitor(&claim.run_id);
                #[cfg(test)]
                let test_monitor_launch_id = launch_id.to_string();
                let monitor_task = tokio::spawn(async move {
                    monitor_recovered_claude_claim(
                        claim,
                        stdout_path,
                        stderr_path,
                        sink,
                        invocation,
                        stream,
                    )
                    .await;
                    drop(monitor);
                });
                #[cfg(test)]
                crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
                #[cfg(not(test))]
                drop(monitor_task);
                recovered += 1;
            }
        }
    }
    Ok(recovered)
}

fn claude_sink_for_claim(
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<ClaudePrintSink> {
    Ok(ClaudePrintSink {
        run: ConsoleRun {
            provider: &CLAUDE_CONSOLE,
            session_id: claim.session_id.clone(),
            thread_id: claim.thread_id.clone(),
            turn_id: claim.turn_id.clone(),
            run_id: claim.run_id.clone(),
            client_request_id: claim.client_request_id.clone(),
            launch_id: claim.launch_id.clone().unwrap_or_default(),
            process_group_id: claim.process_group_id,
            machine_name: machine_name.to_string(),
            local_db_path,
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        provider_thread_id: claim.provider_thread_id.clone().unwrap_or_default(),
        live: Default::default(),
    })
}

async fn settle_recovered_dead_claude_claim(
    registry: &crate::turn_claims::TurnClaimRegistry,
    outbox_dir: &Path,
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<()> {
    let sink = claude_sink_for_claim(claim, machine_name, local_db_path)?;
    let stderr_path = claim.stderr_path.as_deref().map(PathBuf::from);
    if claim.state == "spawned" {
        sink.post_terminal_with_lifecycle(
            "run_cancelled",
            None,
            stderr_path.as_deref().and_then(stderr_tail),
            Some("closed"),
            Some(claim.pending_count),
            Some("machine_agent_restart"),
        )
        .await;
    } else if claim.pending_count > 0 {
        let stopped = crate::console_lifecycle::stopped_items_for_claim(claim);
        crate::console_lifecycle::publish_invocation_closed(
            registry,
            Ok(outbox_dir),
            claim,
            machine_name,
            CLAUDE_RUNTIME_SOURCE,
            InvocationCloseReason::MachineAgentRestart,
            crate::console_lifecycle::recovered_invocation_cleanup(claim),
            &stopped,
        )?;
    }
    registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)?;
    Ok(())
}
/// Event-driven watcher for `stdout.jsonl` growth with a bounded fallback poll.
/// Keeps `child.stdout` attached to the file on disk (so Machine Agent restarts
/// never SIGPIPE a live Claude child) while eliminating the 100 ms polling lag.
struct StdoutGrowthWatcher {
    _watcher: Option<notify::RecommendedWatcher>,
    wake: Arc<tokio::sync::Notify>,
}

impl StdoutGrowthWatcher {
    fn watch(stdout_path: &Path) -> Self {
        let wake = Arc::new(tokio::sync::Notify::new());
        let wake_tx = wake.clone();
        let target = stdout_path.to_path_buf();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(event) = res {
                let is_write = matches!(
                    event.kind,
                    notify::EventKind::Modify(_) | notify::EventKind::Create(_)
                );
                if is_write && (event.paths.is_empty() || event.paths.iter().any(|p| p == &target))
                {
                    wake_tx.notify_one();
                }
            }
        })
        .ok()
        .and_then(|mut w| {
            use notify::Watcher;
            let watch_dir = stdout_path.parent().unwrap_or(stdout_path);
            w.watch(watch_dir, notify::RecursiveMode::NonRecursive)
                .ok()
                .map(|()| w)
        });
        Self {
            _watcher: watcher,
            wake,
        }
    }

    async fn wait_or_timeout(&self, fallback: Duration) {
        let _ = tokio::time::timeout(fallback, self.wake.notified()).await;
    }
}

async fn monitor_recovered_claude_claim(
    claim: crate::turn_claims::TurnClaim,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    sink: ClaudePrintSink,
    invocation: Arc<ConsoleInvocation>,
    mut stream: StreamProgress,
) {
    let stdout_watcher = StdoutGrowthWatcher::watch(&stdout_path);
    let mut offset = claim.projected_stdout_offset;
    let mut pending_bytes = Vec::new();
    let mut observed_run = invocation.latest_turn().run_id;
    let mut wake_trigger = WakeTrigger::new(&observed_run);
    let mut delegation_sync = DelegationSyncState::default();

    loop {
        if invocation.state() == InvocationState::Closed {
            let _ = invocation.close_input().await;
            if shutdown_recovered_claude_group(&claim).await {
                invocation.process_exited();
                record_closed_invocation(&invocation);
                crate::console_lifecycle::unregister(&invocation.launch_id);
            } else {
                tracing::warn!(
                    run_id = %invocation.latest_turn().run_id,
                    process_group_id = invocation.process_identity().1,
                    "Claude invocation closed but its process group could not be verified for cleanup"
                );
            }
            return;
        }

        let lines = match read_growth(&stdout_path, &mut offset, &mut pending_bytes) {
            Ok(lines) => lines,
            Err(error) => {
                let binding = invocation.latest_turn();
                sink.for_binding(&binding)
                    .post_terminal_with_lifecycle(
                        "run_failed",
                        None,
                        Some(error.to_string()),
                        Some("closed"),
                        Some(invocation.pending_count()),
                        None,
                    )
                    .await;
                let _ = invocation.close_input().await;
                if shutdown_recovered_claude_group(&claim).await {
                    invocation.process_exited();
                    record_closed_invocation(&invocation);
                    crate::console_lifecycle::unregister(&invocation.launch_id);
                } else {
                    invocation.handoff_conversation_lock_for_restart();
                    tracing::warn!(
                        run_id = %binding.run_id,
                        process_group_id = invocation.process_identity().1,
                        "Recovered Claude stdout failed but its process group could not be verified gone; preserving owner record"
                    );
                }
                return;
            }
        };
        let had_lines = !lines.is_empty();
        for bytes in lines {
            stream.seq += 1;
            let sequence = stream.seq;
            let event = match serde_json::from_slice::<Value>(&bytes) {
                Ok(event) => event,
                Err(error) => {
                    sink.for_binding(&invocation.latest_turn())
                        .post_decode_gap(sequence, &error.to_string(), &bytes)
                        .await;
                    continue;
                }
            };
            if is_control_response(&event) || is_set_model_replay(&event) {
                continue;
            }
            if let Err(error) = validate_stream_identity(&event, &invocation.provider_thread_id) {
                let binding = invocation.latest_turn();
                sink.for_binding(&binding)
                    .post_terminal_with_lifecycle(
                        "run_failed",
                        None,
                        Some(error.to_string()),
                        Some("closed"),
                        Some(invocation.pending_count()),
                        None,
                    )
                    .await;
                let _ = invocation.close_input().await;
                if shutdown_recovered_claude_group(&claim).await {
                    invocation.process_exited();
                    record_closed_invocation(&invocation);
                    crate::console_lifecycle::unregister(&invocation.launch_id);
                } else {
                    invocation.handoff_conversation_lock_for_restart();
                    tracing::warn!(
                        run_id = %binding.run_id,
                        process_group_id = invocation.process_identity().1,
                        "Recovered Claude stream identity failed but its process group could not be verified gone; preserving owner record"
                    );
                }
                return;
            }
            wake_trigger.turn(&invocation.latest_turn().run_id);
            if invocation.latest_turn().run_id != observed_run {
                observed_run = invocation.latest_turn().run_id;
                stream.begin_turn();
            }
            stream.observe(&event);
            let is_result = !has_parent_tool_use_id(&event)
                && event.get("type").and_then(Value::as_str) == Some("result");
            if is_response_start(&event) && invocation.state() == InvocationState::Parked {
                stream.begin_turn();
                if let Some(wake) = invocation.response_started(wake_trigger.take()) {
                    sink.for_binding(&invocation.latest_turn())
                        .post_wake_signal(&wake)
                        .await;
                }
            }
            if let Some(busy) = provider_busy_report(&event) {
                invocation.provider_reported_busy(busy);
                continue;
            }
            if is_replayed_user_input(&event) {
                invocation.input_acknowledged();
            }
            wake_trigger.note(&event, invocation.state() == InvocationState::Parked);
            if let Some(update) = registry_update(&event) {
                apply_registry_update(&invocation, &sink, update, &mut delegation_sync).await;
            }
            if let Some((binding, event)) = invocation.route_stream_event(sequence, event) {
                sink.for_binding(&binding)
                    .post_stream_event(sequence, event)
                    .await;
            }
            if is_result && invocation.state() == InvocationState::Parked {
                continue;
            }
            if is_result {
                let latest = invocation.latest_turn();
                let cancelled = crate::turn_claims::default_registry()
                    .and_then(|claims| claims.read(&latest.run_id))
                    .ok()
                    .is_some_and(|latest_claim| latest_claim.cancel_requested_at.is_some());
                let terminal = settle_terminal_state(
                    cancelled,
                    true,
                    stream.identity_confirmed,
                    stream.terminal_from_stream,
                );
                if let Some(outcome) = invocation.idle(IdleSignal {
                    terminal_state: terminal,
                    exit_code: None,
                    stderr: stream.failure_detail(&stderr_path),
                    terminal_reason: None,
                }) {
                    let closed = complete_idle(&invocation, &sink, outcome).await;
                    stream.begin_turn();
                    if closed {
                        break;
                    }
                }
            }
        }

        if had_lines && stream.terminal_from_stream.is_none() {
            persist_projection_checkpoint(
                &invocation.latest_turn().run_id,
                offset,
                pending_bytes.len(),
                stream.seq,
            );
        }

        if crate::console_adapter::claim_process_liveness(&claim) == ClaimLiveness::Gone {
            let latest = invocation.latest_turn();
            let latest_claim = crate::turn_claims::default_registry()
                .and_then(|claims| claims.read(&latest.run_id))
                .unwrap_or_else(|_| claim.clone());
            let pending_count = invocation.pending_count();
            if let Some(binding) = invocation.take_active_turn() {
                let cancel_requested = crate::turn_claims::default_registry()
                    .and_then(|claims| claims.read(&binding.run_id))
                    .ok()
                    .is_some_and(|latest_claim| latest_claim.cancel_requested_at.is_some());
                sink.for_binding(&binding)
                    .post_terminal_with_lifecycle(
                        if cancel_requested {
                            "run_cancelled"
                        } else {
                            "run_failed"
                        },
                        None,
                        Some(
                            "Claude provider process ended before its invocation closed"
                                .to_string(),
                        ),
                        Some("closed"),
                        Some(pending_count),
                        Some("machine_agent_restart"),
                    )
                    .await;
            } else if latest_claim.invocation_state.as_deref() == Some("parked")
                && pending_count > 0
            {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let stopped = crate::console_lifecycle::stopped_items_for_claim(&latest_claim);
                    match crate::config::get_agent_runtime_events_outbox_dir() {
                        Ok(outbox_dir) => {
                            if let Err(error) = crate::console_lifecycle::publish_invocation_closed(
                                &registry,
                                Ok(outbox_dir.as_path()),
                                &latest_claim,
                                &sink.machine_name,
                                CLAUDE_RUNTIME_SOURCE,
                                InvocationCloseReason::MachineAgentRestart,
                                crate::console_lifecycle::recovered_invocation_cleanup(
                                    &latest_claim,
                                ),
                                &stopped,
                            ) {
                                tracing::warn!(
                                    %error,
                                    run_id = %latest_claim.run_id,
                                    "Failed to publish recovered Claude close"
                                );
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                run_id = %latest_claim.run_id,
                                "Cannot recover Claude close without the runtime event outbox"
                            );
                        }
                    }
                }
            }
            let _ = crate::turn_claims::default_registry().and_then(|registry| {
                registry.record_invocation_state(&latest.run_id, "closed", pending_count)
            });
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return;
        }
        flush_delegation_sync_if_due(&invocation, &sink, &mut delegation_sync).await;
        // Decided only after this pass read every line the provider wrote, so
        // a run it just started is seen before its process can be ended.
        if invocation.try_drain_close() {
            continue;
        }
        tokio::select! {
            _ = stdout_watcher.wait_or_timeout(Duration::from_millis(100)) => {}
            _ = invocation.wait_stopped() => {}
        }
    }
}

async fn shutdown_recovered_claude_group(claim: &crate::turn_claims::TurnClaim) -> bool {
    let Some(pgid) = claim.process_group_id else {
        return false;
    };
    if !crate::process_group::group_has_running_member(pgid) {
        return true;
    }
    let (Some(pid), Some(expected_start)) = (claim.pid, claim.process_start_time.as_deref()) else {
        return false;
    };
    if !claim.process_group_is_from_this_boot()
        || !crate::process_identity::try_collect_process_fact(pid)
            .is_some_and(|facts| facts.lstart == expected_start)
        || crate::process_group::leader_group_for(pid) != Some(pgid)
    {
        return false;
    }
    crate::process_group::shutdown_group(pgid, crate::process_group::DEFAULT_GRACE)
        .await
        .is_gone()
}

/// Enter a running Claude Console turn with `text` (see
/// `claude_channel_control::record_console_steer`). `Err("turn_not_steerable")`
/// unless this run's recorded Claude process is still the live one.
///
/// The host serves the turn as running once its input is written, before
/// Claude has taken it; a steer recorded then would be cleared by the turn's
/// own UserPromptSubmit. So the steer waits (up to `STEER_START_GRACE`) for
/// this machine to claim and spawn the turn and for Claude to mark it active.
/// Past the grace a spawned turn's steer is recorded anyway, as it was before
/// the wait existed; a turn that ends meanwhile, or never spawns, is refused.
pub async fn steer_claude_print_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    send_id: Option<&str>,
) -> std::result::Result<(), String> {
    let not_steerable = || "turn_not_steerable".to_string();
    let registry = crate::turn_claims::default_registry().map_err(|err| err.to_string())?;
    let started = Instant::now();
    let deadline = started + crate::console_adapter::STEER_START_GRACE;
    let claim = loop {
        let read = registry.read(run_id).ok();
        if read.is_none() && started.elapsed() >= crate::console_adapter::steer_claim_grace() {
            return Err(not_steerable());
        }
        let mut spawned = None;
        if let Some(claim) = read {
            if claim.session_id != session_id
                || claim.provider != "claude"
                || claim.state == "terminal"
                || claim.state == "failed"
                || claim.terminal_event.is_some()
            {
                return Err(not_steerable());
            }
            if claim.state == "spawned" && claim.adapter.as_deref() == Some(CLAUDE_PRINT_ADAPTER) {
                let active = chrono::DateTime::parse_from_rfc3339(&claim.claimed_at)
                    .map(|claimed_at| {
                        crate::claude_channel_control::console_turn_active_since(
                            session_id,
                            std::time::SystemTime::from(claimed_at),
                        )
                    })
                    .unwrap_or(true);
                if active {
                    break claim;
                }
                spawned = Some(claim);
            }
        }
        if Instant::now() >= deadline {
            // Past the grace a spawned turn's steer is recorded anyway.
            break spawned.ok_or_else(not_steerable)?;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let (Some(pid), Some(expected_start)) = (claim.pid, claim.process_start_time.as_deref()) else {
        return Err(not_steerable());
    };
    let alive = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .is_some_and(|facts| facts.lstart == expected_start);
    if !alive {
        return Err(not_steerable());
    }
    crate::claude_channel_control::record_console_steer(session_id, text, send_id)
        .map_err(|err| err.to_string())
}

pub fn interrupt_claude_print_turn(
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<()> {
    let registry = crate::turn_claims::default_registry()?;
    let claim = registry.read(run_id)?;
    if claim.session_id != session_id
        || claim.thread_id != thread_id
        || claim.turn_id.as_deref() != Some(turn_id)
        || claim.provider != "claude"
    {
        anyhow::bail!(
            "Claude Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if claim.adapter.as_deref() != Some(CLAUDE_PRINT_ADAPTER) || claim.state != "spawned" {
        anyhow::bail!("Claude Console turn is not active");
    }
    let pid = claim
        .pid
        .context("Claude Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("Claude Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("Claude Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("Claude Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("Claude Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("Claude Console provider process-group identity changed");
    }
    registry.mark_cancel_requested(run_id)?;
    let result = unsafe { libc::killpg(pgid, libc::SIGINT) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("interrupting Claude Console process group");
        }
    }
    Ok(())
}

async fn monitor_claude_print(
    mut child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    sink: ClaudePrintSink,
    invocation: Arc<ConsoleInvocation>,
) {
    let stdout_watcher = StdoutGrowthWatcher::watch(&stdout_path);
    let mut offset = 0_u64;
    let mut pending_bytes = Vec::new();
    let mut stream = StreamProgress::default();
    let mut delegation_sync = DelegationSyncState::default();
    let mut observed_run = invocation.latest_turn().run_id;
    let mut wake_trigger = WakeTrigger::new(&observed_run);

    loop {
        if invocation.state() == InvocationState::Closed {
            close_invocation(&mut child, &invocation).await;
            return;
        }
        // Observe exit before reading stdout: a child that has exited has
        // written all its output, so this read sees its final lines (an auth
        // failure, the last `result`) before the exit is handled. Checking
        // after the read dropped whatever it wrote in between.
        let exit_status = child.try_wait();
        let lines = match read_growth(&stdout_path, &mut offset, &mut pending_bytes) {
            Ok(lines) => lines,
            Err(error) => {
                fail_active_turn(&mut child, &invocation, &sink, error.to_string(), None).await;
                return;
            }
        };
        let had_lines = !lines.is_empty();
        let mut batched_stream_events: Vec<(u64, TurnBinding, Value)> = Vec::new();
        for bytes in lines {
            stream.seq += 1;
            let sequence = stream.seq;
            let event = match serde_json::from_slice::<Value>(&bytes) {
                Ok(event) => event,
                Err(error) => {
                    flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                    let binding = invocation.latest_turn();
                    sink.for_binding(&binding)
                        .post_decode_gap(sequence, &error.to_string(), &bytes)
                        .await;
                    continue;
                }
            };
            if is_control_response(&event) || is_set_model_replay(&event) {
                continue;
            }
            if let Err(error) = validate_stream_identity(&event, &invocation.provider_thread_id) {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                fail_active_turn(&mut child, &invocation, &sink, error.to_string(), None).await;
                return;
            }
            wake_trigger.turn(&invocation.latest_turn().run_id);
            if invocation.latest_turn().run_id != observed_run {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                observed_run = invocation.latest_turn().run_id;
                stream.begin_turn();
            }
            let is_auth_failure = stream.observe(&event);
            if is_auth_failure {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                fail_active_turn(
                    &mut child,
                    &invocation,
                    &sink,
                    stream.auth_failure.clone().unwrap_or_else(|| {
                        "Claude authentication failed before the model ran".to_string()
                    }),
                    Some(crate::provider_auth::AUTH_REQUIRED),
                )
                .await;
                return;
            }
            let is_result = !has_parent_tool_use_id(&event)
                && event.get("type").and_then(Value::as_str) == Some("result");

            if is_response_start(&event) && invocation.state() == InvocationState::Parked {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                stream.begin_turn();
                if let Some(wake) = invocation.response_started(wake_trigger.take()) {
                    let wake_sink = sink.for_binding(&invocation.latest_turn());
                    wake_sink.post_wake_signal(&wake).await;
                }
            }
            if let Some(busy) = provider_busy_report(&event) {
                invocation.provider_reported_busy(busy);
                continue;
            }
            if is_replayed_user_input(&event) {
                invocation.input_acknowledged();
            }
            wake_trigger.note(&event, invocation.state() == InvocationState::Parked);
            if let Some(update) = registry_update(&event) {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                apply_registry_update(&invocation, &sink, update, &mut delegation_sync).await;
            }

            if let Some((binding, event)) = invocation.route_stream_event(sequence, event) {
                batched_stream_events.push((sequence, binding, event));
            }

            if is_result && invocation.state() == InvocationState::Parked {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                continue;
            }
            if is_result {
                flush_batched_stream_events(&sink, &mut batched_stream_events).await;
                let claim = crate::turn_claims::default_registry()
                    .and_then(|claims| claims.read(&invocation.latest_turn().run_id))
                    .ok();
                let cancelled = claim
                    .as_ref()
                    .is_some_and(|claim| claim.cancel_requested_at.is_some());
                let terminal = settle_terminal_state(
                    cancelled,
                    true,
                    stream.identity_confirmed,
                    stream.terminal_from_stream,
                );
                let stderr = stream.failure_detail(&stderr_path);
                if let Some(outcome) = invocation.idle(IdleSignal {
                    terminal_state: terminal,
                    exit_code: None,
                    stderr,
                    terminal_reason: None,
                }) {
                    let closed = complete_idle(&invocation, &sink, outcome).await;
                    stream.begin_turn();
                    if closed {
                        close_invocation(&mut child, &invocation).await;
                        return;
                    }
                }
            }
        }
        flush_batched_stream_events(&sink, &mut batched_stream_events).await;

        match exit_status {
            Ok(Some(status)) => {
                let active = invocation.take_active_turn();
                if let Some(binding) = active {
                    let terminal = if crate::turn_claims::default_registry()
                        .and_then(|claims| claims.read(&binding.run_id))
                        .ok()
                        .is_some_and(|claim| claim.cancel_requested_at.is_some())
                    {
                        "run_cancelled"
                    } else {
                        "run_failed"
                    };
                    // A Claude killed mid-turn wrote nothing about it; its last
                    // stderr line is about something else.
                    let words = match status.code() {
                        None => Some(format!("Claude process exited unexpectedly ({status})")),
                        Some(_) => stderr_tail(&stderr_path),
                    };
                    sink.for_binding(&binding)
                        .post_terminal_with_lifecycle(
                            terminal,
                            status.code(),
                            words,
                            Some("closed"),
                            Some(invocation.pending_count()),
                            None,
                        )
                        .await;
                }
                let outcome = crate::process_group::shutdown_owned_child(
                    &mut child,
                    Some(invocation.process_identity().1),
                    crate::process_group::DEFAULT_GRACE,
                )
                .await;
                if !outcome.is_gone() {
                    tracing::error!(
                        process_group_id = invocation.process_identity().1,
                        "Claude process group survived child-exit cleanup"
                    );
                    if let Ok(claims) = crate::turn_claims::default_registry() {
                        let binding = invocation.latest_turn();
                        let _ = claims
                            .record_shutdown_survived(&binding.run_id, invocation.pending_count());
                    }
                    return;
                }
                invocation.mark_stopped();
                record_closed_invocation(&invocation);
                crate::console_lifecycle::unregister(&invocation.launch_id);
                return;
            }
            Ok(None) => {}
            Err(error) => {
                fail_active_turn(&mut child, &invocation, &sink, error.to_string(), None).await;
                return;
            }
        }
        if had_lines && stream.terminal_from_stream.is_none() {
            let run_id = invocation.latest_turn().run_id;
            persist_projection_checkpoint(&run_id, offset, pending_bytes.len(), stream.seq);
        }
        flush_delegation_sync_if_due(&invocation, &sink, &mut delegation_sync).await;
        // Decided only after this pass read every line the provider wrote, so
        // a run it just started is seen before its process can be ended.
        if invocation.try_drain_close() {
            continue;
        }
        tokio::select! {
            _ = stdout_watcher.wait_or_timeout(Duration::from_millis(100)) => {}
            _ = invocation.wait_stopped() => {}
        }
    }
}

async fn fail_active_turn(
    child: &mut Child,
    invocation: &ConsoleInvocation,
    sink: &ClaudePrintSink,
    error: String,
    terminal_reason: Option<&str>,
) {
    let pending_count = invocation.pending_count();
    let active = invocation.take_active_turn();
    if let Some(binding) = active {
        sink.for_binding(&binding)
            .post_terminal_with_lifecycle(
                "run_failed",
                None,
                Some(error),
                Some("closed"),
                Some(pending_count),
                terminal_reason,
            )
            .await;
    }
    close_invocation(child, invocation).await;
}

async fn close_invocation(child: &mut Child, invocation: &ConsoleInvocation) {
    let _ = invocation.close_input().await;
    let process_group_id = invocation.process_identity().1;
    let outcome = crate::process_group::shutdown_owned_child(
        child,
        Some(process_group_id),
        crate::process_group::DEFAULT_GRACE,
    )
    .await;
    if !outcome.is_gone() {
        eprintln!("[claude-print] process group {process_group_id} survived shutdown");
        if let Ok(claims) = crate::turn_claims::default_registry() {
            let binding = invocation.latest_turn();
            let _ = claims.record_shutdown_survived(&binding.run_id, invocation.pending_count());
        }
        return;
    }
    invocation.process_exited();
    record_closed_invocation(invocation);
    crate::console_lifecycle::unregister(&invocation.launch_id);
}

fn record_closed_invocation(invocation: &ConsoleInvocation) {
    if let Ok(claims) = crate::turn_claims::default_registry() {
        let binding = invocation.latest_turn();
        let _ =
            claims.record_invocation_state(&binding.run_id, "closed", invocation.pending_count());
    }
}

fn spawn_claude(
    config: &ClaudePrintRunConfig,
    args: &[String],
    stdin_path: &Path,
    stdout: File,
    stderr: File,
) -> std::io::Result<(Child, std::os::unix::net::UnixStream)> {
    let (gate, release) = std::os::unix::net::UnixStream::pair()?;
    crate::console_sink::post_console_turn_start(
        &CLAUDE_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    // A hook can run before Claude ever reads a prompt. Park the child on
    // stdin until both the durable turn and owner are recorded. EOF (including
    // a launcher crash) exits without invoking the provider. exec preserves
    // the claimed PID. The FIFO and all arguments are positional data.
    let mut command = crate::spawn_responsibility::tokio_provider_command("/bin/sh");
    command
        .args([
            "-c",
            r#"exec 3<>"$1" || exit 125
shift
printf 1 >&0 || exit 125
IFS= read -r ready && [ "$ready" = go ] || exit 125
exec "$@" 0<&3 3<&-"#,
            "longhouse-claim",
        ])
        .arg(stdin_path)
        .arg(&config.claude_bin)
        .args(args)
        .current_dir(&config.cwd)
        .stdin(Stdio::from(std::os::fd::OwnedFd::from(gate)))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    ManagedIdentity::new(ManagedProvider::Claude).apply(&mut command, &[]);
    // Claude then reports `session_state_changed` (idle | running |
    // requires_action). It withholds idle while a background task runs or a
    // finished task's notification is still queued, so the engine closes the
    // process only when Claude itself owes nothing more.
    command.env(CLAUDE_SESSION_STATE_EVENTS_ENV, "1");
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, || Ok(()));
    Ok((command.spawn()?, release))
}

#[allow(clippy::too_many_arguments)]
fn spawn_record(
    config: &ClaudePrintRunConfig,
    provider_thread_id: &str,
    launch_id: &str,
    pid: Option<u32>,
    process_group_id: Option<i32>,
    stdout_path: &Path,
    stderr_path: &Path,
    argv: &[String],
) -> Value {
    json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "claude",
        "transport": CLAUDE_PRINT_ADAPTER,
        "provider_thread_id": provider_thread_id,
        "launch_id": launch_id,
        "pid": pid,
        "process_group_id": process_group_id,
        "stdout_path": stdout_path,
        "stderr_path": stderr_path,
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": argv,
    })
}

/// The text of Claude's "I never reached the model" message: a synthetic
/// assistant event flagged as an API error with `error: authentication_failed`
/// (`Not logged in · Please run /login`).
fn auth_failure_message(event: &Value) -> Option<&str> {
    if event.get("type").and_then(Value::as_str) != Some("assistant")
        || event.get("error").and_then(Value::as_str) != Some("authentication_failed")
        || event.get("is_api_error_message").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    Some(
        event
            .pointer("/message/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("Claude authentication failed"),
    )
}

/// Non-auth API error sentence from a synthetic assistant error event
/// (`is_api_error_message: true`, e.g. `billing_error`, `rate_limit`).
fn api_error_assistant_message(event: &Value) -> Option<String> {
    if event.get("type").and_then(Value::as_str) != Some("assistant")
        || event.get("is_api_error_message").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    event
        .pointer("/message/content/0/text")
        .and_then(Value::as_str)
        .or_else(|| event.get("error").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn provider_error_from_result(event: &Value) -> Option<String> {
    event
        .get("result")
        .and_then(Value::as_str)
        .or_else(|| event.get("error").and_then(Value::as_str))
        .or_else(|| {
            event
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn persist_projection_checkpoint(run_id: &str, read_offset: u64, pending_len: usize, seq: u64) {
    let complete_offset = read_offset.saturating_sub(pending_len as u64);
    if let Ok(registry) = crate::turn_claims::default_registry() {
        let _ = registry.mark_projection_checkpoint(run_id, complete_offset, seq);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProviderTerminalResult {
    Success,
    Error,
}

fn terminal_result_from_event(event: &Value) -> Option<ProviderTerminalResult> {
    (event.get("type").and_then(Value::as_str) == Some("result")).then(|| {
        if event.get("subtype").and_then(Value::as_str) == Some("success")
            && event.get("is_error").and_then(Value::as_bool) != Some(true)
        {
            ProviderTerminalResult::Success
        } else {
            ProviderTerminalResult::Error
        }
    })
}

fn stream_session_identity(event: &Value) -> Option<&str> {
    (event.get("type").and_then(Value::as_str) == Some("system")
        && event.get("subtype").and_then(Value::as_str) == Some("init"))
    .then(|| event.get("session_id").and_then(Value::as_str))
    .flatten()
}

fn validate_stream_identity(event: &Value, expected: &str) -> Result<()> {
    if let Some(observed) = stream_session_identity(event) {
        if observed != expected {
            anyhow::bail!(
                "Claude stream session identity {observed} does not match requested {expected}"
            );
        }
    }
    Ok(())
}

fn settle_terminal_state(
    cancel_requested: bool,
    exit_success: bool,
    identity_confirmed: bool,
    provider_result: Option<ProviderTerminalResult>,
) -> String {
    if cancel_requested {
        return "run_cancelled".to_string();
    }
    if exit_success
        && identity_confirmed
        && provider_result == Some(ProviderTerminalResult::Success)
    {
        "run_completed".to_string()
    } else {
        "run_failed".to_string()
    }
}

impl ClaudePrintSink {
    fn for_binding(&self, binding: &TurnBinding) -> Self {
        Self {
            run: self.run.for_binding(binding),
            provider_thread_id: self.provider_thread_id.clone(),
            live: Arc::clone(&self.live),
        }
    }

    async fn post_binding(&self) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": self.provider_thread_id,
        })));
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>) {
        self.publish_phase(phase, tool_name.as_deref(), None);
    }

    async fn post_stream_event(&self, seq: u64, event: Value) {
        if event.get("type").and_then(Value::as_str) == Some("system")
            && event.get("subtype").and_then(Value::as_str) == Some("init")
        {
            let observed = event
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if observed == self.provider_thread_id {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.mark_provider_binding(&self.run_id, observed, None);
                }
                self.post_binding().await;
            }
        }
        if let Some((phase, tool_name)) = claude_phase_from_event(&event) {
            self.post_phase(phase, tool_name).await;
        }
        let live = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .apply(&event);
        let mut payload = self.with_transport(json!({
            "progress_kind": "claude_print_stream",
            "seq": seq,
            "thread_id": self.thread_id,
            "turn_id": self.turn_id,
            "client_request_id": self.client_request_id,
            "provider_thread_id": self.provider_thread_id,
            "event": event,
        }));
        if let Some(live) = live {
            payload["item_id"] = json!(format!("{}:assistant:{}", self.run_id, live.item_index));
            payload["live_text"] = json!(live.text);
            if live.completed {
                payload["completed"] = json!(true);
            }
        }
        let event_value = self.run_event("progress_signal", &format!("stdout:{seq}"), payload);
        if !crate::control_channel::live_previews::try_send_preview_events(std::slice::from_ref(
            &event_value,
        )) {
            self.post_event(&event_value);
        }
    }

    async fn post_decode_gap(&self, seq: u64, error: &str, raw_line: &[u8]) {
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("decode-gap:{seq}"),
            json!({
                "progress_kind": "claude_print_decode_gap",
                "seq": seq,
                "error": error,
                "raw_line": String::from_utf8_lossy(raw_line)
            }),
        ));
    }

    async fn post_delegation_snapshot(&self, snapshot: Value) {
        self.post_event(&self.delegation_event(CLAUDE_RUNTIME_SOURCE, "claude-console", snapshot));
    }

    async fn post_wake_signal(&self, wake: &crate::console_lifecycle::WakeRequest) {
        self.post_event(&self.wake_event(CLAUDE_RUNTIME_SOURCE, wake));
    }

    async fn post_terminal_with_lifecycle(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr: Option<String>,
        invocation_state: Option<&str>,
        pending_count: Option<usize>,
        reason: Option<&str>,
    ) {
        self.persist_local_phase("finished", None, Utc::now());
        let mut payload = self.terminal_payload(
            terminal_state,
            reason.unwrap_or(terminal_state),
            exit_code,
            stderr.as_deref(),
        );
        payload["provider_thread_id"] = json!(self.provider_thread_id);
        let payload = self.with_invocation(payload, invocation_state, pending_count);
        self.hand_off_terminal(terminal_state, payload);
    }
}

/// True for an event emitted by a subagent rather than the main loop.
fn has_parent_tool_use_id(event: &Value) -> bool {
    event
        .get("parent_tool_use_id")
        .is_some_and(|value| !value.is_null())
}

fn stream_event_delta_kind(event: &Value) -> Option<&str> {
    if event.get("type").and_then(Value::as_str) != Some("stream_event") {
        return None;
    }
    let inner = event.get("event")?;
    if inner.get("type").and_then(Value::as_str) != Some("content_block_delta") {
        return None;
    }
    inner
        .get("delta")
        .and_then(|delta| delta.get("type"))
        .and_then(Value::as_str)
}

/// Coalesce consecutive text_delta / thinking_delta stream_events within one
/// batch and drop subagent stream_events + partial tool JSON deltas that no
/// server preview or phase consumer reads. Keeps exact text and thinking
/// content while turning hundreds of per-token outbox files into one per batch.
fn coalesce_stream_events_for_sink(events: Vec<(u64, Value)>) -> Vec<(u64, Value)> {
    let mut out: Vec<(u64, Value)> = Vec::with_capacity(events.len());
    for (seq, event) in events {
        if event.get("type").and_then(Value::as_str) == Some("stream_event") {
            if has_parent_tool_use_id(&event) {
                continue;
            }
            match stream_event_delta_kind(&event) {
                Some("input_json_delta") => continue,
                Some("text_delta") => {
                    if let (Some((prev_seq, prev_event)), Some(next_text)) = (
                        out.last_mut(),
                        event.pointer("/event/delta/text").and_then(Value::as_str),
                    ) {
                        if stream_event_delta_kind(prev_event) == Some("text_delta") {
                            if let Some(prev_text) = prev_event
                                .pointer_mut("/event/delta/text")
                                .and_then(|value| match value {
                                    Value::String(s) => Some(s),
                                    _ => None,
                                })
                            {
                                prev_text.push_str(next_text);
                                *prev_seq = seq;
                                continue;
                            }
                        }
                    }
                }
                Some("thinking_delta") => {
                    if let (Some((prev_seq, prev_event)), Some(next_thinking)) = (
                        out.last_mut(),
                        event
                            .pointer("/event/delta/thinking")
                            .and_then(Value::as_str),
                    ) {
                        if stream_event_delta_kind(prev_event) == Some("thinking_delta") {
                            if let Some(prev_thinking) = prev_event
                                .pointer_mut("/event/delta/thinking")
                                .and_then(|value| match value {
                                    Value::String(s) => Some(s),
                                    _ => None,
                                })
                            {
                                prev_thinking.push_str(next_thinking);
                                *prev_seq = seq;
                                continue;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        out.push((seq, event));
    }
    out
}

async fn flush_batched_stream_events(
    sink: &ClaudePrintSink,
    pending: &mut Vec<(u64, TurnBinding, Value)>,
) {
    if pending.is_empty() {
        return;
    }
    let drained = std::mem::take(pending);
    let mut group_binding: Option<TurnBinding> = None;
    let mut group_events: Vec<(u64, Value)> = Vec::new();
    for (seq, binding, event) in drained {
        if group_binding
            .as_ref()
            .is_some_and(|current| current.run_id != binding.run_id)
        {
            let active = group_binding.take().expect("checked");
            let event_sink = sink.for_binding(&active);
            for (cseq, cevent) in coalesce_stream_events_for_sink(std::mem::take(&mut group_events))
            {
                event_sink.post_stream_event(cseq, cevent).await;
            }
        }
        if group_binding.is_none() {
            group_binding = Some(binding);
        }
        group_events.push((seq, event));
    }
    if let Some(active) = group_binding {
        let event_sink = sink.for_binding(&active);
        for (cseq, cevent) in coalesce_stream_events_for_sink(group_events) {
            event_sink.post_stream_event(cseq, cevent).await;
        }
    }
}

/// Map a Claude stream-json event to a runtime phase.
///
/// Assistant messages carrying `tool_use` blocks mean the provider is
/// executing a tool; a `user` event in print mode is a tool result coming
/// back, after which the model is thinking again.
///
/// Only the main loop speaks for the session's phase. A background subagent's
/// events carry a `parent_tool_use_id`; counting them here made a session whose
/// main loop sat in a ten-minute tool read "Thinking" with the subagent's
/// command, and an idle main loop read "Running a command". Subagent work is
/// reported on the delegation axis (`background_tasks_changed`), not here.
fn claude_phase_from_event(event: &Value) -> Option<(&'static str, Option<String>)> {
    if has_parent_tool_use_id(event) {
        return None;
    }
    match event.get("type").and_then(Value::as_str) {
        Some("assistant") => {
            let tool = event
                .get("message")
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
                .and_then(|block| block.get("name").and_then(Value::as_str))
                .map(str::to_string);
            match tool {
                Some(name) => Some(("running", Some(name))),
                None => None,
            }
        }
        Some("user") => Some(("thinking", None)),
        // Claude reports `status: compacting` when the loop starts waiting on
        // a compaction (and every 30 s while it waits), never for one it
        // precomputes beside the turn; the boundary row is written when it
        // ends and the turn carries on.
        Some("system") => match event.get("subtype").and_then(Value::as_str) {
            Some("status") if event.get("status").and_then(Value::as_str) == Some("compacting") => {
                Some(("compacting", None))
            }
            Some("compact_boundary") => Some(("thinking", None)),
            _ => None,
        },
        _ => None,
    }
}

enum RegistryUpdate {
    Snapshot(Vec<PendingItem>, Vec<PendingItem>),
    ForegroundStarted(String),
    Item {
        item: PendingItem,
        pending: bool,
        only_if_tracked: bool,
    },
    Progress {
        id: String,
        parent_tool_call_id: Option<String>,
        agent_type: Option<String>,
        progress: Value,
    },
}

fn is_response_start(event: &Value) -> bool {
    if has_parent_tool_use_id(event) {
        return false;
    }
    matches!(
        (
            event.get("type").and_then(Value::as_str),
            event.get("subtype").and_then(Value::as_str)
        ),
        (Some("system"), Some("init")) | (Some("assistant"), _)
    )
}

/// `--replay-user-messages` echoes every user message Claude consumes. Our
/// stdin inputs echo with no `origin`; Claude's own injected messages (task
/// notifications, monitor events) echo with an `origin`, and a resume-time
/// orphan notice may run without any echo at all.
fn is_replayed_user_input(event: &Value) -> bool {
    let is_user_replay = event.get("type").and_then(Value::as_str) == Some("user")
        && event.get("isReplay").and_then(Value::as_bool) == Some(true)
        && event.get("origin").is_none_or(Value::is_null)
        && !is_set_model_replay(event);
    // Real Claude 2.1.353 answers user-typed `/model <arg>` with an assistant
    // `local_command_run` note and no `user` `isReplay` row.
    let is_local_command_note = event.get("type").and_then(Value::as_str) == Some("assistant")
        && event.get("local_command_run").is_some();
    is_user_replay || is_local_command_note
}

/// The last busy report in a Claude stdout file, read once at adoption.
fn last_reported_busy(stdout_path: &Path) -> Option<bool> {
    use std::io::BufRead;
    let file = File::open(stdout_path).ok()?;
    std::io::BufReader::new(file)
        .split(b'\n')
        .map_while(Result::ok)
        .filter(|line| {
            line.windows(b"session_state_changed".len())
                .any(|window| window == b"session_state_changed")
        })
        .filter_map(|line| serde_json::from_slice::<Value>(&line).ok())
        .filter_map(|event| provider_busy_report(&event))
        .last()
}

/// Claude's own report of whether it is busy (`session_state_changed`, on
/// when [`CLAUDE_SESSION_STATE_EVENTS_ENV`] is set): `Some(false)` for idle,
/// `Some(true)` for running or waiting on a permission answer.
fn provider_busy_report(event: &Value) -> Option<bool> {
    if has_parent_tool_use_id(event)
        || event.get("type").and_then(Value::as_str) != Some("system")
        || event.get("subtype").and_then(Value::as_str) != Some("session_state_changed")
    {
        return None;
    }
    match event.get("state").and_then(Value::as_str)? {
        "idle" => Some(false),
        "running" | "requires_action" => Some(true),
        _ => None,
    }
}

const TASK_PROGRESS_POST_INTERVAL: Duration = Duration::from_millis(1500);
const DELEGATION_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const MAX_TRACKED_FOREGROUND_TASK_IDS: usize = 256;

#[derive(Default)]
struct DelegationSyncState {
    last_post: Option<Instant>,
    progress_dirty: bool,
    foreground_task_ids: VecDeque<String>,
}

impl DelegationSyncState {
    fn record_foreground(&mut self, id: String) {
        if self
            .foreground_task_ids
            .iter()
            .any(|existing| existing == &id)
        {
            return;
        }
        if self.foreground_task_ids.len() >= MAX_TRACKED_FOREGROUND_TASK_IDS {
            self.foreground_task_ids.pop_front();
        }
        self.foreground_task_ids.push_back(id);
    }

    fn take_foreground(&mut self, id: &str) -> bool {
        if let Some(pos) = self
            .foreground_task_ids
            .iter()
            .position(|existing| existing == id)
        {
            self.foreground_task_ids.remove(pos);
            true
        } else {
            false
        }
    }

    fn should_flush(&self, now: Instant, pending_count: usize) -> bool {
        if self.progress_dirty
            && self
                .last_post
                .is_none_or(|last| now.duration_since(last) >= TASK_PROGRESS_POST_INTERVAL)
        {
            return true;
        }
        pending_count > 0
            && self
                .last_post
                .is_some_and(|last| now.duration_since(last) >= DELEGATION_KEEPALIVE_INTERVAL)
    }

    fn mark_posted(&mut self, now: Instant) {
        self.last_post = Some(now);
        self.progress_dirty = false;
    }
}

async fn flush_delegation_sync_if_due(
    invocation: &ConsoleInvocation,
    sink: &ClaudePrintSink,
    sync: &mut DelegationSyncState,
) {
    let now = Instant::now();
    if !sync.should_flush(now, invocation.pending_count()) {
        return;
    }
    if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
        sync.mark_posted(now);
        sink.for_binding(&binding)
            .post_delegation_snapshot(snapshot)
            .await;
    }
}

/// Mirror Claude's background-task registry. The pending list is shown to the
/// user and holds the invocation open; draining it never closes the process
/// (Claude is self-starting, so it is about to read what finished).
async fn apply_registry_update(
    invocation: &ConsoleInvocation,
    sink: &ClaudePrintSink,
    update: RegistryUpdate,
    sync: &mut DelegationSyncState,
) {
    match update {
        RegistryUpdate::ForegroundStarted(id) => {
            sync.record_foreground(id);
        }
        RegistryUpdate::Progress {
            id,
            parent_tool_call_id,
            agent_type,
            progress,
        } => {
            let changed =
                invocation.update_pending_progress(&id, parent_tool_call_id, agent_type, progress);
            if !changed {
                return;
            }
            let now = Instant::now();
            if sync
                .last_post
                .is_some_and(|last| now.duration_since(last) < TASK_PROGRESS_POST_INTERVAL)
            {
                sync.progress_dirty = true;
                return;
            }
            if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
                sync.mark_posted(now);
                sink.for_binding(&binding)
                    .post_delegation_snapshot(snapshot)
                    .await;
            } else {
                sync.progress_dirty = true;
            }
        }
        RegistryUpdate::Snapshot(items, recent) => {
            for item in &items {
                sync.take_foreground(&item.id);
            }
            let (changed, _) = invocation.replace_pending(items, recent);
            if changed {
                let _ = invocation.persist_pending_claim();
                if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
                    sync.mark_posted(Instant::now());
                    sink.for_binding(&binding)
                        .post_delegation_snapshot(snapshot)
                        .await;
                }
            }
        }
        RegistryUpdate::Item {
            item,
            pending,
            only_if_tracked,
        } => {
            if pending {
                sync.take_foreground(&item.id);
            } else if sync.take_foreground(&item.id) {
                return;
            }
            let (changed, _) = if !pending && only_if_tracked {
                invocation.retire_pending_item_if_tracked(item)
            } else {
                invocation.update_pending_item(item, pending)
            };
            if changed {
                let _ = invocation.persist_pending_claim();
                if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
                    sync.mark_posted(Instant::now());
                    sink.for_binding(&binding)
                        .post_delegation_snapshot(snapshot)
                        .await;
                }
            }
        }
    }
}
fn registry_update(event: &Value) -> Option<RegistryUpdate> {
    let kind = event.get("type").and_then(Value::as_str);
    let subtype = event.get("subtype").and_then(Value::as_str);
    if kind == Some("system") && subtype == Some("background_tasks_changed") {
        let tasks = event
            .get("tasks")
            .or_else(|| event.pointer("/data/tasks"))?
            .as_array()?;
        let mut pending = Vec::new();
        let mut recent = Vec::new();
        for task in tasks {
            let item = pending_item(task, None)?;
            if is_pending_status(&item.status) {
                pending.push(item);
            } else {
                recent.push(item);
            }
        }
        return Some(RegistryUpdate::Snapshot(pending, recent));
    }
    let task_event = subtype.or(kind).filter(|kind| {
        matches!(
            *kind,
            "task_started" | "task_progress" | "task_updated" | "task_notification"
        )
    })?;
    let task = event.get("task").unwrap_or(event);
    if task_event == "task_progress" {
        let id = task_str(task, &["id", "task_id"])?;
        let parent_tool_call_id = task_str(task, &["tool_use_id", "parent_tool_call_id"]);
        let agent_type = task_str(task, &["subagent_type", "agent_type"]);
        let last_intent = task_str(task, &["description", "summary"]);
        let current_tool = task_str(task, &["last_tool_name", "current_tool"]);
        let usage = task.get("usage").and_then(Value::as_object);
        let tokens = usage
            .and_then(|u| u.get("total_tokens"))
            .and_then(Value::as_u64);
        let tool_count = usage
            .and_then(|u| u.get("tool_uses"))
            .and_then(Value::as_u64);
        let duration_ms = usage
            .and_then(|u| u.get("duration_ms"))
            .and_then(Value::as_u64);
        let mut progress = serde_json::Map::new();
        progress.insert(
            "observed_at".to_string(),
            Value::String(Utc::now().to_rfc3339()),
        );
        if let Some(status) = task_str(task, &["status"]) {
            progress.insert(
                "status".to_string(),
                Value::String(status.to_ascii_lowercase()),
            );
        }
        if let Some(intent) = last_intent {
            progress.insert("last_intent".to_string(), Value::String(intent));
        }
        if let Some(tool) = current_tool {
            progress.insert("current_tool".to_string(), Value::String(tool));
        }
        if let Some(tokens) = tokens {
            progress.insert("tokens".to_string(), Value::from(tokens));
        }
        if let Some(tool_count) = tool_count {
            progress.insert("tool_count".to_string(), Value::from(tool_count));
        }
        if let Some(duration_ms) = duration_ms {
            progress.insert("duration_ms".to_string(), Value::from(duration_ms));
        }
        return Some(RegistryUpdate::Progress {
            id,
            parent_tool_call_id,
            agent_type,
            progress: Value::Object(progress),
        });
    }
    if task_event == "task_started"
        && task.get("is_backgrounded").and_then(Value::as_bool) == Some(false)
    {
        return task_str(task, &["id", "task_id"]).map(RegistryUpdate::ForegroundStarted);
    }
    let backgrounded_patch = task_event == "task_updated"
        && task
            .get("is_backgrounded")
            .or_else(|| task.pointer("/patch/is_backgrounded"))
            .and_then(Value::as_bool)
            == Some(true);
    if task_event == "task_updated"
        && !backgrounded_patch
        && task
            .get("status")
            .or_else(|| task.pointer("/patch/status"))
            .and_then(Value::as_str)
            .is_none()
    {
        return None;
    }
    let fallback = match task_event {
        "task_started" => Some("running"),
        "task_updated" if backgrounded_patch => Some("running"),
        "task_notification" => Some("completed"),
        _ => None,
    };
    let item = pending_item(task, fallback)?;
    let pending = is_pending_status(&item.status);
    let owned_by_subagent = task.get("owned_by_subagent").and_then(Value::as_bool) == Some(true);
    let only_if_tracked = !pending && (owned_by_subagent || task_event == "task_updated");
    Some(RegistryUpdate::Item {
        item,
        pending,
        only_if_tracked,
    })
}

fn task_str(task: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = task
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return Some(value.to_string());
        }
    }
    None
}

fn pending_item(task: &Value, fallback_status: Option<&str>) -> Option<PendingItem> {
    let id = task
        .get("id")
        .or_else(|| task.get("task_id"))
        .or_else(|| task.get("tool_use_id"))
        .and_then(Value::as_str)?
        .to_string();
    let status = task
        .get("status")
        .or_else(|| task.pointer("/patch/status"))
        .and_then(Value::as_str)
        .or(fallback_status)
        .unwrap_or("running")
        .to_ascii_lowercase();
    let kind = normalize_task_kind(
        task.get("kind")
            .or_else(|| task.get("task_type"))
            .or_else(|| {
                task.get("type")
                    .filter(|value| value.as_str() != Some("system"))
            })
            .and_then(Value::as_str)
            .unwrap_or("other"),
    );
    let description = task_str(task, &["description", "summary", "subject", "name"]);
    let parent_tool_call_id = task_str(task, &["tool_use_id", "parent_tool_call_id"]);
    let agent_type = task_str(task, &["subagent_type", "agent_type"]);
    let parent_agent_id = task_str(task, &["parent_task_id", "parent_agent_id"]);
    let spawn_depth = task
        .get("spawn_depth")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());
    Some(PendingItem {
        id,
        kind,
        status,
        description,
        parent_tool_call_id,
        agent_type,
        parent_agent_id,
        spawn_depth,
        native_progress: None,
        started_at: task_started_at(task),
    })
}

/// Claude's `background_tasks_changed` carries `start_time` in epoch
/// milliseconds; the dock times running work from it.
fn task_started_at(task: &Value) -> Option<String> {
    if let Some(text) = task.get("started_at").and_then(Value::as_str) {
        return chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|at| at.with_timezone(&Utc).to_rfc3339());
    }
    let millis = task.get("start_time").and_then(Value::as_i64)?;
    chrono::DateTime::<Utc>::from_timestamp_millis(millis).map(|at| at.to_rfc3339())
}

fn is_pending_status(status: &str) -> bool {
    matches!(
        status,
        "running" | "queued" | "pending" | "in_progress" | "working" | "started"
    )
}

fn normalize_task_kind(kind: &str) -> String {
    match kind
        .trim()
        .to_ascii_lowercase()
        .replace([' ', '-'], "_")
        .as_str()
    {
        "monitor" | "watch" | "monitor_task" => "monitor".to_string(),
        "bash" | "shell" | "command" | "local_bash" | "local_shell" => "shell".to_string(),
        "agent" | "subagent" | "task" | "local_agent" | "remote_agent" => "subagent".to_string(),
        "teammate" | "in_process_teammate" => "teammate".to_string(),
        "workflow" => "workflow".to_string(),
        "cloud_session" => "cloud_session".to_string(),
        "mcp_task" => "mcp_task".to_string(),
        "cron" | "schedule" | "scheduled" => "scheduled".to_string(),
        _ => "other".to_string(),
    }
}

/// What Claude last reported while parked that may be what wakes it next.
///
/// Only a task Claude reports while parked can be what wakes it: one reported
/// mid-turn (a foreground command's own completion) is not, and a wake with no
/// report (a Monitor event) is unknown. A turn of the invocation in between
/// (a user's send) leaves Claude parked again with that report behind it, so
/// a new turn forgets it.
struct WakeTrigger {
    run_id: String,
    trigger: Value,
}

impl WakeTrigger {
    fn new(run_id: &str) -> Self {
        Self {
            run_id: run_id.to_string(),
            trigger: unknown_trigger(),
        }
    }

    /// The invocation's current turn; a different one forgets the report.
    fn turn(&mut self, run_id: &str) {
        if self.run_id != run_id {
            self.run_id = run_id.to_string();
            self.trigger = unknown_trigger();
        }
    }

    fn note(&mut self, event: &Value, parked: bool) {
        if parked {
            if let Some(trigger) = task_trigger(event) {
                self.trigger = trigger;
            }
        }
    }

    /// What a response starting now was woken by, at most once.
    fn take(&mut self) -> Value {
        std::mem::replace(&mut self.trigger, unknown_trigger())
    }
}

fn unknown_trigger() -> Value {
    json!({"kind": "unknown", "task_ids": [], "summary": ""})
}

fn task_trigger(event: &Value) -> Option<Value> {
    if event.get("type").and_then(Value::as_str) == Some("command_lifecycle") {
        return scheduled_trigger(event);
    }
    let subtype = event
        .get("subtype")
        .and_then(Value::as_str)
        .or_else(|| event.get("type").and_then(Value::as_str))?;
    if !matches!(subtype, "task_notification" | "task_updated") {
        return None;
    }
    let task = event.get("task").unwrap_or(event);
    let kind = normalize_task_kind(
        task.get("kind")
            .or_else(|| task.get("task_type"))
            .or_else(|| {
                task.get("type")
                    .filter(|value| value.as_str() != Some("system"))
            })
            .and_then(Value::as_str)
            .unwrap_or("other"),
    );
    let trigger_kind = match kind.as_str() {
        "monitor" => "monitor_event",
        "subagent" => "subagent_result",
        "scheduled" => "scheduled",
        _ => "task_completed",
    };
    let task_ids = task
        .get("id")
        .or_else(|| task.get("task_id"))
        .and_then(Value::as_str)
        .map(|id| vec![id.to_string()])
        .unwrap_or_default();
    let summary = task
        .get("description")
        .or_else(|| task.get("summary"))
        .or_else(|| task.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .chars()
        .take(180)
        .collect::<String>();
    Some(json!({
        "kind": trigger_kind,
        "task_ids": task_ids,
        "summary": summary
    }))
}

/// A turn Claude scheduled for itself (ScheduleWakeup, a loop or cron tick)
/// starts with a `command_lifecycle` "started" that names its
/// `wakeup_source`. The prompt it runs is not on the stream.
fn scheduled_trigger(event: &Value) -> Option<Value> {
    if event.get("state").and_then(Value::as_str) != Some("started") {
        return None;
    }
    event
        .get("wakeup_source")
        .and_then(Value::as_str)
        .filter(|source| !source.trim().is_empty())?;
    Some(json!({"kind": "scheduled", "task_ids": [], "summary": ""}))
}

fn claude_provider_home() -> Result<PathBuf> {
    if let Some(value) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Ok(PathBuf::from(value));
    }
    Ok(PathBuf::from(std::env::var("HOME").context("HOME not set")?).join(".claude"))
}

pub(crate) fn require_claude_lifecycle_hook() -> Result<()> {
    require_claude_lifecycle_hook_at(&claude_provider_home()?)
}

fn require_claude_lifecycle_hook_at(provider_home: &Path) -> Result<()> {
    let settings_path = provider_home.join("settings.json");
    let settings: Value = serde_json::from_slice(
        &std::fs::read(&settings_path)
            .with_context(|| format!("reading Claude settings {}", settings_path.display()))?,
    )
    .with_context(|| format!("parsing Claude settings {}", settings_path.display()))?;
    let session_start = settings
        .get("hooks")
        .and_then(|value| value.get("SessionStart"))
        .and_then(Value::as_array);
    let registered = session_start.is_some_and(|entries| {
        entries.iter().any(|entry| {
            entry
                .get("hooks")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|hook| hook.get("command").and_then(Value::as_str))
                .any(|command| {
                    command.contains("longhouse-hook.sh")
                        || command.contains("claude-lifecycle-hook")
                })
        })
    });
    if !registered {
        anyhow::bail!(
            "Claude Console requires the Longhouse SessionStart hook in {}; run `longhouse claude configure`",
            settings_path.display()
        );
    }
    Ok(())
}

fn build_claude_args(
    provider_thread_id: &str,
    is_resume: bool,
    fork_source_file: Option<&Path>,
    model: Option<&str>,
    effort: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut args = vec![
        "--print".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--input-format".to_string(),
        "stream-json".to_string(),
        "--replay-user-messages".to_string(),
        // Token deltas as `stream_event` lines: the live reply text source.
        "--include-partial-messages".to_string(),
    ];
    args.extend(crate::console_permission::console_argv("claude"));
    if let Some(source_path) = fork_source_file {
        args.extend([
            "--resume".to_string(),
            source_path.to_string_lossy().to_string(),
            "--fork-session".to_string(),
            "--session-id".to_string(),
            provider_thread_id.to_string(),
        ]);
    } else {
        args.extend([
            if is_resume {
                "--resume"
            } else {
                "--session-id"
            }
            .to_string(),
            provider_thread_id.to_string(),
        ]);
    }
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    // Longhouse sets the effort it launched with, so what the session shows
    // is what Claude was told, not whatever its settings on this machine say.
    if let Some(effort) = effort
        .map(str::trim)
        .filter(|value| CLAUDE_EFFORT_LEVELS.contains(value))
    {
        args.extend(["--effort".to_string(), effort.to_string()]);
    }
    let recorded = args.clone();
    (args, recorded)
}

fn private_output_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?)
}

fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn validate_uuid(value: &str, label: &str) -> Result<()> {
    Uuid::parse_str(value).with_context(|| format!("{label} must be a UUID"))?;
    Ok(())
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;

    fn golden_claude_sink(home: &crate::console_sink_golden::GoldenHome) -> ClaudePrintSink {
        use crate::console_sink_golden::*;
        ClaudePrintSink {
            run: ConsoleRun {
                provider: &CLAUDE_CONSOLE,
                session_id: SESSION.to_string(),
                thread_id: THREAD.to_string(),
                turn_id: Some(TURN.to_string()),
                run_id: RUN.to_string(),
                client_request_id: Some(CLIENT_REQUEST.to_string()),
                launch_id: LAUNCH.to_string(),
                process_group_id: None,
                machine_name: MACHINE.to_string(),
                local_db_path: Some(home.local_db()),
                runtime_events_outbox_dir: home.outbox(),
            },
            provider_thread_id: PROVIDER_THREAD.to_string(),
            live: Default::default(),
        }
    }

    #[test]
    fn a_user_turns_row_gets_the_id_the_runtime_host_links_it_by() {
        let session = "8f2c0a51-7d3e-4b9a-9c61-2e4f5a6b7c8d";
        let id = crate::input_identity::input_event_id(session, "req-1");
        let message = claude_user_message("run the tests", Some(id.clone()));
        assert_eq!(message["uuid"], json!(id));
        assert_eq!(
            message["message"]["content"],
            json!([{"type": "text", "text": "run the tests"}])
        );
        // A wake has no client request, and so no id.
        assert!(claude_user_message("run the tests", None)
            .get("uuid")
            .is_none());
        // A slash command's rows are the command's.
        assert!(claude_user_message("/compact", Some(id))
            .get("uuid")
            .is_none());
    }

    #[tokio::test]
    async fn console_input_writes_the_row_id_for_its_client_request() {
        let temp = tempfile::tempdir().unwrap();
        let fifo = temp.path().join("stdin");
        std::fs::write(&fifo, b"").unwrap();
        let session = "8f2c0a51-7d3e-4b9a-9c61-2e4f5a6b7c8d";
        let input = ClaudeInput::new(fifo.clone(), session);
        // A regular file stands in for the FIFO: read and empty it after each write.
        let written = || -> Value {
            let line = std::fs::read_to_string(&fifo).unwrap();
            std::fs::write(&fifo, b"").unwrap();
            serde_json::from_str(line.trim()).unwrap()
        };
        input.write_message("first", Some("req-1")).await.unwrap();
        assert_eq!(
            written()["uuid"],
            json!(crate::input_identity::input_event_id(session, "req-1"))
        );
        input.send_input("second", &[]).await.unwrap();
        assert!(written().get("uuid").is_none());
    }

    #[test]
    fn console_sink_golden_claude() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("claude");
        let sink = golden_claude_sink(&home);
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_phase("running", Some("Bash".to_string())).await;
            sink.post_stream_event(
                1,
                json!({"type": "system", "subtype": "init", "session_id": PROVIDER_THREAD}),
            )
            .await;
            sink.post_stream_event(
                2,
                json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "name": "Read"}]}}),
            )
            .await;
            sink.post_stream_event(3, json!({"type": "user"})).await;
            sink.post_decode_gap(4, "bad json", b"{oops").await;
            sink.post_delegation_snapshot(json!({"observed_at": "2026-10-07T00:00:00Z", "agents": []}))
                .await;
            sink.post_wake_signal(&crate::console_lifecycle::WakeRequest {
                invocation_id: LAUNCH.to_string(),
                wake_id: "golden-wake".to_string(),
                provider_thread_id: PROVIDER_THREAD.to_string(),
                trigger: json!({"kind": "task_notification"}),
            })
            .await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal_with_lifecycle(
                "run_failed",
                Some(1),
                Some("Not logged in · Please run /login".to_string()),
                Some("parked"),
                Some(2),
                None,
            )
            .await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("claude", &captured);
    }
    use crate::console_lifecycle::conformance::{
        self, LifecycleScenario, ScenarioFuture, ScenarioOutcome, ScenarioRunner,
    };

    #[test]
    fn fresh_and_resume_argv_use_stream_json_stdin_without_embedding_prompts() {
        let provider_id = Uuid::new_v4().to_string();
        let (fresh, recorded) = build_claude_args(
            &provider_id,
            false,
            None,
            Some("claude-sonnet-4-5"),
            Some("xhigh"),
        );
        assert_eq!(
            fresh,
            vec![
                "--print",
                "--output-format",
                "stream-json",
                "--verbose",
                "--input-format",
                "stream-json",
                "--replay-user-messages",
                "--include-partial-messages",
                "--dangerously-skip-permissions",
                "--session-id",
                &provider_id,
                "--model",
                "claude-sonnet-4-5",
                "--effort",
                "xhigh",
            ]
        );
        assert_eq!(recorded, fresh);
        assert!(!fresh.contains(&"secret prompt".to_string()));

        let (resume, _) = build_claude_args(&provider_id, true, None, None, Some("--bogus"));
        assert_eq!(resume[9], "--resume");
        assert_eq!(resume[10], provider_id);
        assert!(!resume.iter().any(|arg| arg == "--"));
        assert!(!resume
            .iter()
            .any(|arg| arg == "--effort" || arg == "--bogus"));

        let staged = PathBuf::from("/tmp/fork-stage/parent.jsonl");
        let (forked, _) = build_claude_args(&provider_id, false, Some(&staged), None, None);
        assert_eq!(forked[9], "--resume");
        assert_eq!(forked[10], "/tmp/fork-stage/parent.jsonl");
        assert_eq!(forked[11], "--fork-session");
        assert_eq!(forked[12], "--session-id");
        assert_eq!(forked[13], provider_id);
    }

    fn stream_event(inner: Value) -> Value {
        json!({"type": "stream_event", "event": inner, "parent_tool_use_id": null})
    }

    fn text_delta(index: u64, text: &str) -> Value {
        stream_event(json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "text_delta", "text": text},
        }))
    }

    #[test]
    fn live_projection_accumulates_text_deltas_and_completes_on_message_stop() {
        let mut live = ClaudeLiveProjection::default();
        assert!(live
            .apply(&stream_event(
                json!({"type": "message_start", "message": {"id": "m1"}})
            ))
            .is_none());
        let first = live.apply(&text_delta(0, "Hello")).unwrap();
        assert_eq!(
            (first.item_index, first.text.as_str(), first.completed),
            (1, "Hello", false)
        );
        let second = live.apply(&text_delta(0, ", world")).unwrap();
        assert_eq!(second.text, "Hello, world");
        let done = live
            .apply(&stream_event(json!({"type": "message_stop"})))
            .unwrap();
        assert_eq!(
            (done.text.as_str(), done.completed, done.item_index),
            ("Hello, world", true, 1)
        );
        // A repeated stop, or the whole-message events that follow, add nothing.
        assert!(live
            .apply(&stream_event(json!({"type": "message_stop"})))
            .is_none());
        assert!(live
            .apply(&json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hello, world"}]}}))
            .is_none());
    }

    #[test]
    fn live_projection_never_turns_thinking_tool_or_subagent_deltas_into_reply_text() {
        let mut live = ClaudeLiveProjection::default();
        live.apply(&stream_event(json!({"type": "message_start"})));
        for delta in [
            json!({"type": "thinking_delta", "thinking": "hmm"}),
            json!({"type": "input_json_delta", "partial_json": "{\"a\""}),
            json!({"type": "signature_delta", "signature": "sig"}),
        ] {
            assert!(live
                .apply(&stream_event(
                    json!({"type": "content_block_delta", "index": 0, "delta": delta})
                ))
                .is_none());
        }
        let mut sub = text_delta(0, "subagent");
        sub["parent_tool_use_id"] = json!("toolu_1");
        assert!(live.apply(&sub).is_none());
        // Thinking only: nothing to complete.
        assert!(live
            .apply(&stream_event(json!({"type": "message_stop"})))
            .is_none());
    }

    #[test]
    fn live_projection_starts_each_assistant_message_as_its_own_item() {
        let mut live = ClaudeLiveProjection::default();
        live.apply(&stream_event(json!({"type": "message_start"})));
        live.apply(&text_delta(0, "one"));
        live.apply(&stream_event(json!({"type": "message_stop"})));
        live.apply(&stream_event(json!({"type": "message_start"})));
        let next = live.apply(&text_delta(0, "two")).unwrap();
        assert_eq!((next.item_index, next.text.as_str()), (2, "two"));
        // Deltas outside an open message are ignored.
        let mut closed = ClaudeLiveProjection::default();
        assert!(closed.apply(&text_delta(0, "stray")).is_none());
    }

    #[test]
    fn is_response_start_ignores_subagent_assistant_events() {
        assert!(is_response_start(&json!({
            "type": "assistant",
            "parent_tool_use_id": null,
        })));
        assert!(!is_response_start(&json!({
            "type": "assistant",
            "parent_tool_use_id": "toolu_subagent_1",
        })));
        assert!(is_response_start(&json!({
            "type": "system",
            "subtype": "init",
        })));
    }

    #[test]
    fn coalesce_stream_events_merges_text_and_thinking_and_drops_noise() {
        let subagent_delta = json!({
            "type": "stream_event",
            "parent_tool_use_id": "toolu_subagent_1",
            "event": {
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "subagent"}
            }
        });
        let input_json = stream_event(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": "{\"cmd\":"}
        }));
        let think_a = stream_event(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "step 1 "}
        }));
        let think_b = stream_event(json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "thinking_delta", "thinking": "step 2"}
        }));
        let out = coalesce_stream_events_for_sink(vec![
            (1, think_a),
            (2, think_b),
            (3, subagent_delta),
            (4, input_json),
            (5, text_delta(0, "Hello")),
            (6, text_delta(0, ", ")),
            (7, text_delta(0, "world")),
            (8, stream_event(json!({"type": "message_stop"}))),
        ]);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].0, 2);
        assert_eq!(
            out[0]
                .1
                .pointer("/event/delta/thinking")
                .and_then(Value::as_str),
            Some("step 1 step 2")
        );
        assert_eq!(out[1].0, 7);
        assert_eq!(
            out[1]
                .1
                .pointer("/event/delta/text")
                .and_then(Value::as_str),
            Some("Hello, world")
        );
        assert_eq!(out[2].0, 8);
    }

    #[test]
    fn terminal_result_requires_success_record_matching_identity_and_zero_exit() {
        let success = json!({"type": "result", "subtype": "success", "is_error": false});
        assert_eq!(
            terminal_result_from_event(&success),
            Some(ProviderTerminalResult::Success)
        );
        let error = json!({"type": "result", "subtype": "error_during_execution"});
        assert_eq!(
            terminal_result_from_event(&error),
            Some(ProviderTerminalResult::Error)
        );
        let flagged = json!({"type": "result", "subtype": "success", "is_error": true});
        assert_eq!(
            terminal_result_from_event(&flagged),
            Some(ProviderTerminalResult::Error)
        );
        assert_eq!(
            settle_terminal_state(false, true, true, Some(ProviderTerminalResult::Success)),
            "run_completed"
        );
        for (exit_success, identity_confirmed, result) in [
            (true, false, Some(ProviderTerminalResult::Success)),
            (true, true, None),
            (true, true, Some(ProviderTerminalResult::Error)),
            (false, true, Some(ProviderTerminalResult::Success)),
        ] {
            assert_eq!(
                settle_terminal_state(false, exit_success, identity_confirmed, result),
                "run_failed"
            );
        }
        assert_eq!(
            settle_terminal_state(true, false, false, None),
            "run_cancelled"
        );
    }

    #[test]
    fn stream_init_identity_must_match_requested_provider_thread() {
        let expected = Uuid::new_v4().to_string();
        assert!(validate_stream_identity(
            &json!({"type": "system", "subtype": "init", "session_id": expected}),
            &expected,
        )
        .is_ok());
        assert!(validate_stream_identity(
            &json!({"type": "system", "subtype": "init", "session_id": Uuid::new_v4().to_string()}),
            &expected,
        )
        .is_err());
    }

    #[test]
    fn lifecycle_hook_preflight_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        assert!(require_claude_lifecycle_hook_at(temp.path()).is_err());

        let hook_dir = temp.path().join("hooks");
        std::fs::create_dir_all(&hook_dir).unwrap();
        std::fs::write(hook_dir.join("longhouse-hook.sh"), "#!/bin/sh\n").unwrap();
        std::fs::write(temp.path().join("settings.json"), "{}").unwrap();
        assert!(require_claude_lifecycle_hook_at(temp.path()).is_err());

        std::fs::write(
            temp.path().join("settings.json"),
            serde_json::to_vec(&json!({
                "hooks": {"SessionStart": [{"hooks": [{"command": hook_dir.join("longhouse-hook.sh")}]}]}
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(require_claude_lifecycle_hook_at(temp.path()).is_ok());
    }

    #[tokio::test]
    #[ignore = "requires an authenticated stock claude and spends provider tokens"]
    async fn installed_claude_completes_and_resumes_through_production_console_adapter() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let claude_bin = std::env::var("LONGHOUSE_CLAUDE_BIN")
            .unwrap_or_else(|_| DEFAULT_CLAUDE_BIN.to_string());
        let marker = format!("LH_CLAUDE_CONSOLE_{}", Uuid::new_v4().simple());
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();

        async fn run_turn(
            claude_bin: &str,
            cwd: &Path,
            session_id: &str,
            thread_id: &str,
            prompt: String,
            resume: Option<String>,
        ) -> ClaudePrintRunSummary {
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();
            let client_request_id = format!("canary-{run_id}");
            assert!(matches!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .claim(
                        &run_id,
                        session_id,
                        thread_id,
                        Some(&turn_id),
                        Some(&client_request_id),
                        "claude",
                    )
                    .unwrap(),
                crate::turn_claims::ClaimOutcome::Acquired
            ));
            let summary = start_claude_print_turn(ClaudePrintRunConfig {
                session_id: session_id.to_string(),
                thread_id: thread_id.to_string(),
                turn_id: Some(turn_id),
                run_id,
                client_request_id: Some(client_request_id),
                cwd: cwd.to_path_buf(),
                claude_bin: claude_bin.to_string(),
                prompt,
                image_paths: Vec::new(),
                resume_provider_thread_id: resume,
                fork_source_file: None,
                model: None,
                effort: None,
                origin: "user".to_string(),
                wake_id: None,
                invocation_id: None,
                machine_name: "claude-console-canary".to_string(),
                local_db_path: None,
            })
            .await
            .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
            loop {
                let claim = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&summary.run_id)
                    .unwrap();
                if claim.state == "terminal" {
                    assert!(claim.provider_identity_confirmed);
                    assert_eq!(
                        claim.result.as_ref().unwrap()["terminal_state"],
                        "run_completed",
                        "stdout={}\nstderr={}",
                        std::fs::read_to_string(&summary.stdout_path).unwrap_or_default(),
                        std::fs::read_to_string(&summary.stderr_path).unwrap_or_default(),
                    );
                    return summary;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Claude Console canary timed out"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let first = run_turn(
            &claude_bin,
            temp.path(),
            &session_id,
            &thread_id,
            format!("Remember {marker}. Reply with exactly {marker} and nothing else. Do not use tools."),
            None,
        )
        .await;
        assert!(std::fs::read_to_string(&first.stdout_path)
            .unwrap()
            .contains(&marker));

        let second = run_turn(
            &claude_bin,
            temp.path(),
            &session_id,
            &thread_id,
            "Reply with exactly the marker from the previous turn and nothing else. Do not use tools."
                .to_string(),
            Some(first.provider_thread_id.clone()),
        )
        .await;
        assert_eq!(second.provider_thread_id, first.provider_thread_id);
        assert!(std::fs::read_to_string(&second.stdout_path)
            .unwrap()
            .contains(&marker));

        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    /// The exact event Claude 2.1.284 wrote when it found no credential
    /// (recorded from a real failed Console turn, session id elided).
    fn recorded_auth_failure() -> Value {
        serde_json::from_str(include_str!(
            "../tests/fixtures/provider_auth/claude-authentication-failed.json"
        ))
        .unwrap()
    }

    #[test]
    fn auth_failure_is_recognised_only_from_the_flagged_synthetic_message() {
        assert_eq!(
            auth_failure_message(&recorded_auth_failure()),
            Some("Not logged in \u{b7} Please run /login")
        );
        // Ordinary assistant text that merely says the words is not the signal.
        let quoted = json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": "Not logged in \u{b7} Please run /login"}]}
        });
        assert_eq!(auth_failure_message(&quoted), None);
        // Nor is another API error.
        let mut other = recorded_auth_failure();
        other["error"] = json!("rate_limit");
        assert_eq!(auth_failure_message(&other), None);
        // Nor a non-assistant event carrying the same fields.
        let mut wrong_type = recorded_auth_failure();
        wrong_type["type"] = json!("result");
        assert_eq!(auth_failure_message(&wrong_type), None);
    }

    /// A Python fake Claude CLI that speaks stream-json on stdout and stdin.
    struct FakeClaude {
        dir: tempfile::TempDir,
        bin: PathBuf,
    }

    impl FakeClaude {
        fn new(failures: usize) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let bin = dir.path().join("claude");
            std::fs::write(dir.path().join("failures"), failures.to_string()).unwrap();
            std::fs::write(
                &bin,
                r#"#!/usr/bin/env python3
import json
import pathlib
import subprocess
import sys
import time

root = pathlib.Path(__file__).parent
count_file = root / "count"
count = int(count_file.read_text() if count_file.exists() else "0") + 1
count_file.write_text(str(count))
args = sys.argv[1:]
with (root / "argv.log").open("a") as output:
    output.write(json.dumps(args) + "\n")
with (root / "pid.log").open("a") as output:
    output.write(str(__import__("os").getpid()) + "\n")
session_id = ""
for index, arg in enumerate(args[:-1]):
    if arg in ("--session-id", "--resume"):
        session_id = args[index + 1]

def emit(value):
    print(json.dumps(value), flush=True)

def assistant(text):
    emit({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})

task = {"id": "task-1", "kind": "monitor", "status": "running", "description": "watch project files"}
emit({"type": "system", "subtype": "init", "session_id": session_id})
raw = sys.stdin.readline()
if not raw:
    sys.exit(2)
request = json.loads(raw)
message = request["message"]
prompt = next((part.get("text", "") for part in message.get("content", []) if part.get("type") == "text"), "")
if prompt.startswith("scenario=orphan"):
    # Claude's resume-time orphan check: it runs its own notice, which ends
    # in a result with no model turn, before it consumes the queued input.
    emit({"type": "system", "subtype": "task_notification", "task_id": "orphan-1", "status": "stopped", "summary": "Background shell command didn't finish before the previous session ended"})
    emit({"type": "result", "subtype": "success", "is_error": False, "num_turns": 0, "result": ""})
    time.sleep(0.6)
# What the UserPromptSubmit lifecycle hook does when Claude takes the prompt:
# it marks the Longhouse session (not Claude's own session id) active.
assert not __import__("os").environ.get("LONGHOUSE_MANAGED_SESSION_ID")
owner = pathlib.Path(__import__("os").environ.get("LONGHOUSE_HOME", pathlib.Path.home() / ".longhouse")) / "managed-local/conversation-locks/owners/claude" / f"{__import__('os').getpid()}.json"
managed = json.loads(owner.read_text())["session_id"]
active = pathlib.Path.home() / ".claude" / "channels" / "longhouse" / "sessions" / f"{managed}.turn-active.json"
if managed:
    active.parent.mkdir(parents=True, exist_ok=True)
    active.write_text("{}")
emit({"type": "user", "message": message, "isReplay": True})
if count <= int((root / "failures").read_text()):
    emit({"type": "assistant", "error": "authentication_failed", "is_api_error_message": True, "message": {"content": [{"type": "text", "text": "Not logged in - Please run /login"}]}})
    emit({"type": "result", "subtype": "success", "is_error": True})
    sys.exit(1)

if prompt.startswith("scenario=restart-live"):
    assistant("output before restart")
    steer_dir = pathlib.Path.home() / ".claude" / "channels" / "longhouse" / "sessions"
    deadline = time.time() + 15
    steer_files = []
    while not steer_files and time.time() < deadline:
        steer_files = [path for path in steer_dir.glob("*.steers/*.json") if not path.name.startswith(".")]
        time.sleep(0.01)
    if not steer_files:
        sys.exit(3)
    steer_path = steer_files[0]
    steer = json.loads(steer_path.read_text())
    steer_path.unlink()
    assistant("received steer after recovery: " + steer["text"])
    emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
    emit({"type": "result", "subtype": "success", "is_error": False})
elif prompt.startswith("scenario=complete_during_reply"):
    # 2026-12-05 incident shape: the background task finishes while the reply
    # is still streaming, so its notification waits in Claude's queue. At the
    # reply's result Claude dequeues it and starts a follow-up run by itself.
    state_events = __import__("os").environ.get("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS") == "1"
    if state_events:
        emit({"type": "system", "subtype": "session_state_changed", "state": "running"})
    emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
    assistant("auditing in the background")
    emit({"type": "system", "subtype": "task_notification", "task": dict(task, status="completed")})
    emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
    assistant("still writing the first reply")
    emit({"type": "result", "subtype": "success", "is_error": False})
    if prompt.startswith("scenario=complete_during_reply_slow"):
        # A follow-up that starts well after the drain fence (hooks, a slow
        # dequeue): only Claude's own busy report holds the process.
        time.sleep(1.0)
    emit({"type": "system", "subtype": "init", "session_id": session_id})
    assistant("synthesis of the background result")
    emit({"type": "result", "subtype": "success", "is_error": False})
    if state_events:
        emit({"type": "system", "subtype": "session_state_changed", "state": "idle"})
elif prompt.startswith("scenario=background") or prompt.startswith("scenario=park") or prompt.startswith("scenario=restart") or prompt.startswith("scenario=wake") or prompt.startswith("scenario=drain") or prompt.startswith("scenario=stop"):
    if prompt.startswith("scenario=stop"):
        background = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        (root / "task.pid").write_text(str(background.pid))
    emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
    if prompt.startswith("scenario=wake_immediate"):
        # Claude reports a foreground command's own completion mid-turn.
        emit({"type": "system", "subtype": "task_notification", "task_id": "fg-1", "status": "completed", "summary": "List served rows", "task_type": "local_bash"})
    assistant("waiting for background work")
    emit({"type": "result", "subtype": "success", "is_error": False})
    if prompt.startswith("scenario=wake_user"):
        time.sleep(0.15)
        emit({"type": "system", "subtype": "task_notification", "task": dict(task, status="completed")})
        assistant("background task completed")
        time.sleep(0.5)
        emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
        for next_raw in sys.stdin:
            next_request = json.loads(next_raw)
            emit({"type": "user", "message": next_request["message"], "isReplay": True})
            assistant("user message handled")
            emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            emit({"type": "result", "subtype": "success", "is_error": False})
            break
    elif prompt.startswith("scenario=wake_immediate"):
        assistant("background task completed")
        emit({"type": "result", "subtype": "success", "is_error": False})
    elif prompt.startswith("scenario=wake") or prompt.startswith("scenario=drain"):
        time.sleep(0.15)
        emit({"type": "system", "subtype": "task_notification", "task": dict(task, status="completed")})
        assistant("background task completed")
        time.sleep(0.5)
        next_tasks = [] if prompt.startswith("scenario=drain") else [task]
        emit({"type": "system", "subtype": "background_tasks_changed", "tasks": next_tasks})
        emit({"type": "result", "subtype": "success", "is_error": False})
        for next_raw in sys.stdin:
            next_request = json.loads(next_raw)
            emit({"type": "user", "message": next_request["message"], "isReplay": True})
            assistant("user message handled")
            emit({"type": "system", "subtype": "background_tasks_changed", "tasks": []})
            emit({"type": "result", "subtype": "success", "is_error": False})
            break
else:
    assistant("fake answer")
    emit({"type": "result", "subtype": "success", "is_error": False})
for next_raw in sys.stdin:
    next_request = json.loads(next_raw)
    if next_request.get("type") == "control_request":
        with (root / "control.log").open("a") as output:
            output.write(json.dumps(next_request) + "\n")
        req = next_request.get("request") or {}
        req_id = next_request.get("request_id", "")
        if req.get("subtype") == "set_model" and req.get("model") == "reject-this-model":
            emit({"type": "control_response", "response": {"subtype": "error", "request_id": req_id, "error": "model refused"}})
        elif req.get("subtype") == "apply_flag_settings" and (req.get("settings") or {}).get("effortLevel") == "low":
            emit({"type": "control_response", "response": {"subtype": "error", "request_id": req_id, "error": "effort refused"}})
        else:
            if req.get("subtype") == "set_model":
                emit({
                    "type": "user",
                    "isReplay": True,
                    "message": {"role": "user", "content": f"<local-command-stdout>Set model to {req.get('model')}</local-command-stdout>"},
                    "local_command_run": {"command": "model"},
                })
            emit({"type": "control_response", "response": {"subtype": "success", "request_id": req_id, "response": {}}})
        continue
    content = next_request["message"].get("content", "")
    if isinstance(content, str) and content.strip() == "/compact":
        emit({
            "type": "user",
            "isReplay": True,
            "message": {"role": "user", "content": "<local-command-stdout>Compacted</local-command-stdout>"},
            "local_command_run": {"command": "compact"},
        })
        emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task]})
        emit({"type": "result", "subtype": "success", "is_error": False})
        continue
    emit({"type": "user", "message": next_request["message"], "isReplay": True})
    next_text = next((part.get("text", "") for part in next_request["message"].get("content", []) if isinstance(part, dict) and part.get("type") == "text"), "")
    assistant("user message handled")
    keep_parked = next_text.startswith("keep-parked")
    emit({"type": "system", "subtype": "background_tasks_changed", "tasks": [task] if keep_parked else []})
    emit({"type": "result", "subtype": "success", "is_error": False})
    if not keep_parked:
        break
for _ in sys.stdin:
    pass
"#,
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { dir, bin }
        }

        fn control_requests(&self) -> Vec<Value> {
            std::fs::read_to_string(self.dir.path().join("control.log"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        }

        fn launches(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("argv.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }

        fn pids(&self) -> Vec<u32> {
            std::fs::read_to_string(self.dir.path().join("pid.log"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.parse().ok())
                .collect()
        }
    }
    struct FakeHome {
        _guard: std::sync::MutexGuard<'static, ()>,
        root: tempfile::TempDir,
        previous_home: Option<std::ffi::OsString>,
        previous_user_home: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl FakeHome {
        fn new() -> Self {
            let guard = crate::console_adapter::longhouse_home_test_guard();
            let root = tempfile::tempdir().unwrap();
            let previous_home = std::env::var_os("LONGHOUSE_HOME");
            let previous_user_home = std::env::var_os("HOME");
            let previous_config = std::env::var_os("CLAUDE_CONFIG_DIR");
            let provider_home = root.path().join("claude-home");
            std::fs::create_dir_all(&provider_home).unwrap();
            std::fs::write(
                provider_home.join("settings.json"),
                serde_json::to_vec(&json!({
                    "hooks": {"SessionStart": [{"hooks": [{"command": "/x/longhouse-hook.sh"}]}]}
                }))
                .unwrap(),
            )
            .unwrap();
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", root.path().join("longhouse"));
                std::env::set_var("HOME", root.path());
                std::env::set_var("CLAUDE_CONFIG_DIR", provider_home);
            }
            Self {
                _guard: guard,
                root,
                previous_home,
                previous_user_home,
                previous_config,
            }
        }

        fn cwd(&self) -> &Path {
            self.root.path()
        }

        fn events(&self) -> Vec<Value> {
            let Ok(outbox) = crate::config::get_agent_runtime_events_outbox_dir() else {
                return Vec::new();
            };
            std::fs::read_dir(outbox)
                .into_iter()
                .flatten()
                .filter_map(|entry| std::fs::read(entry.ok()?.path()).ok())
                .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .collect()
        }
    }

    impl Drop for FakeHome {
        fn drop(&mut self) {
            for (key, previous) in [
                ("LONGHOUSE_HOME", self.previous_home.take()),
                ("HOME", self.previous_user_home.take()),
                ("CLAUDE_CONFIG_DIR", self.previous_config.take()),
            ] {
                match previous {
                    Some(value) => unsafe { std::env::set_var(key, value) },
                    None => unsafe { std::env::remove_var(key) },
                }
            }
        }
    }

    async fn start_fake_turn(
        home: &FakeHome,
        fake: &FakeClaude,
        session_id: &str,
        thread_id: &str,
        prompt: &str,
        resume_provider_thread_id: Option<String>,
        origin: &str,
        wake_id: Option<String>,
        invocation_id: Option<String>,
    ) -> ClaudePrintRunSummary {
        let run_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let client_request_id = format!("fake-{run_id}");
        let registry = crate::turn_claims::default_registry().unwrap();
        assert!(matches!(
            registry
                .claim(
                    &run_id,
                    session_id,
                    thread_id,
                    Some(&turn_id),
                    Some(&client_request_id),
                    "claude",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: Some(turn_id),
            run_id,
            client_request_id: Some(client_request_id),
            cwd: home.cwd().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: prompt.to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id,
            fork_source_file: None,
            model: None,
            effort: None,
            origin: origin.to_string(),
            wake_id,
            invocation_id,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap()
    }
    /// A drained invocation closes [`crate::console_lifecycle::drain_fence`]
    /// after its last turn settles; wait for its process to be gone.
    async fn wait_for_launch_closed(summary: &ClaudePrintRunSummary) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while crate::console_lifecycle::lookup_launch(&summary.launch_id).is_some()
            || summary
                .process_group_id
                .is_some_and(crate::process_group::group_is_alive)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Claude Console invocation {} did not close",
                summary.launch_id
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_closed_claim(run_id: &str) -> crate::turn_claims::TurnClaim {
        let registry = crate::turn_claims::default_registry().unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let claim = registry.read(run_id).unwrap();
            if claim.invocation_state.as_deref() == Some("closed") {
                return claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "run {run_id} invocation never closed: {:?}",
                claim.invocation_state
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_terminal(run_id: &str) -> crate::turn_claims::TurnClaim {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(run_id)
                .unwrap();
            if claim.state == "terminal" {
                return claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Claude run {run_id} did not settle: {claim:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_event(home: &FakeHome, session_id: &str, kind: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = home
                .events()
                .into_iter()
                .find(|event| event["session_id"] == session_id && event["kind"] == kind)
            {
                return event;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Claude did not post {kind} for session {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn progress_text_count(events: &[Value], session_id: &str, text: &str) -> usize {
        events
            .iter()
            .filter(|event| {
                event["session_id"] == session_id
                    && event["kind"] == "progress_signal"
                    && event["payload"]["event"]["type"] == "assistant"
                    && event["payload"]["event"]["message"]["content"]
                        .as_array()
                        .is_some_and(|content| content.iter().any(|part| part["text"] == text))
            })
            .count()
    }

    async fn wait_for_progress_text(home: &FakeHome, session_id: &str, text: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if progress_text_count(&home.events(), session_id, text) > 0 {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Claude did not emit {text:?} for session {session_id}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_projected_stdout(run_id: &str, stdout_path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(run_id)
                .unwrap();
            let file_len = std::fs::metadata(stdout_path).unwrap().len();
            if claim.projected_stdout_offset >= file_len {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Claude projection cursor did not reach the durable stdout end"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn terminal_event<'a>(events: &'a [Value], session_id: &str, run_id: &str) -> &'a Value {
        events
            .iter()
            .find(|event| {
                event["session_id"] == session_id
                    && event["run_id"] == run_id
                    && event["kind"] == "terminal_signal"
            })
            .expect("terminal runtime event")
    }

    async fn assert_fake_groups_gone(fake: &FakeClaude) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let live_pid = fake
                .pids()
                .into_iter()
                .find(|pid| crate::process_group::group_is_alive(*pid as i32));
            if let Some(pid) = live_pid {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "fake Claude process group {pid} was left running"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            } else {
                return;
            }
        }
    }

    fn run_claude_scenario(scenario: LifecycleScenario) -> ScenarioFuture {
        Box::pin(async move {
            run_claude_scenario_inner(scenario).await;
            ScenarioOutcome::Passed
        })
    }

    /// A turn started the moment a user Stop closes the parked invocation
    /// must not find the conversation still locked by that invocation's
    /// monitor, which reaps its process a poll later. Repeated, because the
    /// window is short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_started_right_after_a_stop_is_never_refused_for_the_lock() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let mut refused = Vec::new();
        let mut resume = None;
        let mut last = None;
        for round in 0..4 {
            let run_id = Uuid::new_v4().to_string();
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(&run_id, &session_id, &thread_id, None, None, "claude")
                .unwrap();
            let started = start_claude_print_turn(ClaudePrintRunConfig {
                session_id: session_id.clone(),
                thread_id: thread_id.clone(),
                turn_id: None,
                run_id,
                client_request_id: None,
                cwd: home.cwd().to_path_buf(),
                claude_bin: fake.bin.to_string_lossy().to_string(),
                prompt: "scenario=stop".to_string(),
                image_paths: Vec::new(),
                resume_provider_thread_id: resume.clone(),
                fork_source_file: None,
                model: None,
                effort: None,
                origin: "user".to_string(),
                wake_id: None,
                invocation_id: None,
                machine_name: "fake-box".to_string(),
                local_db_path: None,
            })
            .await;
            let summary = match started {
                Ok(summary) => summary,
                Err(error) => {
                    refused.push(format!("round {round}: {error:#}"));
                    break;
                }
            };
            let claim = wait_for_terminal(&summary.run_id).await;
            assert_eq!(claim.invocation_state.as_deref(), Some("parked"));
            let invocation = crate::console_lifecycle::lookup_launch(&summary.launch_id).unwrap();
            close_parked_claude_invocation(&claim, invocation, "fake-box")
                .await
                .unwrap()
                .expect("parked Claude invocation should close");
            // The next turn starts as soon as the Stop returns.
            resume = Some(summary.provider_thread_id.clone());
            last = Some(summary);
        }
        if let Some(summary) = last {
            wait_for_launch_closed(&summary).await;
        }
        assert_fake_groups_gone(&fake).await;
        assert!(refused.is_empty(), "{refused:?}");
    }

    async fn run_claude_scenario_inner(scenario: LifecycleScenario) {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let prompt = match scenario {
            LifecycleScenario::Plain => "plain message",
            LifecycleScenario::Background | LifecycleScenario::UserSend => "scenario=park",
            LifecycleScenario::WakePending => "scenario=wake",
            LifecycleScenario::WakeDrained | LifecycleScenario::WakeUnboundDrained => {
                "scenario=drain"
            }
            LifecycleScenario::WakeUserSend => "scenario=wake_user",
            LifecycleScenario::WakeImmediateUnbound => "scenario=wake_immediate",
            LifecycleScenario::Restart => "scenario=restart",
            LifecycleScenario::StopWhileParked => "scenario=stop",
            LifecycleScenario::CompletionDuringReply => "scenario=complete_during_reply",
        };
        let first = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            prompt,
            None,
            "user",
            None,
            None,
        )
        .await;
        let first_claim = wait_for_terminal(&first.run_id).await;
        let events = home.events();

        match scenario {
            LifecycleScenario::CompletionDuringReply => {
                assert_eq!(
                    first_claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed"
                );
                let wake = wait_for_event(&home, &session_id, "wake_signal").await;
                assert_eq!(wake["payload"]["invocation_id"], first.launch_id);
                let wake_run = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "",
                    Some(first.provider_thread_id.clone()),
                    "wake",
                    wake["payload"]["wake_id"].as_str().map(str::to_string),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                )
                .await;
                let wake_claim = wait_for_terminal(&wake_run.run_id).await;
                assert_eq!(wake_claim.origin.as_deref(), Some("wake"));
                assert_eq!(
                    wake_claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed"
                );
                let events = home.events();
                assert!(
                    events.iter().any(|event| {
                        event["run_id"] == wake_run.run_id
                            && event["kind"] == "progress_signal"
                            && event["payload"]["event"]["type"] == "assistant"
                            && event["payload"]["event"]["message"]["content"][0]["text"]
                                == "synthesis of the background result"
                    }),
                    "the follow-up run Claude started by itself must reach its wake turn"
                );
                wait_for_launch_closed(&first).await;
                assert_eq!(fake.pids().len(), 1);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::Plain => {
                assert_eq!(
                    first_claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed"
                );
                assert_eq!(
                    wait_for_closed_claim(&first_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                // Claude can start a run by itself, so the turn settles with the
                // process still draining; it closes once quiet for the fence.
                assert_eq!(
                    terminal_event(&events, &session_id, &first.run_id)["payload"]["invocation"]
                        ["state"],
                    "parked"
                );
                assert_eq!(fake.pids().len(), 1);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::Background | LifecycleScenario::UserSend => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let delegation = events
                    .iter()
                    .find(|event| {
                        event["session_id"] == session_id
                            && event["run_id"] == first.run_id
                            && event["kind"] == "delegation_signal"
                    })
                    .expect("pending task snapshot");
                assert_eq!(delegation["provider"], "claude");
                assert_eq!(delegation["source"], CLAUDE_RUNTIME_SOURCE);
                assert_eq!(delegation["payload"]["delegation"]["count"], 1);
                assert!(crate::process_group::group_is_alive(
                    first.process_group_id.unwrap()
                ));
                let prompt = "continue with this exact text";
                let second = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    prompt,
                    Some(first.provider_thread_id.clone()),
                    "user",
                    None,
                    None,
                )
                .await;
                assert_eq!(second.pid, first.pid);
                assert_eq!(second.launch_id, first.launch_id);
                let second_claim = wait_for_terminal(&second.run_id).await;
                assert_eq!(second_claim.origin.as_deref(), Some("user"));
                assert!(second_claim.adopted_parked_invocation);
                assert_eq!(
                    wait_for_closed_claim(&second_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                let events = home.events();
                if matches!(scenario, LifecycleScenario::UserSend) {
                    assert!(events.iter().any(|event| {
                        event["run_id"] == second.run_id
                            && event["kind"] == "progress_signal"
                            && event["payload"]["event"]["type"] == "user"
                            && event["payload"]["event"]["message"]["content"][0]["text"] == prompt
                    }));
                }
                assert_eq!(fake.pids().len(), 1);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::StopWhileParked => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                assert_eq!(first_claim.pending_count, 1);
                let delegation = wait_for_event(&home, &session_id, "delegation_signal").await;
                assert_eq!(
                    delegation["payload"]["delegation"]["items"][0]["id"],
                    "task-1"
                );
                let process_group_id = first.process_group_id.unwrap();
                let background_pid: u32 = std::fs::read_to_string(fake.dir.path().join("task.pid"))
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(
                    crate::process_identity::try_collect_process_fact(background_pid).is_some()
                );
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let started = std::time::Instant::now();
                let stopped = close_parked_claude_invocation(&first_claim, invocation, "fake-box")
                    .await
                    .unwrap()
                    .expect("parked Claude invocation should close");
                assert!(started.elapsed() >= crate::console_lifecycle::USER_STOP_INPUT_GRACE);
                assert_eq!(stopped.stopped.len(), 1);
                assert_eq!(stopped.stopped[0].id, "task-1");
                // Close reports complete once only unreaped zombies remain; the
                // monitor reaps the leader on its next poll, so allow that poll.
                assert!(
                    crate::process_group::wait_for_group_exit(
                        process_group_id,
                        Duration::from_secs(3)
                    )
                    .await
                );
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while crate::process_identity::try_collect_process_fact(background_pid).is_some() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "background task {background_pid} outlived the Stop close"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let events = home.events();
                let closed = events
                    .iter()
                    .find(|event| event["kind"] == "invocation_closed")
                    .expect("user-stop close event");
                assert_eq!(closed["run_id"], first.run_id);
                assert_eq!(closed["provider"], "claude");
                assert_eq!(closed["source"], CLAUDE_RUNTIME_SOURCE);
                assert_eq!(closed["payload"]["invocation_id"], first.launch_id);
                assert_eq!(closed["payload"]["reason"], "user_stop");
                assert_eq!(
                    closed["payload"]["stopped"][0]["description"],
                    "watch project files"
                );
                let empty = events
                    .iter()
                    .find(|event| {
                        event["kind"] == "delegation_signal"
                            && event["dedupe_key"]
                                == format!("close:{}:delegation", first.launch_id)
                    })
                    .expect("empty delegation snapshot after close");
                assert_eq!(empty["payload"]["delegation"]["count"], 0);

                let resumed = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "fresh turn after stop",
                    Some(first.provider_thread_id.clone()),
                    "user",
                    None,
                    None,
                )
                .await;
                assert_ne!(resumed.pid, first.pid);
                assert_ne!(resumed.launch_id, first.launch_id);
                assert_eq!(resumed.provider_thread_id, first.provider_thread_id);
                wait_for_terminal(&resumed.run_id).await;
                assert_eq!(
                    wait_for_closed_claim(&resumed.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                assert_eq!(fake.pids().len(), 2);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::WakeUserSend => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let wake = wait_for_event(&home, &session_id, "wake_signal").await;
                let prompt = "user input joins the unbound wake response";
                let user_turn = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    prompt,
                    Some(first.provider_thread_id.clone()),
                    "user",
                    None,
                    None,
                )
                .await;
                assert_eq!(user_turn.pid, first.pid);
                assert_eq!(user_turn.launch_id, first.launch_id);
                let user_claim = wait_for_terminal(&user_turn.run_id).await;
                assert_eq!(user_claim.origin.as_deref(), Some("user"));
                assert!(user_claim.adopted_parked_invocation);
                assert_eq!(
                    wait_for_closed_claim(&user_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                let events = home.events();
                assert!(events.iter().any(|event| {
                    event["run_id"] == user_turn.run_id
                        && event["kind"] == "progress_signal"
                        && event["payload"]["event"]["type"] == "assistant"
                        && event["payload"]["event"]["message"]["content"][0]["text"]
                            == "background task completed"
                }));
                assert!(events.iter().any(|event| {
                    event["run_id"] == user_turn.run_id
                        && event["kind"] == "progress_signal"
                        && event["payload"]["event"]["type"] == "user"
                        && event["payload"]["event"]["message"]["content"][0]["text"] == prompt
                }));
                assert!(events.iter().any(|event| {
                    event["kind"] == "wake_signal"
                        && event["payload"]["wake_id"] == wake["payload"]["wake_id"]
                }));
                assert_eq!(fake.pids().len(), 1);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::WakePending | LifecycleScenario::WakeDrained => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let wake = wait_for_event(&home, &session_id, "wake_signal").await;
                assert_eq!(wake["source"], CLAUDE_RUNTIME_SOURCE);
                assert_eq!(wake["payload"]["invocation_id"], first.launch_id);
                assert_eq!(
                    wake["payload"]["provider_thread_id"],
                    first.provider_thread_id
                );
                assert_eq!(wake["payload"]["trigger"]["task_ids"][0], "task-1");
                let wake_run = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "",
                    Some(first.provider_thread_id.clone()),
                    "wake",
                    wake["payload"]["wake_id"].as_str().map(str::to_string),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                )
                .await;
                assert_eq!(wake_run.pid, first.pid);
                let wake_claim = wait_for_terminal(&wake_run.run_id).await;
                assert_eq!(wake_claim.origin.as_deref(), Some("wake"));
                assert!(wake_claim.adopted_parked_invocation);
                assert_eq!(wake_claim.invocation_state.as_deref(), Some("parked"));
                if matches!(scenario, LifecycleScenario::WakeDrained) {
                    // Drained: the process closes once quiet for the fence.
                    wait_for_closed_claim(&wake_run.run_id).await;
                }
                let events = home.events();
                assert!(events.iter().any(|event| {
                    event["run_id"] == wake_run.run_id
                        && event["kind"] == "progress_signal"
                        && event["payload"]["event"]["type"] == "assistant"
                }));
                assert_eq!(fake.pids().len(), 1);
                if matches!(scenario, LifecycleScenario::WakeDrained) {
                    assert!(events.iter().any(|event| {
                        event["run_id"] == wake_run.run_id
                            && event["kind"] == "delegation_signal"
                            && event["payload"]["delegation"]["count"] == 0
                    }));
                }
                if matches!(scenario, LifecycleScenario::WakePending) {
                    let cleanup = start_fake_turn(
                        &home,
                        &fake,
                        &session_id,
                        &thread_id,
                        "finish pending work",
                        Some(first.provider_thread_id.clone()),
                        "user",
                        None,
                        None,
                    )
                    .await;
                    wait_for_terminal(&cleanup.run_id).await;
                } else {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                    while crate::console_lifecycle::lookup_launch(&first.launch_id).is_some()
                        || crate::process_group::group_is_alive(first.process_group_id.unwrap())
                    {
                        assert!(tokio::time::Instant::now() < deadline);
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let resumed = start_fake_turn(
                        &home,
                        &fake,
                        &session_id,
                        &thread_id,
                        "resume after background work drained",
                        Some(first.provider_thread_id.clone()),
                        "user",
                        None,
                        None,
                    )
                    .await;
                    assert_ne!(resumed.pid, first.pid);
                    assert_ne!(resumed.launch_id, first.launch_id);
                    assert_eq!(resumed.provider_thread_id, first.provider_thread_id);
                    let resumed_claim = wait_for_terminal(&resumed.run_id).await;
                    assert_eq!(
                        wait_for_closed_claim(&resumed_claim.run_id)
                            .await
                            .invocation_state
                            .as_deref(),
                        Some("closed")
                    );
                    assert_eq!(fake.pids().len(), 2);
                }
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::WakeUnboundDrained => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let wake = wait_for_event(&home, &session_id, "wake_signal").await;
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while invocation.state() != InvocationState::Closed {
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                while crate::console_lifecycle::lookup_launch(&first.launch_id).is_some()
                    || crate::process_group::group_is_alive(first.process_group_id.unwrap())
                {
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(crate::console_lifecycle::lookup_retained_wake(
                    &first.launch_id,
                    wake["payload"]["wake_id"].as_str().unwrap(),
                )
                .is_some());

                let events = home.events();
                assert!(!events.iter().any(|event| {
                    event["kind"] == "progress_signal"
                        && event["payload"]["event"]["message"]["content"][0]["text"]
                            == "background task completed"
                }));
                let wake_run = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "",
                    Some(first.provider_thread_id.clone()),
                    "wake",
                    wake["payload"]["wake_id"].as_str().map(str::to_string),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                )
                .await;
                assert_eq!(wake_run.pid, None);
                assert_eq!(wake_run.process_group_id, None);
                let wake_claim = wait_for_terminal(&wake_run.run_id).await;
                assert_eq!(wake_claim.origin.as_deref(), Some("wake"));
                assert!(wake_claim.adopted_parked_invocation);
                assert_eq!(
                    wait_for_closed_claim(&wake_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                assert_eq!(
                    wake_claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed"
                );
                let events = home.events();
                assert!(events.iter().any(|event| {
                    event["run_id"] == wake_run.run_id
                        && event["kind"] == "progress_signal"
                        && event["payload"]["event"]["type"] == "assistant"
                        && event["payload"]["event"]["message"]["content"][0]["text"]
                            == "background task completed"
                }));
                assert_eq!(
                    terminal_event(&events, &session_id, &wake_run.run_id)["payload"]
                        ["terminal_state"],
                    "run_completed"
                );

                let stale_wake = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "",
                    Some(first.provider_thread_id.clone()),
                    "wake",
                    wake["payload"]["wake_id"].as_str().map(str::to_string),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                )
                .await;
                let stale_claim = wait_for_terminal(&stale_wake.run_id).await;
                assert_eq!(stale_claim.state, "terminal");
                let events = home.events();
                let stale_terminal = terminal_event(&events, &session_id, &stale_wake.run_id);
                assert_eq!(
                    stale_terminal["payload"]["terminal_reason"],
                    "wake_target_gone"
                );
                assert_eq!(stale_terminal["payload"]["terminal_state"], "run_cancelled");

                let resumed = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "resume after the unbound wake closed",
                    Some(first.provider_thread_id.clone()),
                    "user",
                    None,
                    None,
                )
                .await;
                assert_ne!(resumed.pid, first.pid);
                assert_ne!(resumed.launch_id, first.launch_id);
                assert_eq!(resumed.provider_thread_id, first.provider_thread_id);
                let resumed_claim = wait_for_terminal(&resumed.run_id).await;
                assert_eq!(
                    wait_for_closed_claim(&resumed_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                assert_eq!(fake.pids().len(), 2);
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::WakeImmediateUnbound => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let wake = wait_for_event(&home, &session_id, "wake_signal").await;
                // A wake Claude reports nothing for (a Monitor event) is not
                // labeled with a task that finished during the earlier turn.
                assert_eq!(wake["payload"]["trigger"]["kind"], "unknown");
                assert_eq!(wake["payload"]["trigger"]["summary"], "");
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                while invocation.state() == InvocationState::Responding
                    || invocation.pending_wake_id().is_some()
                {
                    assert!(tokio::time::Instant::now() < deadline);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(invocation.state(), InvocationState::Parked);
                let wake_id = wake["payload"]["wake_id"].as_str().unwrap();
                assert!(
                    crate::console_lifecycle::lookup_retained_wake(&first.launch_id, wake_id)
                        .is_some()
                );

                let wake_run = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "",
                    Some(first.provider_thread_id.clone()),
                    "wake",
                    Some(wake_id.to_string()),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                )
                .await;
                assert_eq!(wake_run.pid, first.pid);
                assert_eq!(wake_run.process_group_id, first.process_group_id);
                let wake_claim = wait_for_terminal(&wake_run.run_id).await;
                assert_eq!(wake_claim.origin.as_deref(), Some("wake"));
                assert!(wake_claim.adopted_parked_invocation);
                assert_eq!(wake_claim.invocation_state.as_deref(), Some("parked"));
                assert_eq!(
                    wake_claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed"
                );
                let events = home.events();
                assert!(events.iter().any(|event| {
                    event["run_id"] == wake_run.run_id
                        && event["kind"] == "progress_signal"
                        && event["payload"]["event"]["type"] == "assistant"
                        && event["payload"]["event"]["message"]["content"][0]["text"]
                            == "background task completed"
                }));
                assert_eq!(
                    terminal_event(&events, &session_id, &wake_run.run_id)["payload"]
                        ["terminal_state"],
                    "run_completed"
                );
                assert!(
                    crate::console_lifecycle::lookup_retained_wake(&first.launch_id, wake_id)
                        .is_none()
                );

                let cleanup = start_fake_turn(
                    &home,
                    &fake,
                    &session_id,
                    &thread_id,
                    "finish pending work",
                    Some(first.provider_thread_id.clone()),
                    "user",
                    None,
                    None,
                )
                .await;
                assert_eq!(cleanup.pid, first.pid);
                let cleanup_claim = wait_for_terminal(&cleanup.run_id).await;
                assert_eq!(
                    wait_for_closed_claim(&cleanup_claim.run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                assert_fake_groups_gone(&fake).await;
            }
            LifecycleScenario::Restart => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                let owner_file = home
                    .root
                    .path()
                    .join("longhouse/managed-local/conversation-locks/owners/claude")
                    .join(format!("{}.json", first.pid.unwrap()));
                assert!(
                    owner_file.is_file(),
                    "live Claude Console process must have a published owner before restart"
                );
                crate::console_lifecycle::handoff_locks_for_daemon_restart();
                crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
                crate::console_lifecycle::unregister(&first.launch_id);
                assert!(
                    owner_file.is_file(),
                    "graceful restart handoff must preserve the live process's owner file"
                );
                assert_eq!(
                    recover_claude_print_turns("fake-box", None).await.unwrap(),
                    1
                );
                assert!(
                    owner_file.is_file(),
                    "recovery must keep the live process's owner file published"
                );
                assert!(
                    crate::process_group::group_is_alive(first.process_group_id.unwrap()),
                    "Machine Agent recovery must leave the Claude provider alive"
                );
                let recovered = crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&first.run_id)
                    .unwrap();
                assert_eq!(recovered.invocation_state.as_deref(), Some("parked"));
                let recovered_events = home
                    .events()
                    .into_iter()
                    .filter(|event| event["session_id"] == session_id)
                    .collect::<Vec<_>>();
                assert!(!recovered_events
                    .iter()
                    .any(|event| event["kind"] == "invocation_closed"));
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let stopped = close_parked_claude_invocation(&recovered, invocation, "fake-box")
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(stopped.stopped[0].id, "task-1");
                assert_fake_groups_gone(&fake).await;
                assert!(
                    !owner_file.exists(),
                    "closing the recovered invocation must clean up its owner file"
                );
            }
        }
    }

    #[tokio::test]
    async fn console_lifecycle_conformance_runs_phase_one_scenarios() {
        let adapters: [(&str, ScenarioRunner); 1] = [("claude", run_claude_scenario)];
        conformance::run_phase_one(&adapters).await;
        for scenario in [
            LifecycleScenario::WakeUserSend,
            LifecycleScenario::WakeUnboundDrained,
            LifecycleScenario::WakeImmediateUnbound,
        ] {
            assert_eq!(run_claude_scenario(scenario).await, ScenarioOutcome::Passed);
        }
    }
    #[tokio::test]
    async fn a_result_that_finished_mid_reply_reaches_its_follow_up_run() {
        run_claude_scenario_inner(LifecycleScenario::CompletionDuringReply).await;
    }

    /// The follow-up starts later than the drain fence; Claude's own busy
    /// report (`session_state_changed running`, no `idle` yet) keeps it alive.
    #[tokio::test]
    async fn a_follow_up_claude_starts_after_the_fence_survives_while_claude_reports_busy() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let first = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            "scenario=complete_during_reply_slow",
            None,
            "user",
            None,
            None,
        )
        .await;
        assert!(crate::console_lifecycle::drain_fence() < Duration::from_secs(1));
        wait_for_terminal(&first.run_id).await;
        let wake = wait_for_event(&home, &session_id, "wake_signal").await;
        assert_eq!(wake["payload"]["invocation_id"], first.launch_id);
        let wake_run = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            "",
            Some(first.provider_thread_id.clone()),
            "wake",
            wake["payload"]["wake_id"].as_str().map(str::to_string),
            wake["payload"]["invocation_id"]
                .as_str()
                .map(str::to_string),
        )
        .await;
        wait_for_terminal(&wake_run.run_id).await;
        assert!(home.events().iter().any(|event| {
            event["run_id"] == wake_run.run_id
                && event["kind"] == "progress_signal"
                && event["payload"]["event"]["message"]["content"][0]["text"]
                    == "synthesis of the background result"
        }));
        wait_for_launch_closed(&first).await;
        assert_eq!(fake.pids().len(), 1);
        assert_fake_groups_gone(&fake).await;
    }

    /// The steer of the stranger run's shape: sent the moment the host serves
    /// the turn as running, before Claude has taken the prompt. Recorded then,
    /// UserPromptSubmit would clear it as a leftover; it waits instead.
    #[tokio::test]
    async fn a_steer_sent_before_claude_takes_the_prompt_survives_user_prompt_submit() {
        let _home = FakeHome::new();
        let session_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                None,
                "claude",
            )
            .unwrap();
        let pid = std::process::id();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                i32::try_from(pid).unwrap(),
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                CLAUDE_PRINT_ADAPTER,
                "launch",
                Some(&session_id),
                "/dev/null",
                "/dev/null",
                json!({}),
            )
            .unwrap();
        let hook_session = session_id.clone();
        let hook = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            crate::claude_channel_control::lifecycle_hook_turn_control(
                &hook_session,
                "UserPromptSubmit",
                &json!({}),
            );
        });
        let started = Instant::now();
        steer_claude_print_turn(&run_id, &session_id, "early steer", None)
            .await
            .unwrap();
        hook.await.unwrap();
        assert!(
            started.elapsed() < crate::console_adapter::STEER_START_GRACE / 2,
            "the steer waited for UserPromptSubmit, not for the grace to run out"
        );
        let queue = crate::claude_channel_control::default_state_root()
            .unwrap()
            .join("sessions")
            .join(format!("{session_id}.steers"));
        let queued: Vec<Value> = std::fs::read_dir(&queue)
            .unwrap()
            .map(|entry| {
                serde_json::from_slice(&std::fs::read(entry.unwrap().path()).unwrap()).unwrap()
            })
            .collect();
        assert_eq!(queued.len(), 1, "{queued:?}");
        assert_eq!(queued[0]["text"], "early steer");
    }

    #[tokio::test]
    async fn console_restart_contract() {
        run_claude_restart_contract().await;
    }

    async fn run_claude_restart_contract() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let first = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            "scenario=restart-live",
            None,
            "user",
            None,
            None,
        )
        .await;
        let first_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&first.run_id)
            .unwrap();
        assert_eq!(first_claim.state, "spawned");
        wait_for_progress_text(&home, &session_id, "output before restart").await;
        wait_for_projected_stdout(&first.run_id, Path::new(&first.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        let process_group_id = first.process_group_id.unwrap();
        assert!(crate::process_group::group_is_alive(process_group_id));

        assert_eq!(
            recover_claude_print_turns("fake-box", None).await.unwrap(),
            1
        );
        assert!(crate::process_group::group_is_alive(process_group_id));
        assert!(
            crate::console_lifecycle::lookup_launch(&first.launch_id).is_some(),
            "the recovered engine must register the live invocation"
        );
        steer_claude_print_turn(&first.run_id, &session_id, "steer after recovery", None)
            .await
            .unwrap();
        let completed = wait_for_terminal(&first.run_id).await;
        assert_eq!(
            completed.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(completed.invocation_state.as_deref(), Some("parked"));
        let events = home.events();
        assert_eq!(
            progress_text_count(&events, &session_id, "output before restart"),
            1,
            "recovery must not replay output already projected by the first engine"
        );
        assert_eq!(
            progress_text_count(
                &events,
                &session_id,
                "received steer after recovery: steer after recovery"
            ),
            1,
            "the recovered engine must keep streaming output from the same provider"
        );

        let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
        let stopped = close_parked_claude_invocation(&completed, invocation, "fake-box")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped.stopped[0].id, "task-1");
        assert_fake_groups_gone(&fake).await;

        let mismatch_session = Uuid::new_v4().to_string();
        let mismatch_thread = Uuid::new_v4().to_string();
        let mismatch = start_fake_turn(
            &home,
            &fake,
            &mismatch_session,
            &mismatch_thread,
            "scenario=restart-live",
            None,
            "user",
            None,
            None,
        )
        .await;
        wait_for_progress_text(&home, &mismatch_session, "output before restart").await;
        wait_for_projected_stdout(&mismatch.run_id, Path::new(&mismatch.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&mismatch.launch_id).await;
        crate::console_lifecycle::unregister(&mismatch.launch_id);
        let claims = crate::turn_claims::default_registry().unwrap();
        let claim = claims.read(&mismatch.run_id).unwrap();
        let pid = claim.pid.unwrap();
        let process_group_id = claim.process_group_id.unwrap();
        claims
            .mark_spawned_invocation(
                &claim.run_id,
                pid,
                process_group_id,
                Some("reused-pid-with-a-different-start-time".to_string()),
                CLAUDE_PRINT_ADAPTER,
                &mismatch.launch_id,
                claim.provider_thread_id.as_deref(),
                claim.stdout_path.as_deref().unwrap(),
                claim.stderr_path.as_deref().unwrap(),
                claim.result.clone().unwrap(),
            )
            .unwrap();
        assert_eq!(
            recover_claude_print_turns("fake-box", None).await.unwrap(),
            0,
            "a reused pid with a different start time must not be adopted"
        );
        assert!(
            crate::process_group::group_is_alive(process_group_id),
            "recovery must not signal a process whose recorded identity mismatches"
        );
        assert!(crate::console_lifecycle::lookup_launch(&mismatch.launch_id).is_none());
        assert!(crate::process_group::shutdown_group(
            process_group_id,
            crate::process_group::DEFAULT_GRACE,
        )
        .await
        .is_gone());
        assert_fake_groups_gone(&fake).await;
    }

    /// 2026-10-07, session ca6e9d23: on `--resume` Claude ran its own orphan
    /// notice and emitted a `result` before consuming the user's queued input.
    /// That result must not end the user turn or close the invocation.
    #[tokio::test]
    async fn a_provider_result_before_the_user_input_is_consumed_does_not_end_the_turn() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let prompt = "scenario=orphan keep pushing forward with tests";
        let run = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            prompt,
            None,
            "user",
            None,
            None,
        )
        .await;
        let claim = wait_for_terminal(&run.run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(
            wait_for_closed_claim(&claim.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("closed")
        );
        let events = home.events();
        let mut run_events = events
            .iter()
            .filter(|event| event["run_id"] == run.run_id && event["kind"] == "progress_signal")
            .collect::<Vec<_>>();
        run_events.sort_by_key(|event| event["payload"]["seq"].as_u64());
        let run_events = run_events
            .into_iter()
            .map(|event| &event["payload"]["event"])
            .collect::<Vec<_>>();
        let replay = run_events
            .iter()
            .position(|event| {
                event["type"] == "user" && event["message"]["content"][0]["text"] == prompt
            })
            .expect("the user input reached Claude");
        let answer = run_events
            .iter()
            .position(|event| {
                event["type"] == "assistant"
                    && event["message"]["content"][0]["text"] == "fake answer"
            })
            .expect("Claude answered the user input inside the user turn");
        assert!(replay < answer);
        assert_eq!(fake.pids().len(), 1);
        assert_fake_groups_gone(&fake).await;
    }

    /// Run one Console turn through the production adapter against `fake`,
    /// returning the terminal claim result and every runtime event it posted.
    async fn run_fake_turn(fake: &FakeClaude) -> (Value, Vec<Value>) {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let previous_config = std::env::var_os("CLAUDE_CONFIG_DIR");
        let provider_home = temp.path().join("claude-home");
        std::fs::create_dir_all(&provider_home).unwrap();
        std::fs::write(
            provider_home.join("settings.json"),
            serde_json::to_vec(&json!({
                "hooks": {"SessionStart": [{"hooks": [{"command": "/x/longhouse-hook.sh"}]}]}
            }))
            .unwrap(),
        )
        .unwrap();
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
            std::env::set_var("CLAUDE_CONFIG_DIR", &provider_home);
        }

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        assert!(matches!(
            registry
                .claim(
                    &run_id,
                    &session_id,
                    &thread_id,
                    Some(&turn_id),
                    None,
                    "claude"
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let summary = start_claude_print_turn(ClaudePrintRunConfig {
            session_id,
            thread_id,
            turn_id: Some(turn_id),
            run_id: run_id.clone(),
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "hello".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            fork_source_file: None,
            model: None,
            effort: None,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let claim = loop {
            let claim = registry.read(&summary.run_id).unwrap();
            if claim.state == "terminal" {
                break claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake Claude turn never settled"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
        let events = std::fs::read_dir(&outbox)
            .map(|entries| {
                entries
                    .filter_map(|entry| std::fs::read(entry.ok()?.path()).ok())
                    .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .collect()
            })
            .unwrap_or_default();
        for (key, previous) in [
            ("LONGHOUSE_HOME", previous_home),
            ("CLAUDE_CONFIG_DIR", previous_config),
        ] {
            match previous {
                Some(value) => unsafe { std::env::set_var(key, value) },
                None => unsafe { std::env::remove_var(key) },
            }
        }
        (claim.result.unwrap_or(Value::Null), events)
    }

    #[tokio::test]
    async fn a_structured_auth_failure_is_typed_and_not_retried() {
        let fake = FakeClaude::new(1000);
        let (result, events) = run_fake_turn(&fake).await;

        assert_eq!(result["terminal_state"], "run_failed");
        let launches = fake.launches();
        assert_eq!(
            launches.len(),
            1,
            "typed auth failures must not be retried: {launches:?}"
        );
        assert!(launches[0].contains("--session-id"), "{launches:?}");
        let terminal = events
            .iter()
            .find(|event| event["kind"] == "terminal_signal")
            .expect("terminal signal posted");
        assert_eq!(
            terminal["payload"]["terminal_reason"],
            "provider_auth_required"
        );
        assert!(!events.iter().any(|event| {
            event
                .pointer("/payload/event/error")
                .and_then(Value::as_str)
                == Some("authentication_failed")
        }));
        assert_fake_groups_gone(&fake).await;
    }

    /// A task Claude reported while parked labels the wake that follows,
    /// unless a turn ran in between: that wake is not the task's.
    #[test]
    fn a_task_reported_before_a_user_turn_does_not_label_a_later_wake() {
        let update = json!({"type": "system", "subtype": "task_updated", "task": {"id": "task-1", "kind": "local_bash", "description": "build"}});
        let mut trigger = WakeTrigger::new("run-1");
        trigger.note(&update, false);
        assert_eq!(trigger.take(), unknown_trigger(), "reported mid-turn");

        trigger.note(&update, true);
        trigger.turn("run-1");
        assert_eq!(trigger.take()["task_ids"][0], "task-1");
        assert_eq!(trigger.take(), unknown_trigger(), "taken once");

        trigger.note(&update, true);
        trigger.turn("run-2");
        assert_eq!(
            trigger.take(),
            unknown_trigger(),
            "a user turn ran in between"
        );
    }

    /// Captured from a Claude 2.1.348 Console run: a ScheduleWakeup firing
    /// starts its turn with this line, before `system/init`. It used to wake
    /// as "unknown"; a user's own send has no `wakeup_source`.
    #[test]
    fn a_scheduled_wakeup_labels_its_wake() {
        let fired = json!({"type":"command_lifecycle","command_uuid":"b317eb2c-f790-4635-b20a-672a620dd96c","state":"started","wakeup_source":"loop_wakeup","scheduled_for":1797455040000u64,"uuid":"77879fd3-8a26-4b1d-99d6-fdd71a0f1bba","session_id":"97ff1245-4959-46b4-b05b-7bc41b47e5c8"});
        let mut trigger = WakeTrigger::new("run-1");
        trigger.note(&fired, true);
        assert_eq!(trigger.take()["kind"], "scheduled");

        let user_send = json!({"type":"command_lifecycle","command_uuid":"e49d25d0","state":"started","session_id":"s"});
        trigger.note(&user_send, true);
        assert_eq!(trigger.take(), unknown_trigger());
        let mut done = fired.clone();
        done["state"] = json!("completed");
        trigger.note(&done, true);
        assert_eq!(trigger.take(), unknown_trigger());
    }

    /// Captured `background_tasks_changed`: the dock times a running command
    /// from `start_time`, not from when Longhouse first saw it.
    #[test]
    fn a_background_task_keeps_its_start_time() {
        let changed = json!({"type":"system","subtype":"background_tasks_changed","tasks":[{"task_id":"bjvmhm6u2","run_id":"0mxqlr46b-1c9a0437","task_type":"local_bash","description":"make ship-watch","start_time":1797454084835u64}]});
        let Some(RegistryUpdate::Snapshot(pending, _)) = registry_update(&changed) else {
            panic!("snapshot");
        };
        assert_eq!(
            pending[0].started_at.as_deref(),
            Some("2026-12-16T20:48:04.835+00:00")
        );
        assert_eq!(
            serde_json::to_value(&pending[0]).unwrap()["started_at"],
            "2026-12-16T20:48:04.835+00:00"
        );
    }

    #[test]
    fn phase_mapping_reads_tool_use_and_tool_results() {
        let tool_call = json!({
            "type": "assistant",
            "message": {"content": [
                {"type": "text", "text": "let me check"},
                {"type": "tool_use", "name": "Bash", "input": {}}
            ]}
        });
        assert_eq!(
            claude_phase_from_event(&tool_call),
            Some(("running", Some("Bash".to_string())))
        );
        let text_only = json!({
            "type": "assistant",
            "message": {"content": [{"type": "text", "text": "answer"}]}
        });
        assert_eq!(claude_phase_from_event(&text_only), None);
        let tool_result = json!({"type": "user", "message": {"content": []}});
        assert_eq!(
            claude_phase_from_event(&tool_result),
            Some(("thinking", None))
        );
        let system = json!({"type": "system", "subtype": "init"});
        assert_eq!(claude_phase_from_event(&system), None);
        // A background subagent's tool call and tool result are not the main
        // loop's phase.
        let mut subagent_call = tool_call.clone();
        subagent_call["parent_tool_use_id"] = json!("toolu_parent");
        assert_eq!(claude_phase_from_event(&subagent_call), None);
        let mut subagent_result = tool_result.clone();
        subagent_result["parent_tool_use_id"] = json!("toolu_parent");
        assert_eq!(claude_phase_from_event(&subagent_result), None);
        let mut main_call = tool_call.clone();
        main_call["parent_tool_use_id"] = Value::Null;
        assert_eq!(
            claude_phase_from_event(&main_call),
            Some(("running", Some("Bash".to_string())))
        );
    }

    #[test]
    fn a_compaction_the_loop_waits_on_reads_as_compacting_until_its_boundary() {
        let compacting = json!({"type": "system", "subtype": "status", "status": "compacting"});
        assert_eq!(
            claude_phase_from_event(&compacting),
            Some(("compacting", None))
        );
        // Claude's status after the compaction is "requesting" or null: not a
        // phase on its own.
        let requesting = json!({"type": "system", "subtype": "status", "status": "requesting"});
        assert_eq!(claude_phase_from_event(&requesting), None);
        let cleared = json!({"type": "system", "subtype": "status", "status": null});
        assert_eq!(claude_phase_from_event(&cleared), None);
        let boundary = json!({
            "type": "system",
            "subtype": "compact_boundary",
            "compact_metadata": {"trigger": "auto", "pre_tokens": 170000}
        });
        assert_eq!(claude_phase_from_event(&boundary), Some(("thinking", None)));
        // A subagent compacting its own context is not the main loop.
        let mut subagent = compacting.clone();
        subagent["parent_tool_use_id"] = json!("toolu_parent");
        assert_eq!(claude_phase_from_event(&subagent), None);
    }
    #[test]
    fn persist_local_phase_survives_locked_sqlite_db_without_stalling() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("agent/longhouse-shipper.db");

        let blocker_conn =
            crate::state::db::open_client_connection(&db_path, Duration::from_millis(500)).unwrap();
        blocker_conn.execute("BEGIN EXCLUSIVE", []).unwrap();

        let sink = ClaudePrintSink {
            run: ConsoleRun {
                provider: &CLAUDE_CONSOLE,
                session_id: "claude-lock-test".to_string(),
                thread_id: "thread-1".to_string(),
                turn_id: None,
                run_id: "run-1".to_string(),
                client_request_id: None,
                launch_id: "launch-1".to_string(),
                process_group_id: None,
                machine_name: "test-box".to_string(),
                local_db_path: Some(db_path),
                runtime_events_outbox_dir: temp.path().join("outbox"),
            },
            provider_thread_id: "p-thread-1".to_string(),
            live: Default::default(),
        };

        let started = std::time::Instant::now();
        sink.persist_local_phase("running", Some("Bash"), Utc::now());
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(1500),
            "persist_local_phase took {:?}, expected < 1500ms even under lock contention",
            elapsed
        );

        blocker_conn.execute("ROLLBACK", []).unwrap();
    }
    #[test]
    fn failed_terminal_handoff_keeps_status_until_durable_and_preserves_invocation() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let successor_run_id = Uuid::new_v4().to_string();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let agent_dir = crate::config::get_agent_dir().unwrap();
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                std::fs::create_dir_all(outbox.parent().unwrap()).unwrap();
                std::fs::write(&outbox, b"outbox path is a file").unwrap();
                let registry = crate::turn_claims::default_registry().unwrap();
                registry
                    .claim(&run_id, &session_id, &thread_id, None, None, "claude")
                    .unwrap();
                let sink = ClaudePrintSink {
                    run: ConsoleRun {
                        provider: &CLAUDE_CONSOLE,
                        session_id: session_id.clone(),
                        thread_id,
                        turn_id: None,
                        run_id: run_id.clone(),
                        client_request_id: None,
                        launch_id: Uuid::new_v4().to_string(),
                        process_group_id: None,
                        machine_name: "test".to_string(),
                        local_db_path: None,
                        runtime_events_outbox_dir: outbox.clone(),
                    },
                    provider_thread_id: Uuid::new_v4().to_string(),
                    live: Default::default(),
                };

                sink.post_phase("thinking", None).await;
                sink.post_terminal_with_lifecycle(
                    "run_completed",
                    Some(0),
                    None,
                    Some("parked"),
                    Some(2),
                    None,
                )
                .await;
                let status_dir = crate::status_slot::status_slot_dir(&agent_dir);
                assert!(crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id && slot.run_id == run_id));
                let claim = registry.read(&run_id).unwrap();
                assert_eq!(claim.state, "terminal");
                assert_eq!(claim.invocation_state.as_deref(), Some("parked"));
                assert_eq!(claim.pending_count, 2);
                let retained_event = claim.terminal_event.clone().expect("retained terminal");
                assert_eq!(retained_event["run_id"], run_id);
                assert_eq!(retained_event["payload"]["invocation"]["pending_count"], 2);
                assert!(!claim.terminal_event_handed_off);
                let reopened =
                    crate::turn_claims::TurnClaimRegistry::new(agent_dir.join("turn-claims"));
                assert_eq!(
                    reopened.pending_terminal_event(&run_id).unwrap(),
                    Some(retained_event.clone())
                );
                assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());

                std::fs::remove_file(&outbox).unwrap();
                assert!(
                    crate::outbox::retry_retained_terminal_event(&reopened, &outbox, &run_id)
                        .unwrap()
                );
                let recovered = reopened.read(&run_id).unwrap();
                assert_eq!(recovered.terminal_event, Some(retained_event.clone()));
                assert!(recovered.terminal_event_handed_off);
                sink.post_terminal_with_lifecycle(
                    "run_completed",
                    Some(0),
                    None,
                    Some("parked"),
                    Some(2),
                    None,
                )
                .await;
                assert_eq!(
                    crate::outbox::collect_runtime_event_outbox(&outbox).len(),
                    1
                );
                assert!(!crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id));

                crate::status_slot::publish_console_phase(
                    "claude",
                    CLAUDE_PRINT_ADAPTER,
                    &session_id,
                    &successor_run_id,
                    &Utc::now().to_rfc3339(),
                    "thinking",
                    None,
                    json!({}),
                );
                sink.post_terminal_with_lifecycle(
                    "run_completed",
                    Some(0),
                    None,
                    Some("parked"),
                    Some(2),
                    None,
                )
                .await;
                assert!(crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id && slot.run_id == successor_run_id));
            });
        });
    }

    #[test]
    fn claude_console_stream_json_background_tasks_preserve_kind_progress_and_retire() {
        assert_eq!(normalize_task_kind("local_agent"), "subagent");
        assert_eq!(normalize_task_kind("remote_agent"), "subagent");
        assert_eq!(normalize_task_kind("local_bash"), "shell");
        assert_eq!(normalize_task_kind("in_process_teammate"), "teammate");

        // Foreground bash inside a subagent records a foreground ID rather than entering pending work.
        let fg_bash = json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "bfg123",
            "owned_by_subagent": true,
            "is_backgrounded": false,
            "parent_task_id": "a0f81ee611cd93c2f",
            "task_type": "local_bash",
            "description": "Read repo status"
        });
        assert!(matches!(
            registry_update(&fg_bash),
            Some(RegistryUpdate::ForegroundStarted(ref id)) if id == "bfg123"
        ));

        // Promoting a foreground task to background via task_updated enters pending tracking.
        let promoted = json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": "bfg123",
            "task_type": "local_bash",
            "patch": {"is_backgrounded": true}
        });
        let Some(RegistryUpdate::Item {
            item: promoted_item,
            pending: promoted_pending,
            ..
        }) = registry_update(&promoted)
        else {
            panic!("expected Item update when task_updated sets is_backgrounded=true");
        };
        assert!(promoted_pending);
        assert_eq!(promoted_item.id, "bfg123");
        assert_eq!(promoted_item.kind, "shell");

        // DelegationSyncState: dirty trailing progress flushes after throttle, keepalive fires while pending,
        // and foreground task IDs are suppressed on completion.
        let mut sync = DelegationSyncState::default();
        let t0 = Instant::now();
        sync.mark_posted(t0);
        sync.progress_dirty = true;
        assert!(!sync.should_flush(t0 + Duration::from_millis(500), 1));
        assert!(sync.should_flush(t0 + TASK_PROGRESS_POST_INTERVAL, 1));
        sync.mark_posted(t0 + TASK_PROGRESS_POST_INTERVAL);
        assert!(!sync.should_flush(
            t0 + TASK_PROGRESS_POST_INTERVAL + Duration::from_secs(60),
            1
        ));
        assert!(sync.should_flush(
            t0 + TASK_PROGRESS_POST_INTERVAL + DELEGATION_KEEPALIVE_INTERVAL,
            1
        ));
        assert!(!sync.should_flush(
            t0 + TASK_PROGRESS_POST_INTERVAL + DELEGATION_KEEPALIVE_INTERVAL,
            0
        ));
        sync.record_foreground("bfg123".to_string());
        assert!(sync.take_foreground("bfg123"));
        assert!(!sync.take_foreground("bfg123"));

        // Depth-1 background local_agent carries tool_use_id, subagent_type, spawn_depth.
        let started = json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "a0f81ee611cd93c2f",
            "tool_use_id": "toolu_01EvUGLSn8UJQGTCuWUoBzWt",
            "description": "Security review",
            "subagent_type": "general-purpose",
            "is_backgrounded": true,
            "spawn_depth": 1,
            "task_type": "local_agent"
        });
        let Some(RegistryUpdate::Item { item, pending, .. }) = registry_update(&started) else {
            panic!("expected Item update for task_started");
        };
        assert!(pending);
        assert_eq!(item.kind, "subagent");
        assert_eq!(
            item.parent_tool_call_id.as_deref(),
            Some("toolu_01EvUGLSn8UJQGTCuWUoBzWt")
        );
        assert_eq!(item.agent_type.as_deref(), Some("general-purpose"));
        assert_eq!(item.spawn_depth, Some(1));

        // Depth-2 agent carries parent_task_id and spawn_depth=2.
        let nested = json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "af23443369ab8198b",
            "tool_use_id": "toolu_0157mrLtZcm4KmSyizPx2E7r",
            "description": "Secrets scan",
            "subagent_type": "general-purpose",
            "is_backgrounded": true,
            "spawn_depth": 2,
            "parent_task_id": "a0f81ee611cd93c2f",
            "task_type": "local_agent"
        });
        let Some(RegistryUpdate::Item {
            item: nested_item, ..
        }) = registry_update(&nested)
        else {
            panic!("expected Item update for nested task_started");
        };
        assert_eq!(nested_item.kind, "subagent");
        assert_eq!(
            nested_item.parent_agent_id.as_deref(),
            Some("a0f81ee611cd93c2f")
        );
        assert_eq!(nested_item.spawn_depth, Some(2));

        // task_progress maps into Progress with tokens, tool_count, current_tool, last_intent.
        let progress_ev = json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": "a0f81ee611cd93c2f",
            "tool_use_id": "toolu_01EvUGLSn8UJQGTCuWUoBzWt",
            "description": "Reading SECURITY.md",
            "subagent_type": "general-purpose",
            "last_tool_name": "Read",
            "usage": {"total_tokens": 31624, "tool_uses": 3, "duration_ms": 5746}
        });
        let Some(RegistryUpdate::Progress {
            id,
            parent_tool_call_id,
            progress,
            ..
        }) = registry_update(&progress_ev)
        else {
            panic!("expected Progress update for task_progress");
        };
        assert_eq!(id, "a0f81ee611cd93c2f");
        assert_eq!(
            parent_tool_call_id.as_deref(),
            Some("toolu_01EvUGLSn8UJQGTCuWUoBzWt")
        );
        assert_eq!(progress["last_intent"], "Reading SECURITY.md");
        assert_eq!(progress["current_tool"], "Read");
        assert_eq!(progress["tokens"], 31624);
        assert_eq!(progress["tool_count"], 3);
        assert_eq!(progress["duration_ms"], 5746);

        // task_updated reads patch.status == "completed" instead of defaulting to "running".
        let updated_done = json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": "af23443369ab8198b",
            "patch": {"status": "completed", "end_time": 1796686751568_u64}
        });
        let Some(RegistryUpdate::Item {
            item: done_item,
            pending: done_pending,
            only_if_tracked,
        }) = registry_update(&updated_done)
        else {
            panic!("expected Item update for task_updated");
        };
        assert!(!done_pending);
        assert!(only_if_tracked);
        assert_eq!(done_item.status, "completed");

        // background_tasks_changed preserves tool_use_id, spawn_depth, and native_progress across replacement.
        let mut fresh_from_bg = pending_item(
            &json!({
                "task_id": "a0f81ee611cd93c2f",
                "task_type": "local_agent",
                "subagent_type": "general-purpose",
                "description": "Security review"
            }),
            None,
        )
        .unwrap();
        let mut prior = item.clone();
        prior.native_progress = Some(progress);
        fresh_from_bg.merge_from(&prior);
        assert_eq!(fresh_from_bg.kind, "subagent");
        assert_eq!(
            fresh_from_bg.parent_tool_call_id.as_deref(),
            Some("toolu_01EvUGLSn8UJQGTCuWUoBzWt")
        );
        assert_eq!(fresh_from_bg.spawn_depth, Some(1));
        assert_eq!(
            fresh_from_bg.native_progress.as_ref().unwrap()["last_intent"],
            "Reading SECURITY.md"
        );
    }

    #[tokio::test]
    async fn recovery_restores_missing_hook_owner_and_clears_stale_unmanaged_binding() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let db_path = home.root.path().join("agent.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let first = start_fake_turn(
            &home,
            &fake,
            &session_id,
            &thread_id,
            "scenario=park",
            None,
            "user",
            None,
            None,
        )
        .await;
        let first_claim = wait_for_terminal(&first.run_id).await;
        assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
        let pid = first.pid.unwrap();
        let owner_file = home
            .root
            .path()
            .join("longhouse/managed-local/conversation-locks/owners/claude")
            .join(format!("{pid}.json"));
        assert!(owner_file.is_file());

        // Simulate an older engine shutting down without handoff (deleting the
        // owner file) and a hook polluting unmanaged_process_binding_state.
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        let _ = std::fs::remove_file(&owner_file);
        assert!(!owner_file.exists());
        let fact = match crate::process_identity::inspect_process_fact(pid) {
            crate::process_identity::ProcessFactLookup::Present(fact) => fact,
            other => panic!("expected live fake claude process fact, got {other:?}"),
        };
        crate::state::unmanaged_process_binding::UnmanagedProcessBindingStore::new(&conn)
            .record(
                &crate::state::unmanaged_process_binding::UnmanagedProcessBindingSignal {
                    provider: "claude".into(),
                    provider_session_id: first.provider_thread_id.clone(),
                    source_path: None,
                    pid,
                    process_start_time: fact.start_time.unwrap_or_else(Utc::now),
                    process_start_time_key: fact.lstart,
                    cwd: None,
                    observed_at: Utc::now(),
                },
            )
            .unwrap();

        assert_eq!(
            recover_claude_print_turns("fake-box", Some(db_path.clone()))
                .await
                .unwrap(),
            1
        );
        assert!(
            owner_file.is_file(),
            "recovery must re-publish a missing owner file"
        );
        assert!(
            crate::state::unmanaged_process_binding::UnmanagedProcessBindingStore::new(&conn)
                .load_all()
                .unwrap()
                .is_empty(),
            "recovery must clear any stale unmanaged binding for the adopted Console PID"
        );
        // Another launcher must be refused while the recovered invocation holds the lock.
        assert!(crate::conversation_lock::ConversationLock::acquire(
            &home.root.path().join("longhouse"),
            "claude",
            &Uuid::new_v4().to_string(),
            Some(&first.provider_thread_id),
        )
        .is_err());

        let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
        let _ = close_parked_claude_invocation(&first_claim, invocation, "fake-box")
            .await
            .unwrap();
        assert_fake_groups_gone(&fake).await;
        assert!(!owner_file.exists());
    }

    #[tokio::test]
    async fn parked_follow_up_switches_model_and_effort_via_control_request() {
        let home = FakeHome::new();
        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run1 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run1, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let first = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run1.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "scenario=park".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            fork_source_file: None,
            model: Some("claude-opus-5-6".to_string()),
            effort: Some("high".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(
            wait_for_terminal(&first.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );

        // Turn 2: switch both model and effort while parked.
        let run2 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run2, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let second = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run2.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "keep-parked switch".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-sonnet-5-6".to_string()),
            effort: Some("medium".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(second.pid, first.pid);
        let run_dir = Path::new(&first.stdout_path).parent().unwrap();
        let applied = AppliedSettings::load_or_fallback(run_dir, AppliedSettings::default);
        assert_eq!(
            applied.model,
            AppliedSetting::Known(Some("claude-sonnet-5-6".to_string()))
        );
        assert_eq!(
            applied.effort,
            AppliedSetting::Known(Some("medium".to_string()))
        );
        assert_eq!(
            wait_for_terminal(&second.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );
        let controls = fake.control_requests();
        assert_eq!(controls.len(), 2);
        assert_eq!(controls[0]["request"]["subtype"], "set_model");
        assert_eq!(controls[0]["request"]["model"], "claude-sonnet-5-6");
        assert_eq!(controls[1]["request"]["subtype"], "apply_flag_settings");
        assert_eq!(controls[1]["request"]["settings"]["effortLevel"], "medium");

        // Turn 3: rejected model switch fails explicitly and leaves the process parked.
        let run3 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run3, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let rejected = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run3.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "should not send".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("reject-this-model".to_string()),
            effort: Some("medium".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap_err();
        assert!(rejected.to_string().contains("model refused"));

        // Turn 3b: model switch accepted (`claude-haiku-5-6`) followed by
        // effort rejection (`low`). Applied model state must reflect
        // `claude-haiku-5-6` immediately so returning to `claude-sonnet-5-6` on
        // the next turn STILL sends `set_model` rather than silently running on
        // Haiku.
        let run3b = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run3b, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let effort_rejected = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run3b.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "should not send".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-haiku-5-6".to_string()),
            effort: Some("low".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap_err();
        assert!(effort_rejected.to_string().contains("effort refused"));

        // Turn 3c: switch back to `claude-sonnet-5-6` with `medium` effort
        // (keeping parked), proving `set_model` is sent even though the last
        // persisted claim still had `claude-sonnet-5-6`.
        let before_back = fake.control_requests().len();
        let run3c = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run3c, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let switched_back = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run3c.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "keep-parked back".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-sonnet-5-6".to_string()),
            effort: Some("medium".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(switched_back.pid, first.pid);
        assert_eq!(
            fake.control_requests().len(),
            before_back + 1,
            "returning to the previous model after a partial model+effort failure must re-send set_model"
        );
        assert_eq!(
            fake.control_requests().last().unwrap()["request"]["model"],
            "claude-sonnet-5-6"
        );
        assert_eq!(
            wait_for_terminal(&switched_back.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );

        // Turn 3d: a parked `/compact` slash command whose only replay row
        // carries `local_command_run: {"command": "compact"}` must still be
        // acknowledged and settle cleanly (regression for overbroad filtering).
        let run3d = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run3d, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let compacted = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run3d.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "/compact".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-sonnet-5-6".to_string()),
            effort: Some("medium".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(compacted.pid, first.pid);
        assert_eq!(
            wait_for_terminal(&compacted.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );

        // Simulate a graceful restart and verify model switching works through
        // the recovered monitor as well.
        crate::console_lifecycle::handoff_locks_for_daemon_restart();
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        assert_eq!(
            recover_claude_print_turns("fake-box", None).await.unwrap(),
            1
        );

        // Turn 4: switch model through the recovered monitor, then finish cleanly.
        let before_recovered_switch = fake.control_requests().len();
        let run4 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run4, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let fourth = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run4.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "finish now".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-opus-5-6".to_string()),
            effort: Some("medium".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(fourth.pid, first.pid);
        assert_eq!(fake.control_requests().len(), before_recovered_switch + 1);
        assert_eq!(
            fake.control_requests().last().unwrap()["request"]["model"],
            "claude-opus-5-6"
        );
        let final_claim = wait_for_terminal(&fourth.run_id).await;
        assert_eq!(
            wait_for_closed_claim(&final_claim.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("closed")
        );
        let events = home.events();
        assert!(
            !events
                .iter()
                .any(|event| event["payload"]["event"]["type"] == "control_response"),
            "internal control_response frames must not be published as transcript stream events"
        );
        assert!(
            !events.iter().any(|event| {
                event["payload"]["event"]
                    .get("local_command_run")
                    .and_then(|v| v.get("command"))
                    .and_then(Value::as_str)
                    == Some("model")
            }),
            "synthetic set_model local_command_run replay rows must not leak into transcript stream events"
        );
        assert!(!is_replayed_user_input(&json!({
            "type": "user",
            "isReplay": true,
            "message": {"role": "user", "content": "<local-command-stdout>Set model to claude-sonnet-5-6</local-command-stdout>"},
            "local_command_run": {"command": "model"}
        })));
        assert!(is_replayed_user_input(&json!({
            "type": "user",
            "isReplay": true,
            "message": {"role": "user", "content": "<local-command-stdout>Compacted</local-command-stdout>"},
            "local_command_run": {"command": "compact"}
        })));
        assert!(is_replayed_user_input(&json!({
            "type": "assistant",
            "local_command_run": {"command": "model", "args": "claude-opus-4-5", "form": "note"}
        })));
        assert_fake_groups_gone(&fake).await;
    }

    #[tokio::test]
    async fn parked_claude_reset_to_default_honors_settings_json_and_durable_unknown_survives_restart(
    ) {
        let home = FakeHome::new();
        let settings_path = home.root.path().join("claude-home/settings.json");
        let mut settings: Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        settings["model"] = json!("claude-haiku-4-5");
        settings["effortLevel"] = json!("medium");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .unwrap();

        let fake = FakeClaude::new(0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run1 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run1, &session_id, &thread_id, None, None, "claude")
            .unwrap();

        let first = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run1.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "scenario=park".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: None,
            fork_source_file: None,
            model: Some("claude-opus-5-6".to_string()),
            effort: Some("high".to_string()),
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(
            wait_for_terminal(&first.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );

        // Turn 2: reset both model and effort to Default (`None`). Must honor
        // `settings.json` (`claude-haiku-4-5` + `low`), NOT built-in `"default"` / `null`.
        let run2 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run2, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let second = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run2.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "keep-parked reset".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: None,
            effort: None,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(second.pid, first.pid);
        let reqs = fake.control_requests();
        assert_eq!(
            reqs.len(),
            2,
            "expected set_model + apply_flag_settings: {reqs:?}"
        );
        assert_eq!(reqs[0]["request"]["subtype"], "set_model");
        assert_eq!(reqs[0]["request"]["model"], "claude-haiku-4-5");
        assert_eq!(reqs[1]["request"]["subtype"], "apply_flag_settings");
        assert_eq!(reqs[1]["request"]["settings"]["effortLevel"], "medium");
        assert_eq!(
            wait_for_terminal(&second.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("parked")
        );

        // Simulate an uncertain mid-switch crash (`Unknown` persisted in
        // `applied-settings.json`) followed by daemon restart: returning to
        // original launch model `claude-opus-5-6` MUST still send `set_model`.
        let run_dir = Path::new(&first.stdout_path).parent().unwrap();
        let mut uncertain = AppliedSettings::load_or_fallback(run_dir, AppliedSettings::default);
        uncertain.model = AppliedSetting::Unknown;
        uncertain.save(run_dir).unwrap();

        crate::console_lifecycle::handoff_locks_for_daemon_restart();
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        assert_eq!(
            recover_claude_print_turns("fake-box", None).await.unwrap(),
            1
        );

        let before = fake.control_requests().len();
        let run3 = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run3, &session_id, &thread_id, None, None, "claude")
            .unwrap();
        let third = start_claude_print_turn(ClaudePrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run3.clone(),
            client_request_id: None,
            cwd: home.root.path().to_path_buf(),
            claude_bin: fake.bin.to_string_lossy().to_string(),
            prompt: "finish now".to_string(),
            image_paths: Vec::new(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            fork_source_file: None,
            model: Some("claude-opus-5-6".to_string()),
            effort: None,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "fake-box".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        assert_eq!(third.pid, first.pid);
        assert_eq!(fake.control_requests().len(), before + 1);
        assert_eq!(
            fake.control_requests().last().unwrap()["request"]["model"],
            "claude-opus-5-6"
        );
        let final_claim = wait_for_terminal(&third.run_id).await;
        assert_eq!(
            wait_for_closed_claim(&final_claim.run_id)
                .await
                .invocation_state
                .as_deref(),
            Some("closed")
        );
        assert_fake_groups_gone(&fake).await;
    }
}
