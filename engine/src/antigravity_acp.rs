//! Antigravity Console turns over `agy acp` (Agent Client Protocol, JSON-RPC
//! over stdio).
//!
//! One `agy acp` process per Console turn, so Console stays turn-scoped. The engine drives the protocol the
//! way Pi and OMP Console are driven over RPC: the provider reads its commands
//! from a FIFO in the run directory that it opens read-write itself (it never
//! sees EOF, so the turn survives a Machine Agent restart), and its stdout goes
//! to a file the live and recovered monitors tail.
//!
//! Handshake (`initialize`, `session/new` or `session/resume`, optional
//! `session/set_model`, first `session/prompt`) runs inside
//! [`start_antigravity_acp_turn`], so the native identity is known, bound and
//! recorded before the launch returns. During the turn a steer is a second
//! `session/prompt`, Stop is `session/cancel`, images are native `image`
//! prompt parts.
//!
//! Why ACP and not `agy --print` plus a hook-inbox steer (both were proven
//! to work): over ACP, steer, Stop and images are protocol calls, as with
//! Codex app-server and Pi/OMP RPC, and do not depend on a hook firing. The
//! trade is that Console passes `--dangerously-skip-permissions`: without it
//! headless agy auto-denies tools instead of pausing, so a Console turn could
//! never use one. Helm passes through exactly what the user typed. Answering
//! agy's `ask_question` and permission prompts is out of scope because
//! Console runs in bypass.
//!
//! Upstream facts the adapter relies on (agy 1.5.9, probed 2026-11-14):
//! resume needs the full conversation id (a short prefix silently starts a new
//! conversation); a backgrounded call stays `in_progress` until the command
//! ends and nothing marks when it went to the background (see `OpenCall`);
//! turn duration, recap and title are not in the transcript, only on the print
//! result, the ACP stream, `session_info_update` and `session/list`; agy has no
//! fork command, no cancel or image frame on stream-json stdin and no
//! login/status subcommand. A tool's child process outlives a killed process
//! group unless the group is reaped. Against an HTTP 429 endpoint agy retries
//! the model call (5 attempts in 40 s), writes one `ERROR_MESSAGE` per attempt,
//! then ends `ERROR`; a scripted model that always answers with a tool call
//! makes agy loop past 1000 steps, which is a script hazard, not a bug here.
//!
//! Two upstream quirks shape turn-end detection (observed on agy 1.5.9):
//!
//! * a model or quota error arrives as an ordinary `agent_message_chunk`
//!   (`"\n⚠ agent executor error: ..."`; on 1.5.6 a request the vendor refused
//!   outright says only `"\n⚠ Agent execution terminated due to error.\n"`)
//!   and a `stopReason: end_turn` result with no `usage`; it is a failed turn,
//!   never a completion. The vendor's own words are then read from agy's
//!   conversation database (`antigravity_step_errors`);
//! * a second `session/prompt` sent while the first is running makes the first
//!   prompt's RPC return `end_turn` at once while the turn continues, so a
//!   turn ends when every prompt issued has a reply, not when the first does.
//!   Issued prompt ids are appended to a sidecar file in the run directory
//!   before they are written to the FIFO, which is how a steer sent from another
//!   call path and a monitor recovered after an engine restart agree.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;

use crate::console_adapter::{claim_process_liveness, stderr_tail, ClaimLiveness};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use uuid::Uuid;

pub const ANTIGRAVITY_ACP_ADAPTER: &str = "antigravity_acp";
pub const DEFAULT_ANTIGRAVITY_BIN: &str = "agy";

/// Prompts issued to the provider, one JSON object per line (`{"id", "kind"}`).
const PROMPTS_SIDECAR: &str = "acp-prompts.jsonl";
/// Present once a monitor has decided the turn is over; a steer arriving after
/// it is refused instead of being written to a process about to be killed.
const CLOSING_MARKER: &str = "acp-closing";
/// The ids of agy's `elicitation/create` requests Longhouse has answered, one
/// JSON line each, written under the prompt-sidecar lock so a question is
/// answered at most once.
const ANSWERS_SIDECAR: &str = "acp-answers.jsonl";
/// How agy asks its `ask_question` tool once the client declares
/// `elicitation.form`.
const ELICITATION_METHOD: &str = "elicitation/create";
/// Matches `REPLY_TRANSPORT_CONSOLE_PUSH` in the server's pause requests: the
/// answer is pushed to the Console turn's Machine Agent, which writes it to the
/// provider's stdin.
const REPLY_TRANSPORT_CONSOLE_PUSH: &str = "console_push";
const ELICITATION_KEY_PREFIX: &str = "antigravity-acp";

const INITIALIZE_ID: i64 = 1;
const SESSION_ID_REQUEST: i64 = 2;
const SET_MODEL_ID: i64 = 3;
const FIRST_PROMPT_ID: i64 = 4;
const CLOSE_ID: i64 = 5;

/// How long the provider gets to answer one handshake request. Measured on agy
/// 1.5.9: `initialize` 0.05 s, `session/new` 0.04 s, `session/set_model`
/// instant (acp1a trace). 30 s is over two orders of magnitude of headroom.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(30);

/// How long a `session/cancel` may take to resolve the running prompt before
/// the process group is killed. ACP cancel is cooperative: agy must abort the
/// in-flight model stream, and a tool call runs in the background after
/// `WaitMsBeforeAsync` (5 s in the traces), so a healthy cancel resolves within
/// one model round trip (about 1 to 4 s observed). 5 s covers the slowest of
/// those plus one tick; past it the turn is disposable (the process is
/// turn-scoped and the transcript is written per step), so it is killed rather
/// than left running after the user pressed Stop.
const CANCEL_GRACE: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(5)
};

/// How long the best-effort `session/close` gets before the group is killed.
const CLOSE_DEADLINE: Duration = Duration::from_secs(2);

/// How long a completed turn waits for agy's transcript file to appear. The
/// transcript is flushed per step, so it is normally there before the final
/// reply; this only covers filesystem lag.
const TRANSCRIPT_WAIT: Duration = Duration::from_secs(3);

/// Markers agy puts at the start of an error it reports as agent text: the
/// error itself (1.5.9), or only that the turn ended on one (1.5.6, a request
/// the vendor refused outright).
const EXECUTOR_ERROR_MARKERS: [&str; 2] = [
    "\u{26a0} agent executor error",
    "\u{26a0} Agent execution terminated due to error",
];

#[derive(Clone, Debug)]
pub struct AntigravityAcpRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub antigravity_bin: String,
    pub prompt: String,
    /// Staged image files, sent as native ACP `image` prompt parts.
    pub image_paths: Vec<PathBuf>,
    pub model: Option<String>,
    /// Continue an existing agy conversation (full id) instead of starting one.
    pub conversation_id: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct AntigravityAcpRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: Option<String>,
    pub launch_id: String,
    pub pid: u32,
    pub process_group_id: i32,
    pub stdout_path: String,
    pub stderr_path: String,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct AntigravityAcpSink {
    run: ConsoleRun,
    stdout_path: PathBuf,
}

static ANTIGRAVITY_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "antigravity",
    adapter: ANTIGRAVITY_ACP_ADAPTER,
    tag: "antigravity-acp",
    lifetime: "one_shot",
};

impl std::ops::Deref for AntigravityAcpSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for AntigravityAcpSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

/// The provider argv for one Console turn: `agy acp` plus the Console
/// permission flags. Model and thought level are protocol calls
/// (`session/set_model`), not flags.
pub fn console_turn_argv() -> Vec<String> {
    std::iter::once("acp".to_string())
        .chain(crate::console_permission::console_argv("antigravity"))
        .collect()
}

fn run_dir_of(stdout_path: &Path) -> PathBuf {
    stdout_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn fifo_of(stdout_path: &Path) -> PathBuf {
    stdout_path.with_file_name(crate::console_rpc::RPC_STDIN)
}

pub async fn start_antigravity_acp_turn(
    config: AntigravityAcpRunConfig,
) -> Result<AntigravityAcpRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    // Hold an active monitor lease across the entire launch window (lock wait,
    // staging, spawn, handshake) so a concurrent periodic recovery pass never
    // mistakes an in-flight launch for an orphaned unrecorded spawn.
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    if crate::turn_claims::default_registry()?
        .peek(&config.run_id)?
        .is_some_and(|claim| claim.state == "terminal")
    {
        anyhow::bail!(
            "Antigravity Console turn {} was already settled before launch",
            config.run_id
        );
    }
    // The conversation id must be the full UUID: agy silently starts a new
    // conversation when given a prefix.
    let resume_id = normalized_optional(&config.conversation_id);
    if let Some(id) = resume_id.as_deref() {
        validate_uuid(id, "conversation_id")?;
    }
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "antigravity",
            &config.session_id,
            resume_id.as_deref(),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;

    let run_dir = crate::config::get_agent_dir()?
        .join("antigravity-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let stdout_path = run_dir.join("stdout.log");
    let stderr_path = run_dir.join("stderr.log");
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;
    // Ownership is recorded as a local claim, so the launch no longer needs the
    // archive database to open first, and a resumed conversation's transcript
    // is fenced before agy can touch it.
    if let Some(id) = resume_id.as_deref() {
        persist_transcript_binding(
            &conversation_transcript_path(&antigravity_brain_root().context("HOME is unset")?, id),
            &config.session_id,
            id,
        )?;
        crate::turn_claims::default_registry()?.mark_provider_binding(&config.run_id, id, None)?;
    }

    let fifo = fifo_of(&stdout_path);
    crate::console_rpc::create_fifo(&fifo)?;
    let args = console_turn_argv();
    let argv = std::iter::once(config.antigravity_bin.clone())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();

    let launch_id = Uuid::new_v4().to_string();
    crate::console_sink::post_console_turn_start(
        &ANTIGRAVITY_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.antigravity_bin);
    command
        .args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    ManagedIdentity::new(ManagedProvider::Antigravity)
        .apply(&mut command, &[("LONGHOUSE_ANTIGRAVITY_ACP_MODE", "1")]);
    let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, move || {
        // SAFETY: runs in the forked child before exec; open/dup2/close only.
        unsafe { crate::console_rpc::adopt_fifo_as_stdin(&fifo_c) }
    });
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(error).with_context(|| format!("spawning `{}` acp", config.antigravity_bin))
        }
    };
    let Some(pid) = child.id() else {
        let _ = child.kill().await;
        anyhow::bail!("agy acp returned no pid");
    };
    let process_group_id =
        i32::try_from(pid).context("Antigravity pid exceeds process-group range")?;
    let sink = AntigravityAcpSink {
        run: ConsoleRun {
            provider: &ANTIGRAVITY_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.clone(),
            process_group_id: Some(process_group_id),
            machine_name: config.machine_name.clone(),
            local_db_path: config.local_db_path.clone(),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        stdout_path: stdout_path.clone(),
    };
    let result = json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "antigravity",
        "transport": ANTIGRAVITY_ACP_ADAPTER,
        // The ACP model is chosen by `session/set_model`, not argv, so the claim records it
        // (the factory's Console lifecycle checks the selected model here).
        "model": config.model,
        "provider_thread_id": resume_id,
        "launch_id": launch_id,
        "pid": pid,
        "process_group_id": process_group_id,
        "stdout_path": stdout_path,
        "stderr_path": stderr_path,
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": argv,
    });
    if let Err(error) = conversation_lock
        .publish_owner(&config.run_id, pid)
        .and_then(|_| {
            crate::turn_claims::default_registry()?.mark_spawned_invocation(
                &config.run_id,
                pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                ANTIGRAVITY_ACP_ADAPTER,
                &launch_id,
                resume_id.as_deref(),
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                result,
            )
        })
    {
        if !abandon_turn(&mut child, Some(process_group_id), &fifo).await {
            conversation_lock.handoff_for_restart();
        }
        return Err(error).context("persisting Antigravity Console spawn identity");
    }

    let session_id = match handshake(&config, &stdout_path, resume_id.as_deref()).await {
        Ok(session_id) => session_id,
        Err(error) => {
            if !abandon_turn(&mut child, Some(process_group_id), &fifo).await {
                conversation_lock.handoff_for_restart();
            }
            let tail = stderr_tail(&stderr_path)
                .map(|tail| format!(": {tail}"))
                .unwrap_or_default();
            return Err(error.context(format!("agy acp handshake failed{tail}")));
        }
    };
    if let Err(error) = conversation_lock.bind_native(&session_id) {
        if !abandon_turn(&mut child, Some(process_group_id), &fifo).await {
            conversation_lock.handoff_for_restart();
        }
        return Err(error);
    }
    sink.bind_session(&session_id, false).await;

    let monitor_stderr = stderr_path.clone();
    #[cfg(test)]
    let monitor_launch_id = launch_id.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let monitor_task = tokio::spawn(async move {
        let mut conversation_lock = Some(conversation_lock);
        monitor_acp_turn(
            MonitorProcess::Live(&mut child),
            &monitor_stderr,
            sink,
            false,
            &mut conversation_lock,
        )
        .await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(AntigravityAcpRunSummary {
        session_id: config.session_id,
        thread_id: config.thread_id,
        run_id: config.run_id,
        provider_thread_id: Some(session_id),
        launch_id,
        pid,
        process_group_id,
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        argv,
    })
}

/// A launch that failed before its monitor existed: leave nothing running.
/// Returns `true` if the process group is proven gone.
#[must_use]
async fn abandon_turn(child: &mut Child, process_group_id: Option<i32>, fifo: &Path) -> bool {
    let gone = cleanup_process_group(process_group_id).await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = std::fs::remove_file(fifo);
    gone
}

fn rpc_request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn rpc_notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

/// The JSON-RPC response with `id` in the provider's stdout, if it has come.
fn find_rpc_response(stdout_path: &Path, id: i64) -> Option<Value> {
    let raw = std::fs::read(stdout_path).ok()?;
    raw.split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find(|frame| {
            frame.get("id").and_then(Value::as_i64) == Some(id)
                && frame.get("method").is_none()
                && (frame.get("result").is_some() || frame.get("error").is_some())
        })
}

fn rpc_error_text(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string())
}

/// Write one request and wait for its response in stdout.
async fn rpc_call(
    fifo: &Path,
    stdout_path: &Path,
    id: i64,
    method: &str,
    params: Value,
    deadline: Duration,
) -> Result<Value> {
    crate::console_rpc::write_command(fifo, &rpc_request(id, method, params)).await?;
    let until = tokio::time::Instant::now() + deadline;
    loop {
        if let Some(frame) = find_rpc_response(stdout_path, id) {
            if let Some(error) = frame.get("error") {
                anyhow::bail!("{method} failed: {}", rpc_error_text(error));
            }
            return Ok(frame.get("result").cloned().unwrap_or(Value::Null));
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < until,
            "{method} was not answered within {}s",
            deadline.as_secs()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The ACP `prompt` content blocks: the text, then one native `image` block per
/// staged file.
fn prompt_blocks(text: &str, image_paths: &[PathBuf]) -> Result<Vec<Value>> {
    let mut blocks = vec![json!({"type": "text", "text": text})];
    blocks.extend(crate::console_rpc::image_entries(image_paths)?);
    Ok(blocks)
}

/// `initialize`, then `session/new` (or `session/resume` of the full id),
/// `session/set_model` when a model was chosen, then the first `session/prompt`.
/// Returns the native session id, already confirmed by the provider.
async fn handshake(
    config: &AntigravityAcpRunConfig,
    stdout_path: &Path,
    resume_id: Option<&str>,
) -> Result<String> {
    let fifo = fifo_of(stdout_path);
    let cwd = config.cwd.to_string_lossy().to_string();
    rpc_call(
        &fifo,
        stdout_path,
        INITIALIZE_ID,
        "initialize",
        json!({
            "protocolVersion": 1,
            // `elicitation.form` makes agy ask its `ask_question` tool as an
            // `elicitation/create` request Longhouse holds and answers; without it
            // agy cancels the tool and prints the question as chat text that
            // never reaches its transcript.
            "clientCapabilities": {
                "fs": {"readTextFile": false, "writeTextFile": false},
                "terminal": false,
                "elicitation": {"form": {}},
            },
        }),
        HANDSHAKE_DEADLINE,
    )
    .await?;
    // agy scopes client system instructions to the ACP connection. Reapply the
    // same append on resume so it never becomes part of a user's prompt.
    let mut params = json!({
        "cwd": cwd,
        "mcpServers": [],
        "_meta": {"antigravity": {"systemPrompt": {"append": crate::session_note::text()}}},
    });
    let method = if let Some(id) = resume_id {
        params["sessionId"] = json!(id);
        "session/resume"
    } else {
        "session/new"
    };
    let session = rpc_call(
        &fifo,
        stdout_path,
        SESSION_ID_REQUEST,
        method,
        params,
        HANDSHAKE_DEADLINE,
    )
    .await?;
    let session_id = session
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| resume_id.map(str::to_string))
        .context("the session response carries no sessionId")?;
    validate_uuid(&session_id, "Antigravity session id")?;
    #[cfg(not(test))]
    crate::provider_models::record_antigravity_acp_models(&session);
    if let Some(expected) = resume_id {
        anyhow::ensure!(
            expected == session_id,
            "agy resumed conversation {session_id} instead of the requested {expected}"
        );
    }
    if let Some(model) = normalized_optional(&config.model) {
        rpc_call(
            &fifo,
            stdout_path,
            SET_MODEL_ID,
            "session/set_model",
            json!({"sessionId": session_id, "modelId": model}),
            HANDSHAKE_DEADLINE,
        )
        .await?;
    }
    let prompt = prompt_blocks(&config.prompt, &config.image_paths)?;
    record_prompt(&run_dir_of(stdout_path), FIRST_PROMPT_ID, "prompt")?;
    crate::turn_claims::default_registry()
        .context("opening turn-claim registry before Antigravity session/prompt")?
        .record_prompt_write_intended(&config.run_id)
        .context("persisting Antigravity pre-write delivery fence")?;
    crate::console_rpc::write_command(
        &fifo,
        &rpc_request(
            FIRST_PROMPT_ID,
            "session/prompt",
            json!({"sessionId": session_id, "prompt": prompt}),
        ),
    )
    .await?;
    let _ = crate::turn_claims::default_registry()
        .and_then(|registry| registry.record_prompt_accepted(&config.run_id));
    Ok(session_id)
}

/// Lock the sidecar for the duration of `f`. Held by the monitor while it
/// decides the turn is over and by a steer while it checks and appends, so a
/// steer is either seen by the monitor or refused.
fn with_sidecar_lock<T>(run_dir: &Path, f: impl FnOnce(&mut File) -> Result<T>) -> Result<T> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(run_dir.join(PROMPTS_SIDECAR))
        .context("opening the Antigravity prompt sidecar")?;
    // SAFETY: flock on a descriptor we own; released when the file drops.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("locking the prompt sidecar");
    }
    f(&mut file)
}

fn record_prompt(run_dir: &Path, id: i64, kind: &str) -> Result<()> {
    with_sidecar_lock(run_dir, |file| append_prompt(file, id, kind))
}

fn append_prompt(file: &mut File, id: i64, kind: &str) -> Result<()> {
    let mut line = serde_json::to_vec(&json!({"id": id, "kind": kind}))?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data().ok();
    Ok(())
}

/// Prompt ids issued so far, in order.
fn read_issued_prompts(run_dir: &Path) -> Vec<i64> {
    std::fs::read_to_string(run_dir.join(PROMPTS_SIDECAR))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|entry| entry.get("id").and_then(Value::as_i64))
        .collect()
}

/// Enter the running Console turn: a second `session/prompt`, which agy lands
/// between tool steps. The first prompt's RPC then returns `end_turn` at once
/// while the turn continues; the monitor ends the turn when every issued prompt
/// has a reply.
pub async fn steer_antigravity_acp_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<(), String> {
    let not_steerable = || "turn_not_steerable".to_string();
    let registry = crate::turn_claims::default_registry().map_err(|err| err.to_string())?;
    let claim = registry.read(run_id).map_err(|_| not_steerable())?;
    if claim.session_id != session_id
        || claim.provider != "antigravity"
        || claim.adapter.as_deref() != Some(ANTIGRAVITY_ACP_ADAPTER)
        || claim.state != "spawned"
        || claim.cancel_requested_at.is_some()
        || claim_process_liveness(&claim) != ClaimLiveness::Live
    {
        return Err(not_steerable());
    }
    let native_session = claim.provider_thread_id.clone().ok_or_else(not_steerable)?;
    let stdout_path = PathBuf::from(claim.stdout_path.clone().ok_or_else(not_steerable)?);
    let run_dir = run_dir_of(&stdout_path);
    let fifo = fifo_of(&stdout_path);
    if !fifo.exists() {
        return Err(not_steerable());
    }
    let prompt = prompt_blocks(text, image_paths).map_err(|error| {
        eprintln!("[antigravity-acp] steer not sent, an image could not be read: {error:#}");
        "steer_failed".to_string()
    })?;
    // Microsecond clock: unique among a run's prompts and an integer JSON-RPC
    // id well inside f64's exact range.
    let id = Utc::now().timestamp_micros();
    let admitted = with_sidecar_lock(&run_dir, |file| {
        if run_dir.join(CLOSING_MARKER).exists() {
            return Ok(false);
        }
        append_prompt(file, id, "steer")?;
        Ok(true)
    })
    .map_err(|_| not_steerable())?;
    if !admitted {
        return Err(not_steerable());
    }
    crate::console_rpc::write_command(
        &fifo,
        &rpc_request(
            id,
            "session/prompt",
            json!({"sessionId": native_session, "prompt": prompt}),
        ),
    )
    .await
    .map_err(|_| not_steerable())
}

/// Stop the running Console turn: `session/cancel`, then the monitor settles
/// the claim as cancelled once the prompts resolve, or kills the process group
/// after [`CANCEL_GRACE`].
pub async fn interrupt_antigravity_acp_turn(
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
        || claim.provider != "antigravity"
    {
        anyhow::bail!(
            "Antigravity Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if !is_antigravity_acp_claim(&claim) || claim.state != "spawned" {
        anyhow::bail!("Antigravity Console turn is not active");
    }
    let pid = claim
        .pid
        .context("Antigravity Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("Antigravity Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("Antigravity Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("Antigravity Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("Antigravity Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("Antigravity Console provider process-group identity changed");
    }
    registry.mark_cancel_requested(run_id)?;
    let stdout_path = PathBuf::from(
        claim
            .stdout_path
            .clone()
            .context("Antigravity Console turn has no stdout path")?,
    );
    // The claim is already marked, so the monitor's grace timer settles a turn
    // that ignores the notification. When the notification cannot be delivered
    // at all (no native session yet, or no process reading the FIFO) waiting
    // the grace out would only delay the kill, so the group dies now.
    let delivered = match claim.provider_thread_id.as_deref() {
        Some(native_session) => crate::console_rpc::write_command(
            &fifo_of(&stdout_path),
            &rpc_notification("session/cancel", json!({"sessionId": native_session})),
        )
        .await
        .is_ok(),
        None => false,
    };
    if !delivered {
        let _ = cleanup_process_group(Some(pgid)).await;
    }
    Ok(())
}

/// A JSON-RPC id as text: a string id as-is, a number in decimal.
fn jsonrpc_id_text(id: &Value) -> Option<String> {
    match id {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// `antigravity-acp:<run id>:<rpc id>`: names the run whose agy holds the
/// question, so an answer reaches that process and no other.
fn elicitation_request_key(run_id: &str, rpc_id: &str) -> String {
    format!("{ELICITATION_KEY_PREFIX}:{run_id}:{rpc_id}")
}

fn parse_elicitation_request_key(key: &str) -> Option<(&str, &str)> {
    let rest = key
        .strip_prefix(ELICITATION_KEY_PREFIX)?
        .strip_prefix(':')?;
    let (run_id, rpc_id) = rest.split_once(':')?;
    (!run_id.is_empty() && !rpc_id.is_empty()).then_some((run_id, rpc_id))
}

/// The form's question fields in order. agy writes one `qN` per question, each
/// with a free-text companion `qN_other`; the companion is folded into its
/// question rather than asked on its own. Go serialises the map in key order,
/// so `q10` sorts before `q2` until the number is compared.
fn elicitation_question_keys(properties: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<String> = properties
        .keys()
        .filter(|key| {
            key.strip_suffix("_other")
                .is_none_or(|base| !properties.contains_key(base))
        })
        .cloned()
        .collect();
    keys.sort_by_key(|key| {
        let digits: String = key.chars().skip_while(|c| !c.is_ascii_digit()).collect();
        (digits.parse::<u64>().unwrap_or(u64::MAX), key.clone())
    });
    keys
}

/// A form field's choices as `(value, label)`: `oneOf`/`anyOf` entries with
/// `const` and `title`, or a plain `enum`, on the field or on its `items`.
fn elicitation_field_options(field: &Value) -> Vec<(String, String)> {
    let mut options = Vec::new();
    for holder in [field, field.get("items").unwrap_or(&Value::Null)] {
        for key in ["oneOf", "anyOf"] {
            for entry in holder
                .get(key)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(value) = entry.get("const").and_then(|value| match value {
                    Value::String(text) => Some(text.clone()),
                    Value::Null => None,
                    other => Some(other.to_string()),
                }) else {
                    continue;
                };
                let label = entry
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|title| !title.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| value.clone());
                options.push((value, label));
            }
        }
        for entry in holder
            .get("enum")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(value) = entry.as_str() {
                options.push((value.to_string(), value.to_string()));
            }
        }
        if !options.is_empty() {
            break;
        }
    }
    options
}

fn elicitation_field_is_multi(field: &Value) -> bool {
    field.get("type").and_then(Value::as_str) == Some("array")
}

/// The pause request's questions, in the shape the app renders: one per form
/// field, its options carrying agy's own values.
fn elicitation_questions(params: &Value) -> Vec<Value> {
    let Some(properties) = params
        .pointer("/requestedSchema/properties")
        .and_then(Value::as_object)
    else {
        return Vec::new();
    };
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    elicitation_question_keys(properties)
        .into_iter()
        .map(|key| {
            let field = &properties[&key];
            let text = ["title", "description"]
                .iter()
                .find_map(|name| {
                    field
                        .get(*name)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                })
                .or(message)
                .unwrap_or("Answer required");
            let options: Vec<Value> = elicitation_field_options(field)
                .into_iter()
                .map(|(value, label)| json!({"label": label, "value": value}))
                .collect();
            json!({
                "id": key,
                "question": text,
                "multi_select": elicitation_field_is_multi(field),
                "options": options,
            })
        })
        .collect()
}

fn answer_values(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
    .into_iter()
    .map(|text| text.trim().to_string())
    .filter(|text| !text.is_empty())
    .collect()
}

/// The form `content` for an app answer. A value that is one of the field's
/// choices fills the field; any other text goes to the field's `_other`
/// companion, or to the field itself when it has none. With no per-question
/// answers, free text answers the only question.
fn elicitation_content(params: &Value, answers: Option<&Value>, free_text: Option<&str>) -> Value {
    let Some(properties) = params
        .pointer("/requestedSchema/properties")
        .and_then(Value::as_object)
    else {
        return json!({});
    };
    let keys = elicitation_question_keys(properties);
    let mut content = serde_json::Map::new();
    for key in &keys {
        let field = &properties[key];
        let mut values = answer_values(answers.and_then(|answers| answers.get(key)));
        if values.is_empty() && keys.len() == 1 {
            values = answer_values(free_text.map(|text| json!(text)).as_ref());
        }
        if values.is_empty() {
            continue;
        }
        let choices: Vec<String> = elicitation_field_options(field)
            .into_iter()
            .map(|(value, _)| value)
            .collect();
        let other_key = format!("{key}_other");
        let has_other = properties.contains_key(&other_key);
        let (chosen, typed): (Vec<String>, Vec<String>) = values
            .into_iter()
            .partition(|value| choices.is_empty() || choices.contains(value));
        let typed = (!typed.is_empty()).then(|| typed.join("\n"));
        if elicitation_field_is_multi(field) {
            if !chosen.is_empty() {
                content.insert(key.clone(), json!(chosen));
            }
        } else if let Some(first) = chosen.into_iter().next() {
            content.insert(key.clone(), json!(first));
        }
        if let Some(typed) = typed {
            if has_other {
                content.insert(other_key, json!(typed));
            } else if !content.contains_key(key) {
                content.insert(key.clone(), json!(typed));
            }
        }
    }
    Value::Object(content)
}

/// Why an app answer did not reach agy: the question is gone (`not_answerable`)
/// or the write failed.
#[derive(Debug, PartialEq, Eq)]
pub enum ElicitationAnswerError {
    NotAnswerable(String),
    Failed(String),
}

/// Answer a question agy holds open in a running Console turn: find its
/// `elicitation/create` in the run's stdout, map the app's answer onto the
/// form, and write the JSON-RPC reply to agy's stdin. Returns the
/// `pause_response` the server records.
pub async fn answer_antigravity_acp_elicitation(
    session_id: &str,
    request_key: &str,
    provider_request_id: Option<&str>,
    decision: &str,
    answers: Option<&Value>,
    content: Option<&Value>,
    message: Option<&str>,
) -> std::result::Result<Value, ElicitationAnswerError> {
    let gone = || {
        ElicitationAnswerError::NotAnswerable(
            "Antigravity is no longer asking that question.".to_string(),
        )
    };
    let (run_id, rpc_id) = parse_elicitation_request_key(request_key).ok_or_else(gone)?;
    if provider_request_id.is_some_and(|asked| asked != rpc_id) {
        return Err(gone());
    }
    let registry = crate::turn_claims::default_registry()
        .map_err(|error| ElicitationAnswerError::Failed(error.to_string()))?;
    let claim = registry.read(run_id).map_err(|_| gone())?;
    if claim.session_id != session_id
        || !is_antigravity_acp_claim(&claim)
        || claim.state != "spawned"
        || claim.cancel_requested_at.is_some()
        || claim_process_liveness(&claim) != ClaimLiveness::Live
    {
        return Err(gone());
    }
    let stdout_path = PathBuf::from(claim.stdout_path.clone().ok_or_else(gone)?);
    let run_dir = run_dir_of(&stdout_path);
    let fifo = fifo_of(&stdout_path);
    let frame = std::fs::read_to_string(&stdout_path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|frame| {
            frame.get("method").and_then(Value::as_str) == Some(ELICITATION_METHOD)
                && frame.get("id").and_then(jsonrpc_id_text).as_deref() == Some(rpc_id)
        })
        .ok_or_else(gone)?;
    let params = frame.get("params").cloned().unwrap_or(Value::Null);
    let free_text = message
        .or_else(|| content.and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let (result, status) = match decision {
        "answer" => {
            let form = match content {
                Some(value @ Value::Object(_)) if answers.is_none() => value.clone(),
                _ => elicitation_content(&params, answers, free_text),
            };
            if form.as_object().is_none_or(|form| form.is_empty()) {
                return Err(ElicitationAnswerError::Failed(
                    "the answer fills none of Antigravity's questions".to_string(),
                ));
            }
            (json!({"action": "accept", "content": form}), "resolved")
        }
        "reject" => (json!({"action": "decline"}), "rejected"),
        "cancel" => (json!({"action": "cancel"}), "rejected"),
        other => {
            return Err(ElicitationAnswerError::Failed(format!(
                "unknown pause decision {other:?}"
            )))
        }
    };
    // One answer per question, and none once the turn is closing.
    let admitted = with_sidecar_lock(&run_dir, |_| {
        if run_dir.join(CLOSING_MARKER).exists() {
            return Ok(false);
        }
        let answers_path = run_dir.join(ANSWERS_SIDECAR);
        let answered = std::fs::read_to_string(&answers_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|entry| entry.get("id").and_then(Value::as_str) == Some(rpc_id));
        if answered {
            return Ok(false);
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&answers_path)?;
        let mut line = serde_json::to_vec(&json!({"id": rpc_id, "decision": decision}))?;
        line.push(b'\n');
        file.write_all(&line)?;
        Ok(true)
    })
    .map_err(|error| ElicitationAnswerError::Failed(error.to_string()))?;
    if !admitted {
        return Err(gone());
    }
    crate::console_rpc::write_command(
        &fifo,
        &json!({"jsonrpc": "2.0", "id": frame["id"], "result": result}),
    )
    .await
    .map_err(|error| ElicitationAnswerError::Failed(format!("{error:#}")))?;
    let response_text = match result.get("content") {
        Some(Value::Object(form)) => {
            let text: Vec<String> = form
                .values()
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", "),
                    other => other.to_string(),
                })
                .collect();
            Some(text.join("; "))
        }
        _ => message.map(str::to_string),
    };
    Ok(json!({
        "status": status,
        "response_text": response_text,
        "response_payload": result,
    }))
}

/// Settle or re-adopt Console turns that outlived the engine that spawned them.
///
/// Without this an engine restart strands every in-flight claim non-terminal:
/// the session shows a turn that never ends, and the run is never reported
/// failed, cancelled or complete.
pub async fn recover_antigravity_acp_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    recover_antigravity_acp_turns_with_mode(machine_name, local_db_path, true).await
}

pub async fn recover_antigravity_acp_turns_with_mode(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
    include_unrecorded_spawns: bool,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    let agent_dir = crate::config::get_agent_dir()?;
    // List claims BEFORE collecting the process inventory so a process spawned
    // concurrently cannot appear missing from the inventory.
    let claims = registry.list_nonterminal()?;
    let inventory = crate::process_identity::try_collect_process_facts_by_pid();
    let mut recovered = 0;
    for claim in claims {
        let unrecorded_spawn = include_unrecorded_spawns
            && claim.provider == "antigravity"
            && claim.state == "claimed"
            && claim.adapter.is_none();
        if (!unrecorded_spawn && (!is_antigravity_acp_claim(&claim) || claim.state != "spawned"))
            || crate::turn_claims::monitor_is_active(&claim.run_id)
        {
            continue;
        }
        let stdout_path = claim_stdout_path(&claim, &agent_dir);
        let stderr_path = claim
            .stderr_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
        let sink = AntigravityAcpSink {
            run: ConsoleRun {
                provider: &ANTIGRAVITY_CONSOLE,
                session_id: claim.session_id.clone(),
                thread_id: claim.thread_id.clone(),
                turn_id: claim.turn_id.clone(),
                run_id: claim.run_id.clone(),
                client_request_id: claim.client_request_id.clone(),
                launch_id: claim.launch_id.clone().unwrap_or_default(),
                process_group_id: claim.process_group_id,
                machine_name: machine_name.to_string(),
                local_db_path: local_db_path.clone(),
                runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
            },
            stdout_path,
        };
        let liveness =
            recovered_claim_liveness(&claim, &sink.stdout_path, inventory.as_ref()).await;
        if liveness == ClaimLiveness::Gone && live_pid_identity_mismatch(&claim, inventory.as_ref())
        {
            tracing::warn!(
                run_id = %claim.run_id,
                "PID identity changed during Antigravity Console recovery; leaving the claim untouched"
            );
            continue;
        }
        match liveness {
            ClaimLiveness::Gone => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                settle_recovered_dead_claim(&claim, &stderr_path, &sink).await;
            }
            ClaimLiveness::Live | ClaimLiveness::Unknown => {
                if liveness == ClaimLiveness::Unknown {
                    tracing::warn!(
                        run_id = %claim.run_id,
                        "Execution evidence unavailable; retrying Antigravity Console recovery"
                    );
                }
                let mut conversation_lock = if let Some(pid) = claim.pid {
                    match crate::console_lifecycle::adopt_recovered_owner(
                        "antigravity",
                        &claim,
                        claim.provider_thread_id.as_deref(),
                        pid,
                        inventory.as_ref(),
                        local_db_path.as_deref(),
                        None,
                        &sink.launch_id,
                    ) {
                        Ok(lock) => Some(lock),
                        Err(error) => {
                            tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Antigravity Console ownership");
                            continue;
                        }
                    }
                } else {
                    None
                };
                let monitor = crate::turn_claims::register_monitor(&claim.run_id);
                #[cfg(test)]
                let monitor_launch_id = sink.launch_id.clone();
                let monitor_task = tokio::spawn(async move {
                    monitor_acp_turn(
                        MonitorProcess::Recovered(claim),
                        &stderr_path,
                        sink,
                        true,
                        &mut conversation_lock,
                    )
                    .await;
                    drop(monitor);
                });
                #[cfg(test)]
                crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
                #[cfg(not(test))]
                drop(monitor_task);
                recovered += 1;
            }
        }
    }
    Ok(recovered)
}

enum MonitorProcess<'a> {
    /// The child this engine spawned; its exit status is observable.
    Live(&'a mut Child),
    /// A claim adopted after an engine restart; liveness comes from the claim.
    Recovered(crate::turn_claims::TurnClaim),
}

/// How one prompt's RPC ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptReply {
    Stopped { reason: String, has_usage: bool },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Verdict {
    Pending,
    Completed,
    Failed(String),
    Cancelled,
}

/// One live signal projected from an ACP `session/update`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LiveSignal {
    /// Reply text of one message, accumulated so far.
    Text {
        item_id: String,
        seq: u64,
        delta: String,
        text: String,
        completed: bool,
    },
    /// A tool call: in progress carries the call, completed adds the output.
    /// `name` is agy's own tool name (`run_command`, `read_file`); `command`
    /// is the one-line summary of its arguments a person reads.
    Tool {
        item_id: String,
        seq: u64,
        name: String,
        command: String,
        output: String,
        completed: bool,
    },
}

/// What the stdout stream has said so far, folded incrementally.
#[derive(Debug, Default)]
struct AcpStream {
    run_id: String,
    offset: u64,
    pending: Vec<u8>,
    seq: u64,
    message_index: u64,
    message_text: String,
    replies: HashMap<i64, PromptReply>,
    /// The text of an error agy reported as an ordinary agent message.
    executor_error: Option<String>,
    session_id: Option<String>,
    /// `elicitation/create` requests read since the monitor last drained them.
    elicitations: Vec<Value>,
    /// Tool calls with no terminal update yet, oldest first.
    open_calls: Vec<OpenCall>,
}

/// A tool call agy reported `in_progress` and has not yet finished or failed.
///
/// agy keeps a `run_command` in the foreground for at most `WaitMsBeforeAsync`
/// (10 s at most), then hands the model a task handle and goes on. ACP says
/// nothing at that moment: the call simply stays open, and its terminal update
/// arrives when the command ends, however long that is. A model step after the
/// call (a thought or a reply) is what shows the model moved on, so from then
/// on the call is background work, not the tool the turn is running. Calls a
/// single step makes together open before any output and stay foreground.
#[derive(Debug, Clone)]
struct OpenCall {
    id: String,
    name: String,
    command: String,
    opened_at: chrono::DateTime<Utc>,
    backgrounded: bool,
}

impl AcpStream {
    fn new(run_id: &str) -> Self {
        Self {
            run_id: run_id.to_string(),
            ..Self::default()
        }
    }

    fn message_item(&self) -> String {
        format!("{}:message:{}", self.run_id, self.message_index)
    }

    fn close_message(&mut self, signals: &mut Vec<LiveSignal>) {
        if self.message_text.is_empty() {
            return;
        }
        self.seq += 1;
        signals.push(LiveSignal::Text {
            item_id: self.message_item(),
            seq: self.seq,
            delta: String::new(),
            text: std::mem::take(&mut self.message_text),
            completed: true,
        });
        self.message_index += 1;
    }

    fn apply(&mut self, frame: &Value, signals: &mut Vec<LiveSignal>) {
        if frame.get("method").and_then(Value::as_str) == Some("session/update") {
            if let Some(update) = frame.pointer("/params/update") {
                self.apply_update(update, signals);
            }
            return;
        }
        if frame.get("method").and_then(Value::as_str) == Some(ELICITATION_METHOD)
            && frame.get("id").is_some()
        {
            self.elicitations.push(frame.clone());
            return;
        }
        if frame.get("method").is_some() {
            // Any other request from the provider (permission, fs). Console
            // runs in bypass and declares no fs or terminal capability, so none
            // are expected.
            return;
        }
        let Some(id) = frame.get("id").and_then(Value::as_i64) else {
            return;
        };
        if let Some(error) = frame.get("error") {
            self.replies
                .insert(id, PromptReply::Failed(rpc_error_text(error)));
            return;
        }
        let Some(result) = frame.get("result") else {
            return;
        };
        if id == SESSION_ID_REQUEST {
            self.session_id = result
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(reason) = result.get("stopReason").and_then(Value::as_str) {
            self.replies.insert(
                id,
                PromptReply::Stopped {
                    reason: reason.to_string(),
                    has_usage: result.get("usage").is_some(),
                },
            );
            self.close_message(signals);
        }
    }

    fn apply_update(&mut self, update: &Value, signals: &mut Vec<LiveSignal>) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                if crate::qa_fault::mutant("antigravity-message-chunk-arm") {
                    return;
                }
                let text = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if text.is_empty() {
                    return;
                }
                let trimmed = text.trim_start();
                if EXECUTOR_ERROR_MARKERS
                    .iter()
                    .any(|marker| trimmed.starts_with(marker))
                {
                    let held = self.executor_error.get_or_insert_with(String::new);
                    held.push_str(text);
                }
                self.message_text.push_str(text);
                self.seq += 1;
                signals.push(LiveSignal::Text {
                    item_id: self.message_item(),
                    seq: self.seq,
                    delta: text.to_string(),
                    text: self.message_text.clone(),
                    completed: false,
                });
            }
            Some("tool_call") | Some("tool_call_update") => {
                self.close_message(signals);
                let Some(call_id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return;
                };
                let name = update.get("name").and_then(Value::as_str).unwrap_or("tool");
                let args = update.get("args").or_else(|| update.get("rawInput"));
                let command = match args {
                    Some(args) if args.is_object() => {
                        crate::status_slot::tool_arguments_summary(name, args)
                    }
                    _ => name.to_string(),
                };
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                let completed = matches!(status, "completed" | "failed");
                let output = update
                    .pointer("/rawOutput/output")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        update
                            .pointer("/content/0/content/text")
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_default()
                    .to_string();
                if completed {
                    self.open_calls.retain(|call| call.id != call_id);
                } else if !self.open_calls.iter().any(|call| call.id == call_id) {
                    self.open_calls.push(OpenCall {
                        id: call_id.to_string(),
                        name: name.to_string(),
                        command: command.clone(),
                        opened_at: Utc::now(),
                        backgrounded: false,
                    });
                }
                self.seq += 1;
                signals.push(LiveSignal::Tool {
                    item_id: format!("{}:tool:{call_id}", self.run_id),
                    seq: self.seq,
                    name: name.to_string(),
                    command,
                    output,
                    completed,
                });
            }
            // agy ends every model step with a `usage_update`, and thinking, a
            // tool call or a user prompt starts the next. The transcript keeps
            // each step's reply as its own row, so the live item ends there too;
            // otherwise a turn of several replies is one preview that matches none
            // of them. Session metadata (`session_info_update` carries the
            // generated title, mid-reply) is not a step and must not split one.
            Some("agent_thought_chunk") => {
                self.model_moved_on();
                self.close_message(signals)
            }
            Some("usage_update") | Some("user_message_chunk") => self.close_message(signals),
            _ => {}
        }
        if update.get("sessionUpdate").and_then(Value::as_str) == Some("agent_message_chunk") {
            self.model_moved_on();
        }
    }

    /// The model produced a new step: every call still open is now background.
    fn model_moved_on(&mut self) {
        for call in &mut self.open_calls {
            call.backgrounded = true;
        }
    }

    /// A call the model is waiting on in the foreground.
    fn foreground_call_open(&self) -> bool {
        self.open_calls.iter().any(|call| !call.backgrounded)
    }

    /// Background calls the turn waits on, oldest first. A subagent's call is
    /// left to the subagent scan, which knows when the worker is done.
    fn background_calls(&self) -> Vec<OpenCall> {
        self.open_calls
            .iter()
            .filter(|call| call.backgrounded && background_call_kind(&call.name).is_some())
            .cloned()
            .collect()
    }

    /// Apply complete stdout lines. Of consecutive text signals for one message
    /// only the newest is kept: each already carries the whole text.
    fn apply_lines(&mut self, lines: &[Vec<u8>]) -> Vec<LiveSignal> {
        let mut signals: Vec<LiveSignal> = Vec::new();
        for line in lines {
            let Ok(frame) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let before = signals.len();
            self.apply(&frame, &mut signals);
            for index in before..signals.len() {
                if index == 0 {
                    continue;
                }
                if let (LiveSignal::Text { item_id: last, .. }, LiveSignal::Text { item_id, .. }) =
                    (&signals[index - 1], &signals[index])
                {
                    if last == item_id {
                        signals.remove(index - 1);
                        break;
                    }
                }
            }
        }
        signals
    }

    fn poll(&mut self, stdout_path: &Path) -> Result<Vec<LiveSignal>> {
        let lines = match crate::console_adapter::read_growth(
            stdout_path,
            &mut self.offset,
            &mut self.pending,
        ) {
            Ok(lines) => lines,
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok(Vec::new())
            }
            Err(error) => return Err(error),
        };
        Ok(self.apply_lines(&lines))
    }

    /// Where the turn stands, given the prompts issued. A turn ends when every
    /// issued prompt has a reply: with a steer outstanding the first prompt's
    /// early `end_turn` does not end it.
    fn verdict(&self, issued: &[i64], cancel_requested: bool) -> Verdict {
        if issued.is_empty() || issued.iter().any(|id| !self.replies.contains_key(id)) {
            return Verdict::Pending;
        }
        let replies: Vec<&PromptReply> = issued
            .iter()
            .filter_map(|id| self.replies.get(id))
            .collect();
        // agy answers a `session/cancel` with `stopReason: cancelled`; that can
        // arrive before the monitor's next look at the claim's cancel mark.
        if cancel_requested
            || replies.iter().any(
                |reply| matches!(reply, PromptReply::Stopped { reason, .. } if reason == "cancelled"),
            )
        {
            return Verdict::Cancelled;
        }
        if let Some(PromptReply::Failed(message)) = replies
            .iter()
            .find(|reply| matches!(reply, PromptReply::Failed(_)))
        {
            return Verdict::Failed(message.clone());
        }
        // An error reported as a chunk ends with `end_turn` and no usage.
        if let Some(error) = self.executor_error.as_deref() {
            let usageless = replies.iter().any(|reply| {
                matches!(reply, PromptReply::Stopped { reason, has_usage: false } if reason == "end_turn")
            });
            if usageless {
                return Verdict::Failed(error.trim().to_string());
            }
        }
        for reply in replies {
            if let PromptReply::Stopped { reason, .. } = reply {
                if reason != "end_turn" {
                    return Verdict::Failed(format!("agy stopped the turn: {reason}"));
                }
            }
        }
        Verdict::Completed
    }
}

fn cancel_request(run_id: &str) -> Option<String> {
    crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(run_id))
        .ok()
        .and_then(|claim| claim.cancel_requested_at)
}

/// How long the model must be silent, with no foreground tool running, before
/// an open turn reads as waiting on its background work rather than thinking.
const WORKER_WAIT_QUIET: Duration = Duration::from_secs(3);
/// How often the parent's worker records are re-read while it waits.
const WORKER_SCAN_INTERVAL: Duration = Duration::from_secs(3);
/// A worker whose transcript has not moved for this long is not waited on.
const WORKER_STALE_AFTER: Duration = Duration::from_secs(15 * 60);
/// A posted wait is restated this often, and lapses after twice that if the
/// monitor stops restating it.
const WORKER_RESTATE_INTERVAL: Duration = Duration::from_secs(60);

/// The delegation kind of a backgrounded call, as the server names the same
/// work when it reads it from the transcript (`task_kind` in the catalog's
/// `provider_facts.rs`); the session label, background line and turn-end footer
/// count kinds with the same nouns.
/// `None` for a subagent call: the worker scan reports those, with their
/// records, and knows when they are done.
fn background_call_kind(tool_name: &str) -> Option<&'static str> {
    match tool_name.to_ascii_lowercase().as_str() {
        "invoke_subagent" | "invoke-subagent" | "swarm" => None,
        "run_command" => Some("shell"),
        // A `schedule` call stays open until its timer fires and wakes the
        // model: the turn is waiting on it, as it waits on a command.
        "schedule" => Some("timer"),
        _ => Some("other"),
    }
}

/// What an open Console turn is waiting on.
///
/// `agy` keeps a prompt open until every worker it spawned has reported back
/// and every command it backgrounded has ended, and says nothing on the wire
/// meanwhile: no tool runs, no text streams. The workers' own records say who
/// is still at work; the stream's open calls say which commands are. While the
/// model is silent, no foreground tool runs and any of that is at work, the
/// turn is waiting on it, not thinking, and the delegation snapshot says so
/// (`blocks_parent`). Model output ends that; the work it names stays listed.
///
/// The wait is a statement on the delegation axis, not an activity state: every
/// person-facing reader takes it from the served primary (`delegated_work`,
/// "Waiting on 2 commands"), while `activity.state` stays `thinking`. Longhouse
/// still never synthesizes a stall: a command hung for ten hours reads as a
/// wait, and the background line shows how long the oldest piece has run (from
/// the producer's own `started_at`). The same run's background work ends with the
/// run: the end of the turn clears it. Incident 2026-12-10: a Console row read
/// `Thinking 9h 56m` while two backgrounded commands had hung on exit and agy kept
/// the prompt open.
struct ParentWait {
    /// When this run began. A task older than it died with its own run.
    run_started: Option<std::time::SystemTime>,
    last_model_at: Instant,
    scanned_at: Option<Instant>,
    posted_at: Option<Instant>,
    /// The subagents found at work by the last scan.
    working: Vec<crate::antigravity_subagents::WorkingChild>,
    standings: crate::antigravity_subagents::Standings,
    /// The items last posted, and whether that post said the parent waits.
    posted: Option<(Vec<Value>, bool)>,
}

impl Default for ParentWait {
    fn default() -> Self {
        Self {
            run_started: None,
            last_model_at: Instant::now(),
            scanned_at: None,
            posted_at: None,
            working: Vec::new(),
            standings: Default::default(),
            posted: None,
        }
    }
}

impl ParentWait {
    /// The model produced output. A posted wait is withdrawn; the work stays.
    fn model_spoke(&mut self) -> Option<Value> {
        self.last_model_at = Instant::now();
        self.scanned_at = None;
        let (items, true) = self.posted.clone()? else {
            return None;
        };
        self.posted = Some((items.clone(), false));
        self.posted_at = Some(Instant::now());
        Some(delegation_snapshot(items, false))
    }

    /// A tick with no foreground tool running. Rescans the workers on their
    /// interval, then posts when the set of waited-on work changes, and
    /// restates a standing wait so it does not lapse.
    fn observe(&mut self, parent: Option<&str>, calls: Vec<OpenCall>) -> Option<Value> {
        if self.last_model_at.elapsed() < WORKER_WAIT_QUIET {
            return None;
        }
        if self
            .scanned_at
            .is_none_or(|at| at.elapsed() >= WORKER_SCAN_INTERVAL)
        {
            self.scanned_at = Some(Instant::now());
            self.working = match (antigravity_brain_root(), parent) {
                (Some(brain), Some(parent)) => crate::antigravity_subagents::working_children(
                    &brain,
                    parent,
                    std::time::SystemTime::now(),
                    WORKER_STALE_AFTER,
                    self.run_started,
                    &mut self.standings,
                ),
                _ => Vec::new(),
            };
        }
        let working = self.working.clone();
        self.record(working, calls)
    }

    /// Fold the working subagents and background calls into what has been posted.
    fn record(
        &mut self,
        working: Vec<crate::antigravity_subagents::WorkingChild>,
        calls: Vec<OpenCall>,
    ) -> Option<Value> {
        let items: Vec<Value> = working
            .iter()
            .map(child_item)
            .chain(calls.iter().filter_map(call_item))
            .collect();
        let waiting = !items.is_empty();
        let ids = |items: &[Value]| -> Vec<Value> {
            items.iter().map(|item| item["id"].clone()).collect()
        };
        let unchanged = self.posted.as_ref().is_some_and(|(posted, was_waiting)| {
            *was_waiting == waiting && ids(posted) == ids(&items)
        }) || (self.posted.is_none() && !waiting);
        let due = waiting
            && self
                .posted_at
                .is_none_or(|at| at.elapsed() >= WORKER_RESTATE_INTERVAL);
        if unchanged && !due {
            return None;
        }
        self.posted = Some((items.clone(), waiting));
        self.posted_at = Some(Instant::now());
        Some(delegation_snapshot(items, waiting))
    }

    /// The turn ended: clear anything posted.
    fn turn_ended(&mut self) -> Option<Value> {
        let (items, _) = self.posted.take()?;
        (!items.is_empty()).then(|| delegation_snapshot(Vec::new(), false))
    }
}

fn child_item(child: &crate::antigravity_subagents::WorkingChild) -> Value {
    let id = &child.conversation_id;
    let mut item = json!({
        "id": id,
        "kind": "subagent",
        "status": "running",
        "native_child_id": id,
    });
    if let Some(role) = child.record.role.as_deref() {
        item["description"] = Value::from(role);
    }
    if let Some(agent_type) = child.record.agent_type() {
        item["agent_type"] = Value::from(agent_type);
    }
    item
}

fn call_item(call: &OpenCall) -> Option<Value> {
    let kind = background_call_kind(&call.name)?;
    Some(json!({
        "id": call.id,
        "kind": kind,
        "status": "running",
        "description": call.command,
        "started_at": call.opened_at.to_rfc3339(),
    }))
}

/// A delegation snapshot naming the work at work.
fn delegation_snapshot(items: Vec<Value>, blocks_parent: bool) -> Value {
    let mut kinds = serde_json::Map::new();
    for item in &items {
        let kind = item["kind"].as_str().unwrap_or("other").to_string();
        let count = kinds.get(&kind).and_then(Value::as_u64).unwrap_or(0);
        kinds.insert(kind, Value::from(count + 1));
    }
    json!({
        "count": items.len(),
        "kinds": kinds,
        "items": items,
        "blocks_parent": blocks_parent,
        "freshness_ms": (2 * WORKER_RESTATE_INTERVAL).as_millis() as u64,
        "observed_at": chrono::Utc::now().to_rfc3339(),
    })
}

async fn monitor_acp_turn(
    mut process: MonitorProcess<'_>,
    stderr_path: &Path,
    sink: AntigravityAcpSink,
    recovered: bool,
    conversation_lock: &mut Option<crate::conversation_lock::ConversationLock>,
) {
    let mut current_phase: &'static str = "thinking";
    let mut current_tool: Option<String> = None;
    sink.post_phase(current_phase, None).await;
    let run_dir = run_dir_of(&sink.stdout_path);
    let mut stream = AcpStream::new(&sink.run_id);
    let mut wake_sent = false;
    // A recovered monitor replays the whole stdout to rebuild its state and
    // publishes nothing from it: the first run already published those signals.
    let mut replaying = recovered;
    let mut tick = 0_u64;
    let mut cancel_at: Option<String> = None;
    let mut workers = ParentWait {
        // The run's own stream file, so a recovered monitor knows it too.
        run_started: std::fs::metadata(&sink.stdout_path)
            .and_then(|meta| meta.created())
            .ok(),
        ..ParentWait::default()
    };
    loop {
        match stream.poll(&sink.stdout_path) {
            Ok(signals) if !replaying => {
                for signal in signals {
                    // The model is producing again: whatever it was waiting on,
                    // it is no longer only waiting.
                    if let Some(snapshot) = workers.model_spoke() {
                        sink.post_workers(snapshot);
                    }
                    match &signal {
                        LiveSignal::Tool {
                            name, completed, ..
                        } => {
                            if *completed {
                                current_phase = "thinking";
                                current_tool = None;
                            } else {
                                current_phase = "running";
                                current_tool = Some(name.clone());
                            }
                            sink.post_phase(current_phase, current_tool.clone()).await;
                        }
                        LiveSignal::Text { .. } => {
                            if current_phase != "thinking" || current_tool.is_some() {
                                current_phase = "thinking";
                                current_tool = None;
                                sink.post_phase(current_phase, None).await;
                            }
                        }
                    }
                    sink.post_event(&sink.live_event(&signal));
                }
                for frame in std::mem::take(&mut stream.elicitations) {
                    if let Some(event) = sink.pause_request_event(&frame) {
                        sink.post_event(&event);
                    }
                }
            }
            Ok(_) => {
                // Replayed questions were published by the first monitor.
                stream.elicitations.clear();
            }
            Err(error) => {
                tracing::warn!(run_id = %sink.run_id, %error, "Antigravity live stream read failed");
            }
        }
        replaying = false;
        if !wake_sent {
            if let Some(session) = stream
                .session_id
                .clone()
                .or_else(|| claim_session(&sink.run_id))
            {
                if sink.transcript_exists(&session) {
                    sink.bind_session(&session, false).await;
                    wake_sent = true;
                }
            }
        }
        if tick.is_multiple_of(5) && cancel_at.is_none() {
            cancel_at = cancel_request(&sink.run_id);
        }
        tick += 1;
        let cancel_requested = cancel_at.is_some();
        let issued = read_issued_prompts(&run_dir);
        let mut verdict = stream.verdict(&issued, cancel_requested);
        let mut exit_code = None;
        let mut gone = false;
        if verdict == Verdict::Pending {
            let cancel_overdue = cancel_at
                .as_deref()
                .and_then(crate::console_rpc::age_since_rfc3339)
                .is_some_and(|age| age >= CANCEL_GRACE);
            let exited = match &mut process {
                MonitorProcess::Live(child) => match child.try_wait() {
                    Ok(Some(status)) => {
                        exit_code = status.code();
                        true
                    }
                    Ok(None) => false,
                    Err(error) => {
                        verdict = Verdict::Failed(error.to_string());
                        gone = true;
                        false
                    }
                },
                MonitorProcess::Recovered(claim) => {
                    if claim.state == "claimed" && claim.pid.is_none() {
                        recovered_claim_liveness(claim, &sink.stdout_path, None).await
                            == ClaimLiveness::Gone
                    } else {
                        claim_process_liveness(claim) == ClaimLiveness::Gone
                    }
                }
            };
            if exited {
                // Drain what the provider wrote on its way out.
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Ok(signals) = stream.poll(&sink.stdout_path) {
                    for signal in signals {
                        sink.post_event(&sink.live_event(&signal));
                    }
                }
                let cancel_now = cancel_at.is_some() || cancel_request(&sink.run_id).is_some();
                verdict = match stream.verdict(&read_issued_prompts(&run_dir), cancel_now) {
                    Verdict::Pending if cancel_now => Verdict::Cancelled,
                    Verdict::Pending => Verdict::Failed(
                        stderr_tail(stderr_path)
                            .unwrap_or_else(|| "agy exited before the turn ended".to_string()),
                    ),
                    other => other,
                };
                gone = true;
            } else if cancel_overdue {
                verdict = Verdict::Cancelled;
            }
        }
        if verdict == Verdict::Pending {
            // The daemon vouches for the slot while its owner lives. Reposting
            // an unchanged phase here would forge a new observation on wake.
            if !stream.foreground_call_open() {
                let parent = stream.session_id.clone();
                if let Some(snapshot) =
                    workers.observe(parent.as_deref(), stream.background_calls())
                {
                    sink.post_workers(snapshot);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        // The turn is over, and nothing waits on its workers any more.
        if let Some(snapshot) = workers.turn_ended() {
            sink.post_workers(snapshot);
        }
        // Decide under the sidecar lock so a steer is either seen here or
        // refused: close the turn only if nothing new was issued meanwhile.
        if !gone && verdict != Verdict::Cancelled {
            let closed = with_sidecar_lock(&run_dir, |_| {
                if read_issued_prompts(&run_dir) != issued {
                    return Ok(false);
                }
                std::fs::write(run_dir.join(CLOSING_MARKER), b"")?;
                Ok(true)
            })
            .unwrap_or(true);
            if !closed {
                continue;
            }
        }
        finish_turn(
            &mut process,
            &sink,
            &mut stream,
            verdict,
            exit_code,
            stderr_path,
            gone,
            conversation_lock,
        )
        .await;
        return;
    }
}

fn claim_session(run_id: &str) -> Option<String> {
    crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(run_id))
        .ok()
        .and_then(|claim| claim.provider_thread_id)
}

/// End the turn: close the session politely, then reap the whole process
/// group (agy leaks `run_command` children when signalled), drop the FIFO and
/// report the terminal state.
#[allow(clippy::too_many_arguments)]
async fn finish_turn(
    process: &mut MonitorProcess<'_>,
    sink: &AntigravityAcpSink,
    stream: &mut AcpStream,
    verdict: Verdict,
    exit_code: Option<i32>,
    stderr_path: &Path,
    process_gone: bool,
    conversation_lock: &mut Option<crate::conversation_lock::ConversationLock>,
) {
    let fifo = fifo_of(&sink.stdout_path);
    let session = stream
        .session_id
        .clone()
        .or_else(|| claim_session(&sink.run_id));
    // Read before the close: agy's conversation database is readable only
    // while agy holds it open.
    let verdict = match verdict {
        Verdict::Failed(message)
            if stream.executor_error.as_deref().map(str::trim) == Some(message.as_str()) =>
        {
            Verdict::Failed(executor_failure_words(&message, session.as_deref()))
        }
        other => other,
    };
    if !process_gone && !matches!(verdict, Verdict::Cancelled) {
        if let Some(session) = session.as_deref() {
            let closed = rpc_call(
                &fifo,
                &sink.stdout_path,
                CLOSE_ID,
                "session/close",
                json!({"sessionId": session}),
                CLOSE_DEADLINE,
            )
            .await;
            if let Err(error) = closed {
                tracing::debug!(run_id = %sink.run_id, %error, "Antigravity session/close was not acknowledged");
            }
        }
    }
    if let Ok(signals) = stream.poll(&sink.stdout_path) {
        for signal in signals {
            sink.post_event(&sink.live_event(&signal));
        }
    }
    let mut verdict = verdict;
    if let (Verdict::Completed, Some(session)) = (&verdict, session.as_deref()) {
        let until = tokio::time::Instant::now() + TRANSCRIPT_WAIT;
        while !sink.transcript_exists(session) && tokio::time::Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !sink.transcript_exists(session) {
            verdict = Verdict::Failed(format!(
                "agy conversation {session} has no transcript on disk"
            ));
        }
    }
    // Ownership is independent of turn success: cancellation and model errors
    // still leave a native transcript that belongs to this Console session.
    if let Some(session) = session.as_deref() {
        sink.bind_session(session, true).await;
    }
    // A dead process's group is signalled only when it is provably ours: a
    // recovered pid may have been reused, and its group with it.
    let reap = !process_gone
        || match &*process {
            MonitorProcess::Live(_) => true,
            MonitorProcess::Recovered(claim) => recovered_group_can_be_signalled(claim),
        };
    let mut group_gone = true;
    if reap {
        group_gone = cleanup_process_group(sink.process_group_id).await;
    }
    if !group_gone {
        if let Some(lock) = conversation_lock.as_mut() {
            lock.handoff_for_restart();
        }
    }
    if let MonitorProcess::Live(child) = process {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    let _ = std::fs::remove_file(&fifo);
    match verdict {
        Verdict::Completed => {
            sink.post_terminal("run_completed", exit_code, None).await;
            // The WAL is stable once ACP exits. A failed upload must not
            // hold the completed turn open or revive an older checkpoint.
            if let Some(native) = session {
                let session_id = sink.session_id.clone();
                let run_id = sink.run_id.clone();
                // The monitor owns the conversation lock. Never hold it
                // while the cache upload waits on the network.
                tokio::spawn(async move {
                    if let Err(error) = checkpoint(&session_id, &native, &run_id).await {
                        tracing::warn!(%error, "Could not archive Antigravity checkpoint");
                    }
                });
            }
        }
        Verdict::Cancelled => sink.post_terminal("run_cancelled", exit_code, None).await,
        Verdict::Failed(message) => {
            let detail = if message.is_empty() {
                stderr_tail(stderr_path)
            } else {
                Some(message)
            };
            sink.post_terminal("run_failed", exit_code, detail).await
        }
        Verdict::Pending => unreachable!("finish_turn is called with a decided verdict"),
    }
}

/// The words a turn agy ended on an error is reported with: agy's own account
/// from its conversation database when it kept one, else the text agy sent when
/// that says more than that an error happened, else
/// [`UNSPECIFIED_FAILURE`](crate::antigravity_step_errors::UNSPECIFIED_FAILURE).
/// Never empty, so the turn reads as failed with something to show.
fn executor_failure_words(sent: &str, conversation: Option<&str>) -> String {
    use crate::antigravity_step_errors as step_errors;
    if let Some(failure) = conversation.and_then(|conversation| {
        step_errors::store_root().and_then(|root| step_errors::turn_failure(&root, conversation))
    }) {
        return failure.error;
    }
    let said = sent.trim().trim_start_matches('\u{26a0}').trim();
    if said.is_empty() || said.starts_with("Agent execution terminated due to error") {
        step_errors::UNSPECIFIED_FAILURE.to_string()
    } else {
        sent.trim().to_string()
    }
}

async fn settle_recovered_dead_claim(
    claim: &crate::turn_claims::TurnClaim,
    stderr_path: &Path,
    sink: &AntigravityAcpSink,
) {
    let mut stream = AcpStream::new(&claim.run_id);
    let _ = stream.poll(&sink.stdout_path);
    let cancel_requested = claim.cancel_requested_at.is_some();
    let issued = read_issued_prompts(&run_dir_of(&sink.stdout_path));
    let verdict = match stream.verdict(&issued, cancel_requested) {
        Verdict::Pending if cancel_requested => Verdict::Cancelled,
        Verdict::Pending => Verdict::Failed(
            stderr_tail(stderr_path)
                .unwrap_or_else(|| "agy exited before the turn ended".to_string()),
        ),
        other => other,
    };
    // The exit status died with the engine that owned the child.
    let mut process = MonitorProcess::Recovered(claim.clone());
    finish_turn(
        &mut process,
        sink,
        &mut stream,
        verdict,
        None,
        stderr_path,
        true,
        &mut None,
    )
    .await;
}
fn live_pid_identity_mismatch(
    claim: &crate::turn_claims::TurnClaim,
    inventory: Option<&std::collections::HashMap<u32, crate::process_identity::ProcessFact>>,
) -> bool {
    let Some(pid) = claim.pid else {
        return false;
    };
    let Some(inventory) = inventory else {
        return !claim.process_group_is_from_this_boot();
    };
    let Some(fact) = inventory.get(&pid) else {
        return false;
    };
    !claim.process_group_is_from_this_boot()
        || claim
            .process_start_time
            .as_deref()
            .is_none_or(|start| start != fact.lstart)
}

fn recovered_group_can_be_signalled(claim: &crate::turn_claims::TurnClaim) -> bool {
    let (Some(pid), Some(process_group_id)) = (claim.pid, claim.process_group_id) else {
        return false;
    };
    process_group_id == pid as i32
        && claim.process_group_is_from_this_boot()
        && crate::process_identity::try_collect_process_fact(pid).is_none()
}

/// A claim is durable before spawn, but the PID is durable only afterwards.
/// The deterministic stdout is opened before spawn and inherited by the child.
/// Its absence proves no child was launched; an existing file needs an exact
/// writer check, not an age cutoff or a guess based on the provider's argv.
async fn recovered_claim_liveness(
    claim: &crate::turn_claims::TurnClaim,
    stdout_path: &Path,
    inventory: Option<&std::collections::HashMap<u32, crate::process_identity::ProcessFact>>,
) -> ClaimLiveness {
    if claim.state != "claimed" || claim.pid.is_some() {
        return crate::console_adapter::claim_liveness(claim, inventory);
    }
    match stdout_path.try_exists() {
        Ok(false) => return ClaimLiveness::Gone,
        Ok(true) => {}
        Err(_) => return ClaimLiveness::Unknown,
    }
    #[cfg(target_os = "linux")]
    {
        unrecorded_stdout_liveness(stdout_path, &claim.claimed_at)
    }
    #[cfg(target_os = "macos")]
    {
        let mut command = tokio::process::Command::new("lsof");
        command
            .args(["-nP", "-Fp", "--"])
            .arg(stdout_path)
            .kill_on_drop(true);
        // A normal full process scan on a busy Mac can exceed one second.
        // Bound recovery without mistaking that ordinary cost for lost evidence.
        let output = match tokio::time::timeout(Duration::from_secs(5), command.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                tracing::debug!(run_id = %claim.run_id, %error, "Cannot inspect Antigravity stdout ownership with lsof");
                return ClaimLiveness::Unknown;
            }
            Err(_) => {
                tracing::debug!(run_id = %claim.run_id, "Antigravity stdout ownership inspection timed out");
                return ClaimLiveness::Unknown;
            }
        };
        if !output.stderr.is_empty() {
            tracing::debug!(run_id = %claim.run_id, stderr = %String::from_utf8_lossy(&output.stderr), "Antigravity stdout ownership inspection reported warnings");
        }
        lsof_output_liveness(&output)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    ClaimLiveness::Unknown
}

#[cfg(any(target_os = "macos", test))]
fn lsof_output_liveness(output: &std::process::Output) -> ClaimLiveness {
    // A found holder is positive evidence even if an unrelated mount could
    // not be scanned. An incomplete negative scan never proves death.
    if String::from_utf8_lossy(&output.stdout).lines().any(|line| {
        line.strip_prefix('p')
            .and_then(|pid| pid.parse::<u32>().ok())
            .is_some_and(|pid| pid > 0)
    }) {
        return ClaimLiveness::Live;
    }
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return ClaimLiveness::Gone;
    }
    ClaimLiveness::Unknown
}

#[cfg(target_os = "linux")]
fn unrecorded_stdout_liveness(stdout_path: &Path, claimed_at: &str) -> ClaimLiveness {
    let inspect = || -> std::io::Result<ClaimLiveness> {
        let stdout = std::fs::metadata(stdout_path)?;
        Ok(stdout_liveness_from_processes(
            std::fs::read_dir("/proc")?,
            &stdout,
            crate::process_identity::parse_rfc3339(claimed_at),
            |pid| crate::process_identity::try_collect_process_fact(pid)?.start_time,
        ))
    };
    inspect().unwrap_or_else(|error| {
        tracing::debug!(path = %stdout_path.display(), %error, "Cannot inspect Antigravity stdout ownership through /proc");
        ClaimLiveness::Unknown
    })
}

/// Looks at one young, inconclusive process before calling the scan unknown.
#[cfg(target_os = "linux")]
const STDOUT_SCAN_ATTEMPTS: usize = 3;
#[cfg(target_os = "linux")]
const STDOUT_SCAN_RETRY_DELAY: Duration = Duration::from_millis(10);

#[cfg(target_os = "linux")]
fn stdout_liveness_from_processes(
    processes: impl IntoIterator<Item = std::io::Result<std::fs::DirEntry>>,
    stdout: &std::fs::Metadata,
    claimed_at: Option<chrono::DateTime<Utc>>,
    mut fresh_start_time: impl FnMut(u32) -> Option<chrono::DateTime<Utc>>,
) -> ClaimLiveness {
    let mut incomplete = false;
    'processes: for entry in processes {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        // A process in the middle of exec briefly denies its fd table even to
        // its own uid, so an inconclusive young process is looked at again.
        for attempt in 0..STDOUT_SCAN_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(STDOUT_SCAN_RETRY_DELAY);
            }
            match process_stdout_liveness(&entry.path(), stdout) {
                Ok(ClaimLiveness::Live) => return ClaimLiveness::Live,
                Ok(ClaimLiveness::Gone) => continue 'processes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue 'processes,
                Ok(ClaimLiveness::Unknown) | Err(_) => {}
            }
            // A process that exited while it was being inspected holds no
            // files: a pid gone before its fd table could be read, or a zombie
            // whose fd table is denied.
            if process_has_exited(&entry.path()) {
                continue 'processes;
            }
            // An inaccessible fd table is not evidence about every claim. The
            // provider and its descendants are born after the durable claim; an
            // older process cannot have inherited this invocation's stdout.
            // Resolve identity after the failed inspection, not from the startup
            // inventory, which could describe a previous occupant of this PID.
            // Leave two seconds for ps/boot-time rounding, not a claim-age timeout.
            let start = fresh_start_time(pid);
            if start.is_none() && process_has_exited(&entry.path()) {
                continue 'processes;
            }
            let predates_claim = start
                .zip(claimed_at)
                .is_some_and(|(start, claim)| start + chrono::Duration::seconds(2) < claim);
            if predates_claim {
                continue 'processes;
            }
        }
        incomplete = true;
    }
    if incomplete {
        ClaimLiveness::Unknown
    } else {
        ClaimLiveness::Gone
    }
}

/// Whether `/proc/<pid>` is gone, or names a zombie or dead process. Neither
/// can hold a file open. An unreadable `stat` proves nothing.
#[cfg(target_os = "linux")]
fn process_has_exited(process_path: &Path) -> bool {
    match std::fs::read_to_string(process_path.join("stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.trim_start().chars().next())
            .is_some_and(|state| matches!(state, 'Z' | 'X' | 'x')),
        Err(_) => !process_path.exists(),
    }
}

#[cfg(target_os = "linux")]
fn process_stdout_liveness(
    process_path: &Path,
    stdout: &std::fs::Metadata,
) -> std::io::Result<ClaimLiveness> {
    use std::os::unix::fs::MetadataExt;

    // A Console child inherits our uid. Keep the existing visibility boundary.
    if std::fs::metadata(process_path)?.uid() != unsafe { libc::geteuid() } {
        return Ok(ClaimLiveness::Gone);
    }
    let mut incomplete = false;
    for descriptor in std::fs::read_dir(process_path.join("fd"))? {
        match descriptor.and_then(|descriptor| std::fs::metadata(descriptor.path())) {
            Ok(metadata) if metadata.dev() == stdout.dev() && metadata.ino() == stdout.ino() => {
                return Ok(ClaimLiveness::Live);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => incomplete = true,
        }
    }
    Ok(if incomplete {
        ClaimLiveness::Unknown
    } else {
        ClaimLiveness::Gone
    })
}

fn locate_conversation_transcript(conversation_id: &str) -> Option<PathBuf> {
    let path = conversation_transcript_path(&antigravity_brain_root()?, conversation_id);
    path.is_file().then_some(path)
}

fn conversation_transcript_path(brain_root: &Path, conversation_id: &str) -> PathBuf {
    brain_root
        .join(conversation_id)
        .join(".system_generated/logs/transcript_full.jsonl")
}

fn antigravity_brain_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain"),
    )
}

fn claim_stdout_path(claim: &crate::turn_claims::TurnClaim, agent_dir: &Path) -> PathBuf {
    claim
        .stdout_path
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            agent_dir
                .join("antigravity-console")
                .join(&claim.session_id)
                .join(&claim.run_id)
                .join("stdout.log")
        })
}

fn is_antigravity_acp_claim(claim: &crate::turn_claims::TurnClaim) -> bool {
    claim.provider == "antigravity"
        && (claim.adapter.as_deref() == Some(ANTIGRAVITY_ACP_ADAPTER)
            || claim
                .result
                .as_ref()
                .and_then(|result| result.get("transport"))
                .and_then(Value::as_str)
                == Some(ANTIGRAVITY_ACP_ADAPTER))
}

/// The native session id the provider's stdout has confirmed: the
/// `session/new` or `session/resume` response. A partially appended frame is
/// pending, not an error.
fn read_session_identity(stdout_path: &Path) -> Result<Option<String>> {
    let Some(frame) = find_rpc_response(stdout_path, SESSION_ID_REQUEST) else {
        return Ok(None);
    };
    let Some(id) = frame.pointer("/result/sessionId").and_then(Value::as_str) else {
        return Ok(None);
    };
    validate_uuid(id, "Antigravity session id")?;
    Ok(Some(id.to_string()))
}

// ACP loads context from the conversation DB but only appends new steps to
// the JSONL. Seed the independent display source before starting the process.
pub(crate) fn restore_transcript(archive: &Path, session_id: &str, native: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    validate_uuid(native, "Antigravity session id")?;
    let root = antigravity_brain_root().context("HOME is unset")?;
    let path = conversation_transcript_path(&root, native);
    crate::codex_attachments::create_dir_owner_only(path.parent().context("missing logs path")?)?;
    let mut source = std::fs::File::open(archive)?;
    persist_transcript_binding(&path, session_id, native)?;
    let mut target = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    std::io::copy(&mut source, &mut target)?;
    target.sync_all()?;
    Ok(())
}

fn persist_transcript_binding(
    transcript: &Path,
    session_id: &str,
    provider_session_id: &str,
) -> Result<()> {
    // A local claim, projected by the daemon before discovery runs.
    crate::managed_source_claim::ensure_bindable(session_id, transcript, provider_session_id)?;
    if transcript
        .file_name()
        .is_some_and(|name| name == "transcript_full.jsonl")
    {
        // Earlier bindings may name the shortened sibling. That durable owner
        // still prevents another session from taking over; it does not
        // authorize another source to be enrolled beside the full transcript.
        crate::managed_source_claim::ensure_bindable(
            session_id,
            &transcript.with_file_name("transcript.jsonl"),
            provider_session_id,
        )?;
    }
    crate::managed_source_claim::confirm_identity(
        session_id,
        "antigravity",
        transcript,
        provider_session_id,
        None,
        None,
    )?;
    Ok(())
}

fn bind_source_owner(
    conn: &rusqlite::Connection,
    transcript: &Path,
    session_id: &str,
    provider_session_id: &str,
) -> Result<()> {
    let path = crate::storage_v2_shipper::stable_source_path(transcript);
    let path = path.to_string_lossy();
    let binding = crate::state::session_binding::SessionBinding::new(conn);
    if let Some(existing) = binding.get_for_provider(&path, "antigravity")? {
        anyhow::ensure!(
            existing == session_id,
            "Antigravity transcript already has another managed owner"
        );
    }
    // Earlier bindings may name the shortened sibling. That durable owner still
    // prevents another session from taking over; it does not authorize another
    // source to be enrolled beside the full native transcript.
    if transcript
        .file_name()
        .is_some_and(|name| name == "transcript_full.jsonl")
    {
        let legacy = crate::storage_v2_shipper::stable_source_path(
            &transcript.with_file_name("transcript.jsonl"),
        );
        if let Some(existing) =
            binding.get_for_provider(&legacy.to_string_lossy(), "antigravity")?
        {
            anyhow::ensure!(
                existing == session_id,
                "Antigravity transcript already has another managed owner"
            );
        }
    }
    binding.bind_for_thread(&path, session_id, "antigravity", Some(provider_session_id))
}

use crate::state::session_binding::SourceOwnership;

/// Resolve exact native identity from durable claims or structured stdout.
/// Unconfirmed nonterminal launches hold unowned sources until identity arrives;
/// once known, unrelated Shadow sources are released without being retagged.
/// Terminal claims remain ownership evidence but never create a global hold.
pub(crate) fn bind_discovered_source(
    conn: &rusqlite::Connection,
    path: &Path,
    claims: &[impl std::borrow::Borrow<crate::turn_claims::TurnClaim>],
    agent_dir: &Path,
) -> Result<SourceOwnership> {
    let Some(logs) = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))
    else {
        return Ok(SourceOwnership::Unclaimed);
    };
    let Some(system) = logs
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))
    else {
        return Ok(SourceOwnership::Unclaimed);
    };
    let Some(conversation) = system.parent() else {
        return Ok(SourceOwnership::Unclaimed);
    };
    let Some(provider_id) = conversation
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|id| Uuid::parse_str(id).is_ok())
    else {
        return Ok(SourceOwnership::Unclaimed);
    };
    let mut owner: Option<&str> = None;
    let mut pending_owner = false;
    for claim in claims
        .iter()
        .map(std::borrow::Borrow::borrow)
        .filter(|claim: &&crate::turn_claims::TurnClaim| claim.provider == "antigravity")
    {
        let nonterminal = !matches!(claim.state.as_str(), "terminal" | "failed");
        let id = if claim.provider_identity_confirmed {
            match claim.provider_thread_id.as_deref() {
                Some(id) if Uuid::parse_str(id).is_ok() => Some(id.to_string()),
                _ => {
                    tracing::warn!(run_id = %claim.run_id, "Ignoring invalid confirmed Antigravity identity");
                    None
                }
            }
        } else {
            let stdout = claim_stdout_path(claim, agent_dir);
            match read_session_identity(&stdout) {
                Ok(id) => id,
                Err(error) => {
                    tracing::warn!(run_id = %claim.run_id, %error, "Skipping invalid Antigravity claim output");
                    None
                }
            }
        };
        pending_owner |= nonterminal && id.is_none();
        if id.as_deref() != Some(provider_id) {
            continue;
        }
        if let Some(existing) = owner {
            anyhow::ensure!(
                existing == claim.session_id,
                "Antigravity thread has conflicting Console claims"
            );
        }
        owner = Some(&claim.session_id);
    }
    if let Some(session_id) = owner {
        bind_source_owner(conn, path, session_id, provider_id)?;
        return Ok(SourceOwnership::Managed(session_id.to_string()));
    }
    Ok(if pending_owner {
        SourceOwnership::Pending
    } else {
        SourceOwnership::Unclaimed
    })
}

async fn checkpoint(session: &str, native: &str, run: &str) -> anyhow::Result<()> {
    let config = crate::config::ShipperConfig::from_env()?;
    config.enforce_transport()?;
    let Some(token) = config.api_token else {
        return Ok(());
    };
    let http = crate::fork_staging::native_state_http_client()?;
    crate::fork_staging::export_antigravity_native_state(
        &http,
        &config.api_url,
        &token,
        session,
        native,
        Some(run),
    )
    .await?;
    Ok(())
}

impl AntigravityAcpSink {
    fn transcript_exists(&self, session_id: &str) -> bool {
        locate_conversation_transcript(session_id).is_some()
    }

    /// Bind the native conversation to this Console session: local claim,
    /// turn-claim identity, binding event, and (once the file exists) a wake for
    /// the transcript shipper.
    async fn bind_session(&self, session_id: &str, turn_ended: bool) {
        let Some(brain) = antigravity_brain_root() else {
            tracing::warn!(run_id = %self.run_id, "HOME is unset; Antigravity source binding is pending");
            return;
        };
        let transcript = conversation_transcript_path(&brain, session_id);
        let bound =
            persist_transcript_binding(&transcript, &self.session_id, session_id).and_then(|()| {
                crate::turn_claims::default_registry()?.mark_provider_binding(
                    &self.run_id,
                    session_id,
                    Some(&transcript.to_string_lossy()),
                )
            });
        if let Err(error) = bound {
            tracing::warn!(run_id = %self.run_id, %error, "Antigravity source binding is pending");
            return;
        }
        self.post_binding(session_id, &transcript).await;
        if transcript.is_file() {
            self.wake_transcript_shipper(&transcript, session_id, turn_ended)
                .await;
        }
    }

    async fn post_binding(&self, provider_session_id: &str, transcript: &Path) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": provider_session_id,
            "source_path": transcript.to_string_lossy(),
        })));
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>) {
        self.publish_phase(phase, tool_name.as_deref(), None);
    }

    fn post_workers(&self, snapshot: Value) {
        self.post_event(&self.delegation_event(
            ANTIGRAVITY_ACP_ADAPTER,
            "antigravity-acp",
            snapshot,
        ));
    }

    /// A held `elicitation/create` as a pause request the app can answer. The
    /// answer comes back as `session.answer_pause` and is written to agy's
    /// stdin by [`answer_antigravity_acp_elicitation`].
    fn pause_request_event(&self, frame: &Value) -> Option<Value> {
        let rpc_id = jsonrpc_id_text(frame.get("id")?)?;
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        let summary = params
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("Antigravity needs your answer before it can continue.");
        Some(self.run_event(
            "pause_request",
            &format!("pause_request:{rpc_id}"),
            json!({
                "managed_transport": ANTIGRAVITY_ACP_ADAPTER,
                "request_key": elicitation_request_key(&self.run_id, &rpc_id),
                "provider_request_id": rpc_id,
                "provider_ref": {
                    "method": ELICITATION_METHOD,
                    "request_id": frame.get("id"),
                    "reply_transport": REPLY_TRANSPORT_CONSOLE_PUSH,
                    "run_id": self.run_id,
                    "tool_call_id": params.get("toolCallId"),
                },
                "kind": "structured_question",
                "title": "Antigravity has a question",
                "summary": summary,
                "tool_name": "ask_question",
                "request_payload": {
                    "questions": elicitation_questions(&params),
                    "message": params.get("message"),
                    "mode": params.get("mode"),
                    "requestedSchema": params.get("requestedSchema"),
                },
                "can_respond": true,
                "single_active": true,
            }),
        ))
    }

    fn live_event(&self, signal: &LiveSignal) -> Value {
        let payload = match signal {
            LiveSignal::Text {
                item_id,
                seq,
                delta,
                text,
                completed,
            } => json!({
                "progress_kind": "bridge_live_transcript_delta",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "item_id": item_id,
                "seq": seq,
                "item_seq": seq,
                "delta": delta,
                "live_text": text,
                "item_completed": completed,
                "turn_completed": false,
            }),
            LiveSignal::Tool {
                item_id,
                seq,
                name,
                command,
                output,
                completed,
            } => json!({
                "progress_kind": "console_live_tool_item",
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "item_id": item_id,
                "tool_name": name,
                "command": command,
                "output": output,
                "status": if *completed { "completed" } else { "running" },
                "seq": seq,
                "completed": completed,
            }),
        };
        let seq = match signal {
            LiveSignal::Text { seq, .. } | LiveSignal::Tool { seq, .. } => *seq,
        };
        self.run_event(
            "progress_signal",
            &format!("live:{seq}"),
            self.with_transport(payload),
        )
    }

    async fn post_terminal(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr: Option<String>,
    ) {
        self.persist_local_phase("finished", None, Utc::now());
        let payload =
            self.terminal_payload(terminal_state, terminal_state, exit_code, stderr.as_deref());
        self.hand_off_terminal(terminal_state, payload);
    }

    #[cfg(unix)]
    async fn wake_transcript_shipper(
        &self,
        source_path: &Path,
        provider_session_id: &str,
        turn_ended: bool,
    ) {
        let Some(socket_path) = crate::config::get_agent_transcript_wake_socket_path().ok() else {
            return;
        };
        if !socket_path.exists() {
            return;
        }
        let payload = json!({
            "provider": "antigravity",
            "path": source_path,
            "phase": if turn_ended { "idle" } else { "thinking" },
            "session_id": self.session_id,
            "run_id": self.run_id,
            "turn_id": self.turn_id,
            "provider_turn_id": provider_session_id,
            "client_request_id": self.client_request_id,
            "wake_reason": if turn_ended { "turn_completed" } else { "turn_started" },
            "observed_at_ms": Utc::now().timestamp_millis(),
            "file_len_hint": std::fs::metadata(source_path).ok().map(|metadata| metadata.len()),
        });
        let bytes = payload.to_string().into_bytes();
        let write = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
            stream.set_write_timeout(Some(Duration::from_millis(50)))?;
            stream.write_all(&bytes)
        });
        if tokio::time::timeout(Duration::from_millis(75), write)
            .await
            .is_err()
        {
            eprintln!(
                "[antigravity-print] latency stage=durable_wake_miss session={} run={} reason=timeout",
                self.session_id, self.run_id
            );
        }
    }

    #[cfg(not(unix))]
    async fn wake_transcript_shipper(
        &self,
        _source_path: &Path,
        _provider_session_id: &str,
        _turn_ended: bool,
    ) {
    }
}

#[must_use]
async fn cleanup_process_group(process_group_id: Option<i32>) -> bool {
    crate::console_adapter::cleanup_process_group("antigravity-acp", process_group_id).await
}

fn private_output_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?)
}

fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(path, permissions)?;
    Ok(())
}

fn validate_uuid(value: &str, field: &str) -> Result<()> {
    Uuid::parse_str(value).with_context(|| format!("{field} must be a UUID"))?;
    Ok(())
}

fn normalized_optional(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
// Tests serialize process-wide env mutations with std::sync::Mutex guards across .await.
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use tokio::process::Command;

    fn worker(id: &str, role: &str) -> crate::antigravity_subagents::WorkingChild {
        crate::antigravity_subagents::WorkingChild {
            conversation_id: id.to_string(),
            record: serde_json::from_value(json!({
                "parent_conversation_id": "p",
                "type_name": "worker",
                "role": role,
            }))
            .unwrap(),
        }
    }

    #[test]
    fn a_quiet_turn_with_workers_at_work_says_it_waits_and_model_output_withdraws_it() {
        let mut wait = ParentWait::default();
        // Nothing at work: nothing to say.
        assert_eq!(wait.record(Vec::new(), Vec::new()), None);

        let waiting = wait
            .record(
                vec![worker("w1", "Doc auditor"), worker("w2", "Nav auditor")],
                Vec::new(),
            )
            .expect("a new wait is posted");
        assert_eq!(waiting["blocks_parent"], true);
        assert_eq!(waiting["count"], 2);
        assert_eq!(waiting["kinds"], json!({"subagent": 2}));
        assert_eq!(waiting["items"][0]["description"], "Doc auditor");
        assert_eq!(waiting["items"][0]["agent_type"], "swarm");
        assert_eq!(waiting["items"][0]["native_child_id"], "w1");
        // The same set inside the restate interval is not reposted.
        assert_eq!(
            wait.record(
                vec![worker("w1", "Doc auditor"), worker("w2", "Nav auditor")],
                Vec::new()
            ),
            None
        );
        // One worker finished: the set changed.
        let fewer = wait
            .record(vec![worker("w2", "Nav auditor")], Vec::new())
            .unwrap();
        assert_eq!(fewer["count"], 1);
        assert_eq!(fewer["blocks_parent"], true);

        // The model spoke: still one worker, no longer a wait, still named.
        let spoke = wait.model_spoke().expect("a standing wait is withdrawn");
        assert_eq!(spoke["blocks_parent"], false);
        assert_eq!(spoke["count"], 1);
        assert_eq!(spoke["items"][0]["description"], "Nav auditor");
        assert_eq!(wait.model_spoke(), None, "withdrawn once");

        // The turn ended: an empty registry clears it.
        let ended = wait.turn_ended().unwrap();
        assert_eq!(ended["count"], 0);
        assert_eq!(ended["items"], json!([]));
        assert_eq!(wait.turn_ended(), None);
    }

    fn session_update(sid: &str, update: Value) -> Value {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": update}})
    }

    fn call(id: &str, name: &str, status: &str) -> Value {
        session_update(
            "s",
            json!({
                "sessionUpdate": if status == "in_progress" { "tool_call" } else { "tool_call_update" },
                "toolCallId": id,
                "name": name,
                "status": status,
                "args": {"CommandLine": format!("probe {id}")},
            }),
        )
    }

    fn fold(stream: &mut AcpStream, frames: &[Value]) {
        let lines: Vec<Vec<u8>> = frames
            .iter()
            .map(|frame| serde_json::to_vec(frame).unwrap())
            .collect();
        stream.apply_lines(&lines);
    }

    /// The 2026-12-10 incident, frame for frame: two commands agy backgrounded,
    /// a reply, then nothing for ten hours with the prompt open.
    #[test]
    fn a_call_the_model_moved_on_from_is_background_work_not_the_running_tool() {
        let mut stream = AcpStream::new("run");
        let thought = session_update(
            "s",
            json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "hm"}}),
        );
        let usage = session_update(
            "s",
            json!({"sessionUpdate": "usage_update", "used": 1, "size": 2}),
        );
        let reply = session_update(
            "s",
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Raycasting."}}),
        );

        // One step makes two calls at once: both run in the foreground.
        fold(
            &mut stream,
            &[
                thought.clone(),
                usage.clone(),
                call("a", "read_file", "in_progress"),
                call("b", "run_command", "in_progress"),
            ],
        );
        assert!(stream.foreground_call_open());
        assert!(stream.background_calls().is_empty());
        fold(
            &mut stream,
            &[
                call("a", "read_file", "completed"),
                call("b", "run_command", "completed"),
            ],
        );
        assert!(!stream.foreground_call_open());

        // A command outlives its step: the model thinks again while it runs.
        fold(
            &mut stream,
            &[
                call("c", "run_command", "in_progress"),
                thought.clone(),
                usage.clone(),
            ],
        );
        assert!(!stream.foreground_call_open());
        assert_eq!(stream.background_calls().len(), 1);
        // Another, then a subagent call the worker scan owns, then the reply.
        fold(
            &mut stream,
            &[
                call("d", "run_command", "in_progress"),
                call("e", "invoke_subagent", "in_progress"),
                reply,
                usage,
            ],
        );
        let background = stream.background_calls();
        assert_eq!(
            background
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "d"]
        );
        assert_eq!(background[0].command, "probe c");
        assert!(!stream.foreground_call_open());

        // The wait names both commands as shell work the parent is blocked on.
        let mut wait = ParentWait {
            last_model_at: Instant::now() - WORKER_WAIT_QUIET,
            ..ParentWait::default()
        };
        let waiting = wait
            .record(Vec::new(), background)
            .expect("a wait is posted");
        assert_eq!(waiting["blocks_parent"], true);
        assert_eq!(waiting["kinds"], json!({"shell": 2}));
        assert_eq!(waiting["items"][1]["description"], "probe d");
        assert!(waiting["items"][0]["started_at"].is_string());

        // Killing them ends both calls; nothing is left to wait on.
        fold(
            &mut stream,
            &[
                call("c", "run_command", "failed"),
                call("d", "run_command", "failed"),
            ],
        );
        assert!(stream.background_calls().is_empty());
        let cleared = wait
            .record(Vec::new(), stream.background_calls())
            .expect("the change is posted");
        assert_eq!(cleared["count"], 0);
        assert_eq!(cleared["blocks_parent"], false);
    }

    #[test]
    fn an_open_timer_is_waited_on_and_a_subagent_call_is_left_to_the_scan() {
        assert_eq!(background_call_kind("run_command"), Some("shell"));
        assert_eq!(background_call_kind("schedule"), Some("timer"));
        assert_eq!(background_call_kind("read_file"), Some("other"));
        assert_eq!(background_call_kind("invoke_subagent"), None);
    }

    #[test]
    fn workers_and_commands_wait_together() {
        let mut wait = ParentWait::default();
        let command = OpenCall {
            id: "c".to_string(),
            name: "run_command".to_string(),
            command: "bun test".to_string(),
            opened_at: Utc::now(),
            backgrounded: true,
        };
        let waiting = wait
            .record(vec![worker("w1", "Doc auditor")], vec![command])
            .unwrap();
        assert_eq!(waiting["count"], 2);
        assert_eq!(waiting["kinds"], json!({"subagent": 1, "shell": 1}));
        assert_eq!(waiting["blocks_parent"], true);
    }

    fn golden_antigravity_sink(
        home: &crate::console_sink_golden::GoldenHome,
    ) -> AntigravityAcpSink {
        use crate::console_sink_golden::*;
        AntigravityAcpSink {
            run: ConsoleRun {
                provider: &ANTIGRAVITY_CONSOLE,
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
            stdout_path: home.temp.path().join("stdout.jsonl"),
        }
    }

    #[test]
    fn console_sink_golden_antigravity() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("antigravity");
        let sink = golden_antigravity_sink(&home);
        let transcript = home.temp.path().join("brain/conversation.pb");
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_binding(PROVIDER_THREAD, &transcript).await;
            sink.post_phase("thinking", None).await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal("run_failed", Some(2), Some("boom".to_string()))
                .await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("antigravity", &captured);
    }

    #[test]
    #[cfg(unix)]
    fn lsof_positive_holder_survives_unrelated_scan_warnings() {
        use std::os::unix::process::ExitStatusExt;
        let mut output = std::process::Output {
            status: std::process::ExitStatus::from_raw(256),
            stdout: b"p1234\n".to_vec(),
            stderr: b"WARNING: cannot stat unrelated filesystem\n".to_vec(),
        };
        assert_eq!(lsof_output_liveness(&output), ClaimLiveness::Live);
        output.stdout.clear();
        assert_eq!(lsof_output_liveness(&output), ClaimLiveness::Unknown);
        output.stderr.clear();
        assert_eq!(lsof_output_liveness(&output), ClaimLiveness::Gone);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_stdout_scan_excludes_only_proven_pre_claim_inspection_failures() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let stdout = dir.path().join("stdout.log");
        std::fs::write(&stdout, "").unwrap();
        let stdout = std::fs::metadata(stdout).unwrap();
        let proc_root = dir.path().join("proc");
        let process = proc_root.join("123");
        std::fs::create_dir_all(&process).unwrap();
        // A symlink loop gives a deterministic fd-table inspection error,
        // including when the tests run as root and chmod cannot deny access.
        symlink("fd", process.join("fd")).unwrap();
        let claimed_at = Utc::now();
        let inspect = |claim, start| {
            stdout_liveness_from_processes(
                std::fs::read_dir(&proc_root).unwrap(),
                &stdout,
                claim,
                |_| start,
            )
        };
        let old_start = claimed_at - chrono::Duration::minutes(10);
        assert_eq!(
            inspect(Some(claimed_at), Some(old_start)),
            ClaimLiveness::Gone
        );
        // A provider born in the claim's second can round down in ps. Neither
        // that overlap nor unavailable claim/process identity proves absence.
        assert_eq!(
            inspect(
                Some(claimed_at),
                Some(claimed_at - chrono::Duration::seconds(1))
            ),
            ClaimLiveness::Unknown
        );
        assert_eq!(
            inspect(
                Some(claimed_at),
                Some(claimed_at + chrono::Duration::seconds(1))
            ),
            ClaimLiveness::Unknown
        );
        assert_eq!(inspect(Some(claimed_at), None), ClaimLiveness::Unknown);
        assert_eq!(inspect(None, Some(old_start)), ClaimLiveness::Unknown);

        // An exited process holds nothing, however young: a zombie whose fd
        // table cannot be read, and a pid that vanished mid-scan.
        let young = Some(claimed_at + chrono::Duration::seconds(1));
        std::fs::write(process.join("stat"), "123 (gh) Z 1 123 123 0 -1\n").unwrap();
        assert_eq!(inspect(Some(claimed_at), young), ClaimLiveness::Gone);
        std::fs::write(process.join("stat"), "123 (a) b) R 1 123 123 0 -1\n").unwrap();
        assert_eq!(inspect(Some(claimed_at), young), ClaimLiveness::Unknown);
        let entries: Vec<_> = std::fs::read_dir(&proc_root).unwrap().collect();
        std::fs::remove_dir_all(&process).unwrap();
        assert_eq!(
            stdout_liveness_from_processes(entries, &stdout, Some(claimed_at), |_| young),
            ClaimLiveness::Gone
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_stdout_scan_finds_writer_after_process_and_descriptor_errors() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout.log");
        std::fs::write(&stdout_path, "").unwrap();
        let stdout = std::fs::metadata(&stdout_path).unwrap();
        let proc_root = dir.path().join("proc");
        std::fs::create_dir_all(proc_root.join("1")).unwrap();
        symlink("fd", proc_root.join("1/fd")).unwrap();
        for pid in ["2", "3"] {
            let fd = proc_root.join(pid).join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            symlink("0", fd.join("0")).unwrap();
        }
        symlink(&stdout_path, proc_root.join("3/fd/1")).unwrap();
        let mut entries = std::fs::read_dir(&proc_root)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        entries.sort_by_key(|entry| entry.file_name());
        // Force incomplete evidence before the holder, regardless of filesystem
        // enumeration order. Missing identity must not short-circuit positives.
        let entries = std::iter::once(Err(std::io::Error::from(
            std::io::ErrorKind::PermissionDenied,
        )))
        .chain(entries.into_iter().map(Ok));
        assert_eq!(
            stdout_liveness_from_processes(entries, &stdout, Some(Utc::now()), |_| None),
            ClaimLiveness::Live
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_stdout_scan_does_not_retain_vanished_descriptors() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout.log");
        std::fs::write(&stdout_path, "").unwrap();
        let stdout = std::fs::metadata(stdout_path).unwrap();
        let proc_root = dir.path().join("proc");
        let fd = proc_root.join("123/fd");
        std::fs::create_dir_all(&fd).unwrap();
        symlink("already-closed", fd.join("1")).unwrap();
        assert_eq!(
            stdout_liveness_from_processes(
                std::fs::read_dir(&proc_root).unwrap(),
                &stdout,
                Some(Utc::now()),
                |_| None,
            ),
            ClaimLiveness::Gone
        );
    }

    #[test]
    fn antigravity_startup_releases_abandoned_pre_spawn_claims_without_mutating_sources() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let longhouse_home = dir.path().join("longhouse");
        let db_path = dir.path().join("state.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
                let registry = crate::turn_claims::default_registry().unwrap();
                let agent_dir = crate::config::get_agent_dir().unwrap();
                let native_id = Uuid::new_v4().to_string();
                let native = conversation_transcript_path(&antigravity_brain_root().unwrap(), &native_id);
                let shadow = conversation_transcript_path(&antigravity_brain_root().unwrap(), &Uuid::new_v4().to_string());
                let source = b"{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-09-06T22:07:35Z\",\"content\":\"native answer\"}\n";
                for path in [&native, &shadow] {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, source).unwrap();
                }
                // These are distinct crash boundaries, not elapsed-time cases:
                // before output setup, before exec, mid-response, and after the session response.
                for output in [
                    None,
                    Some(String::new()),
                    Some("{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"".to_string()),
                    Some(format!("{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessionId\":\"{native_id}\"}}}}\n")),
                ] {
                    let run_id = Uuid::new_v4().to_string();
                    let session_id = Uuid::new_v4().to_string();
                    registry.claim(&run_id, &session_id, &Uuid::new_v4().to_string(), None, None, "antigravity").unwrap();
                    let claim = registry.read(&run_id).unwrap();
                    let stdout = claim_stdout_path(&claim, &agent_dir);
                    if let Some(output) = output {
                        std::fs::create_dir_all(stdout.parent().unwrap()).unwrap();
                        std::fs::write(&stdout, output).unwrap();
                    }
                    let has_identity = read_session_identity(&stdout).unwrap().is_some();
                    assert_eq!(
                        bind_discovered_source(&conn, &shadow, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                        if has_identity { SourceOwnership::Unclaimed } else { SourceOwnership::Pending },
                    );
                    assert_eq!(recover_antigravity_acp_turns("test", Some(db_path.clone())).await.unwrap(), 0);
                    assert_eq!(registry.read(&run_id).unwrap().state, "terminal");
                    let terminal = read_outbox_events(&crate::config::get_agent_runtime_events_outbox_dir().unwrap())
                        .into_iter().find(|event| event["run_id"] == run_id && event["kind"] == "terminal_signal").unwrap();
                    assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
                    assert_eq!(
                        bind_discovered_source(&conn, &shadow, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                        SourceOwnership::Unclaimed,
                    );
                    if has_identity {
                        assert_eq!(
                            bind_discovered_source(&conn, &native, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                            SourceOwnership::Managed(session_id),
                        );
                    }
                    assert_eq!(std::fs::read(&native).unwrap(), source);
                    assert_eq!(std::fs::read(&shadow).unwrap(), source);
                }
            })
            },
        );
    }

    #[test]
    fn antigravity_startup_retains_unrecorded_live_writer_until_identity_and_exit() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let longhouse_home = dir.path().join("longhouse");
        let db_path = dir.path().join("state.db");
        let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
                use tokio::io::AsyncWriteExt;

                let registry = crate::turn_claims::default_registry().unwrap();
                let agent_dir = crate::config::get_agent_dir().unwrap();
                let run_id = Uuid::new_v4().to_string();
                let session_id = Uuid::new_v4().to_string();
                let native_id = Uuid::new_v4().to_string();
                let native = conversation_transcript_path(&antigravity_brain_root().unwrap(), &native_id);
                let shadow = conversation_transcript_path(&antigravity_brain_root().unwrap(), &Uuid::new_v4().to_string());
                let source = b"{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-09-06T22:07:35Z\",\"content\":\"native answer\"}\n";
                std::fs::create_dir_all(native.parent().unwrap()).unwrap();
                std::fs::write(&native, source).unwrap();
                registry.claim(&run_id, &session_id, &Uuid::new_v4().to_string(), None, None, "antigravity").unwrap();
                let stdout = claim_stdout_path(&registry.read(&run_id).unwrap(), &agent_dir);
                std::fs::create_dir_all(stdout.parent().unwrap()).unwrap();
                std::fs::write(stdout.with_file_name(PROMPTS_SIDECAR), b"{\"id\":4,\"kind\":\"prompt\"}\n").unwrap();
                // The child owns the durable output, but the engine died
                // before persisting any PID, adapter or provider identity.
                let mut child = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(format!(
                        "read first; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessionId\":\"{native_id}\"}}}}'; read second; printf '%s\\n' '{{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{{\"stopReason\":\"end_turn\",\"usage\":{{\"inputTokens\":1}}}}}}'"
                    ))
                    .stdin(Stdio::piped())
                    .stdout(Stdio::from(private_output_file(&stdout).unwrap()))
                    .kill_on_drop(true)
                    .spawn().unwrap();
                assert_eq!(recover_antigravity_acp_turns("test", Some(db_path.clone())).await.unwrap(), 1);
                assert_eq!(registry.read(&run_id).unwrap().state, "claimed");
                assert_eq!(
                    bind_discovered_source(&conn, &shadow, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                    SourceOwnership::Pending,
                );
                child.stdin.as_mut().unwrap().write_all(b"\n").await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !registry.read(&run_id).unwrap().provider_identity_confirmed {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await.unwrap();
                assert_eq!(
                    bind_discovered_source(&conn, &native, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                    SourceOwnership::Managed(session_id.clone()),
                );
                assert_eq!(
                    bind_discovered_source(&conn, &shadow, &registry.list_all().unwrap(), &agent_dir).unwrap(),
                    SourceOwnership::Unclaimed,
                );
                child.stdin.as_mut().unwrap().write_all(b"\n").await.unwrap();
                assert!(child.wait().await.unwrap().success());
                tokio::time::timeout(Duration::from_secs(5), async {
                    while registry.read(&run_id).unwrap().state != "terminal" {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }).await.unwrap();
                let terminal = read_outbox_events(&crate::config::get_agent_runtime_events_outbox_dir().unwrap())
                    .into_iter().find(|event| event["run_id"] == run_id && event["kind"] == "terminal_signal").unwrap();
                assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
                assert_eq!(std::fs::read(&native).unwrap(), source);
            })
            },
        );
    }

    #[test]
    fn antigravity_legacy_mirror_owner_blocks_cross_session_rebinding() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::state::db::open_db(Some(&dir.path().join("state.db"))).unwrap();
        let native_id = Uuid::new_v4().to_string();
        let transcript = conversation_transcript_path(dir.path(), &native_id);
        let legacy = transcript.with_file_name("transcript.jsonl");
        let session_id = Uuid::new_v4().to_string();
        bind_source_owner(&conn, &legacy, &session_id, &native_id).unwrap();
        assert!(
            bind_source_owner(&conn, &transcript, &Uuid::new_v4().to_string(), &native_id).is_err()
        );
        bind_source_owner(&conn, &transcript, &session_id, &native_id).unwrap();
        let binding = crate::state::session_binding::SessionBinding::new(&conn);
        for path in [&transcript, &legacy] {
            assert_eq!(
                binding
                    .get_for_provider(
                        &crate::storage_v2_shipper::stable_source_path(path).to_string_lossy(),
                        "antigravity"
                    )
                    .unwrap(),
                Some(session_id.clone()),
            );
        }
    }

    #[test]
    fn antigravity_console_and_discovery_share_one_source_across_current_and_legacy_turns() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let dir = tempfile::Builder::new()
            .prefix("agy-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = dir.path().join("home");
        let longhouse_home = dir.path().join("longhouse");
        let db_path = dir.path().join("state.db");
        crate::state::db::open_db(Some(&db_path)).unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
            async fn receive_wake(listener: &tokio::net::UnixListener) -> Value {
                tokio::time::timeout(Duration::from_secs(2), async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut bytes).await.unwrap();
                    serde_json::from_slice(&bytes).unwrap()
                }).await.unwrap()
            }

            let registry = crate::turn_claims::default_registry().unwrap();
            let agent_dir = crate::config::get_agent_dir().unwrap();
            let session_id = Uuid::new_v4().to_string();
            let provider_id = Uuid::new_v4().to_string();
            let transcript = conversation_transcript_path(&antigravity_brain_root().unwrap(), &provider_id);
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            std::fs::write(&transcript, b"{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-09-06T22:07:35Z\",\"content\":\"hello\"}\n").unwrap();
            let native_bytes = std::fs::read(&transcript).unwrap();
            let mirror = transcript.with_file_name("transcript.jsonl");
            std::fs::write(&mirror, &native_bytes).unwrap();
            let socket = crate::config::get_agent_transcript_wake_socket_path().unwrap();
            std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let make_sink = || {
                let run_id = Uuid::new_v4().to_string();
                let thread_id = Uuid::new_v4().to_string();
                registry.claim(&run_id, &session_id, &thread_id, None, None, "antigravity").unwrap();
                let run_dir = agent_dir.join("antigravity-console").join(&session_id).join(&run_id);
                std::fs::create_dir_all(&run_dir).unwrap();
                AntigravityAcpSink {
                    run: ConsoleRun {
                        provider: &ANTIGRAVITY_CONSOLE,
                        session_id: session_id.clone(),
                        thread_id,
                        turn_id: None,
                        run_id,
                        client_request_id: None,
                        launch_id: Uuid::new_v4().to_string(),
                        process_group_id: None,
                        machine_name: "test".to_string(),
                        local_db_path: Some(db_path.clone()),
                        runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir().unwrap(),
                    },
                    stdout_path: run_dir.join("stdout.log"),
                }
            };
            let sink = make_sink();
            std::fs::write(&sink.stdout_path, format!("{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessionId\":\"{provider_id}\"}}}}\n")).unwrap();
            sink.bind_session(&provider_id, false).await;
            let wake = receive_wake(&listener).await;
            assert_eq!(wake["phase"], "thinking");
            assert_eq!(wake["wake_reason"], "turn_started");
            let providers = crate::discovery::get_providers().into_iter()
                .filter(|provider| provider.name == "antigravity")
                .collect::<Vec<_>>();
            let discovered = crate::discovery::discover_all_files(&providers);
            let selected = crate::storage_v2_shipper::stable_source_path(&transcript);
            assert_eq!(discovered, vec![(selected.clone(), "antigravity")]);
            assert_eq!(crate::storage_v2_shipper::stable_source_path(Path::new(wake["path"].as_str().unwrap())), selected);
            assert_eq!(crate::discovery::session_path_for_watcher_event(&mirror, &providers), None);
            assert!(registry.list_nonterminal().unwrap().iter().any(|claim| claim.run_id == sink.run_id));
            assert_eq!(registry.read(&sink.run_id).unwrap().provider_thread_id.as_deref(), Some(provider_id.as_str()));
            finish_for_test(&sink, Verdict::Completed).await;
            let wake = receive_wake(&listener).await;
            assert_eq!(wake["phase"], "idle");
            assert_eq!(wake["wake_reason"], "turn_completed");
            assert_eq!(registry.read(&sink.run_id).unwrap().state, "terminal");
            let terminal = read_outbox_events(&sink.runtime_events_outbox_dir).into_iter()
                .find(|event| event["run_id"] == sink.run_id && event["kind"] == "terminal_signal").unwrap();
            assert_eq!(terminal["payload"]["terminal_state"], "run_completed");

            let legacy = make_sink();
            registry.mark_provider_binding(&legacy.run_id, &provider_id, Some(&mirror.to_string_lossy())).unwrap();
            finish_for_test(&legacy, Verdict::Completed).await;
            receive_wake(&listener).await;
            let terminal = read_outbox_events(&legacy.runtime_events_outbox_dir).into_iter()
                .find(|event| event["run_id"] == legacy.run_id && event["kind"] == "terminal_signal").unwrap();
            assert_eq!(terminal["payload"]["terminal_state"], "run_completed");
            // The console writes a claim; discovery reads a binding. The daemon
            // is what joins them, so the test projects the claims exactly as the
            // observation scan does before asserting what discovery sees.
            crate::managed_source_claim::project_claims(&db_path).expect("project claims");
            let conn = crate::state::db::open_db(Some(&db_path)).unwrap();
            assert_eq!(
                crate::state::session_binding::SessionBinding::new(&conn)
                    .get_for_provider(&std::fs::canonicalize(&transcript).unwrap().to_string_lossy(), "antigravity").unwrap(),
                Some(session_id.clone()),
            );
            assert_eq!(
                crate::state::session_binding::SessionBinding::new(&conn)
                    .get_for_provider(&std::fs::canonicalize(&mirror).unwrap().to_string_lossy(), "antigravity").unwrap(),
                None,
            );
            assert_eq!(registry.read(&legacy.run_id).unwrap().source_path.as_deref(), Some(transcript.to_string_lossy().as_ref()));
            assert_eq!(std::fs::read(&transcript).unwrap(), native_bytes);
            assert_eq!(std::fs::read(&mirror).unwrap(), native_bytes);

            // A launch that terminates without a session fails rather than claiming
            // success, and its pending hold must not outlive the terminal claim.
            let missing = make_sink();
            let unrelated = conversation_transcript_path(&antigravity_brain_root().unwrap(), &Uuid::new_v4().to_string());
            assert_eq!(bind_discovered_source(&conn, &unrelated, &registry.list_all().unwrap(), &agent_dir).unwrap(), SourceOwnership::Pending);
            finish_for_test(&missing, Verdict::Failed("agy exited before the turn ended".to_string())).await;
            let terminal = read_outbox_events(&missing.runtime_events_outbox_dir).into_iter()
                .find(|event| event["run_id"] == missing.run_id && event["kind"] == "terminal_signal").unwrap();
            assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
            assert_eq!(bind_discovered_source(&conn, &unrelated, &registry.list_all().unwrap(), &agent_dir).unwrap(), SourceOwnership::Unclaimed);
        })
            },
        );
    }

    #[test]
    fn antigravity_conflicting_claims_block_only_their_exact_native_source() {
        let dir = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(dir.path().join("claims"));
        let conflicted_id = Uuid::new_v4().to_string();
        let unrelated_id = Uuid::new_v4().to_string();
        let unrelated_owner = Uuid::new_v4().to_string();
        for (provider_id, session_id) in [
            (&conflicted_id, Uuid::new_v4().to_string()),
            (&conflicted_id, Uuid::new_v4().to_string()),
            (&unrelated_id, unrelated_owner.clone()),
        ] {
            let run_id = Uuid::new_v4().to_string();
            registry
                .claim(
                    &run_id,
                    &session_id,
                    &Uuid::new_v4().to_string(),
                    None,
                    None,
                    "antigravity",
                )
                .unwrap();
            registry
                .mark_provider_binding(&run_id, provider_id, None)
                .unwrap();
        }
        let conn = crate::state::db::open_db(Some(&dir.path().join("state.db"))).unwrap();
        let claims = registry.list_all().unwrap();
        let unrelated = conversation_transcript_path(&dir.path().join("brain"), &unrelated_id);
        assert_eq!(
            bind_discovered_source(&conn, &unrelated, &claims, dir.path()).unwrap(),
            SourceOwnership::Managed(unrelated_owner)
        );
        let conflicted = conversation_transcript_path(&dir.path().join("brain"), &conflicted_id);
        assert!(bind_discovered_source(&conn, &conflicted, &claims, dir.path()).is_err());
    }

    /// Settle a test sink the way `finish_turn` does for a recovered claim whose
    /// process is already gone.
    async fn finish_for_test(sink: &AntigravityAcpSink, verdict: Verdict) {
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&sink.run_id)
            .unwrap();
        let mut stream = AcpStream::new(&sink.run_id);
        let mut process = MonitorProcess::Recovered(claim);
        finish_turn(
            &mut process,
            sink,
            &mut stream,
            verdict,
            None,
            &sink.stdout_path.with_file_name("stderr.log"),
            true,
            &mut None,
        )
        .await;
    }

    fn read_outbox_events(outbox: &Path) -> Vec<Value> {
        crate::execution_journal::captured(outbox)
    }

    // ---- Protocol fold -------------------------------------------------

    fn frame(value: Value) -> Vec<u8> {
        serde_json::to_vec(&value).unwrap()
    }

    fn update(kind: &str, extra: Value) -> Vec<u8> {
        let mut update = json!({"sessionUpdate": kind});
        for (key, value) in extra.as_object().unwrap() {
            update[key] = value.clone();
        }
        frame(
            json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}}),
        )
    }

    fn reply(id: i64, stop: &str, usage: bool) -> Vec<u8> {
        let mut result = json!({"stopReason": stop});
        if usage {
            result["usage"] = json!({"inputTokens": 1, "totalTokens": 2});
        }
        frame(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    #[test]
    fn console_argv_is_acp_with_the_console_permission_flag_only() {
        assert_eq!(
            console_turn_argv(),
            vec![
                "acp".to_string(),
                "--dangerously-skip-permissions".to_string()
            ]
        );
    }

    #[test]
    fn a_turn_ends_when_every_issued_prompt_has_a_reply() {
        let mut stream = AcpStream::new("run");
        let issued = [FIRST_PROMPT_ID];
        assert_eq!(stream.verdict(&issued, false), Verdict::Pending);
        stream.apply_lines(&[reply(FIRST_PROMPT_ID, "end_turn", true)]);
        assert_eq!(stream.verdict(&issued, false), Verdict::Completed);
    }

    #[test]
    fn the_first_prompts_early_end_turn_does_not_end_a_steered_turn() {
        // The acp2 trace: the steer arrives, the first prompt's RPC returns at
        // once, the turn keeps running and the steer's reply ends it.
        let mut stream = AcpStream::new("run");
        let issued = [FIRST_PROMPT_ID, 1_700_000_000_000_000];
        stream.apply_lines(&[reply(FIRST_PROMPT_ID, "end_turn", true)]);
        assert_eq!(stream.verdict(&issued, false), Verdict::Pending);
        stream.apply_lines(&[
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "ACP_STEER_OK"}}),
            ),
            reply(1_700_000_000_000_000, "end_turn", true),
        ]);
        assert_eq!(stream.verdict(&issued, false), Verdict::Completed);
    }

    #[test]
    fn an_executor_error_chunk_with_a_usageless_end_turn_is_a_failed_turn() {
        // The acp4 trace: a 429 arrives as agent text and `end_turn` without usage.
        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "\n\u{26a0} agent executor error: generating and executing: Error 429"}}),
            ),
            reply(FIRST_PROMPT_ID, "end_turn", false),
        ]);
        match stream.verdict(&[FIRST_PROMPT_ID], false) {
            Verdict::Failed(message) => assert!(message.contains("Error 429"), "{message}"),
            other => panic!("expected a failed turn, got {other:?}"),
        }
    }

    #[test]
    fn agy_1_5_6s_bare_termination_chunk_is_a_failed_turn_too() {
        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "\n\u{26a0} Agent execution terminated due to error.\n"}}),
            ),
            reply(FIRST_PROMPT_ID, "end_turn", false),
        ]);
        assert!(matches!(
            stream.verdict(&[FIRST_PROMPT_ID], false),
            Verdict::Failed(_)
        ));
    }

    #[test]
    fn failure_words_come_from_agys_database_then_its_text_then_a_plain_statement() {
        use crate::antigravity_step_errors::tests::{add_step, error_payload, make_db};
        let home = tempfile::tempdir().unwrap();
        temp_env::with_var("HOME", Some(home.path()), || {
            let bare = "\u{26a0} Agent execution terminated due to error.";
            assert_eq!(
                executor_failure_words(bare, Some("c1")),
                crate::antigravity_step_errors::UNSPECIFIED_FAILURE
            );
            let detailed = "\u{26a0} agent executor error: generating and executing: Error 429";
            assert_eq!(executor_failure_words(detailed, None), detailed);
            let db = home
                .path()
                .join(".gemini/antigravity-cli/conversations/c1.db");
            let conn = make_db(&db);
            add_step(&conn, 0, 14, b"");
            add_step(
                &conn,
                1,
                17,
                &error_payload("Error 400, Message: Incorrect API key provided.", 400, 1),
            );
            assert_eq!(
                executor_failure_words(bare, Some("c1")),
                "Error 400, Message: Incorrect API key provided."
            );
        });
    }

    #[test]
    fn a_reply_that_merely_quotes_the_error_marker_with_usage_still_completes() {
        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "\u{26a0} agent executor error was transient"}}),
            ),
            reply(FIRST_PROMPT_ID, "end_turn", true),
        ]);
        assert_eq!(
            stream.verdict(&[FIRST_PROMPT_ID], false),
            Verdict::Completed
        );
    }

    #[test]
    fn rpc_errors_cancel_requests_and_odd_stop_reasons_are_classified() {
        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[frame(
            json!({"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"boom"}}),
        )]);
        assert_eq!(
            stream.verdict(&[4], false),
            Verdict::Failed("boom".to_string())
        );
        assert_eq!(stream.verdict(&[4], true), Verdict::Cancelled);

        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[reply(4, "cancelled", true)]);
        assert_eq!(stream.verdict(&[4], true), Verdict::Cancelled);
        // A provider-reported cancel is a cancel even before the claim shows it.
        assert_eq!(stream.verdict(&[4], false), Verdict::Cancelled);
        let mut stream = AcpStream::new("run");
        stream.apply_lines(&[reply(4, "max_tokens", true)]);
        assert_eq!(
            stream.verdict(&[4], false),
            Verdict::Failed("agy stopped the turn: max_tokens".to_string())
        );
        assert_eq!(stream.verdict(&[], false), Verdict::Pending);
    }

    #[test]
    fn each_model_step_reply_is_its_own_message() {
        // Shape of a real agy turn (2026-11-27): replies between subagent waits
        // are split only by usage and thought updates, never by a tool call.
        let mut stream = AcpStream::new("run");
        let signals = stream.apply_lines(&[
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "Launched"}}),
            ),
            // The generated title arrives mid-reply and does not end it.
            update("session_info_update", json!({"title": "Launched"})),
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": " 4"}}),
            ),
            update("usage_update", json!({"used": 10})),
            update(
                "agent_thought_chunk",
                json!({"content": {"type": "text", "text": "waiting"}}),
            ),
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "\n\n1 of 4"}}),
            ),
            update("usage_update", json!({"used": 20})),
            update(
                "agent_message_chunk",
                json!({"content": {"type": "text", "text": "\n\n2 of 4"}}),
            ),
            update("usage_update", json!({"used": 30})),
            reply(4, "end_turn", true),
        ]);
        let texts: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                LiveSignal::Text {
                    item_id,
                    text,
                    completed,
                    ..
                } => Some((item_id.clone(), text.clone(), *completed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            texts,
            vec![
                ("run:message:0".to_string(), "Launched 4".to_string(), true),
                ("run:message:1".to_string(), "\n\n1 of 4".to_string(), true),
                ("run:message:2".to_string(), "\n\n2 of 4".to_string(), true),
            ]
        );
    }

    #[test]
    fn message_chunks_accumulate_and_a_tool_call_closes_the_message() {
        let mut stream = AcpStream::new("run");
        let signals = stream.apply_lines(&[
            update("agent_message_chunk", json!({"content": {"type": "text", "text": "Hel"}})),
            update("agent_message_chunk", json!({"content": {"type": "text", "text": "lo"}})),
            update(
                "tool_call",
                json!({"toolCallId": "c1", "name": "run_command", "args": {"CommandLine": "echo hi"}, "status": "in_progress"}),
            ),
            update(
                "tool_call_update",
                json!({"toolCallId": "c1", "name": "run_command", "args": {"CommandLine": "echo hi"}, "status": "completed", "rawOutput": {"output": "hi\n"}}),
            ),
            update("agent_message_chunk", json!({"content": {"type": "text", "text": "Done"}})),
            reply(4, "end_turn", true),
        ]);
        let texts: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                LiveSignal::Text {
                    item_id,
                    text,
                    completed,
                    ..
                } => Some((item_id.clone(), text.clone(), *completed)),
                _ => None,
            })
            .collect();
        // Only the newest text of a message is kept per read, and the tool call
        // starts a new message.
        assert_eq!(
            texts,
            vec![
                ("run:message:0".to_string(), "Hello".to_string(), true),
                ("run:message:1".to_string(), "Done".to_string(), true),
            ]
        );
        let tools: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                LiveSignal::Tool {
                    command,
                    output,
                    completed,
                    ..
                } => Some((command.clone(), output.clone(), *completed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            vec![
                ("echo hi".to_string(), String::new(), false),
                ("echo hi".to_string(), "hi\n".to_string(), true),
            ]
        );
    }

    /// agy names the tool and passes its arguments separately (observed on a
    /// real `agy acp` run). The tool name is what the status slot carries, so it
    /// stays the bare name: a name with the JSON arguments appended overflowed
    /// the Runtime Host's 128-character `tool_name` and was refused with a 422.
    #[test]
    fn a_tool_call_keeps_its_bare_name_and_summarizes_its_arguments() {
        let mut stream = AcpStream::new("run");
        let long_command = format!("search-hub sources \"{}\"\necho done", "x".repeat(200));
        let signals = stream.apply_lines(&[
            update(
                "tool_call",
                json!({"toolCallId": "c1", "name": "read_file", "args": {"EndLine": 120, "Path": "/repo/AGENTS.md", "StartLine": 1}, "status": "in_progress", "kind": "read", "title": "File ../repo/AGENTS.md"}),
            ),
            update(
                "tool_call",
                json!({"toolCallId": "c2", "name": "run_command", "args": {"CommandLine": long_command}, "status": "in_progress"}),
            ),
            update("tool_call", json!({"toolCallId": "c3", "name": "list_dir", "status": "in_progress"})),
        ]);
        let tools: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                LiveSignal::Tool { name, command, .. } => Some((name.clone(), command.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            tools,
            vec![
                ("read_file".to_string(), "/repo/AGENTS.md".to_string()),
                ("run_command".to_string(), long_command.clone()),
                ("list_dir".to_string(), "list_dir".to_string()),
            ]
        );
    }

    #[test]
    fn the_growth_reader_waits_for_a_whole_line_and_tolerates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout.log");
        let mut stream = AcpStream::new("run");
        assert!(stream.poll(&path).unwrap().is_empty());
        let whole = update(
            "agent_message_chunk",
            json!({"content": {"type": "text", "text": "hi"}}),
        );
        let (head, tail) = whole.split_at(10);
        std::fs::write(&path, head).unwrap();
        assert!(stream.poll(&path).unwrap().is_empty());
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(tail).unwrap();
        file.write_all(b"\n").unwrap();
        assert_eq!(stream.poll(&path).unwrap().len(), 1);
    }

    #[test]
    fn session_identity_comes_from_the_session_response_and_must_be_a_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout.log");
        assert_eq!(read_session_identity(&path).unwrap(), None);
        std::fs::write(
            &path,
            b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"abc\"}}\n",
        )
        .unwrap();
        assert!(
            read_session_identity(&path).is_err(),
            "a prefix is not an identity"
        );
        let id = Uuid::new_v4().to_string();
        std::fs::write(
            &path,
            format!("{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"sessionId\":\"{id}\"}}}}\n"),
        )
        .unwrap();
        assert_eq!(read_session_identity(&path).unwrap(), Some(id));
    }

    // ---- A fake `agy acp` ------------------------------------------------

    /// A scripted ACP agent. The first prompt's text picks the scenario:
    /// `ok`, `child`, `hold:<name>`, `steer:<name>`, `cancel`, `stubborn`,
    /// `error`, `exit`. Every request it receives is appended to
    /// `requests.jsonl` in its working directory.
    #[cfg(unix)]
    fn write_fake_agy(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = root.join("fake-agy");
        std::fs::write(
            &bin,
            r#"#!/usr/bin/env python3
import json, os, pathlib, queue, subprocess, sys, threading, time, uuid

cwd = pathlib.Path.cwd()
home = pathlib.Path.home()
incoming = queue.Queue()

def reader():
    for line in sys.stdin:
        line = line.strip()
        if line:
            incoming.put(json.loads(line))
    incoming.put(None)

threading.Thread(target=reader, daemon=True).start()

def out(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()

def log(message):
    with open(cwd / "requests.jsonl", "a") as handle:
        handle.write(json.dumps(message) + "\n")

def update(sid, body):
    out({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": body}})

def transcript(sid, text):
    path = home / ".gemini" / "antigravity-cli" / "brain" / sid / ".system_generated" / "logs" / "transcript_full.jsonl"
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a") as handle:
        handle.write(json.dumps({"step_index": path.stat().st_size if path.exists() else 0, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-10-12T00:00:00Z", "content": text}) + "\n")

def finish(mid, stop="end_turn", usage=True):
    result = {"stopReason": stop}
    if usage:
        result["usage"] = {"inputTokens": 1, "outputTokens": 1, "totalTokens": 2}
    out({"jsonrpc": "2.0", "id": mid, "result": result})

def chunk(sid, text):
    update(sid, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})

def tool(sid, status="in_progress"):
    update(sid, {"sessionUpdate": "tool_call", "toolCallId": "call_1", "name": "run_command", "args": {"CommandLine": "sleep 1"}, "status": status})

def wait_for(name):
    while not (cwd / name).exists():
        time.sleep(0.01)

def prompt_text(message):
    return "".join(block.get("text", "") for block in message["params"]["prompt"] if block.get("type") == "text")

sid = None
while True:
    message = incoming.get()
    if message is None:
        break
    log(message)
    method, mid = message.get("method"), message.get("id")
    if method == "initialize":
        out({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1, "agentCapabilities": {"promptCapabilities": {"image": True}}}})
    elif method in ("session/new", "session/resume"):
        sid = message["params"].get("sessionId") or str(uuid.uuid4())
        transcript(sid, "seed")
        out({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid}})
    elif method == "session/set_model":
        out({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/close":
        out({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/prompt":
        text = prompt_text(message)
        scenario, _, name = text.partition(":")
        if scenario == "child":
            child = subprocess.Popen(["sleep", "300"])
            (cwd / "child.pid").write_text(str(child.pid))
        if scenario in ("hold", "steer", "cancel", "stubborn"):
            tool(sid)
        if scenario == "hold":
            wait_for("release-" + name)
        elif scenario == "steer":
            follow = incoming.get()
            log(follow)
            finish(mid)  # the quirk: the first prompt returns at once
            wait_for("release-" + name)
            chunk(sid, "STEERED")
            transcript(sid, "STEERED")
            finish(follow["id"])
            continue
        elif scenario == "cancel":
            while True:
                follow = incoming.get()
                log(follow)
                if follow.get("method") == "session/cancel":
                    finish(mid, "cancelled")
                    break
            continue
        elif scenario == "stubborn":
            while True:
                follow = incoming.get()
                log(follow)
        elif scenario == "error":
            chunk(sid, "\n⚠ agent executor error: generating and executing: Error 429")
            finish(mid, usage=False)
            continue
        elif scenario == "refused":
            # agy 1.5.6 on a request the vendor refused outright (HTTP 400/404).
            chunk(sid, "\n⚠ Agent execution terminated due to error.\n")
            finish(mid, usage=False)
            continue
        elif scenario == "exit":
            os._exit(3)
        elif scenario == "ask":
            out({"jsonrpc": "2.0", "id": "elicit-1", "method": "elicitation/create", "params": {
                "sessionId": sid, "mode": "form", "message": "Which way?",
                "requestedSchema": {"type": "object", "properties": {
                    "q1": {"type": "string", "title": "Which path?", "oneOf": [{"const": "a", "title": "Path A"}, {"const": "b", "title": "Path B"}]},
                    "q1_other": {"type": "string", "title": "Other"}}}}})
            while True:
                follow = incoming.get()
                log(follow)
                if follow.get("id") == "elicit-1" and "result" in follow:
                    break
        chunk(sid, "DONE")
        transcript(sid, "DONE")
        finish(mid)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(unix)]
    fn acp_requests(root: &Path) -> Vec<Value> {
        std::fs::read_to_string(root.join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[cfg(unix)]
    fn requests_with_method(root: &Path, method: &str) -> Vec<Value> {
        acp_requests(root)
            .into_iter()
            .filter(|request| request["method"] == method)
            .collect()
    }

    #[cfg(unix)]
    async fn start_fake_turn(
        root: &Path,
        bin: &Path,
        prompt: &str,
        conversation_id: Option<String>,
        image_paths: Vec<PathBuf>,
        model: Option<&str>,
    ) -> Result<AntigravityAcpRunSummary> {
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let client_request_id = format!("acp-{run_id}");
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                Some(&client_request_id),
                "antigravity",
            )
            .unwrap();
        start_antigravity_acp_turn(AntigravityAcpRunConfig {
            session_id,
            thread_id,
            turn_id: Some(turn_id),
            run_id,
            client_request_id: Some(client_request_id),
            cwd: root.to_path_buf(),
            antigravity_bin: bin.to_string_lossy().into_owned(),
            prompt: prompt.to_string(),
            image_paths,
            model: model.map(str::to_string),
            conversation_id,
            machine_name: "antigravity-acp-test".to_string(),
            local_db_path: Some(root.join("state.db")),
        })
        .await
    }

    #[cfg(unix)]
    async fn wait_terminal(run_id: &str) -> crate::turn_claims::TurnClaim {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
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
                "run {run_id} did not settle"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_group_exit(process_group_id: i32) {
        wait_until("the process group to exit", || {
            !crate::process_group::group_is_alive(process_group_id)
        })
        .await;
    }

    /// Run `body` with a scratch HOME and Longhouse home and a fake agent.
    #[cfg(unix)]
    fn with_fake_agy<F, Fut>(body: F)
    where
        F: FnOnce(PathBuf, PathBuf, PathBuf) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::Builder::new()
            .prefix("agy-acp-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("longhouse");
        std::fs::create_dir_all(&home).unwrap();
        let root = temp.path().join("work");
        std::fs::create_dir_all(&root).unwrap();
        let fake = write_fake_agy(temp.path());
        let db_path = temp.path().join("state.db");
        let _ = crate::state::db::open_db(Some(&db_path)).unwrap();
        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || runtime.block_on(body(root, db_path, fake)),
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_new_console_turn_handshakes_completes_and_reaps_its_process_group() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(
                &root,
                &fake,
                "child",
                None,
                vec![],
                Some("gemini-4-hydrogen-low"),
            )
            .await
            .unwrap();
            let session = summary
                .provider_thread_id
                .clone()
                .expect("identity is known at launch");
            assert!(Uuid::parse_str(&session).is_ok());
            assert_eq!(
                summary.argv[1..],
                [
                    "acp".to_string(),
                    "--dangerously-skip-permissions".to_string()
                ]
            );
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            assert_eq!(claim.provider_thread_id.as_deref(), Some(session.as_str()));
            let methods: Vec<String> = acp_requests(&root)
                .iter()
                .filter_map(|request| request["method"].as_str().map(str::to_string))
                .collect();
            assert_eq!(
                methods,
                [
                    "initialize",
                    "session/new",
                    "session/set_model",
                    "session/prompt",
                    "session/close"
                ]
            );
            assert_eq!(
                requests_with_method(&root, "session/set_model")[0]["params"]["modelId"],
                "gemini-4-hydrogen-low"
            );
            let params = &requests_with_method(&root, "session/new")[0]["params"];
            assert_eq!(
                params["_meta"]["antigravity"]["systemPrompt"]["append"],
                crate::session_note::text()
            );
            assert_eq!(params["mcpServers"], json!([]));
            assert_eq!(
                requests_with_method(&root, "session/prompt")[0]["params"]["prompt"],
                json!([{"type": "text", "text": "child"}])
            );
            wait_group_exit(summary.process_group_id).await;
            let child: i32 = std::fs::read_to_string(root.join("child.pid"))
                .unwrap()
                .parse()
                .unwrap();
            assert_eq!(
                unsafe { libc::kill(child, 0) },
                -1,
                "the tool child outlived the turn"
            );
            assert!(!fifo_of(Path::new(&summary.stdout_path)).exists());
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    /// A turn started the moment the previous one on the same conversation
    /// reports its terminal must not find the conversation still locked by the
    /// previous monitor. Repeated, because the window is short.
    #[cfg(unix)]
    #[test]
    fn a_turn_started_right_after_the_last_one_ends_is_never_refused_for_the_lock() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::Builder::new()
            .prefix("agy-acp-")
            .tempdir_in("/tmp")
            .unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("longhouse");
        std::fs::create_dir_all(&home).unwrap();
        let root = temp.path().join("work");
        std::fs::create_dir_all(&root).unwrap();
        let fake = write_fake_agy(temp.path());
        let _ = crate::state::db::open_db(Some(&temp.path().join("state.db"))).unwrap();
        let refused = temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
                    let registry = crate::turn_claims::default_registry().unwrap();
                    let conversation = Uuid::new_v4().to_string();
                    let session_id = Uuid::new_v4().to_string();
                    let thread_id = Uuid::new_v4().to_string();
                    let mut refused = Vec::new();
                    let mut previous: Option<String> = None;
                    for round in 0..12 {
                        if let Some(run_id) = previous.as_ref() {
                            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                            while registry.read(run_id).unwrap().state != "terminal" {
                                assert!(tokio::time::Instant::now() < deadline);
                                tokio::task::yield_now().await;
                            }
                        }
                        let run_id = Uuid::new_v4().to_string();
                        registry
                            .claim(&run_id, &session_id, &thread_id, None, None, "antigravity")
                            .unwrap();
                        match start_antigravity_acp_turn(AntigravityAcpRunConfig {
                            session_id: session_id.clone(),
                            thread_id: thread_id.clone(),
                            turn_id: None,
                            run_id,
                            client_request_id: None,
                            cwd: root.clone(),
                            antigravity_bin: fake.to_string_lossy().into_owned(),
                            prompt: "ok".to_string(),
                            image_paths: Vec::new(),
                            model: None,
                            conversation_id: Some(conversation.clone()),
                            machine_name: "antigravity-acp-test".to_string(),
                            local_db_path: Some(root.join("state.db")),
                        })
                        .await
                        {
                            Ok(summary) => previous = Some(summary.run_id),
                            Err(error) => {
                                refused.push(format!("round {round}: {error:#}"));
                                break;
                            }
                        }
                    }
                    if let Some(run_id) = previous {
                        wait_terminal(&run_id).await;
                    }
                    refused
                })
            },
        );
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[cfg(unix)]
    #[test]
    fn resume_sends_the_full_conversation_id_and_refuses_a_prefix() {
        with_fake_agy(|root, _db, fake| async move {
            let id = Uuid::new_v4().to_string();
            let prefix = id[..8].to_string();
            let refused = start_fake_turn(&root, &fake, "ok", Some(prefix), vec![], None).await;
            assert!(refused.is_err(), "a short id must never reach agy");
            assert!(acp_requests(&root).is_empty());

            let summary = start_fake_turn(&root, &fake, "ok", Some(id.clone()), vec![], None)
                .await
                .unwrap();
            assert_eq!(summary.provider_thread_id.as_deref(), Some(id.as_str()));
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            let resumes = requests_with_method(&root, "session/resume");
            assert_eq!(resumes.len(), 1);
            assert_eq!(resumes[0]["params"]["sessionId"], id);
            assert_eq!(
                resumes[0]["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
                crate::session_note::text()
            );
            assert!(requests_with_method(&root, "session/new").is_empty());
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn images_travel_as_native_image_prompt_parts() {
        with_fake_agy(|root, _db, fake| async move {
            let png = root.join("shot.png");
            std::fs::write(&png, b"\x89PNG fake").unwrap();
            let summary = start_fake_turn(&root, &fake, "ok", None, vec![png], None)
                .await
                .unwrap();
            wait_terminal(&summary.run_id).await;
            let prompt = &requests_with_method(&root, "session/prompt")[0]["params"]["prompt"];
            assert_eq!(prompt[0], json!({"type": "text", "text": "ok"}));
            assert_eq!(prompt[1]["type"], "image");
            assert_eq!(prompt[1]["mimeType"], "image/png");
            assert!(!prompt[1]["data"].as_str().unwrap().is_empty());
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_steer_with_an_image_is_a_second_prompt_and_the_early_end_turn_does_not_end_the_turn() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "steer:s1", None, vec![], None)
                .await
                .unwrap();
            wait_until("the first prompt", || {
                !requests_with_method(&root, "session/prompt").is_empty()
            })
            .await;
            let png = root.join("steer.png");
            std::fs::write(&png, b"\x89PNG steer").unwrap();
            steer_antigravity_acp_turn(
                &summary.run_id,
                &summary.session_id,
                "change course",
                &[png],
            )
            .await
            .unwrap();
            wait_until("the steer to arrive", || {
                requests_with_method(&root, "session/prompt").len() == 2
            })
            .await;
            let steer = &requests_with_method(&root, "session/prompt")[1]["params"]["prompt"];
            assert_eq!(steer[0]["text"], "change course");
            assert_eq!(steer[1]["type"], "image");
            // The first prompt has already answered end_turn; the turn is not over.
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert_eq!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&summary.run_id)
                    .unwrap()
                    .state,
                "spawned"
            );
            std::fs::write(root.join("release-s1"), b"go").unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            wait_group_exit(summary.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn an_ask_question_is_held_as_a_pause_and_the_app_answer_reaches_agy() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "ask", None, vec![], None)
                .await
                .unwrap();
            let initialize = &requests_with_method(&root, "initialize")[0];
            assert_eq!(
                initialize["params"]["clientCapabilities"]["elicitation"],
                json!({"form": {}})
            );
            let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
            let pause_request = || {
                read_outbox_events(&outbox)
                    .into_iter()
                    .find(|event| event["kind"] == "pause_request")
            };
            wait_until("the pause request", || pause_request().is_some()).await;
            let event = pause_request().unwrap();
            let payload = &event["payload"];
            assert_eq!(payload["provider_ref"]["reply_transport"], "console_push");
            assert_eq!(payload["provider_request_id"], "elicit-1");
            assert_eq!(payload["can_respond"], true);
            assert_eq!(
                payload["request_payload"]["questions"],
                json!([{
                    "id": "q1",
                    "question": "Which path?",
                    "multi_select": false,
                    "options": [
                        {"label": "Path A", "value": "a"},
                        {"label": "Path B", "value": "b"},
                    ],
                }])
            );
            let request_key = payload["request_key"].as_str().unwrap().to_string();
            // The question is open: the turn waits on it.
            assert_eq!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .read(&summary.run_id)
                    .unwrap()
                    .state,
                "spawned"
            );
            let response = answer_antigravity_acp_elicitation(
                &summary.session_id,
                &request_key,
                Some("elicit-1"),
                "answer",
                Some(&json!({"q1": ["b"]})),
                None,
                Some("Which path?: b"),
            )
            .await
            .unwrap();
            assert_eq!(response["status"], "resolved");
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            let reply = acp_requests(&root)
                .into_iter()
                .find(|message| message["id"] == "elicit-1")
                .unwrap();
            assert_eq!(
                reply["result"],
                json!({"action": "accept", "content": {"q1": "b"}})
            );
            // Answered once; the turn is over.
            assert!(matches!(
                answer_antigravity_acp_elicitation(
                    &summary.session_id,
                    &request_key,
                    Some("elicit-1"),
                    "answer",
                    Some(&json!({"q1": ["a"]})),
                    None,
                    None,
                )
                .await,
                Err(ElicitationAnswerError::NotAnswerable(_))
            ));
            wait_group_exit(summary.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[test]
    fn an_agy_question_form_maps_to_app_questions_and_back() {
        let params = json!({
            "message": "Two questions",
            "requestedSchema": {"type": "object", "properties": {
                "q10": {"type": "string", "title": "Tenth?"},
                "q2": {"type": "array", "title": "Which files?", "items": {"anyOf": [
                    {"const": "x.rs", "title": "x.rs"}, {"const": "y.rs", "title": "y.rs"}]}},
                "q2_other": {"type": "string", "title": "Other"},
                "q1": {"type": "string", "title": "Which path?", "oneOf": [
                    {"const": "a", "title": "Path A"}, {"const": "b", "title": "Path B"}]},
                "q1_other": {"type": "string", "title": "Other"},
            }},
        });
        let questions = elicitation_questions(&params);
        let ids: Vec<&str> = questions
            .iter()
            .map(|q| q["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["q1", "q2", "q10"]);
        assert_eq!(questions[1]["multi_select"], true);
        assert_eq!(
            questions[1]["options"][1],
            json!({"label": "y.rs", "value": "y.rs"})
        );
        assert_eq!(questions[2]["options"], json!([]));
        // A choice fills the field; typed text goes to its `_other` companion,
        // or to the field itself when it has none.
        let content = elicitation_content(
            &params,
            Some(&json!({"q1": ["something else"], "q2": ["x.rs", "z.rs"], "q10": "ten"})),
            None,
        );
        assert_eq!(
            content,
            json!({"q1_other": "something else", "q2": ["x.rs"], "q2_other": "z.rs", "q10": "ten"})
        );
        // Free text answers a lone question.
        let single = json!({"requestedSchema": {"properties": {
            "q1": {"type": "string", "oneOf": [{"const": "a", "title": "A"}]},
            "q1_other": {"type": "string"}}}});
        assert_eq!(
            elicitation_content(&single, None, Some("neither")),
            json!({"q1_other": "neither"})
        );
        assert_eq!(jsonrpc_id_text(&json!(7)).as_deref(), Some("7"));
        assert_eq!(
            parse_elicitation_request_key(&elicitation_request_key("run-1", "7")),
            Some(("run-1", "7"))
        );
        assert_eq!(parse_elicitation_request_key("codex:run-1:7"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_steer_is_refused_once_the_turn_is_over_or_unknown() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "ok", None, vec![], None)
                .await
                .unwrap();
            wait_terminal(&summary.run_id).await;
            assert_eq!(
                steer_antigravity_acp_turn(&summary.run_id, &summary.session_id, "late", &[]).await,
                Err("turn_not_steerable".to_string())
            );
            assert_eq!(
                steer_antigravity_acp_turn(
                    &Uuid::new_v4().to_string(),
                    &summary.session_id,
                    "x",
                    &[]
                )
                .await,
                Err("turn_not_steerable".to_string())
            );
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn an_executor_error_chunk_settles_the_turn_as_failed() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "error", None, vec![], None)
                .await
                .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_failed");
            let events =
                read_outbox_events(&crate::config::get_agent_runtime_events_outbox_dir().unwrap());
            let terminal = events
                .iter()
                .find(|event| {
                    event["run_id"] == summary.run_id && event["kind"] == "terminal_signal"
                })
                .expect("a terminal event");
            assert!(
                terminal["payload"]["stderr_tail"]
                    .as_str()
                    .unwrap()
                    .contains("Error 429"),
                "{terminal}"
            );
            wait_group_exit(summary.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_request_fails_the_turn_in_the_words_agy_kept_in_its_database() {
        use crate::antigravity_step_errors::tests::{add_step, error_payload, make_db};
        with_fake_agy(|root, _db, fake| async move {
            let terminal_detail = |run_id: &str| {
                read_outbox_events(&crate::config::get_agent_runtime_events_outbox_dir().unwrap())
                    .into_iter()
                    .find(|event| event["run_id"] == run_id && event["kind"] == "terminal_signal")
                    .expect("a terminal event")["payload"]["stderr_tail"]
                    .as_str()
                    .unwrap()
                    .to_string()
            };
            // Nothing recorded: the turn still fails, with a plain statement.
            let summary = start_fake_turn(&root, &fake, "refused", None, vec![], None)
                .await
                .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_failed");
            assert_eq!(
                terminal_detail(&summary.run_id),
                crate::antigravity_step_errors::UNSPECIFIED_FAILURE
            );
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;

            // agy kept the refusal: its words are the failure's.
            let id = Uuid::new_v4().to_string();
            let words = "agent executor error: generating and executing: Error 400, Message: Incorrect API key provided.";
            let db = PathBuf::from(std::env::var_os("HOME").unwrap())
                .join(".gemini/antigravity-cli/conversations")
                .join(format!("{id}.db"));
            let conn = make_db(&db);
            add_step(&conn, 0, 14, b"");
            add_step(&conn, 1, 17, &error_payload(words, 400, 1));
            let summary = start_fake_turn(&root, &fake, "refused", Some(id), vec![], None)
                .await
                .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_failed");
            assert_eq!(terminal_detail(&summary.run_id), words);
            drop(conn);
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_provider_that_exits_mid_turn_fails_the_turn() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "exit", None, vec![], None)
                .await
                .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_failed");
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn interrupt_sends_session_cancel_and_settles_as_cancelled() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "cancel", None, vec![], None)
                .await
                .unwrap();
            wait_until("the prompt", || {
                !requests_with_method(&root, "session/prompt").is_empty()
            })
            .await;
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&summary.run_id)
                .unwrap();
            interrupt_antigravity_acp_turn(
                &summary.run_id,
                &summary.session_id,
                &summary.thread_id,
                claim.turn_id.as_deref().unwrap(),
            )
            .await
            .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
            assert_eq!(requests_with_method(&root, "session/cancel").len(), 1);
            wait_group_exit(summary.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_cancel_agy_ignores_is_enforced_by_killing_the_group_after_the_grace() {
        with_fake_agy(|root, _db, fake| async move {
            let summary = start_fake_turn(&root, &fake, "stubborn", None, vec![], None)
                .await
                .unwrap();
            wait_until("the prompt", || {
                !requests_with_method(&root, "session/prompt").is_empty()
            })
            .await;
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&summary.run_id)
                .unwrap();
            let started = std::time::Instant::now();
            interrupt_antigravity_acp_turn(
                &summary.run_id,
                &summary.session_id,
                &summary.thread_id,
                claim.turn_id.as_deref().unwrap(),
            )
            .await
            .unwrap();
            let claim = wait_terminal(&summary.run_id).await;
            assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
            assert!(
                started.elapsed() >= CANCEL_GRACE,
                "killed before the grace elapsed"
            );
            wait_group_exit(summary.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&summary.launch_id).await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn console_restart_contract() {
        with_fake_agy(|root, db_path, fake| async move {
            // A turn whose monitor dies with the engine is re-adopted and completes.
            let first = start_fake_turn(&root, &fake, "hold:live", None, vec![], None)
                .await
                .unwrap();
            wait_until("the first prompt", || {
                !requests_with_method(&root, "session/prompt").is_empty()
            })
            .await;
            crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
            assert!(crate::process_group::group_is_alive(first.process_group_id));
            assert_eq!(
                recover_antigravity_acp_turns("antigravity-acp-test", Some(db_path.clone()))
                    .await
                    .unwrap(),
                1
            );
            assert!(crate::process_group::group_is_alive(first.process_group_id));
            std::fs::write(root.join("release-live"), b"go").unwrap();
            let completed = wait_terminal(&first.run_id).await;
            assert_eq!(completed.result.unwrap()["terminal_state"], "run_completed");
            wait_group_exit(first.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
            let events =
                read_outbox_events(&crate::config::get_agent_runtime_events_outbox_dir().unwrap());
            let binding_keys = events
                .iter()
                .filter(|event| {
                    event["run_id"] == first.run_id && event["kind"] == "binding_signal"
                })
                .filter_map(|event| event["dedupe_key"].as_str())
                .collect::<std::collections::HashSet<_>>();
            assert_eq!(
                binding_keys.len(),
                1,
                "recovery must preserve one logical binding"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event["run_id"] == first.run_id
                        && event["kind"] == "terminal_signal")
                    .count(),
                1
            );

            // A recovered turn can still be stopped, and the stop is enforced.
            let stop = start_fake_turn(&root, &fake, "stubborn", None, vec![], None)
                .await
                .unwrap();
            wait_until("the stop prompt", || {
                requests_with_method(&root, "session/prompt").len() == 2
            })
            .await;
            crate::console_lifecycle::stop_test_monitor(&stop.launch_id).await;
            assert_eq!(
                recover_antigravity_acp_turns("antigravity-acp-test", Some(db_path.clone()))
                    .await
                    .unwrap(),
                1
            );
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&stop.run_id)
                .unwrap();
            interrupt_antigravity_acp_turn(
                &stop.run_id,
                &stop.session_id,
                &stop.thread_id,
                claim.turn_id.as_deref().unwrap(),
            )
            .await
            .unwrap();
            let stopped = wait_terminal(&stop.run_id).await;
            assert_eq!(stopped.result.unwrap()["terminal_state"], "run_cancelled");
            wait_group_exit(stop.process_group_id).await;
            crate::console_lifecycle::stop_test_monitor(&stop.launch_id).await;

            // A reused pid with a different start time is not adopted or signalled.
            let mismatch = start_fake_turn(&root, &fake, "stubborn", None, vec![], None)
                .await
                .unwrap();
            wait_until("the mismatch prompt", || {
                requests_with_method(&root, "session/prompt").len() == 3
            })
            .await;
            crate::console_lifecycle::stop_test_monitor(&mismatch.launch_id).await;
            let claims = crate::turn_claims::default_registry().unwrap();
            let claim = claims.read(&mismatch.run_id).unwrap();
            claims
                .mark_spawned_invocation(
                    &claim.run_id,
                    claim.pid.unwrap(),
                    claim.process_group_id.unwrap(),
                    Some("reused-pid-with-a-different-start-time".to_string()),
                    ANTIGRAVITY_ACP_ADAPTER,
                    &mismatch.launch_id,
                    claim.provider_thread_id.as_deref(),
                    claim.stdout_path.as_deref().unwrap(),
                    claim.stderr_path.as_deref().unwrap(),
                    claim.result.clone().unwrap(),
                )
                .unwrap();
            assert_eq!(
                recover_antigravity_acp_turns("antigravity-acp-test", Some(db_path.clone()))
                    .await
                    .unwrap(),
                0
            );
            assert!(crate::process_group::group_is_alive(
                mismatch.process_group_id
            ));
            assert_eq!(claims.read(&mismatch.run_id).unwrap().state, "spawned");
            assert!(crate::process_group::shutdown_group(
                mismatch.process_group_id,
                crate::process_group::DEFAULT_GRACE,
            )
            .await
            .is_gone());
        });
    }

    #[test]
    fn live_events_use_the_codex_live_text_envelope_under_the_antigravity_source() {
        let sink = AntigravityAcpSink {
            run: ConsoleRun {
                provider: &ANTIGRAVITY_CONSOLE,
                session_id: Uuid::new_v4().to_string(),
                thread_id: Uuid::new_v4().to_string(),
                turn_id: Some("turn-1".to_string()),
                run_id: "run".to_string(),
                client_request_id: Some("req-1".to_string()),
                launch_id: Uuid::new_v4().to_string(),
                process_group_id: None,
                machine_name: "test".to_string(),
                local_db_path: None,
                runtime_events_outbox_dir: PathBuf::from("/nonexistent"),
            },
            stdout_path: PathBuf::from("/nonexistent"),
        };
        let text = sink.live_event(&LiveSignal::Text {
            item_id: "run:message:1".to_string(),
            seq: 7,
            delta: "b".to_string(),
            text: "ab".to_string(),
            completed: false,
        });
        assert_eq!(text["provider"], "antigravity");
        assert_eq!(text["source"], ANTIGRAVITY_ACP_ADAPTER);
        assert_eq!(text["kind"], "progress_signal");
        assert!(text["dedupe_key"].as_str().unwrap().ends_with(":live:7"));
        assert_eq!(
            text["payload"]["progress_kind"],
            "bridge_live_transcript_delta"
        );
        assert_eq!(text["payload"]["live_text"], "ab");
        assert_eq!(text["payload"]["item_id"], "run:message:1");
        assert_eq!(text["payload"]["turn_id"], "turn-1");
        assert_eq!(text["payload"]["seq"], 7);
        let tool = sink.live_event(&LiveSignal::Tool {
            item_id: "run:step:2".to_string(),
            seq: 8,
            name: "run_command".to_string(),
            command: "ls".to_string(),
            output: "out".to_string(),
            completed: true,
        });
        assert_eq!(tool["payload"]["progress_kind"], "console_live_tool_item");
        assert_eq!(tool["payload"]["tool_name"], "run_command");
        assert_eq!(tool["payload"]["status"], "completed");
        assert_eq!(tool["payload"]["output"], "out");
    }

    #[test]
    fn journal_commit_retires_status_even_with_a_broken_file_inbox() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let agent_dir = crate::config::get_agent_dir().unwrap();
                let outbox = crate::config::get_agent_runtime_events_outbox_dir().unwrap();
                std::fs::create_dir_all(outbox.parent().unwrap()).unwrap();
                std::fs::write(&outbox, b"outbox path is a file").unwrap();
                let registry = crate::turn_claims::default_registry().unwrap();
                registry
                    .claim(&run_id, &session_id, &thread_id, None, None, "antigravity")
                    .unwrap();
                let sink = AntigravityAcpSink {
                    run: ConsoleRun {
                        provider: &ANTIGRAVITY_CONSOLE,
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
                    stdout_path: temp.path().join("stdout.jsonl"),
                };

                sink.post_phase("thinking", None).await;
                sink.post_terminal("run_completed", Some(0), None).await;
                let status_dir = crate::status_slot::status_slot_dir(&agent_dir);
                assert!(!crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id && slot.run_id == run_id));
                assert_eq!(registry.read(&run_id).unwrap().state, "terminal");
                assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());

                std::fs::remove_file(&outbox).unwrap();
                sink.post_terminal("run_completed", Some(0), None).await;
                assert_eq!(
                    crate::execution_journal::all(&agent_dir.join("turn-claims"))
                        .iter()
                        .filter(|e| e["kind"] == "terminal_signal")
                        .count(),
                    1
                );
                assert!(!crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id));
            });
        });
    }

    // ---- Live receipt against a real agy ---------------------------------

    /// One-pixel PNG, enough for agy to forward as an image part.
    #[cfg(unix)]
    const LIVE_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xf8,
        0xff, 0xff, 0x3f, 0x00, 0x05, 0xfe, 0x02, 0xfe, 0xdc, 0xcc, 0x59, 0xe7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    #[cfg(unix)]
    fn live_stdout_has(summary: &AntigravityAcpRunSummary, needle: &str) -> bool {
        std::fs::read_to_string(&summary.stdout_path)
            .map(|raw| raw.contains(needle))
            .unwrap_or(false)
    }

    #[cfg(unix)]
    async fn live_terminal(run_id: &str, budget: Duration) -> crate::turn_claims::TurnClaim {
        let deadline = tokio::time::Instant::now() + budget;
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
                "live run {run_id} did not settle"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Receipt driver, run by `scripts/qa/agy-acp-live-receipt.sh` on a bench
    /// host: the real `agy` (LONGHOUSE_ANTIGRAVITY_BIN) behind the credential-free
    /// scripted Gemini server, in a scratch HOME. It drives the adapter's own
    /// entry points: a new turn, resume by full id, a steer with an image, and
    /// an interrupt, and writes what it saw to `LIVE_RECEIPT_FILE`.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs a real agy and the scripted model endpoint; run scripts/qa/agy-acp-live-receipt.sh on a bench host"]
    async fn live_agy_console_receipt() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let bin = std::env::var("LONGHOUSE_ANTIGRAVITY_BIN").expect("LONGHOUSE_ANTIGRAVITY_BIN");
        let receipt_path =
            PathBuf::from(std::env::var("LIVE_RECEIPT_FILE").expect("LIVE_RECEIPT_FILE"));
        let cwd = PathBuf::from(std::env::var("LIVE_CWD").expect("LIVE_CWD"));
        std::fs::create_dir_all(&cwd).unwrap();
        let db_path = cwd.join("state.db");
        let _ = crate::state::db::open_db(Some(&db_path)).unwrap();
        let png = cwd.join("steer.png");
        std::fs::write(&png, LIVE_PNG).unwrap();
        let budget = Duration::from_secs(180);
        let mut receipt = json!({"agy_bin": bin});
        let save = |receipt: &Value| {
            std::fs::write(&receipt_path, serde_json::to_vec_pretty(receipt).unwrap()).unwrap()
        };
        let start = |prompt: &str, resume: Option<(String, String)>, images: Vec<PathBuf>| {
            let bin = bin.clone();
            let cwd = cwd.clone();
            let db_path = db_path.clone();
            let prompt = prompt.to_string();
            async move {
                let (session_id, conversation_id) = match resume {
                    Some((lh, native)) => (lh, Some(native)),
                    None => (Uuid::new_v4().to_string(), None),
                };
                let thread_id = Uuid::new_v4().to_string();
                let turn_id = Uuid::new_v4().to_string();
                let run_id = Uuid::new_v4().to_string();
                crate::turn_claims::default_registry()
                    .unwrap()
                    .claim(
                        &run_id,
                        &session_id,
                        &thread_id,
                        Some(&turn_id),
                        None,
                        "antigravity",
                    )
                    .unwrap();
                start_antigravity_acp_turn(AntigravityAcpRunConfig {
                    session_id,
                    thread_id,
                    turn_id: Some(turn_id),
                    run_id,
                    client_request_id: None,
                    cwd,
                    antigravity_bin: bin,
                    prompt,
                    image_paths: images,
                    model: None,
                    conversation_id,
                    machine_name: "agy-live-receipt".to_string(),
                    local_db_path: Some(db_path.clone()),
                })
                .await
                .expect("the live turn starts")
            }
        };
        let terminal_state = |claim: &crate::turn_claims::TurnClaim| {
            claim
                .result
                .as_ref()
                .map(|r| r["terminal_state"].clone())
                .unwrap_or(Value::Null)
        };
        let transcript_text = |session: &str| {
            let path = conversation_transcript_path(&antigravity_brain_root().unwrap(), session);
            std::fs::read_to_string(path).unwrap_or_default()
        };
        let mut groups: Vec<i32> = Vec::new();

        // 1. A new Console turn.
        let began = std::time::Instant::now();
        let first = start("LIVE_PING please answer", None, vec![]).await;
        groups.push(first.process_group_id);
        let claim = live_terminal(&first.run_id, budget).await;
        let session = first.provider_thread_id.clone().unwrap();
        receipt["new_turn"] = json!({
            "terminal_state": terminal_state(&claim),
            "session_id": session,
            "elapsed_ms": began.elapsed().as_millis() as u64,
            "transcript_has_reply": transcript_text(&session).contains("LIVE_PONG"),
            "argv": first.argv,
        });
        save(&receipt);

        // 2. Resume the same conversation by its full id.
        let resumed = start(
            "LIVE_RESUME please answer",
            Some((first.session_id.clone(), session.clone())),
            vec![],
        )
        .await;
        groups.push(resumed.process_group_id);
        let claim = live_terminal(&resumed.run_id, budget).await;
        let transcript = transcript_text(&session);
        receipt["resume"] = json!({
            "terminal_state": terminal_state(&claim),
            "same_session": resumed.provider_thread_id.as_deref() == Some(session.as_str()),
            "transcript_has_both_turns": transcript.contains("LIVE_PONG") && transcript.contains("RESUMED_OK"),
        });
        save(&receipt);

        // 3. Steer a running turn with an image.
        let steered = start("LIVE_STEER_START go", None, vec![]).await;
        groups.push(steered.process_group_id);
        let until = tokio::time::Instant::now() + budget;
        while !live_stdout_has(&steered, "\"tool_call\"") {
            assert!(
                tokio::time::Instant::now() < until,
                "the steer target never ran a tool"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let steer_result = steer_antigravity_acp_turn(
            &steered.run_id,
            &steered.session_id,
            "LIVE_STEER_NOW change course",
            std::slice::from_ref(&png),
        )
        .await;
        let claim = live_terminal(&steered.run_id, budget).await;
        let stdout = std::fs::read_to_string(&steered.stdout_path).unwrap_or_default();
        let steer_session = steered.provider_thread_id.clone().unwrap();
        receipt["steer_with_image"] = json!({
            "steer_accepted": steer_result.is_ok(),
            "terminal_state": terminal_state(&claim),
            "end_turn_replies": stdout.matches("\"stopReason\":\"end_turn\"").count(),
            "transcript_has_steer_reply": transcript_text(&steer_session).contains("STEER_ACK"),
        });
        save(&receipt);

        // 4. Interrupt a running turn.
        let cancelled = start("LIVE_CANCEL_START go", None, vec![]).await;
        groups.push(cancelled.process_group_id);
        let until = tokio::time::Instant::now() + budget;
        while !live_stdout_has(&cancelled, "\"tool_call\"") {
            assert!(
                tokio::time::Instant::now() < until,
                "the cancel target never ran a tool"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&cancelled.run_id)
            .unwrap();
        let asked = std::time::Instant::now();
        interrupt_antigravity_acp_turn(
            &cancelled.run_id,
            &cancelled.session_id,
            &cancelled.thread_id,
            claim.turn_id.as_deref().unwrap(),
        )
        .await
        .expect("interrupt is accepted");
        let claim = live_terminal(&cancelled.run_id, budget).await;
        let elapsed = asked.elapsed();
        let stdout = std::fs::read_to_string(&cancelled.stdout_path).unwrap_or_default();
        receipt["interrupt"] = json!({
            "terminal_state": terminal_state(&claim),
            "elapsed_ms": elapsed.as_millis() as u64,
            "grace_ms": CANCEL_GRACE.as_millis() as u64,
            "provider_resolved_the_cancel": stdout.contains("\"stopReason\":\"cancelled\""),
        });
        save(&receipt);

        // 5. Nothing left behind.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let alive: Vec<i32> = groups
            .iter()
            .copied()
            .filter(|group| crate::process_group::group_is_alive(*group))
            .collect();
        receipt["groups_still_alive"] = json!(alive);
        save(&receipt);
        assert!(
            alive.is_empty(),
            "process groups outlived their turns: {alive:?}"
        );
        for key in ["new_turn", "resume", "steer_with_image", "interrupt"] {
            let expected = if key == "interrupt" {
                "run_cancelled"
            } else {
                "run_completed"
            };
            assert_eq!(receipt[key]["terminal_state"], expected, "{key}: {receipt}");
        }
    }

    #[tokio::test]
    async fn periodic_recovery_skips_unrecorded_claimed_antigravity_turn_while_startup_settles_it()
    {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                        None => std::env::remove_var("LONGHOUSE_HOME"),
                    }
                }
            }
        }
        let _restore = RestoreHome(prev_home);

        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "antigravity")
            .unwrap();

        // Periodic retry (`include_unrecorded_spawns = false`) must leave an
        // in-flight `claimed` turn untouched.
        assert_eq!(
            recover_antigravity_acp_turns_with_mode("test", None, false)
                .await
                .unwrap(),
            0
        );
        assert_eq!(registry.read(&run_id).unwrap().state, "claimed");

        // Even during startup recovery (`include_unrecorded_spawns = true`),
        // an active monitor lease protects the in-flight launch.
        let monitor = crate::turn_claims::register_monitor(&run_id);
        assert_eq!(
            recover_antigravity_acp_turns_with_mode("test", None, true)
                .await
                .unwrap(),
            0
        );
        assert_eq!(registry.read(&run_id).unwrap().state, "claimed");
        drop(monitor);

        // Startup recovery with no monitor lease settles the orphaned claim.
        assert_eq!(
            recover_antigravity_acp_turns_with_mode("test", None, true)
                .await
                .unwrap(),
            0
        );
        assert_eq!(registry.read(&run_id).unwrap().state, "terminal");
    }
}
