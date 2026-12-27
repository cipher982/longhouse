//! Pi Console turns through stock `pi --mode rpc`.
//!
//! Turn-scoped adapter: one bounded stock `pi --mode rpc` process per Console
//! turn, fed its prompt as an RPC command over a FIFO stdin and stopped once
//! the agent settles. The JSON event stream is projected live while
//! Pi's native JSONL remains the only durable transcript. Native identity is
//! reserved before spawn and exact session files are verified for every resume.
//!
//! Why RPC and not `pi -p --mode json`: print mode takes no input after launch,
//! so a running Console turn could not be steered (moved 2026-09-28). RPC prints
//! no session header, so identity is confirmed from `get_state`'s `sessionId`;
//! the process stays up after `agent_settled`, so Longhouse ends it then and
//! counts that exit as success. `agent_end` is not the settle point: it can
//! precede a retry, compaction or follow-up, so settle on `agent_settled` and a
//! confirmed process and output drain.
//!
//! Console keeps Pi's stock tools, context files, auth, selected model and
//! project trust. Rejected for production: `--no-tools`, `--no-context-files`,
//! forced OpenRouter, and auto-trusting project extensions headlessly (project
//! trust only gates loading project extensions; it is not a tool permission).
//! Pi has no tool permission prompts or sandbox, so its Console permission
//! entry (`console_permission.rs`) adds no flag. A steer is delivered after the
//! current tool calls finish and before the next model call, not by token-level
//! preemption.
//!
//! Resume: a fresh launch may preallocate a UUID with `--session-id`, but that
//! flag creates when missing, so it is never a resume check. A resume resolves
//! and verifies the recorded file and header id and passes `--session <exact
//! path>`. There is no `--continue`, prefix lookup, newest-file selection or
//! implicit creation when history is missing.
//!
//! Runtime: Pi's normal distribution is npm on Node. The standalone binaries
//! are Bun-compiled, which would change the runtime under test, so Node and Bun
//! builds are not treated as equivalent. Node's `zlib.createZstdDecompress`
//! arrived in 23.8.0 and was backported to 22.15.0 (23.6.1 lacks it), so qualify
//! the actual Pi, Node and HTTP combination; do not patch Pi or Undici or swap
//! the user's runtime.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;

use crate::console_adapter::{claim_process_liveness, stderr_tail, ClaimLiveness};
use crate::console_lifecycle::{
    ConsoleInvocation, IdleSignal, InvocationCloseReason, InvocationState, TurnBinding, TurnOrigin,
};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use crate::pi_session::prepare_session;
use uuid::Uuid;

pub const PI_PRINT_ADAPTER: &str = "pi_print";
pub const DEFAULT_PI_BIN: &str = "pi";
const PI_RUNTIME_SOURCE: &str = "pi_console";

#[derive(Clone, Debug)]
pub struct PiPrintRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub pi_bin: String,
    pub prompt: String,
    /// Staged image files, passed as `@<path>` arguments ahead of the prompt
    /// so pi attaches them as image content natively.
    pub image_paths: Vec<PathBuf>,
    /// Pi's upstream provider id (e.g. `openrouter`), passed through only when
    /// the caller explicitly selected one.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Where Pi writes its native session JSONL. When absent, Pi's native
    /// `PI_CODING_AGENT_DIR`/default root is used by `prepare_session`.
    pub session_dir: Option<PathBuf>,
    /// Existing native identity to resume. The exact file is required when the
    /// caller has one; otherwise `prepare_session` performs an exact UUID scan.
    pub resume_thread_id: Option<String>,
    pub resume_session_file: Option<PathBuf>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct PiPrintRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: String,
    pub launch_id: String,
    pub pid: u32,
    pub process_group_id: i32,
    pub stdout_path: String,
    pub stderr_path: String,
    pub session_dir: String,
    pub session_file: Option<String>,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct PiPrintSink {
    run: ConsoleRun,
    stdout_path: PathBuf,
    session_dir: PathBuf,
    provider_thread_id: String,
    session_file: Option<PathBuf>,
    binding_emitted: bool,
}

static PI_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "pi",
    adapter: PI_PRINT_ADAPTER,
    tag: "pi-print",
    lifetime: "one_shot",
};

impl std::ops::Deref for PiPrintSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for PiPrintSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

fn without_unwritten_resume(mut config: PiPrintRunConfig) -> PiPrintRunConfig {
    let Some(path) = config.resume_session_file.as_deref() else {
        return config;
    };
    let unwritten = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type().is_file() && metadata.len() == 0,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    if unwritten {
        tracing::warn!(
            session_id = %config.session_id,
            session_file = %path.display(),
            "Pi never wrote this session's file; starting a fresh Pi session"
        );
        config.resume_session_file = None;
        config.resume_thread_id = None;
    }
    config
}

pub async fn start_pi_print_turn(config: PiPrintRunConfig) -> Result<PiPrintRunSummary> {
    let config = without_unwritten_resume(config);
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    let launch_id = Uuid::new_v4().to_string();
    let target = prepare_session(
        &config.cwd,
        config.session_dir.as_deref(),
        config.resume_thread_id.as_deref(),
        config.resume_session_file.as_deref(),
    )?;
    let provider_thread_id = target.provider_thread_id.clone();
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "pi",
            &config.session_id,
            Some(&provider_thread_id),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let exact_session_file = target.session_file.clone();
    let session_dir = target.session_dir.clone();
    std::fs::create_dir_all(&session_dir)?;
    set_private_dir(&session_dir)?;

    // Reserve the native identity before Pi can create or touch a session
    // file. This is the fence against watcher discovery winning the initial
    // write race and creating an unrelated Shadow session.
    if let Some(path) = exact_session_file.as_deref() {
        persist_transcript_binding(path, &config.session_id, &provider_thread_id)?;
    }
    crate::turn_claims::default_registry()?.mark_provider_binding(
        &config.run_id,
        &provider_thread_id,
        exact_session_file
            .as_deref()
            .map(|path| path.to_string_lossy().to_string())
            .as_deref(),
    )?;

    let run_dir = crate::config::get_agent_dir()?
        .join("pi-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let stdout_path = run_dir.join("stdout.log");
    let stderr_path = run_dir.join("stderr.log");
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;
    let runtime_events_outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;

    let mut effective_model = config.model.clone();
    let mut effective_effort = config.effort.clone();
    // Pi cold `--session <file>` restores the session file's last
    // `model_change` / `thinking_level_change` when `--model` / `--thinking`
    // are omitted. When the user requests Default (`None`) on a resume,
    // explicitly pass Pi's configured default so the session resets cleanly.
    if target.session_file.is_some()
        && (effective_model
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
            || effective_effort
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty())
    {
        let (default_model, default_effort) = crate::provider_models::configured_default("pi");
        if effective_model
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            effective_model = default_model;
        }
        if effective_effort
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            effective_effort = default_effort;
        }
    }

    let mut args = build_pi_args(
        config.provider.as_deref(),
        effective_model.as_deref(),
        effective_effort.as_deref(),
        &target,
    );
    let note = crate::session_note::write_pi_extension(&run_dir)?;
    args.extend(["-e".to_string(), note.to_string_lossy().into_owned()]);
    // RPC mode reads commands from stdin. Pi opens this FIFO read-write itself,
    // so it never sees EOF: the turn survives a Machine Agent restart exactly
    // as the print-mode turn did, and a steer can be written at any time.
    let rpc_stdin = run_dir.join(crate::console_rpc::RPC_STDIN);
    crate::console_rpc::create_fifo(&rpc_stdin)?;
    let prompt_command = crate::console_rpc::prompt_command(&config.prompt, &config.image_paths)?;
    let argv = std::iter::once(config.pi_bin.clone())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();

    crate::console_sink::post_console_turn_start(
        &PI_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.pi_bin);
    command
        .args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    ManagedIdentity::new(ManagedProvider::Pi).apply(&mut command, &[]);
    let rpc_stdin_c = std::ffi::CString::new(rpc_stdin.as_os_str().as_bytes())?;
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, move || {
        // SAFETY: runs in the forked child before exec; open/dup2/close only.
        unsafe { crate::console_rpc::adopt_fifo_as_stdin(&rpc_stdin_c) }
    });
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Err(error).with_context(|| format!("spawning `{}` --mode rpc", config.pi_bin))
        }
    };
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            let _ = child.kill().await;
            return Err(anyhow::anyhow!("pi --mode rpc returned no pid"));
        }
    };
    let process_group_id = i32::try_from(pid).context("Pi pid exceeds process-group range")?;
    let sink = PiPrintSink {
        run: ConsoleRun {
            provider: &PI_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.clone(),
            process_group_id: Some(process_group_id),
            machine_name: config.machine_name.clone(),
            local_db_path: config.local_db_path.clone(),
            runtime_events_outbox_dir,
        },
        stdout_path: stdout_path.clone(),
        session_dir: session_dir.clone(),
        provider_thread_id: provider_thread_id.clone(),
        session_file: exact_session_file.clone(),
        binding_emitted: false,
    };
    let result = json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "pi",
        "transport": PI_PRINT_ADAPTER,
        "provider_thread_id": provider_thread_id,
        "launch_id": launch_id,
        "pid": pid,
        "process_group_id": process_group_id,
        "stdout_path": stdout_path,
        "stderr_path": stderr_path,
        "session_dir": session_dir,
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": argv,
    });
    let registry = crate::turn_claims::default_registry()?;
    if let Err(error) = conversation_lock
        .publish_owner(&config.run_id, pid)
        .and_then(|_| {
            registry.mark_spawned_invocation(
                &config.run_id,
                pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                PI_PRINT_ADAPTER,
                &launch_id,
                Some(&target.provider_thread_id),
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                result,
            )
        })
    {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        return Err(error).context("persisting Pi Console spawn identity");
    }
    if let Err(error) = registry.record_invocation_turn(&config.run_id, "user", false) {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error).context("recording Pi Console turn origin");
    }
    let invocation = Arc::new(ConsoleInvocation::new(
        "pi",
        target.provider_thread_id.clone(),
        launch_id.clone(),
        pid,
        process_group_id,
        TurnBinding {
            run_id: config.run_id.clone(),
            turn_id: config.turn_id.clone(),
            client_request_id: config.client_request_id.clone(),
            origin: TurnOrigin::User,
        },
        Arc::new(crate::console_rpc::ConsoleRpcInput::new(rpc_stdin.clone())),
    ));
    if let Err(error) = crate::console_lifecycle::register(invocation.clone()) {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error);
    }
    // Stock Pi (0.73.1) prints no `ready` frame, so waiting for one would hang
    // every Pi launch; commands go out at spawn. That is safe only because the
    // writes happen right away: Pi tolerated write-at-spawn with a 450 KB frame
    // (5 of 5) but wedged on a large frame written after 6 s idle. OMP is the
    // opposite and must wait for `ready` (see `console_rpc::ready_frame`).
    // Identity first: RPC mode prints no session header, so `get_state`'s
    // sessionId is what confirms the reserved native session.
    let get_state_cmd = json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "get_state"});
    if let Err(error) = crate::console_rpc::write_command(&rpc_stdin, &get_state_cmd).await {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error).context("sending Pi Console get_state");
    }
    if let Err(error) = registry.record_prompt_write_intended(&config.run_id) {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error).context("persisting Pi pre-write delivery fence");
    }
    if let Err(error) = crate::console_rpc::write_command(&rpc_stdin, &prompt_command).await {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error).context("sending the Pi Console prompt");
    }
    let _ = registry.record_prompt_accepted(&config.run_id);
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let monitor_stderr = stderr_path.clone();
    let monitored_invocation = invocation.clone();
    #[cfg(test)]
    let test_monitor_launch_id = launch_id.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    invocation.hold_conversation_lock(conversation_lock);
    crate::console_lifecycle::clear_stale_unmanaged_binding(
        config.local_db_path.as_deref(),
        "pi",
        pid,
    );
    let monitor_task = tokio::spawn(async move {
        monitor_pi_print(&mut child, &monitor_stderr, sink, monitored_invocation).await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(PiPrintRunSummary {
        session_id: config.session_id,
        thread_id: config.thread_id,
        run_id: config.run_id,
        provider_thread_id: target.provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        session_dir: session_dir.to_string_lossy().to_string(),
        session_file: exact_session_file.map(|path| path.to_string_lossy().to_string()),
        argv,
    })
}

/// Enter the running Pi Console turn: an RPC `steer`, which Pi delivers after
/// the current tool calls finish and before the next model call. Waits for
/// Pi's own response to that command in the turn's stdout.
pub async fn steer_pi_print_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<(), String> {
    let not_steerable = || "turn_not_steerable".to_string();
    let registry = crate::turn_claims::default_registry().map_err(|err| err.to_string())?;
    let claim = registry.read(run_id).map_err(|_| not_steerable())?;
    if claim.session_id != session_id
        || claim.provider != "pi"
        || claim.adapter.as_deref() != Some(PI_PRINT_ADAPTER)
        || claim.state != "spawned"
        || claim_process_liveness(&claim) != ClaimLiveness::Live
    {
        return Err(not_steerable());
    }
    let stdout_path = PathBuf::from(claim.stdout_path.clone().ok_or_else(not_steerable)?);
    // A Pi Console process serves one turn: once Pi reports the run settled,
    // the monitor stops it, so a steer written then is never read. A message
    // sent as the turn ends is refused here instead, and the host starts the
    // next turn with it.
    if pi_run_settled(&stdout_path) {
        return Err(not_steerable());
    }
    let fifo = stdout_path.with_file_name(crate::console_rpc::RPC_STDIN);
    match crate::console_rpc::steer(&fifo, &stdout_path, text, image_paths).await {
        // No answer, and the process is gone: Pi settled and was stopped
        // before it took the steer, so it was not delivered.
        Err(reason)
            if reason == "steer_outcome_unknown"
                && registry
                    .read(run_id)
                    .is_ok_and(|claim| claim_process_liveness(&claim) == ClaimLiveness::Gone) =>
        {
            Err(not_steerable())
        }
        outcome => outcome,
    }
}

/// Whether this Pi run's stream already reports `agent_settled`.
fn pi_run_settled(stdout_path: &Path) -> bool {
    std::fs::read_to_string(stdout_path).is_ok_and(|stream| {
        stream
            .lines()
            .filter(|line| line.contains("agent_settled"))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|event| event.get("type").and_then(Value::as_str) == Some("agent_settled"))
    })
}

pub async fn recover_pi_print_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    let outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
    // List claims BEFORE collecting the process inventory so a process spawned
    // concurrently cannot appear missing from the inventory.
    let claims = registry.list_all()?;
    let inventory = crate::process_identity::try_collect_process_facts_by_pid();
    let mut seen_launches = std::collections::HashSet::new();
    let mut recovered = 0;
    for claim in claims.into_iter().rev() {
        if claim.adapter.as_deref() != Some(PI_PRINT_ADAPTER) {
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
        let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
            tracing::warn!(run_id = %claim.run_id, "Leaving Pi Console claim without stdout path untouched");
            continue;
        };
        let stderr_path = claim
            .stderr_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
        let provider_thread_id = claim.provider_thread_id.clone().unwrap_or_default();
        if provider_thread_id.is_empty() {
            tracing::warn!(run_id = %claim.run_id, "Leaving Pi Console claim without provider identity untouched");
            continue;
        }
        let session_dir = claim
            .result
            .as_ref()
            .and_then(|result| result.get("session_dir").and_then(Value::as_str))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let session_file = claim.source_path.as_deref().map(PathBuf::from).or_else(|| {
            claim
                .result
                .as_ref()
                .and_then(|result| result.get("session_file").and_then(Value::as_str))
                .map(PathBuf::from)
        });
        let sink = PiPrintSink {
            run: ConsoleRun {
                provider: &PI_CONSOLE,
                session_id: claim.session_id.clone(),
                thread_id: claim.thread_id.clone(),
                turn_id: claim.turn_id.clone(),
                run_id: claim.run_id.clone(),
                client_request_id: claim.client_request_id.clone(),
                launch_id: launch_id.to_string(),
                process_group_id: claim.process_group_id,
                machine_name: machine_name.to_string(),
                local_db_path: local_db_path.clone(),
                runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
            },
            stdout_path: stdout_path.clone(),
            session_dir,
            provider_thread_id: provider_thread_id.clone(),
            session_file,
            binding_emitted: false,
        };
        match crate::console_adapter::claim_liveness(&claim, inventory.as_ref()) {
            ClaimLiveness::Live => {
                let Some(run_dir) = stdout_path.parent() else {
                    continue;
                };
                let fifo = run_dir.join(crate::console_rpc::RPC_STDIN);
                if !fifo.try_exists().unwrap_or(false) {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live Pi Console claim without input FIFO untouched");
                    continue;
                }
                let input = Arc::new(crate::console_rpc::ConsoleRpcInput::new(fifo));
                let invocation = match ConsoleInvocation::from_claim(&claim, input) {
                    Ok(invocation) => Arc::new(invocation),
                    Err(error) => {
                        tracing::warn!(%error, run_id = %claim.run_id, "Cannot reconstruct Pi Console invocation");
                        continue;
                    }
                };
                if let Err(error) = crate::console_lifecycle::adopt_recovered_invocation(
                    "pi",
                    &claim,
                    Some(&provider_thread_id),
                    &invocation,
                    inventory.as_ref(),
                    local_db_path.as_deref(),
                    None,
                ) {
                    tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Pi Console ownership");
                    continue;
                }
                #[cfg(test)]
                let test_monitor_launch_id = launch_id.to_string();
                let monitor_task = tokio::spawn(async move {
                    monitor_recovered_claim(claim, stdout_path, stderr_path, sink, invocation)
                        .await;
                });
                #[cfg(test)]
                crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
                #[cfg(not(test))]
                drop(monitor_task);
                recovered += 1;
            }
            ClaimLiveness::Gone if active => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                settle_recovered_dead_claim(&claim, &stderr_path, &sink).await;
            }
            ClaimLiveness::Gone if parked && claim.pending_count > 0 => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                let stopped = crate::console_lifecycle::stopped_items_for_claim(&claim);
                crate::console_lifecycle::publish_invocation_closed(
                    &registry,
                    Ok(&outbox_dir),
                    &claim,
                    machine_name,
                    PI_RUNTIME_SOURCE,
                    InvocationCloseReason::MachineAgentRestart,
                    crate::console_lifecycle::recovered_invocation_cleanup(&claim),
                    &stopped,
                )?;
                registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)?;
            }
            ClaimLiveness::Gone => {}
            ClaimLiveness::Unknown => tracing::warn!(
                run_id = %claim.run_id,
                "Process inventory unavailable; leaving Pi Console turn claim for a later scan"
            ),
        }
    }
    Ok(recovered)
}

/// Pi wrote its aborted message 3 ms after the tool died; this leaves room for
/// a loaded machine and still reads as an immediate stop.
const ABORT_WRITE_GRACE: Duration = Duration::from_millis(750);

pub async fn interrupt_pi_print_turn(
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
        || claim.provider != "pi"
    {
        anyhow::bail!(
            "Pi Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if claim.adapter.as_deref() != Some(PI_PRINT_ADAPTER) || claim.state != "spawned" {
        anyhow::bail!("Pi Console turn is not active");
    }
    let pid = claim.pid.context("Pi Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("Pi Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("Pi Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("Pi Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("Pi Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("Pi Console provider process-group identity changed");
    }
    registry.mark_cancel_requested(run_id)?;
    let stdout_path = claim
        .stdout_path
        .as_deref()
        .context("Pi Console turn has no stdout path")?;
    let fifo = Path::new(stdout_path).with_file_name(crate::console_rpc::RPC_STDIN);
    let abort_result = crate::console_rpc::abort(&fifo).await;
    if abort_result.is_ok() {
        // SIGINT ends Pi at once, so it comes after Pi has written the turn's
        // `aborted` message. Without it the transcript stops at the tool call
        // and nothing says the turn was stopped (Pi 1.11.0).
        tokio::time::sleep(ABORT_WRITE_GRACE).await;
    }
    let result = unsafe { libc::killpg(pgid, libc::SIGINT) };
    let signal_error = if result != 0 {
        let error = std::io::Error::last_os_error();
        (error.raw_os_error() != Some(libc::ESRCH)).then_some(error)
    } else {
        None
    };
    let _ = cleanup_process_group(Some(pgid)).await;
    if let Err(error) = abort_result {
        return Err(error).context("aborting the Pi Console response");
    }
    if let Some(error) = signal_error {
        return Err(error).context("interrupting Pi Console process group");
    }
    Ok(())
}

async fn monitor_pi_print(
    child: &mut Child,
    stderr_path: &Path,
    mut sink: PiPrintSink,
    invocation: Arc<ConsoleInvocation>,
) {
    let mut projection = PiStreamProjection::default();
    sink.post_phase("thinking", None, 0).await;
    let mut offset = 0_u64;
    let mut pending = Vec::new();
    let mut seq = 0_u64;
    let mut settled_shutdown = false;
    loop {
        if let Err(error) = publish_stdout_growth(
            &mut sink,
            &mut projection,
            &mut offset,
            &mut pending,
            &mut seq,
            None,
        )
        .await
        {
            if !cleanup_process_group(sink.process_group_id).await {
                invocation.handoff_conversation_lock_for_restart();
            }
            if let Some(outcome) = invocation.idle(IdleSignal {
                terminal_state: "run_failed".to_string(),
                exit_code: None,
                stderr: Some(error.to_string()),
                terminal_reason: None,
            }) {
                sink.post_terminal_with_lifecycle(
                    &outcome.signal.terminal_state,
                    outcome.signal.exit_code,
                    outcome.signal.stderr,
                    Some(outcome.invocation_state.as_str()),
                    Some(outcome.pending_count),
                )
                .await;
            }
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return;
        }
        if !settled_shutdown && (projection.agent_settled || projection.rpc_rejected) {
            settled_shutdown = projection.agent_settled;
            let _ = cleanup_process_group(sink.process_group_id).await;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let drain_error = publish_stdout_growth(
                    &mut sink,
                    &mut projection,
                    &mut offset,
                    &mut pending,
                    &mut seq,
                    None,
                )
                .await
                .err()
                .map(|error| error.to_string());
                let cancel_requested = crate::turn_claims::default_registry()
                    .and_then(|registry| registry.read(&sink.run_id))
                    .ok()
                    .and_then(|claim| claim.cancel_requested_at)
                    .is_some();
                let source_bound = sink.ensure_transcript_binding().await.unwrap_or(false);
                if source_bound {
                    if let Some(path) = sink.session_file.as_deref() {
                        sink.wake_transcript_shipper(path, &sink.provider_thread_id)
                            .await;
                    }
                }
                if !cleanup_process_group(sink.process_group_id).await {
                    invocation.handoff_conversation_lock_for_restart();
                }
                let (terminal_state, reason) = terminal_state_for_projection(
                    &projection,
                    if status.success() || settled_shutdown {
                        PiProcessExitEvidence::Succeeded
                    } else {
                        PiProcessExitEvidence::Failed
                    },
                    cancel_requested,
                    drain_error.as_deref(),
                    pending.is_empty(),
                    source_bound,
                );
                let stderr = if terminal_state == "run_failed" {
                    reason.or_else(|| stderr_tail(stderr_path))
                } else {
                    reason
                };
                if let Some(outcome) = invocation.idle(IdleSignal {
                    terminal_state: terminal_state.to_string(),
                    exit_code: status.code(),
                    stderr,
                    terminal_reason: None,
                }) {
                    sink.post_terminal_with_lifecycle(
                        &outcome.signal.terminal_state,
                        outcome.signal.exit_code,
                        outcome.signal.stderr,
                        Some(outcome.invocation_state.as_str()),
                        Some(outcome.pending_count),
                    )
                    .await;
                }
                invocation.close_input().await.ok();
                invocation.process_exited();
                crate::console_lifecycle::unregister(&invocation.launch_id);
                return;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(error) => {
                if !cleanup_process_group(sink.process_group_id).await {
                    invocation.handoff_conversation_lock_for_restart();
                }
                if let Some(outcome) = invocation.idle(IdleSignal {
                    terminal_state: "run_failed".to_string(),
                    exit_code: None,
                    stderr: Some(error.to_string()),
                    terminal_reason: None,
                }) {
                    sink.post_terminal_with_lifecycle(
                        &outcome.signal.terminal_state,
                        outcome.signal.exit_code,
                        outcome.signal.stderr,
                        Some(outcome.invocation_state.as_str()),
                        Some(outcome.pending_count),
                    )
                    .await;
                }
                invocation.process_exited();
                crate::console_lifecycle::unregister(&invocation.launch_id);
                return;
            }
        }
    }
}

async fn monitor_recovered_claim(
    claim: crate::turn_claims::TurnClaim,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    mut sink: PiPrintSink,
    invocation: Arc<ConsoleInvocation>,
) {
    let mut projection = replay_projection(
        &stdout_path,
        claim.projected_stdout_offset,
        &sink.provider_thread_id,
    );
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut seq = claim.projected_seq;
    sink.post_phase("thinking", None, seq).await;
    loop {
        if invocation.state() == InvocationState::Closed {
            let _ = invocation.close_input().await;
            if crate::console_adapter::claim_owns_live_process_group(&claim)
                && !cleanup_process_group(sink.process_group_id).await
            {
                invocation.handoff_conversation_lock_for_restart();
            }
            invocation.process_exited();
            let _ = crate::turn_claims::default_registry().and_then(|registry| {
                registry.record_invocation_state(
                    &invocation.latest_turn().run_id,
                    "closed",
                    invocation.pending_count(),
                )
            });
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return;
        }
        if let Err(error) = publish_stdout_growth(
            &mut sink,
            &mut projection,
            &mut offset,
            &mut pending,
            &mut seq,
            Some(&invocation),
        )
        .await
        {
            let binding = invocation.latest_turn();
            if let Some(outcome) = invocation.idle(IdleSignal {
                terminal_state: "run_failed".to_string(),
                exit_code: None,
                stderr: Some(error.to_string()),
                terminal_reason: None,
            }) {
                sink.for_binding(&binding)
                    .post_terminal_with_lifecycle(
                        &outcome.signal.terminal_state,
                        outcome.signal.exit_code,
                        outcome.signal.stderr,
                        Some(outcome.invocation_state.as_str()),
                        Some(outcome.pending_count),
                    )
                    .await;
            }
            continue;
        }
        if projection.agent_settled || projection.rpc_rejected {
            let binding = invocation.latest_turn();
            let cancel_requested = crate::turn_claims::default_registry()
                .and_then(|registry| registry.read(&binding.run_id))
                .ok()
                .is_some_and(|current| current.cancel_requested_at.is_some());
            let source_bound = sink.ensure_transcript_binding().await.unwrap_or(false);
            if source_bound {
                if let Some(path) = sink.session_file.as_deref() {
                    sink.wake_transcript_shipper(path, &sink.provider_thread_id)
                        .await;
                }
            }
            let (terminal_state, reason) = terminal_state_for_projection(
                &projection,
                if projection.agent_settled {
                    PiProcessExitEvidence::Succeeded
                } else {
                    PiProcessExitEvidence::Failed
                },
                cancel_requested,
                None,
                pending.is_empty(),
                source_bound,
            );
            if let Some(outcome) = invocation.idle(IdleSignal {
                terminal_state: terminal_state.to_string(),
                exit_code: None,
                stderr: reason.or_else(|| {
                    (terminal_state == "run_failed")
                        .then(|| stderr_tail(&stderr_path))
                        .flatten()
                }),
                terminal_reason: None,
            }) {
                sink.for_binding(&outcome.binding)
                    .post_terminal_with_lifecycle(
                        &outcome.signal.terminal_state,
                        outcome.signal.exit_code,
                        outcome.signal.stderr,
                        Some(outcome.invocation_state.as_str()),
                        Some(outcome.pending_count),
                    )
                    .await;
            }
            if invocation.state() == InvocationState::Closed {
                let _ = invocation.close_input().await;
                if crate::console_adapter::claim_owns_live_process_group(&claim)
                    && !cleanup_process_group(sink.process_group_id).await
                {
                    invocation.handoff_conversation_lock_for_restart();
                }
                invocation.process_exited();
                let _ = crate::turn_claims::default_registry().and_then(|registry| {
                    registry.record_invocation_state(
                        &invocation.latest_turn().run_id,
                        "closed",
                        invocation.pending_count(),
                    )
                });
                crate::console_lifecycle::unregister(&invocation.launch_id);
                return;
            }
        }
        if claim_process_liveness(&claim) == ClaimLiveness::Gone {
            settle_recovered_dead_claim(&claim, &stderr_path, &sink).await;
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            let _ = crate::turn_claims::default_registry().and_then(|registry| {
                registry.record_invocation_state(
                    &invocation.latest_turn().run_id,
                    "closed",
                    invocation.pending_count(),
                )
            });
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn settle_recovered_dead_claim(
    claim: &crate::turn_claims::TurnClaim,
    stderr_path: &Path,
    sink: &PiPrintSink,
) {
    let mut sink = sink.clone();
    let mut projection = replay_projection(
        &sink.stdout_path,
        claim.projected_stdout_offset,
        &sink.provider_thread_id,
    );
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut seq = claim.projected_seq;
    let stream_error = publish_stdout_growth(
        &mut sink,
        &mut projection,
        &mut offset,
        &mut pending,
        &mut seq,
        None,
    )
    .await
    .err()
    .map(|error| error.to_string());
    let source_bound = sink.ensure_transcript_binding().await.unwrap_or(false);
    if source_bound {
        if let Some(path) = sink.session_file.as_deref() {
            sink.wake_transcript_shipper(path, &sink.provider_thread_id)
                .await;
        }
    }
    if crate::console_adapter::claim_owns_live_process_group(claim) {
        let _ = cleanup_process_group(sink.process_group_id).await;
    }
    let (terminal_state, reason) = terminal_state_for_projection(
        &projection,
        PiProcessExitEvidence::Unknown,
        claim.cancel_requested_at.is_some(),
        stream_error.as_deref(),
        pending.is_empty(),
        source_bound,
    );
    let terminal_reason = if terminal_state == "run_failed" {
        reason.or_else(|| stderr_tail(stderr_path))
    } else {
        reason
    };
    sink.post_terminal(terminal_state, None, terminal_reason)
        .await;
    let _ = crate::turn_claims::default_registry().and_then(|registry| {
        registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)
    });
}

fn split_pi_provider_prefix(model: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = model.split_once('/')?;
    let p = prefix.trim();
    let r = rest.trim();
    if p.is_empty() || r.is_empty() {
        return None;
    }
    let is_known_provider = matches!(
        p.to_ascii_lowercase().as_str(),
        "openrouter"
            | "anthropic"
            | "openai"
            | "google"
            | "vertex"
            | "google-vertex"
            | "amazon-bedrock"
            | "bedrock"
            | "cursor"
            | "opencode-go"
            | "groq"
            | "xai"
            | "mistral"
            | "together"
            | "fireworks"
            | "ollama"
            | "github-copilot"
    );
    if is_known_provider {
        Some((p, r))
    } else {
        None
    }
}

fn build_pi_args(
    provider: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    target: &crate::pi_session::PiSessionTarget,
) -> Vec<String> {
    // The prompt and any images go over stdin as an RPC `prompt` command.
    let mut args = vec!["--mode".to_string(), "rpc".to_string()];
    let explicit_provider = provider.map(str::trim).filter(|value| !value.is_empty());
    let raw_model = model.map(str::trim).filter(|value| !value.is_empty());
    let (resolved_provider, resolved_model) = match (explicit_provider, raw_model) {
        (Some(p), m) => (Some(p), m),
        (None, Some(m)) => match split_pi_provider_prefix(m) {
            Some((p, rest)) => (Some(p), Some(rest)),
            None => (None, Some(m)),
        },
        (None, None) => (None, None),
    };
    if let Some(provider) = resolved_provider {
        args.extend(["--provider".to_string(), provider.to_string()]);
    }
    if let Some(model) = resolved_model {
        args.extend(["--model".to_string(), model.to_string()]);
    }
    if let Some(effort) = effort.map(str::trim).filter(|value| !value.is_empty()) {
        args.extend(["--thinking".to_string(), effort.to_ascii_lowercase()]);
    }
    args.extend([
        "--session-dir".to_string(),
        target.session_dir.to_string_lossy().to_string(),
    ]);
    if let Some(session_file) = target.session_file.as_ref() {
        args.extend([
            "--session".to_string(),
            session_file.to_string_lossy().to_string(),
        ]);
    } else {
        args.extend([
            "--session-id".to_string(),
            target.provider_thread_id.clone(),
        ]);
    }
    args
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PiStreamProjection {
    identity_confirmed: bool,
    assistant_message_index: u64,
    current_assistant: Option<PiAssistantProjection>,
    final_stop_reason: Option<String>,
    agent_settled: bool,
    native_error: Option<String>,
    /// Pi refused the prompt before accepting it: no run will follow.
    rpc_rejected: bool,
    /// The thinking of the message in flight, posted on its own, labelled.
    thinking: crate::console_rpc::ThinkingTracker,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PiAssistantProjection {
    index: u64,
    live_text: crate::console_rpc::ReplyText,
}

impl PiStreamProjection {
    fn apply(&mut self, expected_provider_thread_id: &str, event: &Value) -> Result<()> {
        match event.get("type").and_then(Value::as_str) {
            Some("session") => {
                let observed = event
                    .get("id")
                    .and_then(Value::as_str)
                    .context("Pi JSON stream session header has no id")?;
                anyhow::ensure!(
                    observed == expected_provider_thread_id,
                    "Pi JSON stream session id {observed} does not match reserved provider thread {expected_provider_thread_id}"
                );
                self.identity_confirmed = true;
            }
            Some("agent_start") => {
                self.agent_settled = false;
                self.final_stop_reason = None;
                self.native_error = None;
            }
            Some("message_start") => {
                let message = event
                    .get("message")
                    .context("Pi message_start has no message")?;
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    self.final_stop_reason = None;
                    let index = self.assistant_message_index;
                    self.assistant_message_index += 1;
                    self.current_assistant = Some(PiAssistantProjection {
                        index,
                        live_text: crate::console_rpc::ReplyText::from_message(message),
                    });
                }
            }
            Some("message_update") => {
                if let Some(current) = self.current_assistant.as_mut() {
                    current.live_text.observe_update(event);
                }
            }
            Some("message_end") => {
                let message = event
                    .get("message")
                    .context("Pi message_end has no message")?;
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    if self.current_assistant.is_none() {
                        let index = self.assistant_message_index;
                        self.assistant_message_index += 1;
                        self.current_assistant = Some(PiAssistantProjection {
                            index,
                            live_text: Default::default(),
                        });
                    }
                    if let Some(current) = self.current_assistant.as_mut() {
                        // Pi's final message is authoritative after delta-only
                        // message_update events in current JSON mode.
                        current.live_text = crate::console_rpc::ReplyText::from_message(message);
                    }
                    self.final_stop_reason = message
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    if self.final_stop_reason.as_deref() == Some("error") {
                        if let Some(error) = message
                            .get("errorMessage")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                        {
                            self.native_error = Some(error.to_string());
                        }
                    }
                }
            }
            Some("agent_settled") => self.agent_settled = true,
            Some("response") => {
                let command = event.get("command").and_then(Value::as_str);
                let ok = event.get("success").and_then(Value::as_bool) == Some(true);
                if event.get("id").and_then(Value::as_str)
                    == Some(crate::console_rpc::RPC_IDENTITY_ID)
                    && ok
                {
                    let observed = event
                        .pointer("/data/sessionId")
                        .and_then(Value::as_str)
                        .context("Pi get_state reported no sessionId")?;
                    anyhow::ensure!(
                        observed == expected_provider_thread_id,
                        "Pi RPC session id {observed} does not match reserved provider thread {expected_provider_thread_id}"
                    );
                    self.identity_confirmed = true;
                } else if command == Some("prompt")
                    && ok
                    && event.pointer("/data/disposition").and_then(Value::as_str) == Some("handled")
                {
                    // A command Pi ran without the model (an extension command,
                    // a built-in): no run started, so no agent_settled follows
                    // (Pi docs/rpc.md "Run lifecycle"). The turn is over.
                    self.agent_settled = true;
                } else if command == Some("prompt") && !ok {
                    self.rpc_rejected = true;
                    self.native_error = Some(
                        event
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Pi refused the prompt")
                            .to_string(),
                    );
                }
            }
            Some("error") => {
                self.native_error = event
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| event.get("errorMessage").and_then(Value::as_str))
                    .map(str::to_string);
            }
            _ => {}
        }
        Ok(())
    }

    fn live_text(&self) -> Option<&str> {
        self.current_assistant
            .as_ref()
            .map(|assistant| assistant.live_text.as_str())
    }

    fn item_id(&self, run_id: &str) -> Option<String> {
        self.current_assistant
            .as_ref()
            .map(|assistant| format!("{run_id}:assistant:{}", assistant.index))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PiProcessExitEvidence {
    Succeeded,
    Failed,
    Unknown,
}

fn terminal_state_for_projection(
    projection: &PiStreamProjection,
    process_exit: PiProcessExitEvidence,
    cancel_requested: bool,
    stream_error: Option<&str>,
    output_drained: bool,
    source_bound: bool,
) -> (&'static str, Option<String>) {
    let evidence = crate::console_rpc::RpcTurnEvidence {
        cancelled: cancel_requested,
        error: stream_error.or(projection.native_error.as_deref()),
        exit_failed: process_exit == PiProcessExitEvidence::Failed,
        output_drained,
        source_bound,
        source_drain_error: None,
        identity_confirmed: projection.identity_confirmed,
    };
    if let Some(outcome) = evidence.terminal_override("Pi") {
        return outcome;
    }
    if !projection.agent_settled {
        return (
            "run_failed",
            Some("Pi exited before agent_settled".to_string()),
        );
    }
    let Some(stop_reason) = projection.final_stop_reason.as_deref() else {
        return (
            "run_failed",
            Some("Pi settled without a final assistant message".to_string()),
        );
    };
    if matches!(stop_reason, "error" | "aborted") {
        return (
            "run_failed",
            Some(format!("Pi assistant stopped with {stop_reason}")),
        );
    }
    if !matches!(stop_reason, "stop" | "length") {
        return (
            "run_failed",
            Some(format!("Pi reported unsupported stop reason {stop_reason}")),
        );
    }
    ("run_completed", None)
}

async fn publish_stdout_growth(
    sink: &mut PiPrintSink,
    projection: &mut PiStreamProjection,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    seq: &mut u64,
    invocation: Option<&ConsoleInvocation>,
) -> Result<()> {
    let lines = crate::console_adapter::read_growth(&sink.stdout_path, offset, pending)?;
    let had_lines = !lines.is_empty();
    let mut pending_message_update: Option<(PiPrintSink, u64, Value, PiStreamProjection)> = None;
    for bytes in lines {
        *seq += 1;
        let mut event_sink = if let Some(invocation) = invocation {
            let mut event_sink = sink.clone();
            event_sink.run = sink.run.for_binding(&invocation.latest_turn());
            event_sink.binding_emitted = sink.binding_emitted;
            event_sink
        } else {
            sink.clone()
        };
        let event: Value = match serde_json::from_slice(&bytes) {
            Ok(event) => event,
            Err(error) => {
                event_sink.post_decode_gap(*seq, &error.to_string()).await;
                continue;
            }
        };
        let _ = event_sink.ensure_transcript_binding().await?;
        sink.binding_emitted = event_sink.binding_emitted;
        if sink.session_file.is_none() {
            sink.session_file = event_sink.session_file.clone();
        }
        projection.apply(&sink.provider_thread_id, &event)?;
        if !crate::qa_fault::mutant("pi-console-thinking-forward") {
            projection.thinking.observe(*seq, &event);
        }
        if let Some((phase, tool_name)) = pi_phase_from_event(&event) {
            event_sink.post_phase(phase, tool_name, *seq).await;
        }
        if crate::console_rpc::is_non_text_rpc_message_update(&event) {
            continue;
        }
        if event.get("type").and_then(Value::as_str) == Some("message_update") {
            if let Some((prev_sink, prev_seq, prev_event, prev_proj)) =
                pending_message_update.take()
            {
                if prev_sink.run_id != event_sink.run_id {
                    prev_sink
                        .post_stream_event(prev_seq, &prev_event, &prev_proj)
                        .await;
                }
            }
            pending_message_update = Some((event_sink, *seq, event, projection.clone()));
        } else {
            if let Some((prev_sink, prev_seq, prev_event, prev_proj)) =
                pending_message_update.take()
            {
                prev_sink
                    .post_stream_event(prev_seq, &prev_event, &prev_proj)
                    .await;
            }
            event_sink.post_stream_event(*seq, &event, projection).await;
        }
    }
    if let Some((prev_sink, prev_seq, prev_event, prev_proj)) = pending_message_update.take() {
        prev_sink
            .post_stream_event(prev_seq, &prev_event, &prev_proj)
            .await;
    }
    if let Some((thinking_seq, text)) = projection.thinking.take_unposted() {
        let thinking_sink = match invocation {
            Some(invocation) => sink.run.for_binding(&invocation.latest_turn()),
            None => sink.run.clone(),
        };
        thinking_sink.publish_thinking(
            "pi_print_stream",
            Some(sink.provider_thread_id.as_str()),
            thinking_seq,
            text,
        );
    }
    let _ = sink.ensure_transcript_binding().await?;
    if had_lines {
        let complete_offset = offset.saturating_sub(pending.len() as u64);
        let run_id = invocation
            .map(|invocation| invocation.latest_turn().run_id)
            .unwrap_or_else(|| sink.run_id.clone());
        if let Ok(registry) = crate::turn_claims::default_registry() {
            let _ = registry.mark_projection_checkpoint(&run_id, complete_offset, *seq);
        }
    }
    Ok(())
}

fn pi_phase_from_event(event: &Value) -> Option<(&'static str, Option<String>)> {
    match event.get("type").and_then(Value::as_str) {
        Some("tool_execution_start") => Some((
            "running",
            event
                .get("toolName")
                .and_then(Value::as_str)
                .map(str::to_string),
        )),
        Some("tool_execution_end") => Some(("thinking", None)),
        // A compaction blocks the loop (Pi has no background compaction): a
        // manual one returns to the prompt, an automatic one to the turn.
        Some("compaction_start") => Some(("compacting", None)),
        Some("compaction_end") => Some(
            if event.get("reason").and_then(Value::as_str) == Some("manual") {
                ("idle", None)
            } else {
                ("thinking", None)
            },
        ),
        Some("agent_settled") => Some(("idle", None)),
        _ => None,
    }
}

fn replay_projection(
    path: &Path,
    limit: u64,
    expected_provider_thread_id: &str,
) -> PiStreamProjection {
    let mut projection = PiStreamProjection::default();
    let Ok(file) = File::open(path) else {
        return projection;
    };
    let mut bytes = Vec::new();
    if file.take(limit).read_to_end(&mut bytes).is_err() {
        return projection;
    }
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let Ok(event) = serde_json::from_slice::<Value>(line) {
            let _ = projection.apply(expected_provider_thread_id, &event);
        }
    }
    projection
}

fn locate_exact_transcript(
    session_dir: &Path,
    provider_thread_id: &str,
) -> Result<Option<PathBuf>> {
    let mut matches = Vec::new();
    for entry in walkdir::WalkDir::new(session_dir)
        .follow_links(false)
        .max_depth(2)
        .into_iter()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if !entry.file_type().is_file()
            || path.extension().and_then(|value| value.to_str()) != Some("jsonl")
        {
            continue;
        }
        if crate::pi_session::read_session_header_id(path)
            .ok()
            .as_deref()
            == Some(provider_thread_id)
        {
            matches.push(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()));
        }
    }
    matches.sort();
    matches.dedup();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        count => anyhow::bail!(
            "Pi provider thread {provider_thread_id} has {count} native session files"
        ),
    }
}

fn persist_transcript_binding(
    transcript: &Path,
    session_id: &str,
    provider_thread_id: &str,
) -> Result<()> {
    // A local claim: the daemon projects it into the binding discovery reads,
    // before it enumerates sources, so the watcher cannot win the initial write
    // race and mint an unrelated Shadow session.
    crate::managed_source_claim::ensure_bindable(session_id, transcript, provider_thread_id)?;
    crate::managed_source_claim::confirm_identity(
        session_id,
        "pi",
        transcript,
        provider_thread_id,
        None,
        None,
    )?;
    Ok(())
}

impl PiPrintSink {
    fn for_binding(&self, binding: &TurnBinding) -> Self {
        let mut sink = self.clone();
        sink.run = self.run.for_binding(binding);
        sink.binding_emitted = false;
        sink
    }

    async fn ensure_transcript_binding(&mut self) -> Result<bool> {
        if self.binding_emitted {
            return Ok(self.session_file.is_some());
        }
        if self.session_file.is_none() {
            self.session_file =
                locate_exact_transcript(&self.session_dir, &self.provider_thread_id)?;
        }
        let Some(transcript) = self.session_file.clone() else {
            return Ok(false);
        };
        let Ok(provider_session_id) = crate::pi_session::read_session_header_id(&transcript) else {
            return Ok(false);
        };
        anyhow::ensure!(
            provider_session_id == self.provider_thread_id,
            "Pi native session header changed identity after launch"
        );
        persist_transcript_binding(&transcript, &self.session_id, &self.provider_thread_id)?;
        crate::turn_claims::default_registry()?.mark_provider_binding(
            &self.run_id,
            &self.provider_thread_id,
            Some(&transcript.to_string_lossy()),
        )?;
        if !self.binding_emitted {
            self.post_binding(&self.provider_thread_id, &transcript)
                .await;
            self.binding_emitted = true;
        }
        Ok(true)
    }

    async fn post_binding(&self, provider_session_id: &str, transcript: &Path) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": provider_session_id,
            "source_path": transcript.to_string_lossy(),
        })));
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>, activity_seq: u64) {
        self.publish_phase(
            phase,
            tool_name.as_deref(),
            Some(("activity_seq", json!(activity_seq))),
        );
    }

    async fn post_stream_event(&self, seq: u64, event: &Value, projection: &PiStreamProjection) {
        let mut payload = self.with_transport(json!({
            "progress_kind": "pi_print_stream",
            "seq": seq,
            "thread_id": self.thread_id,
            "turn_id": self.turn_id,
            "client_request_id": self.client_request_id,
            "provider_thread_id": self.provider_thread_id,
            "event": crate::console_rpc::runtime_stream_event(event),
        }));
        if let Some(item_id) = projection.item_id(&self.run_id) {
            payload["item_id"] = json!(item_id);
        }
        if let Some(live_text) = projection.live_text() {
            payload["live_text"] = json!(live_text);
        }
        if let Some(tool_call_id) = event
            .get("toolCallId")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            payload["item_id"] = json!(tool_call_id);
            payload["toolCallId"] = json!(tool_call_id);
            for key in ["toolName", "args", "partialResult", "result", "isError"] {
                if let Some(value) = event.get(key) {
                    payload[key] = value.clone();
                }
            }
        }
        self.post_event(&self.run_event("progress_signal", &format!("stdout:{seq}"), payload));
    }

    async fn post_decode_gap(&self, seq: u64, error: &str) {
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("decode-gap:{seq}"),
            self.with_transport(json!({
                "progress_kind": "pi_print_decode_gap",
                "seq": seq,
                "error": error,
            })),
        ));
    }

    async fn post_terminal(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr: Option<String>,
    ) {
        self.post_terminal_with_lifecycle(terminal_state, exit_code, stderr, None, None)
            .await;
    }

    async fn post_terminal_with_lifecycle(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr: Option<String>,
        invocation_state: Option<&str>,
        pending_count: Option<usize>,
    ) {
        self.persist_local_phase("finished", None, Utc::now());
        let mut payload =
            self.terminal_payload(terminal_state, terminal_state, exit_code, stderr.as_deref());
        payload["provider_thread_id"] = json!(self.provider_thread_id);
        payload["source_path"] = json!(self
            .session_file
            .as_ref()
            .map(|path| path.to_string_lossy()));
        let payload = self.with_invocation(payload, invocation_state, pending_count);
        self.hand_off_terminal(terminal_state, payload);
    }

    #[cfg(unix)]
    async fn wake_transcript_shipper(&self, source_path: &Path, provider_session_id: &str) {
        let Some(socket_path) = crate::config::get_agent_transcript_wake_socket_path().ok() else {
            eprintln!(
                "[pi-print] latency stage=durable_wake_miss session={} run={} reason=socket_unresolved",
                self.session_id, self.run_id
            );
            return;
        };
        if !socket_path.exists() {
            eprintln!(
                "[pi-print] latency stage=durable_wake_miss session={} run={} reason=socket_missing socket={}",
                self.session_id,
                self.run_id,
                socket_path.display()
            );
            return;
        }
        let payload = json!({
            "provider": "pi",
            "path": source_path,
            "phase": "idle",
            "session_id": self.session_id,
            "run_id": self.run_id,
            "turn_id": self.turn_id,
            "provider_turn_id": provider_session_id,
            "client_request_id": self.client_request_id,
            "wake_reason": "turn_completed",
            "observed_at_ms": Utc::now().timestamp_millis(),
            "file_len_hint": std::fs::metadata(source_path).ok().map(|metadata| metadata.len()),
        });
        let bytes = payload.to_string().into_bytes();
        let socket_display = socket_path.display().to_string();
        let write = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
            stream.set_write_timeout(Some(Duration::from_millis(50)))?;
            stream.write_all(&bytes)
        });
        match tokio::time::timeout(Duration::from_millis(75), write).await {
            Ok(Ok(Ok(()))) => eprintln!(
                "[pi-print] latency stage=durable_wake_sent session={} run={} turn={} provider_turn={} path={}",
                self.session_id,
                self.run_id,
                self.turn_id.as_deref().unwrap_or("unknown"),
                provider_session_id,
                source_path.display()
            ),
            Ok(Ok(Err(err))) => eprintln!(
                "[pi-print] latency stage=durable_wake_miss session={} run={} reason=connect_or_write_failed socket={} error={err}",
                self.session_id, self.run_id, socket_display
            ),
            Ok(Err(err)) => eprintln!(
                "[pi-print] latency stage=durable_wake_miss session={} run={} reason=join_failed error={err}",
                self.session_id, self.run_id
            ),
            Err(_) => eprintln!(
                "[pi-print] latency stage=durable_wake_miss session={} run={} reason=timeout socket={}",
                self.session_id, self.run_id, socket_display
            ),
        }
    }

    #[cfg(not(unix))]
    async fn wake_transcript_shipper(&self, _source_path: &Path, _provider_session_id: &str) {}
}

#[must_use]
async fn cleanup_process_group(process_group_id: Option<i32>) -> bool {
    crate::console_adapter::cleanup_process_group("pi-print", process_group_id).await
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

    #[test]
    fn a_compaction_reads_as_compacting_until_it_ends() {
        let start = serde_json::json!({"type": "compaction_start", "reason": "threshold"});
        assert_eq!(pi_phase_from_event(&start), Some(("compacting", None)));
        let auto_end =
            serde_json::json!({"type": "compaction_end", "reason": "overflow", "willRetry": true});
        assert_eq!(pi_phase_from_event(&auto_end), Some(("thinking", None)));
        let manual_end =
            serde_json::json!({"type": "compaction_end", "reason": "manual", "aborted": false});
        assert_eq!(pi_phase_from_event(&manual_end), Some(("idle", None)));
    }

    #[test]
    fn a_command_pi_handled_without_the_model_settles_the_turn() {
        let mut projection = PiStreamProjection::default();
        projection
            .apply(
                "thread-1",
                &serde_json::json!({"type":"response","command":"prompt","success":true,"data":{"disposition":"handled"}}),
            )
            .unwrap();
        assert!(projection.agent_settled);
        let mut started = PiStreamProjection::default();
        started
            .apply(
                "thread-1",
                &serde_json::json!({"type":"response","command":"prompt","success":true,"data":{"disposition":"started"}}),
            )
            .unwrap();
        assert!(!started.agent_settled);
    }

    fn golden_pi_sink(home: &crate::console_sink_golden::GoldenHome) -> PiPrintSink {
        use crate::console_sink_golden::*;
        PiPrintSink {
            run: ConsoleRun {
                provider: &PI_CONSOLE,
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
            session_dir: home.temp.path().join("sessions"),
            provider_thread_id: PROVIDER_THREAD.to_string(),
            session_file: Some(home.temp.path().join("sessions/native.jsonl")),
            binding_emitted: false,
        }
    }

    #[test]
    fn console_sink_golden_pi() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("pi");
        let sink = golden_pi_sink(&home);
        let projection = PiStreamProjection {
            current_assistant: Some(PiAssistantProjection {
                index: 2,
                live_text: "partial answer".into(),
            }),
            ..PiStreamProjection::default()
        };
        let transcript = home.temp.path().join("sessions/native.jsonl");
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_binding(PROVIDER_THREAD, &transcript).await;
            sink.post_phase("running", Some("bash".to_string()), 5).await;
            sink.post_stream_event(1, &json!({"type": "message_update"}), &projection)
                .await;
            sink.post_stream_event(
                2,
                &json!({"type": "tool_execution_end", "toolCallId": "call-1", "toolName": "bash", "result": "ok", "isError": false}),
                &PiStreamProjection::default(),
            )
            .await;
            sink.post_decode_gap(3, "bad json").await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal_with_lifecycle(
                "run_completed",
                Some(0),
                None,
                Some("idle"),
                Some(0),
            )
            .await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("pi", &captured);
    }
    use crate::console_lifecycle::conformance::{
        self, LifecycleScenario, ScenarioFuture, ScenarioOutcome, ScenarioRunner,
    };
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn console_runs_pi_in_rpc_mode_with_the_prompt_on_stdin() {
        let target = crate::pi_session::PiSessionTarget {
            provider_thread_id: "thread-1".to_string(),
            session_dir: PathBuf::from("/sessions"),
            session_file: None,
        };
        let args = build_pi_args(None, None, None, &target);
        assert_eq!(&args[..2], ["--mode", "rpc"]);
        assert!(!args.iter().any(|arg| arg == "-p" || arg.starts_with('@')));

        let routed = build_pi_args(
            None,
            Some("openrouter/deepseek/deepseek-v4-flash"),
            Some("high"),
            &target,
        );
        assert!(routed.windows(2).any(|w| w == ["--provider", "openrouter"]));
        assert!(routed
            .windows(2)
            .any(|w| w == ["--model", "deepseek/deepseek-v4-flash"]));
        assert!(routed.windows(2).any(|w| w == ["--thinking", "high"]));

        let temp = tempfile::tempdir().unwrap();
        let image = temp.path().join("a.png");
        std::fs::write(&image, [1u8, 2, 3]).unwrap();
        let command = crate::console_rpc::prompt_command("what color", &[image]).unwrap();
        assert_eq!(command["type"], "prompt");
        assert_eq!(command["message"], "what color");
        assert_eq!(command["images"][0]["mimeType"], "image/png");
        assert_eq!(command["images"][0]["data"], "AQID");
        let plain = crate::console_rpc::prompt_command("what color", &[]).unwrap();
        assert!(plain.get("images").is_none());
    }

    #[test]
    fn rpc_identity_comes_from_get_state_and_a_refused_prompt_ends_the_run() {
        let mut projection = PiStreamProjection::default();
        projection
            .apply(
                "thread-1",
                &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "thread-1"}}),
            )
            .unwrap();
        assert!(projection.identity_confirmed);
        assert!(projection
            .apply(
                "thread-2",
                &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "thread-1"}}),
            )
            .is_err());
        projection
            .apply(
                "thread-1",
                &json!({"id": "longhouse-prompt", "type": "response", "command": "prompt", "success": false, "error": "no model"}),
            )
            .unwrap();
        assert!(projection.rpc_rejected);
        assert_eq!(projection.native_error.as_deref(), Some("no model"));
        // A steer's own response is not the prompt's.
        let mut steering = PiStreamProjection::default();
        steering
            .apply("thread-1", &json!({"id": "longhouse-steer-x", "type": "response", "command": "steer", "success": true}))
            .unwrap();
        assert!(!steering.rpc_rejected);
    }

    #[test]
    fn session_header_id_is_read_from_the_session_jsonl_header() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp
            .path()
            .join("1723200000_019f6b93-edf6-7bd0-a757-b5195a61abdd.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"session\",\"version\":3,\"id\":\"019f6b93-edf6-7bd0-a757-b5195a61abdd\",\"cwd\":\"/tmp\",\"timestamp\":\"2026-08-10T00:00:00Z\"}\n{\"type\":\"message\",\"id\":\"msg1\",\"timestamp\":\"2026-08-10T00:00:01Z\"}\n",
        )
        .unwrap();
        assert_eq!(
            crate::pi_session::read_session_header_id(&path)
                .ok()
                .as_deref(),
            Some("019f6b93-edf6-7bd0-a757-b5195a61abdd")
        );

        std::fs::write(&path, "{\"type\":\"message\",\"id\":\"msg1\"}\n").unwrap();
        assert!(crate::pi_session::read_session_header_id(&path).is_err());
    }

    #[test]
    fn exact_native_transcript_is_located_by_header_identity() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp
            .path()
            .join("1723100000_019f6b93-0000-7000-8000-000000000001.jsonl");
        let second = temp
            .path()
            .join("1723200000_019f6b93-0000-7000-8000-000000000002.jsonl");
        std::fs::write(
            &first,
            "{\"type\":\"session\",\"id\":\"019f6b93-0000-7000-8000-000000000001\"}\n",
        )
        .unwrap();
        std::fs::write(
            &second,
            "{\"type\":\"session\",\"id\":\"019f6b93-0000-7000-8000-000000000002\"}\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("stderr.log"), "noise").unwrap();
        assert_eq!(
            locate_exact_transcript(temp.path(), "019f6b93-0000-7000-8000-000000000002").unwrap(),
            Some(second.canonicalize().unwrap())
        );
    }

    #[test]
    fn json_deltas_accumulate_until_message_end_replaces_with_authoritative_text() {
        let provider_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let mut projection = PiStreamProjection::default();
        projection
            .apply(provider_id, &json!({"type":"session","id":provider_id}))
            .unwrap();
        projection
            .apply(
                provider_id,
                &json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            )
            .unwrap();
        projection
            .apply(
                provider_id,
                &json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"stale"}}),
            )
            .unwrap();
        assert_eq!(projection.live_text(), Some("stale"));
        projection
            .apply(
                provider_id,
                &json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"authoritative"}],"stopReason":"stop"}}),
            )
            .unwrap();
        assert_eq!(projection.live_text(), Some("authoritative"));
    }

    /// Pi builds `message_start` from a partial message the provider may
    /// already have written its first chunk into, and then sends that chunk
    /// as the first `text_delta` too (the OMP "PROOFSTARTPROOFSTART" of
    /// 2026-12-09; OMP and Pi share the agent loop).
    #[test]
    fn a_first_chunk_in_message_start_and_its_delta_is_shown_once() {
        let provider_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let mut projection = PiStreamProjection::default();
        projection
            .apply(
                provider_id,
                &json!({"type":"message_start","message":{"role":"assistant","content":[{"type":"text","text":"PROOFSTART"}]}}),
            )
            .unwrap();
        for (kind, delta) in [
            ("text_start", ""),
            ("text_delta", "PROOFSTART"),
            ("text_delta", " one two"),
        ] {
            projection
                .apply(
                    provider_id,
                    &json!({"type":"message_update","assistantMessageEvent":{"type":kind,"contentIndex":0,"delta":delta}}),
                )
                .unwrap();
        }
        assert_eq!(projection.live_text(), Some("PROOFSTART one two"));
    }

    #[test]
    fn settlement_requires_the_current_native_run_to_finish_successfully() {
        let provider_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        let mut projection = PiStreamProjection::default();
        for event in [
            json!({"type":"session","id":provider_id}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error"}}),
            json!({"type":"agent_settled"}),
        ] {
            projection.apply(provider_id, &event).unwrap();
        }
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Succeeded,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_failed"
        );
        projection
            .apply(provider_id, &json!({"type":"agent_start"}))
            .unwrap();
        projection.apply(provider_id, &json!({
            "type":"message_end",
            "message":{"role":"assistant","content":[{"type":"text","text":"recovered"}],"stopReason":"stop"}
        })).unwrap();
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Succeeded,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_failed"
        );
        projection
            .apply(provider_id, &json!({"type":"agent_settled"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Succeeded,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_completed"
        );
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Unknown,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_completed"
        );
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Failed,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_failed"
        );
        projection
            .apply(provider_id, &json!({"type":"agent_start"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(
                &projection,
                PiProcessExitEvidence::Succeeded,
                false,
                None,
                true,
                true,
            )
            .0,
            "run_failed"
        );
    }

    fn write_fake_pi(path: &Path, sleep_secs: u32) {
        let sleep_line = if sleep_secs > 0 {
            format!("        time.sleep({sleep_secs})\n")
        } else {
            String::new()
        };
        std::fs::write(
            path,
            format!(
                r#"#!/usr/bin/env python3
import signal
# Die on SIGINT the way Pi does, from whichever thread takes it. CPython's own
# KeyboardInterrupt handling loses a SIGINT that lands while the interpreter starts
# or that another thread takes while the main one is blocked reading stdin.
signal.signal(signal.SIGINT, signal.SIG_DFL)
import json, os, sys, threading, time, uuid
if "--version" in sys.argv:
    print("0.84.1")
    sys.exit(0)
args = sys.argv[1:]
def out(event):
    print(json.dumps(event), flush=True)
if args[:2] == ["--mode", "rpc"]:
    session_dir = args[args.index("--session-dir") + 1]
    os.makedirs(session_dir, exist_ok=True)
    sid = args[args.index("--session-id") + 1]
    path = os.path.join(session_dir, f"1723200000_{{sid}}.jsonl")
    header = {{"type": "session", "version": 3, "id": sid, "cwd": os.getcwd(), "timestamp": "2026-08-10T00:00:00Z"}}
    prompt = ""
    def record_assistant(text, mode):
        with open(path, mode) as stream:
            if mode == "w":
                stream.write(json.dumps(header) + "\n")
            message = {{"role": "assistant", "content": [{{"type": "text", "text": text}}], "stopReason": "stop"}}
            entry = {{"type": "message", "id": str(uuid.uuid4()), "parentId": None, "timestamp": "2026-08-10T00:00:01Z", "message": message}}
            stream.write(json.dumps(entry) + "\n")
    def run():
{sleep_line}        if prompt in ("restart-contract", "restart-stop"):
            text = "before restart" if prompt == "restart-contract" else "before stop"
            record_assistant(text, "w")
            out({{"type": "message_start", "message": {{"role": "assistant", "content": []}}}})
            out({{"type": "message_update", "assistantMessageEvent": {{"type": "text_delta", "delta": text}}}})
            out({{"type": "message_end", "message": {{"role": "assistant", "content": [{{"type": "text", "text": text}}], "stopReason": "stop"}}}})
            with open(path + ".active", "w") as marker:
                marker.write("active")
            return
        with open(path, "w") as f:
            f.write(json.dumps(header) + "\n")
            f.write(json.dumps({{"type": "message", "id": str(uuid.uuid4()), "parentId": None, "timestamp": "2026-08-10T00:00:01Z", "message": {{"role": "assistant", "content": [{{"type": "text", "text": "fake pi reply"}}], "stopReason": "stop"}}}}) + "\n")
        for event in [
            {{"type": "message_start", "message": {{"role": "assistant", "content": []}}}},
            {{"type": "message_update", "assistantMessageEvent": {{"type": "text_delta", "delta": "fake pi reply"}}}},
            {{"type": "message_end", "message": {{"role": "assistant", "content": [{{"type": "text", "text": "fake pi reply"}}], "stopReason": "stop"}}}},
            {{"type": "agent_end", "messages": []}},
            {{"type": "agent_settled"}},
        ]:
            out(event)
    # RPC mode never exits on its own: Longhouse ends it after agent_settled.
    for line in sys.stdin:
        command = json.loads(line)
        kind = command["type"]
        if kind == "get_state":
            out({{"id": command.get("id"), "type": "response", "command": "get_state", "success": True, "data": {{"sessionId": sid}}}})
        elif kind == "prompt":
            prompt = command["message"]
            out({{"id": command.get("id"), "type": "response", "command": "prompt", "success": True}})
            out({{"type": "agent_start"}})
            threading.Thread(target=run, daemon=True).start()
        elif kind == "steer":
            with open(os.path.join(session_dir, "steer.log"), "a") as f:
                f.write(command["message"])
            with open(os.path.join(session_dir, "steer-images.log"), "a") as f:
                f.write(",".join(image["mimeType"] for image in command.get("images", [])))
            out({{"id": command.get("id"), "type": "response", "command": "steer", "success": True}})
            if prompt == "restart-contract":
                text = "steered after recovery"
                record_assistant(text, "a")
                for event in [
                    {{"type": "message_start", "message": {{"role": "assistant", "content": []}}}},
                    {{"type": "message_update", "assistantMessageEvent": {{"type": "text_delta", "delta": text}}}},
                    {{"type": "message_end", "message": {{"role": "assistant", "content": [{{"type": "text", "text": text}}], "stopReason": "stop"}}}},
                    {{"type": "agent_end", "messages": []}},
                    {{"type": "agent_settled"}},
                ]:
                    out(event)
"#,
                sleep_line = sleep_line
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    fn run_config(
        pi_bin: &str,
        session_id: &str,
        thread_id: &str,
        run_id: &str,
        cwd: &Path,
        prompt: &str,
    ) -> PiPrintRunConfig {
        PiPrintRunConfig {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: None,
            run_id: run_id.to_string(),
            client_request_id: Some(format!("canary-{run_id}")),
            cwd: cwd.to_path_buf(),
            pi_bin: pi_bin.to_string(),
            prompt: prompt.to_string(),
            image_paths: Vec::new(),
            provider: Some("openrouter".to_string()),
            model: Some("deepseek/deepseek-v4-flash-latest".to_string()),
            effort: None,
            session_dir: Some(cwd.join("pi-sessions")),
            resume_thread_id: None,
            resume_session_file: None,
            machine_name: "pi-console-canary".to_string(),
            local_db_path: None,
        }
    }

    fn run_pi_scenario(scenario: LifecycleScenario) -> ScenarioFuture {
        Box::pin(async move {
            match scenario {
                LifecycleScenario::Plain | LifecycleScenario::Restart => {
                    run_pi_closed_scenario(scenario).await;
                    ScenarioOutcome::Passed
                }
                LifecycleScenario::Background
                | LifecycleScenario::WakePending
                | LifecycleScenario::UserSend
                | LifecycleScenario::WakeDrained
                | LifecycleScenario::StopWhileParked
                | LifecycleScenario::WakeUserSend
                | LifecycleScenario::WakeUnboundDrained
                | LifecycleScenario::WakeImmediateUnbound
                | LifecycleScenario::CompletionDuringReply => {
                    ScenarioOutcome::Unsupported("upstream_absent")
                }
            }
        })
    }
    async fn wait_for_pi_invocation_close(summary: &PiPrintRunSummary) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while crate::process_group::group_is_alive(summary.process_group_id)
            || crate::console_lifecycle::lookup("pi", &summary.provider_thread_id).is_some()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pi Console invocation did not close"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn run_pi_closed_scenario(scenario: LifecycleScenario) {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let longhouse_home = temp.path().join("longhouse");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }
        std::fs::create_dir_all(longhouse_home.join("agent")).unwrap();
        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                None,
                Some(&format!("canary-{run_id}")),
                "pi",
            )
            .unwrap();
        let summary = start_pi_print_turn(run_config(
            fake_pi.to_str().unwrap(),
            &session_id,
            &thread_id,
            &run_id,
            temp.path(),
            "plain conformance turn",
        ))
        .await
        .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let claim = loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&run_id)
                .unwrap();
            if claim.state == "terminal" {
                break claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pi scenario {scenario:?} did not settle"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        wait_for_pi_invocation_close(&summary).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed",
            "claim={claim:?}\nnative={:?}",
            claim
                .source_path
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
        );
        assert_eq!(claim.invocation_state.as_deref(), Some("closed"));
        assert_eq!(claim.pending_count, 0);
        assert_ne!(unsafe { libc::killpg(summary.process_group_id, 0) }, 0);
        assert!(crate::console_lifecycle::lookup("pi", &summary.provider_thread_id).is_none());
        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    /// A turn started the moment the previous one reports its terminal must
    /// not find the conversation still locked by the previous monitor, which
    /// is still stopping its provider. Repeated, because the window is short.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_turn_started_right_after_the_last_one_ends_is_never_refused_for_the_lock() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let longhouse_home = temp.path().join("longhouse");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }
        std::fs::create_dir_all(longhouse_home.join("agent")).unwrap();
        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 0);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        let mut refused = Vec::new();
        let mut previous: Option<(String, PiPrintRunSummary)> = None;
        for round in 0..12 {
            if let Some((run_id, _)) = previous.as_ref() {
                // Start the next turn as soon as the last one is terminal.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                while registry.read(run_id).unwrap().state != "terminal" {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "round {round} never ended"
                    );
                    tokio::task::yield_now().await;
                }
            }
            let run_id = Uuid::new_v4().to_string();
            registry
                .claim(&run_id, &session_id, &thread_id, None, None, "pi")
                .unwrap();
            match start_pi_print_turn(run_config(
                fake_pi.to_str().unwrap(),
                &session_id,
                &thread_id,
                &run_id,
                temp.path(),
                "back to back",
            ))
            .await
            {
                Ok(summary) => previous = Some((run_id, summary)),
                Err(error) => {
                    refused.push(format!("round {round}: {error:#}"));
                    break;
                }
            }
        }
        if let Some((run_id, summary)) = previous {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while registry.read(&run_id).unwrap().state != "terminal" {
                assert!(tokio::time::Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            wait_for_pi_invocation_close(&summary).await;
        }
        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[tokio::test]
    async fn console_lifecycle_conformance_runs_supported_phase_one_scenarios() {
        let adapters: [(&str, ScenarioRunner); 1] = [("pi", run_pi_scenario)];
        conformance::run_phase_one(&adapters).await;
    }

    fn runtime_events() -> Vec<Value> {
        let Ok(directory) = crate::config::get_agent_runtime_events_outbox_dir() else {
            return Vec::new();
        };
        std::fs::read_dir(directory)
            .into_iter()
            .flatten()
            .filter_map(|entry| std::fs::read(entry.ok()?.path()).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect()
    }

    fn progress_text_count(events: &[Value], session_id: &str, run_id: &str, text: &str) -> usize {
        events
            .iter()
            .filter(|event| {
                event["session_id"] == session_id
                    && event["run_id"] == run_id
                    && event["kind"] == "progress_signal"
                    && event["payload"]["event"]["type"] == "message_end"
                    && event["payload"]["event"]["message"]["content"]
                        .as_array()
                        .is_some_and(|content| content.iter().any(|part| part["text"] == text))
            })
            .count()
    }

    async fn wait_for_progress_text(session_id: &str, run_id: &str, text: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if progress_text_count(&runtime_events(), session_id, run_id, text) > 0 {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pi did not emit {text:?} for run {run_id}"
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
                "Pi projection cursor did not reach the durable stdout end"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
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
                "Pi run {run_id} did not settle: {claim:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn console_restart_contract() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let longhouse_home = temp.path().join("longhouse");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }
        std::fs::create_dir_all(longhouse_home.join("agent")).unwrap();
        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 0);
        let claims = crate::turn_claims::default_registry().unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let client_request_id = format!("restart-{run_id}");
        claims
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                Some(&client_request_id),
                "pi",
            )
            .unwrap();
        let mut config = run_config(
            fake_pi.to_str().unwrap(),
            &session_id,
            &thread_id,
            &run_id,
            temp.path(),
            "restart-contract",
        );
        config.turn_id = Some(turn_id);
        config.client_request_id = Some(client_request_id);
        let first = start_pi_print_turn(config).await.unwrap();
        wait_for_progress_text(&session_id, &run_id, "before restart").await;
        wait_for_projected_stdout(&run_id, Path::new(&first.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        assert!(crate::process_group::group_is_alive(first.process_group_id));

        assert_eq!(
            recover_pi_print_turns("pi-console-canary", None)
                .await
                .unwrap(),
            1
        );
        assert!(crate::process_group::group_is_alive(first.process_group_id));
        steer_pi_print_turn(&run_id, &session_id, "steer after recovery", &[])
            .await
            .unwrap();
        let completed = wait_for_terminal(&run_id).await;
        assert_eq!(
            completed.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        let events = runtime_events();
        assert_eq!(
            progress_text_count(&events, &session_id, &run_id, "before restart"),
            1,
            "recovery must not replay output already projected by the first engine"
        );
        assert_eq!(
            progress_text_count(&events, &session_id, &run_id, "steered after recovery"),
            1,
            "the recovered engine must project output from the same provider"
        );
        wait_for_pi_invocation_close(&first).await;

        let stop_session = Uuid::new_v4().to_string();
        let stop_thread = Uuid::new_v4().to_string();
        let stop_run = Uuid::new_v4().to_string();
        let stop_turn = Uuid::new_v4().to_string();
        let stop_request = format!("restart-stop-{stop_run}");
        claims
            .claim(
                &stop_run,
                &stop_session,
                &stop_thread,
                Some(&stop_turn),
                Some(&stop_request),
                "pi",
            )
            .unwrap();
        let mut config = run_config(
            fake_pi.to_str().unwrap(),
            &stop_session,
            &stop_thread,
            &stop_run,
            temp.path(),
            "restart-stop",
        );
        config.turn_id = Some(stop_turn.clone());
        config.client_request_id = Some(stop_request);
        let stop = start_pi_print_turn(config).await.unwrap();
        wait_for_progress_text(&stop_session, &stop_run, "before stop").await;
        wait_for_projected_stdout(&stop_run, Path::new(&stop.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&stop.launch_id).await;
        crate::console_lifecycle::unregister(&stop.launch_id);
        assert_eq!(
            recover_pi_print_turns("pi-console-canary", None)
                .await
                .unwrap(),
            1
        );
        assert!(crate::process_group::group_is_alive(stop.process_group_id));
        interrupt_pi_print_turn(&stop_run, &stop_session, &stop_thread, &stop_turn)
            .await
            .unwrap();
        wait_for_pi_invocation_close(&stop).await;
        crate::process_group::assert_group_gone(stop.process_group_id, "stopped").await;

        let mismatch_session = Uuid::new_v4().to_string();
        let mismatch_thread = Uuid::new_v4().to_string();
        let mismatch_run = Uuid::new_v4().to_string();
        let mismatch_turn = Uuid::new_v4().to_string();
        let mismatch_request = format!("restart-mismatch-{mismatch_run}");
        claims
            .claim(
                &mismatch_run,
                &mismatch_session,
                &mismatch_thread,
                Some(&mismatch_turn),
                Some(&mismatch_request),
                "pi",
            )
            .unwrap();
        let mut config = run_config(
            fake_pi.to_str().unwrap(),
            &mismatch_session,
            &mismatch_thread,
            &mismatch_run,
            temp.path(),
            "restart-stop",
        );
        config.turn_id = Some(mismatch_turn);
        config.client_request_id = Some(mismatch_request);
        let mismatch = start_pi_print_turn(config).await.unwrap();
        wait_for_progress_text(&mismatch_session, &mismatch_run, "before stop").await;
        wait_for_projected_stdout(&mismatch_run, Path::new(&mismatch.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&mismatch.launch_id).await;
        crate::console_lifecycle::unregister(&mismatch.launch_id);
        let claim = claims.read(&mismatch_run).unwrap();
        let pid = claim.pid.unwrap();
        let process_group_id = claim.process_group_id.unwrap();
        claims
            .mark_spawned_invocation(
                &claim.run_id,
                pid,
                process_group_id,
                Some("reused-pid-with-a-different-start-time".to_string()),
                PI_PRINT_ADAPTER,
                &mismatch.launch_id,
                claim.provider_thread_id.as_deref(),
                claim.stdout_path.as_deref().unwrap(),
                claim.stderr_path.as_deref().unwrap(),
                claim.result.clone().unwrap(),
            )
            .unwrap();
        assert_eq!(
            recover_pi_print_turns("pi-console-canary", None)
                .await
                .unwrap(),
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
        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    #[tokio::test]
    async fn fake_pi_completes_binds_and_wakes_daemon() {
        use tokio::io::AsyncReadExt;
        use tokio::net::UnixListener;

        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let agent_dir = temp.path().join("longhouse").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        let socket_path = agent_dir.join("transcript-wake.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();

        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 0);

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        assert!(matches!(
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(
                    &run_id,
                    &session_id,
                    &thread_id,
                    None,
                    Some(&format!("canary-{run_id}")),
                    "pi",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let summary = start_pi_print_turn(run_config(
            fake_pi.to_str().unwrap(),
            &session_id,
            &thread_id,
            &run_id,
            temp.path(),
            "Do one bounded turn",
        ))
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let claim = loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&summary.run_id)
                .unwrap();
            if claim.state == "terminal" {
                break claim;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pi canary timed out; stderr={}",
                std::fs::read_to_string(&summary.stderr_path).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed",
            "claim={claim:?}\nstdout={}\nstderr={}\nnative={:?}",
            std::fs::read_to_string(&summary.stdout_path).unwrap_or_default(),
            std::fs::read_to_string(&summary.stderr_path).unwrap_or_default(),
            claim
                .source_path
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok()),
        );
        let provider_session_id = claim.provider_thread_id.expect("provider binding recorded");
        assert!(std::fs::read_to_string(&summary.stderr_path)
            .unwrap()
            .is_empty());

        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let wake: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(wake["provider"], "pi");
        assert_eq!(wake["wake_reason"], "turn_completed");
        assert_eq!(wake["provider_turn_id"], provider_session_id);
        assert_eq!(wake["session_id"], session_id);

        if let Some(value) = previous_home {
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", value);
            }
        } else {
            unsafe {
                std::env::remove_var("LONGHOUSE_HOME");
            }
        }
    }

    #[test]
    fn a_run_is_settled_only_once_pi_reports_agent_settled() {
        let temp = tempfile::tempdir().unwrap();
        let stdout = temp.path().join("stdout.log");
        assert!(!pi_run_settled(&stdout));
        std::fs::write(
            &stdout,
            "{\"type\":\"agent_start\"}\n{\"type\":\"message_update\",\"text\":\"agent_settled\"}\n",
        )
        .unwrap();
        assert!(!pi_run_settled(&stdout));
        let mut stream = std::fs::read_to_string(&stdout).unwrap();
        stream.push_str("{\"type\":\"agent_settled\"}\n");
        std::fs::write(&stdout, stream).unwrap();
        assert!(pi_run_settled(&stdout));
    }
    #[tokio::test]
    async fn fake_pi_takes_a_steer_mid_run_and_still_completes() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        std::fs::create_dir_all(temp.path().join("longhouse").join("agent")).unwrap();
        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 3);

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                None,
                Some(&format!("canary-{run_id}")),
                "pi",
            )
            .unwrap();
        let config = run_config(
            fake_pi.to_str().unwrap(),
            &session_id,
            &thread_id,
            &run_id,
            temp.path(),
            "Run long",
        );
        start_pi_print_turn(config).await.unwrap();

        let image = temp.path().join("shot.png");
        std::fs::write(&image, [1u8, 2, 3]).unwrap();
        steer_pi_print_turn(&run_id, &session_id, "change of plan", &[image])
            .await
            .unwrap();
        // The staged image goes over the RPC `steer` as inline image content.
        assert_eq!(
            std::fs::read_to_string(temp.path().join("pi-sessions").join("steer-images.log"))
                .unwrap(),
            "image/png"
        );
        let steer_log = temp.path().join("pi-sessions").join("steer.log");
        assert_eq!(
            std::fs::read_to_string(&steer_log).unwrap(),
            "change of plan"
        );
        assert_eq!(
            steer_pi_print_turn(&run_id, &Uuid::new_v4().to_string(), "wrong session", &[]).await,
            Err("turn_not_steerable".to_string())
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&run_id)
                .unwrap();
            if claim.state == "terminal" {
                assert_eq!(
                    claim.result.as_ref().unwrap()["terminal_state"],
                    "run_completed",
                    "{claim:?}"
                );
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "steered Pi run did not settle"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Settled RPC turns are ended by Longhouse, so nothing lingers.
        assert_eq!(
            steer_pi_print_turn(&run_id, &session_id, "late", &[]).await,
            Err("turn_not_steerable".to_string())
        );

        if let Some(value) = previous_home {
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", value);
            }
        } else {
            unsafe {
                std::env::remove_var("LONGHOUSE_HOME");
            }
        }
    }

    #[tokio::test]
    async fn fake_pi_interrupt_settles_cancelled() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let agent_dir = temp.path().join("longhouse").join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();

        let fake_pi = temp.path().join("pi");
        write_fake_pi(&fake_pi, 60);

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        assert!(matches!(
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(
                    &run_id,
                    &session_id,
                    &thread_id,
                    Some(&turn_id),
                    Some(&format!("canary-{run_id}")),
                    "pi",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let mut config = run_config(
            fake_pi.to_str().unwrap(),
            &session_id,
            &thread_id,
            &run_id,
            temp.path(),
            "Run long",
        );
        config.turn_id = Some(turn_id.clone());
        let summary = start_pi_print_turn(config).await.unwrap();
        // Interrupt a turn that is running, not one still starting. This test hung
        // in CI with no Longhouse code involved: the fake is a Python script, and
        // CPython loses a SIGINT sent while its interpreter starts. On the CI
        // image under load, interrupting at the first frame lost 20 of 8000
        // launches and interrupting within 80 ms of spawn lost 64 of 8000; a lost
        // SIGINT leaves the fake asleep for its whole 60 s turn. The fake now
        // restores the kernel's default SIGINT action on its first line, and
        // `agent_start` (printed after it, once the prompt is read) proves that
        // line ran, so the interrupt cannot land in the lossy window: 0 of 16000.
        let started = tokio::time::Instant::now() + Duration::from_secs(30);
        while !std::fs::read_to_string(&summary.stdout_path)
            .unwrap_or_default()
            .contains("\"agent_start\"")
        {
            assert!(
                tokio::time::Instant::now() < started,
                "the fake Pi never acknowledged its prompt"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        interrupt_pi_print_turn(&run_id, &session_id, &thread_id, &turn_id)
            .await
            .unwrap();

        // A healthy settle takes a fraction of a second; the wait below is the
        // fake's own turn length, so a run that never settles fails at the
        // moment the fake would have finished anyway.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&summary.run_id)
                .unwrap();
            if claim.state == "terminal" {
                assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Pi interrupt did not settle"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_ne!(unsafe { libc::killpg(summary.process_group_id, 0) }, 0);

        if let Some(value) = previous_home {
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", value);
            }
        } else {
            unsafe {
                std::env::remove_var("LONGHOUSE_HOME");
            }
        }
    }
    #[test]
    fn failed_terminal_handoff_keeps_status_and_pending_invocation_until_durable() {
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
                    .claim(&run_id, &session_id, &thread_id, None, None, "pi")
                    .unwrap();
                let sink = PiPrintSink {
                    run: ConsoleRun {
                        provider: &PI_CONSOLE,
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
                    session_dir: temp.path().to_path_buf(),
                    provider_thread_id: Uuid::new_v4().to_string(),
                    session_file: None,
                    binding_emitted: false,
                };

                sink.post_phase("thinking", None, 0).await;
                sink.post_terminal_with_lifecycle(
                    "run_completed",
                    Some(0),
                    None,
                    Some("parked"),
                    Some(2),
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
                assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());

                std::fs::remove_file(&outbox).unwrap();
                sink.post_terminal_with_lifecycle(
                    "run_completed",
                    Some(0),
                    None,
                    Some("parked"),
                    Some(2),
                )
                .await;
                assert_eq!(
                    crate::outbox::collect_runtime_event_outbox(&outbox).len(),
                    1
                );
                assert!(!crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id));
            });
        });
    }

    #[test]
    fn pi_resume_with_none_model_or_effort_uses_configured_default_to_override_session_history() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let pi_dir = temp.path().join("pi-agent");
        std::fs::create_dir_all(&pi_dir).unwrap();
        std::fs::write(
            pi_dir.join("settings.json"),
            r#"{"defaultProvider":"anthropic","defaultModel":"claude-opus-5-5","defaultThinkingLevel":"medium"}"#,
        )
        .unwrap();
        temp_env::with_var("PI_CODING_AGENT_DIR", Some(&pi_dir), || {
            let (default_model, default_effort) = crate::provider_models::configured_default("pi");
            assert_eq!(default_model.as_deref(), Some("anthropic/claude-opus-5-5"));
            assert_eq!(default_effort.as_deref(), Some("medium"));
            let target = crate::pi_session::PiSessionTarget {
                provider_thread_id: "native-1".to_string(),
                session_dir: temp.path().join("sessions"),
                session_file: Some(temp.path().join("sessions/existing.jsonl")),
            };
            let args = build_pi_args(
                None,
                default_model.as_deref(),
                default_effort.as_deref(),
                &target,
            );
            assert!(args.windows(2).any(|w| w == ["--provider", "anthropic"]));
            assert!(args.windows(2).any(|w| w == ["--model", "claude-opus-5-5"]));
            assert!(args.windows(2).any(|w| w == ["--thinking", "medium"]));
        });
    }
}
