//! OMP Console turns through the stock `omp --mode rpc` surface.
//!
//! OMP is Pi-shaped, but its native archive and identity rules are separate.
//! Fresh runs let OMP create its source and capture the exact path it reports;
//! cold resumes use only a validated retained file and native id.
//!
//! One stock `omp --mode rpc` process runs per user turn (prompt and images as
//! an RPC `prompt` over stdin, steer as an RPC `steer`). It moved off
//! `-p --mode json` on 2026-09-28 because print mode takes no input after
//! launch, so a running Console turn could not be steered. Console passes
//! `--auto-approve`, its entry in the one Console permission table
//! (`console_permission.rs`); Helm adds no permission flag and keeps the user's
//! own approval UI.
//!
//! Completion needs a terminal outcome, drained output, exact source binding
//! and process exit; an exit code alone is not proof. The native JSONL archive
//! never records the live `agent_end` frame, so the RPC stream is the
//! settlement source and nothing here may manufacture an archive terminal
//! record. Do not copy Pi's `agent_settled` semantics: OMP settles from
//! `agent_end` (an explicit `isTerminal` wins over `willContinue`), streaming
//! state, queued messages and async work.
//!
//! Rejected: forcing OpenRouter, `--no-tools`, `--no-context-files` or
//! trusted-only extension loading in production.

use crate::omp_live::{agent_end_is_terminal, OmpLive};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;
use uuid::Uuid;

use crate::console_adapter::{stderr_tail, ClaimLiveness};
use crate::console_lifecycle::{
    ConsoleInvocation, IdleOutcome, IdleSignal, InvocationState, PendingItem, TurnBinding,
    TurnOrigin, WakeRequest,
};
use crate::console_rpc::{AppliedSetting, AppliedSettings, RpcControlError};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;

pub const OMP_PRINT_ADAPTER: &str = "omp_print";
const OMP_RUNTIME_SOURCE: &str = "omp_console";
const OMP_ASYNC_WORK_PLACEHOLDER_ID: &str = "omp:async-work";
/// How long a parked follow-up waits for OMP to answer `set_model`,
/// `set_thinking_level`, or `get_available_models`.
const OMP_RPC_CONTROL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a follow-up with a changed model/effort waits for a responding OMP
/// invocation to settle to `Parked` before refusing.
const OMP_CONFIG_CHANGE_PARK_WAIT: Duration = Duration::from_secs(5);
/// How a turn fails once OMP reports that it no longer saves to the bound file.
const SESSION_MOVED: &str = "OMP stopped saving to this session's file";
/// Brief grace window when stdout settles slightly ahead of OMP's native JSONL flush.
const SOURCE_DRAIN_GRACE: Duration = Duration::from_millis(250);
const SOURCE_DRAIN_POLL: Duration = Duration::from_millis(25);
/// OMP protocol v1 elides oversized RPC frames instead of chunking them
/// (`rpc-frame.ts`). The native transcript stays complete, so an elided final
/// message is verified against the transcript rather than exact RPC text.
const RPC_ELISION_MARKER: &str = " elided for RPC frame]";
const RPC_ELIDED_KEYS_FIELD: &str = "rpcFrameElidedKeys";

#[derive(Clone, Debug)]
pub struct OmpPrintRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub omp_bin: String,
    pub prompt: String,
    /// Staged image files, passed as `@<path>` messages after `--` so OMP
    /// attaches them as image content natively.
    pub image_paths: Vec<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub profile: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub resume_provider_thread_id: Option<String>,
    pub resume_session_file: Option<PathBuf>,
    pub origin: String,
    pub wake_id: Option<String>,
    pub invocation_id: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct OmpPrintRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: Option<String>,
    pub launch_id: String,
    pub pid: Option<u32>,
    pub process_group_id: Option<i32>,
    pub stdout_path: String,
    pub stderr_path: String,
    pub session_dir: String,
    pub session_file: String,
    pub argv: Vec<String>,
    /// OMP holds the prompt. A fresh launch is acknowledged at spawn, before
    /// OMP is ready to take it; hosted keeps the message sending until the
    /// run's `prompt_delivered` signal.
    pub prompt_delivered: bool,
}

#[derive(Clone)]
struct OmpPrintSink {
    run: ConsoleRun,
    stdout_path: PathBuf,
    session_dir: PathBuf,
    session_file: PathBuf,
    provider_thread_id: Option<String>,
    source_anchor_id: Option<String>,
    binding_emitted: bool,
}

static OMP_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "omp",
    adapter: OMP_PRINT_ADAPTER,
    tag: "omp-print",
    lifetime: "persistent",
};

impl std::ops::Deref for OmpPrintSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for OmpPrintSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

/// A resume of a session file OMP never wrote starts a fresh OMP session.
///
/// OMP reports its session file before it writes it, so a first turn whose
/// provider died mid-request (killed, crashed) leaves a session bound to a
/// file that does not exist. There is no history to resume, and resuming it
/// failed every later turn at launch; the next turn starts OMP afresh instead.
fn without_unwritten_resume(mut config: OmpPrintRunConfig) -> OmpPrintRunConfig {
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
            "OMP never wrote this session's file; starting a fresh OMP session"
        );
        config.resume_session_file = None;
        config.resume_provider_thread_id = None;
    }
    config
}

pub async fn start_omp_print_turn(config: OmpPrintRunConfig) -> Result<OmpPrintRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = config.turn_id.as_deref() {
        validate_uuid(turn_id, "turn_id")?;
    }
    if config.origin == "wake" {
        let invocation_id = config.invocation_id.as_deref().unwrap_or_default();
        let wake_id = config.wake_id.as_deref().unwrap_or_default();
        if let Some(invocation) = crate::console_lifecycle::lookup_launch(invocation_id) {
            match bind_wake_turn(&config, invocation, wake_id, TurnOrigin::Wake).await {
                Ok(summary) => return Ok(summary),
                Err(error) if error.is::<crate::console_lifecycle::WakeTargetGone>() => {}
                Err(error) => return Err(error).context("binding OMP Console wake"),
            }
        }
        if let Some(invocation) =
            crate::console_lifecycle::lookup_retained_wake(invocation_id, wake_id)
        {
            match bind_retained_wake_turn(&config, invocation, wake_id).await {
                Ok(summary) => return Ok(summary),
                Err(error) if error.is::<crate::console_lifecycle::WakeTargetGone>() => {}
                Err(error) => {
                    return Err(error).context("binding retained OMP Console wake");
                }
            }
        }
        return cancel_missing_wake(&config).await;
    }

    let config = without_unwritten_resume(config);
    if let Some(provider_thread_id) = config.resume_provider_thread_id.as_deref() {
        crate::console_lifecycle::discard_retained_wakes("omp", provider_thread_id);
        if let Some(invocation) = crate::console_lifecycle::lookup("omp", provider_thread_id) {
            let mut attempts = 0_u8;
            loop {
                attempts += 1;
                let mut state = invocation.state();
                if state == InvocationState::Parked {
                    if invocation.reserve_for_user_input() {
                        match adopt_reserved_turn(&config, invocation.clone()).await {
                            Err(error)
                                if error.is::<crate::console_lifecycle::InvocationNotParked>()
                                    && attempts < 3 =>
                            {
                                // OMP started a run of its own under the send;
                                // re-check state and bind to it on the next pass.
                                continue;
                            }
                            result => return result,
                        }
                    }
                    // A drain close or a provider-started run won the race.
                    state = invocation.state();
                    if state == InvocationState::Parked || attempts >= 3 {
                        anyhow::bail!("parked OMP Console invocation is being closed; send again");
                    }
                }
                match state {
                    InvocationState::Parked => continue,
                    InvocationState::Closed => {
                        invocation.wait_stopped().await;
                        crate::console_lifecycle::unregister(&invocation.launch_id);
                        break;
                    }
                    InvocationState::Responding => {
                        if let Some(wake_id) = invocation.pending_wake_id() {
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
                                        && attempts < 3 =>
                                {
                                    continue;
                                }
                                Err(error) => {
                                    return Err(error).context(
                                        "binding OMP Console user input to wake response",
                                    );
                                }
                            }
                        }
                        if let Ok(run) = existing_run(&invocation, true) {
                            if omp_request_changes_applied_settings(&run, &config)? {
                                wait_until_omp_not_responding(
                                    &invocation,
                                    OMP_CONFIG_CHANGE_PARK_WAIT,
                                )
                                .await;
                                if invocation.state() != InvocationState::Responding && attempts < 3
                                {
                                    continue;
                                }
                                anyhow::bail!(
                                    "Cannot queue a follow-up with a different model or reasoning effort while OMP is still responding; wait for the turn to finish or stop it first."
                                );
                            }
                        }
                        return queue_responding_turn(&config, invocation).await;
                    }
                }
            }
        }
    }

    let session_root = match config.session_dir.clone() {
        Some(path) => path,
        None => crate::omp_session::session_dir_for_launch(&config.cwd, config.profile.as_deref())?,
    };
    let explicit_session_dir =
        crate::omp_session::session_dir_flag_required(config.session_dir.as_deref());
    let expected_provider_thread_id = config
        .resume_provider_thread_id
        .clone()
        .filter(|value| !value.trim().is_empty());
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "omp",
            &config.session_id,
            expected_provider_thread_id.as_deref(),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let exact_file = match (&config.resume_session_file, &expected_provider_thread_id) {
        (None, Some(native)) => {
            let id = native.clone();
            let file =
                tokio::task::spawn_blocking(move || crate::discovery::imported_omp_file(&id))
                    .await?;
            Some(file.context("Cannot find a unique OMP session file on this machine")?)
        }
        (path, _) => path.clone(),
    };
    let (session_dir, session_file) = if let Some(path) = exact_file {
        let expected = expected_provider_thread_id
            .as_deref()
            .context("OMP exact resume requires a native session id")?;
        crate::omp_session::verify_exact_session_file(
            &path,
            expected,
            Some(&config.cwd.display().to_string()),
        )?;
        let retained_dir = path
            .parent()
            .context("OMP exact resume file has no session directory")?;
        anyhow::ensure!(
            retained_dir.is_absolute(),
            "OMP exact resume requires an absolute session directory"
        );
        crate::omp_session::ensure_session_dir_is_disjoint_from_pi(&config.cwd, retained_dir)?;
        (retained_dir.to_path_buf(), Some(path))
    } else {
        anyhow::ensure!(
            expected_provider_thread_id.is_none(),
            "OMP native resume id has no exact session file"
        );
        crate::omp_session::ensure_session_dir_is_disjoint_from_pi(&config.cwd, &session_root)?;
        std::fs::create_dir_all(&session_root)?;
        set_private_dir(&session_root)?;
        (session_root, None)
    };
    let source_anchor_id = session_file.as_deref().and_then(last_assistant_record_id);
    let local_db_path = config
        .local_db_path
        .clone()
        .or_else(|| crate::config::get_agent_db_path().ok());
    let registry = crate::turn_claims::default_registry()?;
    // No live invocation holds this native session (those joined above), but a
    // provider this managed session started for it can still run: a turn a
    // restarted Machine Agent follows from its claim, or one whose stop was
    // never verified. OMP moves a second process on the session to a forked
    // file, so none is started. The session's lease belongs to the OMP process
    // itself, so only each claim's recorded leader is asked for; a surviving
    // descendant holds nothing and is recovery's to stop. A leader that cannot
    // be shown to have exited is not assumed gone, except one recorded under
    // another boot than this one: no process outlives a reboot.
    if let Some(provider_thread_id) = expected_provider_thread_id.as_deref() {
        let inventory = crate::process_identity::try_collect_process_facts_by_pid();
        let boot_id = crate::heartbeat::machine_boot_id();
        for claim in registry.list_all_shared()?.iter().filter(|claim| {
            claim.adapter.as_deref() == Some(OMP_PRINT_ADAPTER)
                && claim.session_id == config.session_id
                && claim.provider_thread_id.as_deref() == Some(provider_thread_id)
                && claim.pid.is_some()
                && !matches!(
                    (claim.boot_id.as_deref(), boot_id.as_deref()),
                    (Some(recorded), Some(current)) if recorded != current
                )
        }) {
            let leader = crate::turn_claims::TurnClaim {
                owned_processes: Vec::new(),
                ..crate::turn_claims::TurnClaim::clone(claim)
            };
            match crate::console_adapter::claim_liveness(&leader, inventory.as_ref()) {
                ClaimLiveness::Gone => {}
                ClaimLiveness::Live => anyhow::bail!(
                    "the OMP process of an earlier turn in this session (run {}) is still running",
                    claim.run_id
                ),
                ClaimLiveness::Unknown => anyhow::bail!(
                    "could not confirm that the OMP process of an earlier turn in this session \
                     (run {}) has exited, so a second one was not started",
                    claim.run_id
                ),
            }
        }
    }
    // A cold resume already has an exact retained path to reserve. A fresh
    // session has no path until OMP creates its native source, so its turn
    // claim holds this private directory Pending before the child can start.
    if let Some(session_file) = session_file.as_deref() {
        crate::managed_source_claim::reserve(
            &config.session_id,
            "omp",
            session_file,
            &config.cwd,
            None,
            None,
        )
        .with_context(|| format!("claiming the OMP console source {}", session_file.display()))?;
    }

    let launch_id = Uuid::new_v4().to_string();
    let run_dir = crate::config::get_agent_dir()?
        .join("omp-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let stdout_path = run_dir.join("stdout.log");
    let stderr_path = run_dir.join("stderr.log");
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;
    let runtime_events_outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
    let config_overlay = crate::omp_session::write_launch_config_overlay(
        &run_dir,
        crate::omp_session::CONSOLE_LAUNCH_CONFIG_OVERLAY,
    )?;
    // `omp --help` runs off the async workers: a slow host must not stall them.
    let no_ui = {
        let omp_bin = config.omp_bin.clone();
        tokio::task::spawn_blocking(move || omp_supports_no_ui(&omp_bin))
            .await
            .unwrap_or(true)
    };
    let (initial_model, initial_effort) =
        requested_omp_model_and_effort(config.model.as_deref(), config.effort.as_deref())?;
    // Cold `--resume` on stock OMP restores the session file's last model and
    // thinking level when flags are omitted. When resuming with Default
    // (`None`), explicitly pass OMP's configured defaults from `config.yml`
    // whenever configured so the resumed turn resets cleanly, while keeping
    // `initial_settings` as `Known(None)` (not `Unknown`) so ordinary Default
    // follow-ups on a config without a `:effort` suffix are never treated as
    // an active explicit override.
    let (mut launch_model, mut launch_effort) = (initial_model.clone(), initial_effort.clone());
    let initial_settings = AppliedSettings::initial(initial_model.clone(), initial_effort.clone());
    if session_file.is_some() && (launch_model.is_none() || launch_effort.is_none()) {
        let (default_model, default_effort) = crate::provider_models::configured_default("omp");
        if launch_model.is_none() {
            launch_model = default_model;
        }
        if launch_effort.is_none() {
            launch_effort = default_effort;
        }
    }
    let _ = initial_settings.save(&run_dir);
    let mut args = build_omp_args(
        launch_model.as_deref(),
        launch_effort.as_deref(),
        config.profile.as_deref(),
        explicit_session_dir.then_some(session_dir.as_path()),
        session_file.as_deref(),
        Some(config_overlay.as_path()),
        no_ui,
    );
    let note = crate::session_note::write_omp_extension(&run_dir)?;
    args.extend(["-e".to_string(), note.to_string_lossy().into_owned()]);
    // RPC stdin: see `console_rpc`. The prompt and a later steer are written
    // there; stdout still goes to the file the monitors tail.
    let rpc_stdin = run_dir.join(crate::console_rpc::RPC_STDIN);
    crate::console_rpc::create_fifo(&rpc_stdin)?;
    let rpc_stdin_c = std::ffi::CString::new(rpc_stdin.as_os_str().as_bytes())?;
    let argv = std::iter::once(config.omp_bin.clone())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();

    crate::console_sink::post_console_turn_start(
        &OMP_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.omp_bin);
    command
        .args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    ManagedIdentity::new(ManagedProvider::Omp).apply(&mut command, &[]);
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, move || {
        // SAFETY: runs in the forked child before exec; open/dup2/close only.
        unsafe { crate::console_rpc::adopt_fifo_as_stdin(&rpc_stdin_c) }
    });
    if session_file.is_none() {
        if let Err(error) = registry.set_pending_omp_session_dir(&config.run_id, &session_dir) {
            let _ = registry.mark_failed(&config.run_id, &error.to_string());
            return Err(error);
        }
    }
    // Claim the monitor lease BEFORE spawn so a periodic recovery pass can
    // never race between `mark_spawned_invocation` and `deliver_omp_turn` and
    // treat this live start as an undelivered orphan.
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = registry.mark_failed(&config.run_id, &error.to_string());
            return Err(error).with_context(|| format!("spawning `{}` --mode rpc", config.omp_bin));
        }
    };
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let error = anyhow::anyhow!("omp --mode rpc returned no pid");
            let _ = registry.mark_failed(&config.run_id, &error.to_string());
            return Err(error);
        }
    };
    let process_group_id = match i32::try_from(pid) {
        Ok(process_group_id) => process_group_id,
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = registry.mark_failed(&config.run_id, &error.to_string());
            return Err(error).context("OMP pid exceeds process-group range");
        }
    };
    let result = json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "omp",
        "transport": OMP_PRINT_ADAPTER,
        "provider_thread_id": expected_provider_thread_id,
        "source_anchor_id": source_anchor_id,
        "launch_id": launch_id,
        "pid": pid,
        "process_group_id": process_group_id,
        "stdout_path": stdout_path,
        "stderr_path": stderr_path,
        "session_dir": session_dir,
        "session_file": session_file.as_ref().map(|path| path.display().to_string()),
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": argv,
        "prompt_delivered": false,
    });
    if let Err(error) = conversation_lock
        .publish_owner(&config.run_id, pid)
        .and_then(|_| {
            registry.mark_spawned_invocation(
                &config.run_id,
                pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                OMP_PRINT_ADAPTER,
                &launch_id,
                expected_provider_thread_id.as_deref(),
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
        let _ = registry.mark_failed(&config.run_id, &error.to_string());
        return Err(error).context("persisting OMP Console spawn identity");
    }
    refresh_owned_processes(&config.run_id);

    let sink = OmpPrintSink {
        run: ConsoleRun {
            provider: &OMP_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.clone(),
            process_group_id: Some(process_group_id),
            machine_name: config.machine_name.clone(),
            local_db_path,
            runtime_events_outbox_dir,
        },
        stdout_path: stdout_path.clone(),
        session_dir: session_dir.clone(),
        session_file: session_file.clone().unwrap_or_default(),
        provider_thread_id: expected_provider_thread_id.clone(),
        source_anchor_id: source_anchor_id.clone(),
        binding_emitted: false,
    };
    // The turn is acknowledged here, at spawn. The claim already names the
    // process, so Stop reaches it from this moment. Delivery continues in the
    // background and waits only on signals: OMP's `ready` frame, its replies,
    // its exit, or Stop (which ends the process). No clock decides that OMP
    // is broken; a start slowed by a sick host is slow, not failed, and the
    // user can see it running and stop it. A failure before the prompt is in
    // reaches hosted as this run's terminal event with OMP's own reason.
    let acknowledged = OmpPrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: expected_provider_thread_id.clone(),
        launch_id: launch_id.clone(),
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        session_dir: session_dir.to_string_lossy().to_string(),
        session_file: session_file
            .as_deref()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default(),
        argv: argv.clone(),
        prompt_delivered: false,
    };
    // From here the session's owner ends with this run's terminal event, so a
    // turn sent after Stop waits for the release instead of failing as busy.
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let delivery = tokio::spawn(deliver_omp_turn(OmpDelivery {
        config,
        monitor,
        child,
        sink,
        conversation_lock,
        rpc_stdin,
        stdout_path,
        stderr_path,
        session_file,
        expected_provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        argv,
    }));
    #[cfg(test)]
    track_test_delivery(acknowledged.run_id.clone(), delivery);
    #[cfg(not(test))]
    drop(delivery);
    Ok(acknowledged)
}

/// What an acknowledged OMP turn needs to finish delivering its prompt.
struct OmpDelivery {
    config: OmpPrintRunConfig,
    monitor: crate::turn_claims::MonitorLease,
    child: Child,
    sink: OmpPrintSink,
    conversation_lock: crate::conversation_lock::ConversationLock,
    rpc_stdin: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    /// The retained native file of an exact resume; `None` for a fresh session.
    session_file: Option<PathBuf>,
    expected_provider_thread_id: Option<String>,
    launch_id: String,
    pid: u32,
    process_group_id: i32,
    argv: Vec<String>,
}

/// End a run whose prompt OMP never took. A Stop the user pressed (the
/// interrupt marks the claim first) ends it as cancelled.
/// Anything else is a launch failure: the message never reached the
/// transcript, so hosted shows it as not delivered, with Retry.
async fn launch_failed(sink: &OmpPrintSink, error: anyhow::Error) -> Result<OmpPrintRunSummary> {
    let stopped = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(&sink.run_id))
        .is_ok_and(|claim| claim.cancel_requested_at.is_some());
    if stopped {
        sink.post_terminal_with_lifecycle(
            "run_cancelled",
            None,
            Some("Stopped before OMP took the message".to_string()),
            None,
            None,
            None,
        )
        .await;
    } else {
        sink.post_terminal_with_lifecycle(
            "run_failed",
            None,
            Some(format!("{error:#}")),
            None,
            None,
            Some(LAUNCH_FAILED_REASON),
        )
        .await;
    }
    Err(error)
}

#[cfg(test)]
static TEST_DELIVERIES: std::sync::LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<String, tokio::task::JoinHandle<Result<OmpPrintRunSummary>>>,
    >,
> = std::sync::LazyLock::new(Default::default);

#[cfg(test)]
fn track_test_delivery(
    run_id: String,
    delivery: tokio::task::JoinHandle<Result<OmpPrintRunSummary>>,
) {
    TEST_DELIVERIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(run_id, delivery);
}

/// Await the delivery an acknowledged turn started, for tests that need the
/// prompt in OMP's hands. A turn that joined a live invocation has none.
#[cfg(test)]
pub(crate) async fn delivered(acknowledged: OmpPrintRunSummary) -> Result<OmpPrintRunSummary> {
    let delivery = TEST_DELIVERIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&acknowledged.run_id);
    match delivery {
        Some(delivery) => delivery.await.expect("OMP delivery task panicked"),
        None => Ok(acknowledged),
    }
}

/// `terminal_reason` for a run whose provider never took its prompt.
const LAUNCH_FAILED_REASON: &str = "provider_launch_failed";

/// `progress_kind` of the event that says the provider took the run's prompt.
pub const PROMPT_DELIVERED_PROGRESS: &str = "prompt_delivered";

/// What OMP said about itself once it was ready for the prompt.
struct OmpReady {
    provider_thread_id: String,
    session_file: PathBuf,
    async_work_placeholder: bool,
}

/// Wait for OMP to say `ready`, confirm its identity, and bind its native
/// source. Each step ends on OMP's own frame or its exit; Stop ends the
/// process, which ends the step.
#[allow(clippy::too_many_arguments)]
async fn prepare_omp_delivery(
    config: &OmpPrintRunConfig,
    child: &mut Child,
    sink: &mut OmpPrintSink,
    rpc_stdin: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
    retained_file: Option<&Path>,
    expected_provider_thread_id: Option<&str>,
    pid: u32,
    fresh_source_reserved: &mut bool,
) -> Result<OmpReady> {
    // Nothing is written until OMP says `ready`: see `console_rpc::ready_frame`.
    let ready = match wait_for_rpc_ready(child, stdout_path).await {
        Ok(ready) => ready,
        Err(error) => {
            // The user reads only this message, so it carries OMP's own reason: a
            // bare "OMP exited" hid 18.7's empty-resume refusal on 2026-10-07.
            let reason = stderr_tail(stderr_path)
                .as_deref()
                .and_then(provider_error_line)
                .map(|line| format!(": {line}"))
                .unwrap_or_default();
            anyhow::bail!("{error}{reason}");
        }
    };
    if ready.supports_protocol(crate::console_rpc::OMP_RPC_PROTOCOL_V2) {
        negotiate_omp_rpc_v2(child, rpc_stdin, stdout_path, stderr_path)
            .await
            .context("negotiating OMP RPC protocol v2")?;
        request_message_deltas(rpc_stdin)
            .await
            .context("asking OMP for message deltas")?;
    }
    let identity_start = std::fs::metadata(stdout_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    crate::console_rpc::write_command_until_taken(
        rpc_stdin,
        &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "get_state"}),
    )
    .await
    .context("requesting OMP Console identity")?;
    let state = wait_for_rpc_response(
        child,
        stdout_path,
        stderr_path,
        identity_start,
        crate::console_rpc::RPC_IDENTITY_ID,
    )
    .await
    .context("waiting for OMP Console identity")?;
    let provider_thread_id = state
        .pointer("/data/sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .context("OMP get_state reported no sessionId")?;
    // Only capture `initial_default_*` from a fresh session's `get_state`: a
    // cold `--resume` reports the resumed session's last override, not the
    // machine's default.
    if expected_provider_thread_id.is_none() {
        if let Some(run_dir) = stdout_path.parent() {
            record_omp_initial_defaults_from_state(run_dir, &state);
        }
    }
    if let Some(expected) = expected_provider_thread_id {
        anyhow::ensure!(
            expected == provider_thread_id,
            "OMP RPC session id {provider_thread_id} does not match the exact resume identity"
        );
    }
    let session_file = (|| -> Result<PathBuf> {
        let reported = state
            .pointer("/data/sessionFile")
            .and_then(Value::as_str)
            .filter(|path| !path.trim().is_empty())
            .context("OMP get_state reported no sessionFile")?;
        let reported = PathBuf::from(reported);
        if let Some(retained) = retained_file {
            anyhow::ensure!(
                crate::storage_v2_shipper::stable_source_path(&reported)
                    == crate::storage_v2_shipper::stable_source_path(retained),
                "OMP RPC source does not match the exact resume source"
            );
        } else {
            anyhow::ensure!(
                crate::omp_session::session_file_path_in_session_dir(&sink.session_dir, &reported),
                "OMP RPC source is outside its launch session root"
            );
        }
        Ok(reported)
    })()
    .context("reserving the reported OMP native source")?;
    if expected_provider_thread_id.is_none() {
        crate::managed_source_claim::reserve(
            &config.session_id,
            "omp",
            &session_file,
            &config.cwd,
            Some(pid),
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
        )
        .context("claiming the fresh OMP native source")?;
        *fresh_source_reserved = true;
        sink.source_anchor_id = last_assistant_record_id(&session_file);
    }
    if let Some(parent) = session_file.parent() {
        sink.session_dir = parent.to_path_buf();
    }
    sink.session_file = session_file.clone();
    sink.provider_thread_id = Some(provider_thread_id.clone());
    // `get_state` reports the exact native identity before a fresh session's
    // JSONL is materialized. Reserve it now; the monitor verifies the provider
    // header and emits the archive binding once the first prompt creates it.
    crate::turn_claims::default_registry()?
        .set_pending_omp_source(&config.run_id, &provider_thread_id, &session_file)
        .context("recording OMP Console pending source identity")?;
    sink.ensure_transcript_binding()
        .await
        .context("validating the OMP native source before prompt delivery")?;
    Ok(OmpReady {
        provider_thread_id,
        session_file,
        async_work_placeholder: state
            .pointer("/data/hasPendingAsyncWork")
            .and_then(Value::as_bool)
            == Some(true),
    })
}

/// End a delivery before OMP had the prompt: stop its process group, give
/// back a source this delivery reserved, and post the run's terminal event.
/// No claim is marked failed first: a failed claim with no terminal event is
/// one recovery never settles, and hosted would wait on it forever.
async fn abandon_delivery(
    child: &mut Child,
    sink: &OmpPrintSink,
    conversation_lock: &mut crate::conversation_lock::ConversationLock,
    fresh_source_reserved: bool,
    error: anyhow::Error,
) -> Result<OmpPrintRunSummary> {
    if !cleanup_owned_child(child, &sink.run_id).await {
        conversation_lock.handoff_for_restart();
    }
    if fresh_source_reserved {
        let _ = crate::managed_source_claim::release(&sink.session_id);
    }
    launch_failed(sink, error).await
}

async fn deliver_omp_turn(delivery: OmpDelivery) -> Result<OmpPrintRunSummary> {
    let OmpDelivery {
        config,
        monitor,
        mut child,
        mut sink,
        mut conversation_lock,
        rpc_stdin,
        stdout_path,
        stderr_path,
        session_file: retained_file,
        expected_provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        argv,
    } = delivery;
    let mut fresh_source_reserved = false;
    let ready = match prepare_omp_delivery(
        &config,
        &mut child,
        &mut sink,
        &rpc_stdin,
        &stdout_path,
        &stderr_path,
        retained_file.as_deref(),
        expected_provider_thread_id.as_deref(),
        pid,
        &mut fresh_source_reserved,
    )
    .await
    {
        Ok(ready) => ready,
        Err(error) => {
            return abandon_delivery(
                &mut child,
                &sink,
                &mut conversation_lock,
                fresh_source_reserved,
                error,
            )
            .await;
        }
    };
    if let Err(error) = conversation_lock.bind_native(&ready.provider_thread_id) {
        return abandon_delivery(
            &mut child,
            &sink,
            &mut conversation_lock,
            fresh_source_reserved,
            error,
        )
        .await;
    }
    let registry = match crate::turn_claims::default_registry().and_then(|registry| {
        registry.record_invocation_turn(&config.run_id, "user", false)?;
        Ok(registry)
    }) {
        Ok(registry) => registry,
        Err(error) => {
            return abandon_delivery(
                &mut child,
                &sink,
                &mut conversation_lock,
                fresh_source_reserved,
                error.context("recording OMP Console turn origin"),
            )
            .await;
        }
    };
    let input = Arc::new(crate::console_rpc::ConsoleRpcInput::new(rpc_stdin.clone()));
    let binding = turn_binding(&config, TurnOrigin::User);
    let invocation = Arc::new(ConsoleInvocation::new(
        "omp",
        ready.provider_thread_id.clone(),
        launch_id.clone(),
        pid,
        process_group_id,
        binding,
        input,
    ));
    // OMP answers an `async-result` with a run it starts by itself.
    invocation.set_self_starting(crate::console_lifecycle::SelfStart::ForPendingWork);
    if ready.async_work_placeholder {
        invocation.replace_pending(vec![async_work_placeholder_item()], vec![]);
    }
    if let Err(error) = crate::console_lifecycle::register(invocation.clone()) {
        return abandon_delivery(
            &mut child,
            &sink,
            &mut conversation_lock,
            fresh_source_reserved,
            error,
        )
        .await;
    }
    // Not "thinking" yet: the monitor says so when OMP acknowledges the
    // prompt. Persist `WriteIntended` BEFORE writing the first byte so a crash
    // between write and ack can never look provably unsent.
    let command = match crate::console_rpc::prompt_command(&config.prompt, &config.image_paths) {
        Ok(command) => command,
        Err(error) => {
            invocation.close_input().await.ok();
            invocation.process_exited();
            crate::console_lifecycle::unregister(&launch_id);
            return abandon_delivery(
                &mut child,
                &sink,
                &mut conversation_lock,
                fresh_source_reserved,
                error.context("building the OMP prompt command"),
            )
            .await;
        }
    };
    if let Err(error) = registry.record_prompt_write_intended(&config.run_id) {
        invocation.close_input().await.ok();
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        return abandon_delivery(
            &mut child,
            &sink,
            &mut conversation_lock,
            fresh_source_reserved,
            error.context("persisting OMP pre-write delivery fence"),
        )
        .await;
    }
    if let Err(error) = crate::console_rpc::write_command_until_taken(&rpc_stdin, &command).await {
        invocation.close_input().await.ok();
        invocation.process_exited();
        crate::console_lifecycle::unregister(&launch_id);
        return abandon_delivery(
            &mut child,
            &sink,
            &mut conversation_lock,
            fresh_source_reserved,
            error.context("writing the prompt to OMP"),
        )
        .await;
    }
    let monitor_stderr_path = stderr_path.clone();
    let monitored_invocation = invocation.clone();
    #[cfg(test)]
    let test_monitor_launch_id = launch_id.clone();
    invocation.hold_conversation_lock(conversation_lock);
    let async_work_placeholder = ready.async_work_placeholder;
    let monitor_task = tokio::spawn(async move {
        monitor_omp_print(
            &mut child,
            &monitor_stderr_path,
            sink,
            monitored_invocation,
            async_work_placeholder,
        )
        .await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(test_monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(OmpPrintRunSummary {
        session_id: config.session_id,
        thread_id: config.thread_id,
        run_id: config.run_id,
        provider_thread_id: Some(ready.provider_thread_id),
        launch_id,
        pid: Some(pid),
        process_group_id: Some(process_group_id),
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        session_dir: ready
            .session_file
            .parent()
            .map(|dir| dir.to_string_lossy().to_string())
            .unwrap_or_default(),
        session_file: ready.session_file.to_string_lossy().to_string(),
        argv,
        prompt_delivered: true,
    })
}

/// The line of a provider's stderr that names its failure: the last one that
/// starts with "error", else the last substantive line (skipping stack frames,
/// numbered source excerpts, and trailing CLI usage hints like "Run `omp models`").
fn provider_error_line(tail: &str) -> Option<String> {
    let is_cli_hint = |line: &str| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("run `")
            || lower.starts_with("try `")
            || lower.starts_with("usage:")
            || lower.starts_with("hint:")
            // OMP's startup notice: `logs: <path> · re-run with PI_DEBUG_STARTUP=1`.
            || lower.starts_with("logs:")
    };
    let lines: Vec<&str> = tail
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("at ")
                && line
                    .split_once(" | ")
                    .is_none_or(|(gutter, _)| !gutter.trim().chars().all(|c| c.is_ascii_digit()))
        })
        .collect();
    lines
        .iter()
        .rev()
        .find(|line| line.to_ascii_lowercase().starts_with("error"))
        .or_else(|| lines.iter().rev().find(|line| !is_cli_hint(line)))
        .or_else(|| lines.last())
        .map(|line| line.chars().take(500).collect())
}

/// Wait for OMP's `ready` frame (see `console_rpc::ready_frame`). Only
/// two things end the wait: the frame, or the process exiting (on its own, or
/// because the user pressed Stop). There is no deadline: a start slowed by a
/// stalled host is still a start, and the turn shows as running meanwhile.
async fn wait_for_rpc_ready(
    child: &mut Child,
    stdout_path: &Path,
) -> Result<crate::console_rpc::RpcReadyFrame> {
    loop {
        if let Some(ready) = crate::console_rpc::ready_frame(stdout_path) {
            return Ok(ready);
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!("OMP exited ({status}) before it was ready");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// OMP protocol v2 chunks frames above its 1 MiB v1 limit instead of eliding
/// their content. Only versions that advertise v2 are asked to switch.
async fn negotiate_omp_rpc_v2(
    child: &mut Child,
    rpc_stdin: &Path,
    stdout_path: &Path,
    stderr_path: &Path,
) -> Result<()> {
    let start = std::fs::metadata(stdout_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    crate::console_rpc::write_command_until_taken(
        rpc_stdin,
        &json!({
            "id": crate::console_rpc::RPC_PROTOCOL_ID,
            "type": "negotiate_protocol",
            "protocolVersion": crate::console_rpc::OMP_RPC_PROTOCOL_V2,
        }),
    )
    .await
    .context("writing OMP RPC protocol negotiation")?;
    let response = wait_for_rpc_response(
        child,
        stdout_path,
        stderr_path,
        start,
        crate::console_rpc::RPC_PROTOCOL_ID,
    )
    .await
    .context("waiting for OMP RPC protocol negotiation")?;
    anyhow::ensure!(
        response.get("command").and_then(Value::as_str) == Some("negotiate_protocol")
            && response
                .pointer("/data/protocolVersion")
                .and_then(Value::as_u64)
                == Some(crate::console_rpc::OMP_RPC_PROTOCOL_V2),
        "OMP RPC did not confirm protocol v2"
    );
    Ok(())
}

/// Ask OMP to stream what changed in a reply, not the whole reply each time.
///
/// By default every `message_update` restates the message so far, so a turn's
/// stdout grows with the square of its length: on 2026-12-28 one 25-minute turn
/// wrote 672 MB, 611 MB of it restated messages. `ReplyText` and
/// `ThinkingTracker` read deltas, and `message_end` still carries the message.
///
/// The answer is not awaited. OMP takes commands in order, so this holds before
/// the prompt runs, and a version that does not know it answers with an error
/// that nothing reads and keeps restating.
async fn request_message_deltas(rpc_stdin: &Path) -> Result<()> {
    crate::console_rpc::write_command_until_taken(
        rpc_stdin,
        &json!({
            "id": crate::console_rpc::RPC_EVENT_FILTER_ID,
            "type": "set_event_filter",
            "events": null,
            "messageUpdates": "delta",
        }),
    )
    .await
}

fn turn_binding(config: &OmpPrintRunConfig, origin: TurnOrigin) -> TurnBinding {
    TurnBinding {
        run_id: config.run_id.clone(),
        turn_id: config.turn_id.clone(),
        client_request_id: config.client_request_id.clone(),
        origin,
    }
}

fn async_work_placeholder_item() -> PendingItem {
    PendingItem {
        id: OMP_ASYNC_WORK_PLACEHOLDER_ID.to_string(),
        kind: "other".to_string(),
        status: "running".to_string(),
        description: Some("OMP reports pending asynchronous work".to_string()),
        ..Default::default()
    }
}
fn should_replace_async_placeholder(
    state: InvocationState,
    placeholder_pending: bool,
    updates: &[(PendingItem, bool)],
) -> bool {
    placeholder_pending
        && updates
            .iter()
            .any(|(item, _)| item.id != OMP_ASYNC_WORK_PLACEHOLDER_ID)
        && !(state == InvocationState::Parked && updates.iter().all(|(_, pending)| !pending))
}

/// Wait for OMP's reply to RPC command `id`, or for the process to exit. OMP
/// answers a command as soon as it reads it, so no deadline is needed.
async fn wait_for_rpc_response(
    child: &mut Child,
    stdout_path: &Path,
    stderr_path: &Path,
    start: u64,
    id: &str,
) -> Result<Value> {
    loop {
        if let Some(response) = crate::console_rpc::find_response(stdout_path, start, id) {
            anyhow::ensure!(
                response.get("success").and_then(Value::as_bool) == Some(true),
                "OMP RPC command {id} failed: {}",
                response
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error")
            );
            return Ok(response);
        }
        if let Some(status) = child.try_wait()? {
            anyhow::bail!(
                "OMP exited ({status}) before RPC command {id} returned{}",
                stderr_tail(stderr_path)
                    .map(|tail| format!("; omp stderr: {tail}"))
                    .unwrap_or_default()
            );
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

struct OmpExistingRun {
    pid: u32,
    process_group_id: i32,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    session_dir: PathBuf,
    session_file: PathBuf,
    source_anchor_id: Option<String>,
    argv: Vec<String>,
}

fn existing_run(
    invocation: &ConsoleInvocation,
    capture_source_anchor: bool,
) -> Result<OmpExistingRun> {
    let previous =
        crate::turn_claims::default_registry()?.read(&invocation.latest_turn().run_id)?;
    let result = previous
        .result
        .as_ref()
        .context("parked OMP invocation has no launch record")?;
    let stdout_path = previous
        .stdout_path
        .as_deref()
        .context("parked OMP invocation has no stdout path")?;
    let stderr_path = previous
        .stderr_path
        .as_deref()
        .context("parked OMP invocation has no stderr path")?;
    let session_file = result
        .get("session_file")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .context("parked OMP invocation has no exact session file")?;
    let session_dir = result
        .get("session_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .context("parked OMP invocation has no session directory")?;
    // Wake bindings can run after OMP has already persisted the wake reply, so
    // capturing the file tail there would anchor on the wake turn's own output.
    let source_anchor_id = capture_source_anchor
        .then(|| last_assistant_record_id(&session_file))
        .flatten();
    let argv = result
        .get("argv")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    let (pid, process_group_id) = invocation.process_identity();
    Ok(OmpExistingRun {
        pid,
        process_group_id,
        stdout_path: PathBuf::from(stdout_path),
        stderr_path: PathBuf::from(stderr_path),
        session_dir,
        session_file,
        source_anchor_id,
        argv,
    })
}

fn invocation_spawn_result(
    config: &OmpPrintRunConfig,
    invocation: &ConsoleInvocation,
    run: &OmpExistingRun,
) -> Value {
    json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "omp",
        "transport": OMP_PRINT_ADAPTER,
        "provider_thread_id": invocation.provider_thread_id,
        "source_anchor_id": run.source_anchor_id,
        "launch_id": invocation.launch_id,
        "pid": run.pid,
        "process_group_id": run.process_group_id,
        "stdout_path": run.stdout_path,
        "stderr_path": run.stderr_path,
        "session_dir": run.session_dir,
        "session_file": run.session_file,
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": run.argv,
    })
}

fn sink_for_existing_run(
    config: &OmpPrintRunConfig,
    invocation: &ConsoleInvocation,
    run: &OmpExistingRun,
) -> Result<OmpPrintSink> {
    Ok(OmpPrintSink {
        run: ConsoleRun {
            provider: &OMP_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: invocation.launch_id.clone(),
            process_group_id: Some(run.process_group_id),
            machine_name: config.machine_name.clone(),
            local_db_path: config
                .local_db_path
                .clone()
                .or_else(|| crate::config::get_agent_db_path().ok()),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        stdout_path: run.stdout_path.clone(),
        session_dir: run.session_dir.clone(),
        session_file: run.session_file.clone(),
        provider_thread_id: Some(invocation.provider_thread_id.clone()),
        source_anchor_id: run.source_anchor_id.clone(),
        binding_emitted: true,
    })
}
/// A fresh launch acknowledged at spawn that OMP has not yet acknowledged.
fn start_unacknowledged(claim: &crate::turn_claims::TurnClaim) -> bool {
    claim.prompt_fence != crate::turn_claims::PromptFence::Accepted
        && claim
            .result
            .as_ref()
            .and_then(|result| result.get("prompt_delivered"))
            .and_then(Value::as_bool)
            == Some(false)
}

/// A fresh launch acknowledged at spawn whose prompt never reached OMP: the
/// Machine Agent stopped before recording `WriteIntended` (`Unsent`), and OMP's
/// stdout holds no acknowledgement either. Hosted already counts the turn as
/// started, so only its terminal event can end it.
fn start_never_delivered(claim: &crate::turn_claims::TurnClaim) -> bool {
    if claim.state != "spawned"
        || claim.prompt_fence != crate::turn_claims::PromptFence::Unsent
        || !start_unacknowledged(claim)
    {
        return false;
    }
    let Some(stdout_path) = claim.stdout_path.as_deref() else {
        return true;
    };
    let projection = replay_projection(
        Path::new(stdout_path),
        u64::MAX,
        claim.provider_thread_id.as_deref(),
    );
    !projection.prompt_acknowledged && !projection.rpc_rejected
}

/// Stop the process of a start whose prompt never reached OMP and post the
/// run's terminal event: not delivered, or cancelled when Stop was pressed.
/// False, with the claim left as it was for the next Machine Agent start,
/// when the process cannot be shown stopped.
async fn settle_undelivered_start(
    claim: &crate::turn_claims::TurnClaim,
    inventory: Option<&std::collections::HashMap<u32, crate::process_identity::ProcessFact>>,
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> bool {
    match crate::console_adapter::claim_liveness(claim, inventory) {
        ClaimLiveness::Unknown => {
            tracing::warn!(run_id = %claim.run_id, "Process inventory unavailable; leaving an undelivered OMP start untouched");
            return false;
        }
        ClaimLiveness::Live => {
            if !cleanup_recovered_process_group(&claim.run_id, claim, claim.process_group_id).await
            {
                tracing::warn!(run_id = %claim.run_id, "Could not stop the OMP process of an undelivered start");
                return false;
            }
        }
        ClaimLiveness::Gone => {}
    }
    // A start that never reached `get_state` has no native file yet, and its
    // terminal event names none.
    let mut claim = claim.clone();
    claim.source_path.get_or_insert_with(String::new);
    let sink = match sink_for_claim(&claim, machine_name, local_db_path, false) {
        Ok(sink) => sink,
        Err(error) => {
            tracing::warn!(%error, run_id = %claim.run_id, "Cannot settle an undelivered OMP start");
            return false;
        }
    };
    let _ = launch_failed(
        &sink,
        anyhow::anyhow!("the Machine Agent restarted before OMP took the message"),
    )
    .await;
    true
}

fn sink_for_claim(
    claim: &crate::turn_claims::TurnClaim,
    machine_name: &str,
    local_db_path: Option<PathBuf>,
    binding_emitted: bool,
) -> Result<OmpPrintSink> {
    let result = claim
        .result
        .as_ref()
        .context("OMP Console claim has no launch record")?;
    let stdout_path = claim
        .stdout_path
        .as_deref()
        .map(PathBuf::from)
        .context("OMP Console claim has no stdout path")?;
    let session_file = result
        .get("session_file")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| claim.source_path.as_deref().map(PathBuf::from))
        .context("OMP Console claim has no exact session file")?;
    let session_dir = result
        .get("session_dir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .or_else(|| session_file.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let provider_thread_id = claim.provider_thread_id.clone().or_else(|| {
        crate::omp_session::read_session_header(&session_file)
            .ok()
            .map(|header| header.native_id)
    });
    Ok(OmpPrintSink {
        run: ConsoleRun {
            provider: &OMP_CONSOLE,
            session_id: claim.session_id.clone(),
            thread_id: claim.thread_id.clone(),
            turn_id: claim.turn_id.clone(),
            run_id: claim.run_id.clone(),
            client_request_id: claim.client_request_id.clone(),
            launch_id: claim.launch_id.clone().unwrap_or_default(),
            process_group_id: claim.process_group_id,
            machine_name: result
                .get("machine_name")
                .and_then(Value::as_str)
                .unwrap_or(machine_name)
                .to_string(),
            local_db_path: local_db_path.or_else(|| crate::config::get_agent_db_path().ok()),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        stdout_path,
        session_dir,
        session_file,
        provider_thread_id,
        source_anchor_id: result
            .get("source_anchor_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        binding_emitted,
    })
}

fn existing_summary(
    config: &OmpPrintRunConfig,
    invocation: &ConsoleInvocation,
    run: &OmpExistingRun,
    process_active: bool,
) -> OmpPrintRunSummary {
    OmpPrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: Some(invocation.provider_thread_id.clone()),
        launch_id: invocation.launch_id.clone(),
        pid: process_active.then_some(run.pid),
        process_group_id: process_active.then_some(run.process_group_id),
        stdout_path: run.stdout_path.to_string_lossy().into_owned(),
        stderr_path: run.stderr_path.to_string_lossy().into_owned(),
        session_dir: run.session_dir.to_string_lossy().into_owned(),
        session_file: run.session_file.to_string_lossy().into_owned(),
        argv: run.argv.clone(),
        prompt_delivered: true,
    }
}

fn hold_turn_monitor(run_id: &str, invocation: Arc<ConsoleInvocation>) {
    let monitor = crate::turn_claims::register_monitor(run_id);
    tokio::spawn(async move {
        while invocation.state() != InvocationState::Closed {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(monitor);
    });
}

fn persist_rebound_claim(
    claims: &crate::turn_claims::TurnClaimRegistry,
    config: &OmpPrintRunConfig,
    invocation: &ConsoleInvocation,
    run: &OmpExistingRun,
    origin: &TurnOrigin,
) -> Result<()> {
    claims.mark_spawned_invocation(
        &config.run_id,
        run.pid,
        run.process_group_id,
        crate::turn_claims::process_start_time_for_pid(Some(run.pid)),
        OMP_PRINT_ADAPTER,
        &invocation.launch_id,
        Some(&invocation.provider_thread_id),
        &run.stdout_path.to_string_lossy(),
        &run.stderr_path.to_string_lossy(),
        invocation_spawn_result(config, invocation, run),
    )?;
    claims.record_invocation_turn(&config.run_id, origin.as_str(), true)?;
    claims.mark_provider_binding(
        &config.run_id,
        &invocation.provider_thread_id,
        Some(&run.session_file.to_string_lossy()),
    )?;
    Ok(())
}

async fn queue_responding_turn(
    config: &OmpPrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<OmpPrintRunSummary> {
    let run = existing_run(&invocation, true)?;
    let claims = crate::turn_claims::default_registry()?;
    let sink = sink_for_existing_run(config, &invocation, &run)?;
    claims.record_invocation_turn(&config.run_id, "user", false)?;
    claims.mark_provider_binding(
        &config.run_id,
        &invocation.provider_thread_id,
        Some(&run.session_file.to_string_lossy()),
    )?;
    let active_run_id = invocation.latest_turn().run_id;
    let binding = turn_binding(config, TurnOrigin::User);
    if let Err(error) = invocation
        .queue_user_input(binding.clone(), &config.prompt, &config.image_paths)
        .await
    {
        let pending_count = invocation.pending_count();
        if !invocation.has_queued_user_turn(&config.run_id) {
            sink.post_terminal_with_lifecycle(
                "run_failed",
                None,
                Some(error.to_string()),
                Some(invocation.state().as_str()),
                Some(pending_count),
                None,
            )
            .await;
            return Err(error).context("queueing user input in a responding OMP invocation");
        }
        let _ = invocation.close_input().await;
        let cleanup_verified = cleanup_live_claim(&active_run_id).await;
        let reason = if cleanup_verified {
            error.to_string()
        } else {
            invocation.handoff_conversation_lock_for_restart();
            format!("{error}; OMP Console process-group cleanup was not verified")
        };
        settle_omp_invocation_turns(&invocation, &sink, "run_failed", &reason, None).await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&invocation.launch_id);
        return Err(error).context("queueing user input in a responding OMP invocation");
    }
    if let Err(error) = claims.mark_spawned_invocation(
        &config.run_id,
        run.pid,
        run.process_group_id,
        crate::turn_claims::process_start_time_for_pid(Some(run.pid)),
        OMP_PRINT_ADAPTER,
        &invocation.launch_id,
        Some(&invocation.provider_thread_id),
        &run.stdout_path.to_string_lossy(),
        &run.stderr_path.to_string_lossy(),
        invocation_spawn_result(config, &invocation, &run),
    ) {
        let _ = invocation.close_input().await;
        let cleanup_verified = cleanup_live_claim(&active_run_id).await;
        let reason = if cleanup_verified {
            format!("could not persist queued OMP invocation: {error}")
        } else {
            invocation.handoff_conversation_lock_for_restart();
            format!(
                "could not persist queued OMP invocation: {error}; process-group cleanup was not verified"
            )
        };
        settle_omp_invocation_turns(&invocation, &sink, "run_failed", &reason, None).await;
        settle_omp_turn_claim(
            &claims,
            &binding,
            &sink,
            "run_failed",
            &reason,
            None,
            invocation.pending_count(),
            None,
        )
        .await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&invocation.launch_id);
        return Err(error).context("persisting queued OMP invocation identity");
    }
    sink.post_phase("thinking", None, 0).await;
    hold_turn_monitor(&config.run_id, invocation.clone());
    Ok(existing_summary(config, &invocation, &run, true))
}

async fn wait_until_omp_not_responding(invocation: &ConsoleInvocation, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    while invocation.state() == InvocationState::Responding
        && invocation.pending_wake_id().is_none()
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn omp_argv_flag_value(argv: &[String], flag: &str) -> Option<String> {
    argv.windows(2)
        .find(|pair| pair[0] == flag)
        .map(|pair| pair[1].trim().to_string())
        .filter(|value| !value.is_empty())
}

fn requested_omp_model_and_effort(
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(Option<String>, Option<String>)> {
    let explicit_effort = match effort.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => {
            let level = raw.to_ascii_lowercase();
            anyhow::ensure!(
                crate::provider_models::OMP_EFFORTS.contains(&level.as_str()),
                "OMP does not support reasoning effort {raw:?}"
            );
            Some(level)
        }
        None => None,
    };
    let raw_model = model.map(str::trim).filter(|value| !value.is_empty());
    match (raw_model, explicit_effort) {
        (Some(raw), Some(level)) => {
            let stripped = strip_omp_thinking_suffix(raw);
            let clean = (!stripped.is_empty()).then(|| stripped.to_string());
            Ok((clean, Some(level)))
        }
        (Some(raw), None) => {
            if let Some((base, suffix)) = raw.rsplit_once(':') {
                let lower = suffix.trim().to_ascii_lowercase();
                if crate::provider_models::OMP_EFFORTS.contains(&lower.as_str()) {
                    let base = base.trim();
                    let clean = (!base.is_empty()).then(|| base.to_string());
                    return Ok((clean, Some(lower)));
                }
            }
            Ok((Some(raw.to_string()), None))
        }
        (None, level) => Ok((None, level)),
    }
}

fn load_omp_applied_settings(run: &OmpExistingRun) -> AppliedSettings {
    let Some(run_dir) = run.stdout_path.parent() else {
        return AppliedSettings::default();
    };
    AppliedSettings::load_or_fallback(run_dir, || {
        let argv_model = omp_argv_flag_value(&run.argv, "--model");
        let argv_effort =
            omp_argv_flag_value(&run.argv, "--thinking").map(|value| value.to_ascii_lowercase());
        let (model, effort) =
            requested_omp_model_and_effort(argv_model.as_deref(), argv_effort.as_deref())
                .unwrap_or((argv_model, argv_effort));
        AppliedSettings::initial(model, effort)
    })
}

fn record_omp_initial_defaults_from_state(run_dir: &Path, state: &Value) {
    let mut settings =
        AppliedSettings::load_or_fallback(run_dir, || AppliedSettings::initial(None, None));
    let mut changed = false;
    if settings.model == AppliedSetting::Known(None) && settings.initial_default_model.is_none() {
        let provider = state
            .pointer("/data/model/provider")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let model_id = state
            .pointer("/data/model/id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(p), Some(id)) = (provider, model_id) {
            settings.initial_default_model = Some(format!("{p}/{id}"));
            changed = true;
        }
    }
    if settings.effort == AppliedSetting::Known(None) && settings.initial_default_effort.is_none() {
        if let Some(level) = state
            .pointer("/data/thinkingLevel")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| crate::provider_models::OMP_EFFORTS.contains(&s.as_str()))
        {
            settings.initial_default_effort = Some(level);
            changed = true;
        }
    }
    if changed {
        let _ = settings.save(run_dir);
    }
}

fn omp_request_changes_applied_settings(
    run: &OmpExistingRun,
    config: &OmpPrintRunConfig,
) -> Result<bool> {
    let (requested_model, requested_effort) =
        requested_omp_model_and_effort(config.model.as_deref(), config.effort.as_deref())?;
    let current = load_omp_applied_settings(run);
    Ok(current.model != AppliedSetting::Known(requested_model)
        || current.effort != AppliedSetting::Known(requested_effort))
}

async fn resolve_omp_provider_and_model(
    fifo: &Path,
    stdout_path: &Path,
    invocation: &ConsoleInvocation,
    spec: &str,
) -> Result<(String, String)> {
    let trimmed = spec.trim();
    if let Some((provider, model_id)) = trimmed.split_once('/') {
        let provider = provider.trim();
        let model_id = model_id.trim();
        anyhow::ensure!(
            !provider.is_empty() && !model_id.is_empty(),
            "OMP model {spec:?} must be in 'provider/model' format"
        );
        return Ok((provider.to_string(), model_id.to_string()));
    }
    // Bare model id: query OMP's own live catalog so we only switch when the
    // id maps unambiguously to a single `(provider, id)` pair.
    let data = crate::console_rpc::send_rpc_command(
        fifo,
        stdout_path,
        invocation,
        "get_available_models",
        json!({}),
        OMP_RPC_CONTROL_TIMEOUT,
    )
    .await
    .map_err(|error| anyhow::anyhow!("resolving OMP model {spec:?}: {error}"))?;
    let matches: Vec<(String, String)> = data
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let provider = entry.get("provider").and_then(Value::as_str)?.trim();
            let id = entry.get("id").and_then(Value::as_str)?.trim();
            if !provider.is_empty() && id.eq_ignore_ascii_case(trimmed) {
                Some((provider.to_string(), id.to_string()))
            } else {
                None
            }
        })
        .collect();
    match matches.as_slice() {
        [(provider, id)] => Ok((provider.clone(), id.clone())),
        [] => anyhow::bail!(
            "OMP model {spec:?} is not available in this session; specify 'provider/model'"
        ),
        _ => anyhow::bail!(
            "OMP model {spec:?} matches multiple providers; specify 'provider/model' explicitly"
        ),
    }
}

async fn apply_requested_omp_settings(
    run: &OmpExistingRun,
    invocation: &ConsoleInvocation,
    config: &OmpPrintRunConfig,
) -> Result<()> {
    let run_dir = run
        .stdout_path
        .parent()
        .context("parked OMP invocation stdout has no run directory")?;
    let fifo = run_dir.join(crate::console_rpc::RPC_STDIN);
    let (requested_model, requested_effort) =
        requested_omp_model_and_effort(config.model.as_deref(), config.effort.as_deref())?;
    let mut current = load_omp_applied_settings(run);

    let prev_effort_was_explicit = !matches!(current.effort, AppliedSetting::Known(None));
    if current.model != AppliedSetting::Known(requested_model.clone()) {
        let target_spec = match requested_model.clone() {
            Some(spec) => spec,
            None => crate::provider_models::configured_default("omp")
                .0
                .or_else(|| current.initial_default_model.clone())
                .context(
                    "Cannot reset this parked OMP session to the default model while background work is active because no default model is known; pick a model explicitly or stop the background work first.",
                )?,
        };
        let (provider, model_id) =
            resolve_omp_provider_and_model(&fifo, &run.stdout_path, invocation, &target_spec)
                .await?;
        let prev_model = current.model.clone();
        current.model = AppliedSetting::Unknown;
        let _ = current.save(run_dir);
        match crate::console_rpc::send_rpc_command(
            &fifo,
            &run.stdout_path,
            invocation,
            "set_model",
            json!({
                "provider": provider,
                "modelId": model_id,
            }),
            OMP_RPC_CONTROL_TIMEOUT,
        )
        .await
        {
            Ok(_) => {
                current.model = AppliedSetting::Known(requested_model);
                // OMP can clamp or reset the active thinking level when
                // switching models, so force `set_thinking_level` to be
                // reconciled after every `set_model`.
                current.effort = AppliedSetting::Unknown;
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

    if current.effort != AppliedSetting::Known(requested_effort.clone()) {
        let wire_level = match requested_effort.clone() {
            Some(level) => Some(level),
            None => {
                let default_level = crate::provider_models::configured_default("omp")
                    .1
                    .or_else(|| current.initial_default_effort.clone());
                match default_level {
                    Some(level) => Some(level),
                    None if prev_effort_was_explicit => {
                        anyhow::bail!(
                            "Cannot reset this parked OMP session's reasoning effort to default while background work is active because no default effort is known; pick a reasoning level explicitly or stop the background work first."
                        );
                    }
                    // No explicit override was active before `set_model` and
                    // no configured/initial default is known: keep Default.
                    None => None,
                }
            }
        };
        if let Some(wire_level) = wire_level {
            let prev_effort = current.effort.clone();
            current.effort = AppliedSetting::Unknown;
            let _ = current.save(run_dir);
            match crate::console_rpc::send_rpc_command(
                &fifo,
                &run.stdout_path,
                invocation,
                "set_thinking_level",
                json!({
                    "level": wire_level,
                }),
                OMP_RPC_CONTROL_TIMEOUT,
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
        } else {
            current.effort = AppliedSetting::Known(None);
            let _ = current.save(run_dir);
        }
    }

    Ok(())
}

async fn adopt_reserved_turn(
    config: &OmpPrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<OmpPrintRunSummary> {
    let result = adopt_parked_turn(config, invocation.clone()).await;
    if result.is_err() {
        invocation.release_input_reservation();
    }
    result
}

async fn adopt_parked_turn(
    config: &OmpPrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
) -> Result<OmpPrintRunSummary> {
    let run = existing_run(&invocation, true)?;
    // Apply requested model & thinking level BEFORE rebinding the turn claim
    // or starting turn telemetry, so a rejection or InvocationNotParked race
    // never mutates claim ownership or kills live background work.
    apply_requested_omp_settings(&run, &invocation, config).await?;
    crate::console_sink::post_console_turn_start(
        &OMP_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let claims = crate::turn_claims::default_registry()?;
    let sink = sink_for_existing_run(config, &invocation, &run)?;
    persist_rebound_claim(&claims, config, &invocation, &run, &TurnOrigin::User)?;
    sink.post_phase("thinking", None, 0).await;
    if let Err(error) = invocation
        .send_user_input_with_fence(
            turn_binding(config, TurnOrigin::User),
            &config.prompt,
            &config.image_paths,
            || {
                claims
                    .record_prompt_write_intended(&config.run_id)
                    .context("persisting OMP parked pre-write delivery fence")?;
                Ok(())
            },
        )
        .await
    {
        if error.is::<crate::console_lifecycle::InvocationNotParked>() {
            // Nothing was written: OMP started a run of its own or a close won
            // the race. Never touch or kill the live process group here; the
            // caller loops and binds to the live run instead.
            return Err(error).context("parked OMP invocation changed state before the send");
        }
        if !cleanup_live_claim(&config.run_id).await {
            invocation.handoff_conversation_lock_for_restart();
        }
        invocation.close_input().await.ok();
        settle_omp_invocation_turns(
            &invocation,
            &sink,
            "run_failed",
            &format!("writing user input to parked OMP invocation failed: {error}"),
            None,
        )
        .await;
        invocation.process_exited();
        crate::console_lifecycle::unregister(&invocation.launch_id);
        return Err(error).context("writing user input to parked OMP invocation");
    }
    hold_turn_monitor(&config.run_id, invocation.clone());
    Ok(existing_summary(config, &invocation, &run, true))
}

async fn bind_wake_turn(
    config: &OmpPrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
    wake_id: &str,
    origin: TurnOrigin,
) -> Result<OmpPrintRunSummary> {
    let run = existing_run(&invocation, false)?;
    if origin == TurnOrigin::User {
        apply_requested_omp_settings(&run, &invocation, config).await?;
    }
    crate::console_sink::post_console_turn_start(
        &OMP_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let claims = crate::turn_claims::default_registry()?;
    let sink = sink_for_existing_run(config, &invocation, &run)?;
    let binding = turn_binding(config, origin.clone());
    let wake = invocation.bind_wake(&invocation.launch_id, wake_id, binding, || {
        persist_rebound_claim(&claims, config, &invocation, &run, &origin)
    })?;
    sink.post_phase("thinking", None, 0).await;
    let mut projection = OmpStreamProjection::default();
    for event in wake.buffered_events {
        projection.apply(Some(&invocation.provider_thread_id), &event.value)?;
        sink.for_binding(&invocation.latest_turn())
            .post_stream_event(event.sequence, &event.value, &projection)
            .await;
    }
    if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
        sink.for_binding(&binding)
            .post_delegation_snapshot(snapshot)
            .await;
    }
    if origin == TurnOrigin::User {
        if let Err(error) = claims
            .record_prompt_write_intended(&config.run_id)
            .context("persisting OMP wake pre-write delivery fence")
        {
            invocation.close_input().await.ok();
            if !cleanup_live_claim(&config.run_id).await {
                invocation.handoff_conversation_lock_for_restart();
            }
            settle_omp_invocation_turns(
                &invocation,
                &sink,
                "run_failed",
                &format!("persisting OMP wake pre-write fence failed: {error}"),
                None,
            )
            .await;
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return Err(error);
        }
        if let Err(error) = invocation
            .write_input(&config.prompt, &config.image_paths)
            .await
        {
            invocation.close_input().await.ok();
            if !cleanup_live_claim(&config.run_id).await {
                invocation.handoff_conversation_lock_for_restart();
            }
            settle_omp_invocation_turns(
                &invocation,
                &sink,
                "run_failed",
                &format!("writing user input to OMP wake response failed: {error}"),
                None,
            )
            .await;
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return Err(error).context("writing user input to OMP wake response");
        }
        if let Some(outcome) = invocation.finish_pending_user_input() {
            complete_idle(&invocation, &sink, outcome).await;
        }
    } else if let Some(outcome) = wake.deferred_idle {
        complete_idle(&invocation, &sink, outcome).await;
    }
    hold_turn_monitor(&config.run_id, invocation.clone());
    Ok(existing_summary(
        config,
        &invocation,
        &run,
        invocation.state() != InvocationState::Closed,
    ))
}

async fn bind_retained_wake_turn(
    config: &OmpPrintRunConfig,
    invocation: Arc<ConsoleInvocation>,
    wake_id: &str,
) -> Result<OmpPrintRunSummary> {
    let run = existing_run(&invocation, false)?;
    let claims = crate::turn_claims::default_registry()?;
    let sink = sink_for_existing_run(config, &invocation, &run)?;
    let binding = turn_binding(config, TurnOrigin::Wake);
    let wake =
        invocation.bind_retained_wake(&invocation.launch_id, wake_id, binding, |source_state| {
            if source_state == InvocationState::Parked {
                persist_rebound_claim(&claims, config, &invocation, &run, &TurnOrigin::Wake)?;
            } else {
                claims.mark_spawned(
                    &config.run_id,
                    None,
                    None,
                    None,
                    OMP_PRINT_ADAPTER,
                    invocation_spawn_result(config, &invocation, &run),
                )?;
                claims.record_invocation_turn(&config.run_id, "wake", true)?;
                claims.mark_provider_binding(
                    &config.run_id,
                    &invocation.provider_thread_id,
                    Some(&run.session_file.to_string_lossy()),
                )?;
            }
            Ok(())
        })?;
    sink.post_phase("thinking", None, 0).await;
    let mut projection = OmpStreamProjection::default();
    for event in wake.buffered_events {
        projection.apply(Some(&invocation.provider_thread_id), &event.value)?;
        sink.post_stream_event(event.sequence, &event.value, &projection)
            .await;
    }
    if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
        sink.for_binding(&binding)
            .post_delegation_snapshot(snapshot)
            .await;
    }
    if let Some(outcome) = wake.deferred_idle {
        complete_idle(&invocation, &sink, outcome).await;
    }
    if invocation.state() != InvocationState::Closed {
        hold_turn_monitor(&config.run_id, invocation.clone());
    }
    Ok(existing_summary(
        config,
        &invocation,
        &run,
        invocation.state() != InvocationState::Closed,
    ))
}

async fn cancel_missing_wake(config: &OmpPrintRunConfig) -> Result<OmpPrintRunSummary> {
    let launch_id = config.invocation_id.as_deref().unwrap_or_default();
    let provider_thread_id = config.resume_provider_thread_id.clone().unwrap_or_default();
    let session_file = config.resume_session_file.clone().unwrap_or_default();
    let sink = OmpPrintSink {
        run: ConsoleRun {
            provider: &OMP_CONSOLE,
            session_id: config.session_id.clone(),
            thread_id: config.thread_id.clone(),
            turn_id: config.turn_id.clone(),
            run_id: config.run_id.clone(),
            client_request_id: config.client_request_id.clone(),
            launch_id: launch_id.to_string(),
            process_group_id: None,
            machine_name: config.machine_name.clone(),
            local_db_path: config.local_db_path.clone(),
            runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()?,
        },
        stdout_path: PathBuf::new(),
        session_dir: session_file.parent().unwrap_or(Path::new("")).to_path_buf(),
        session_file: session_file.clone(),
        provider_thread_id: Some(provider_thread_id.clone()),
        source_anchor_id: None,
        binding_emitted: true,
    };
    sink.post_terminal_with_lifecycle(
        "run_cancelled",
        None,
        Some("wake target is gone or wake_id is unknown".to_string()),
        Some("closed"),
        Some(0),
        None,
    )
    .await;
    Ok(OmpPrintRunSummary {
        session_id: config.session_id.clone(),
        thread_id: config.thread_id.clone(),
        run_id: config.run_id.clone(),
        provider_thread_id: Some(provider_thread_id),
        launch_id: launch_id.to_string(),
        pid: None,
        process_group_id: None,
        stdout_path: String::new(),
        stderr_path: String::new(),
        session_dir: session_file
            .parent()
            .unwrap_or(Path::new(""))
            .to_string_lossy()
            .into_owned(),
        session_file: session_file.to_string_lossy().into_owned(),
        argv: Vec::new(),
        prompt_delivered: true,
    })
}

/// Enter the running OMP Console turn with an RPC `steer`. OMP delivers it at
/// the next message boundary; a long-running command is moved to the
/// background rather than cancelled, and its result is collected later.
pub async fn steer_omp_print_turn(
    run_id: &str,
    session_id: &str,
    text: &str,
    image_paths: &[PathBuf],
) -> std::result::Result<(), String> {
    let not_steerable = || "turn_not_steerable".to_string();
    let registry = crate::turn_claims::default_registry().map_err(|err| err.to_string())?;
    let claim = registry.read(run_id).map_err(|_| not_steerable())?;
    if claim.session_id != session_id
        || claim.provider != "omp"
        || claim.adapter.as_deref() != Some(OMP_PRINT_ADAPTER)
        || claim.state != "spawned"
        || crate::console_adapter::claim_process_liveness(&claim)
            != crate::console_adapter::ClaimLiveness::Live
    {
        return Err(not_steerable());
    }
    let stdout_path = PathBuf::from(claim.stdout_path.clone().ok_or_else(not_steerable)?);
    let fifo = stdout_path.with_file_name(crate::console_rpc::RPC_STDIN);
    crate::console_rpc::steer(&fifo, &stdout_path, text, image_paths).await
}

pub async fn close_parked_omp_invocation(
    claim: &crate::turn_claims::TurnClaim,
    invocation: Arc<ConsoleInvocation>,
    machine_name: &str,
) -> Result<Option<crate::console_lifecycle::InvocationCloseOutcome>> {
    crate::console_lifecycle::close_parked_invocation(
        &invocation,
        claim,
        machine_name,
        OMP_RUNTIME_SOURCE,
    )
    .await
}

pub async fn recover_omp_print_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    // List claims BEFORE taking the process inventory so a process spawned
    // concurrently after `list_all()` cannot appear missing and look dead.
    let claims = registry.list_all()?;
    let inventory = crate::process_identity::try_collect_process_facts_by_pid();
    let mut undelivered = Vec::new();
    let mut followed_launches = std::collections::HashSet::new();
    for claim in claims.iter().rev() {
        if claim.adapter.as_deref() != Some(OMP_PRINT_ADAPTER) {
            continue;
        }
        let Some(launch_id) = claim.launch_id.as_deref() else {
            continue;
        };
        if crate::console_lifecycle::lookup_launch(launch_id).is_some() {
            continue;
        }
        let active_turn = claim.state == "spawned"
            && (claim.origin.is_some()
                || claim.invocation_state.is_some()
                || claim.projected_seq > 0);
        if active_turn || claim.invocation_state.as_deref() == Some("parked") {
            followed_launches.insert(launch_id.to_string());
        }
    }
    let mut seen_launches = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for claim in claims.into_iter().rev() {
        if claim.adapter.as_deref() != Some(OMP_PRINT_ADAPTER) {
            continue;
        }
        let Some(launch_id) = claim.launch_id.as_deref() else {
            continue;
        };
        if crate::console_lifecycle::lookup_launch(launch_id).is_some() {
            continue;
        }
        if start_never_delivered(&claim) {
            // A start this process is still delivering is its own, not one a
            // restart orphaned.
            if !crate::turn_claims::monitor_is_active(&claim.run_id)
                && seen_launches.insert(launch_id.to_string())
            {
                undelivered.push(claim);
            }
            continue;
        }
        let followed = followed_launches.contains(launch_id);
        let unfollowable_spawn = claim.state == "spawned"
            && claim.origin.is_none()
            && claim.invocation_state.is_none()
            && claim.projected_seq == 0
            && !followed;
        let cleanup_only = !followed
            && (claim.state == "failed"
                || unfollowable_spawn
                || (claim.state == "terminal"
                    && claim.invocation_state.as_deref() == Some("closed")));
        let active_turn = claim.state == "spawned"
            && (claim.origin.is_some()
                || claim.invocation_state.is_some()
                || claim.projected_seq > 0);
        if !active_turn && claim.invocation_state.as_deref() != Some("parked") && !cleanup_only {
            continue;
        }
        if !seen_launches.insert(launch_id.to_string()) {
            continue;
        }
        candidates.push((claim, cleanup_only));
    }

    let mut recovered = 0;
    for claim in undelivered {
        if settle_undelivered_start(
            &claim,
            inventory.as_ref(),
            machine_name,
            local_db_path.clone(),
        )
        .await
        {
            recovered += 1;
        }
    }
    for (mut claim, cleanup_only) in candidates {
        match crate::console_adapter::claim_liveness(&claim, inventory.as_ref()) {
            ClaimLiveness::Unknown => {
                tracing::warn!(
                    run_id = %claim.run_id,
                    "Process inventory unavailable; leaving OMP Console claim untouched"
                );
                continue;
            }
            ClaimLiveness::Gone => {
                if cleanup_only
                    || !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                        &registry, &claim,
                    )
                {
                    continue;
                }
                if claim.state == "spawned" {
                    let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
                        continue;
                    };
                    let stderr_path = claim
                        .stderr_path
                        .as_deref()
                        .map(PathBuf::from)
                        .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
                    let Some(sink) =
                        sink_for_claim(&claim, machine_name, local_db_path.clone(), false).ok()
                    else {
                        continue;
                    };
                    settle_recovered_dead_claim(&claim, &stderr_path, &sink).await;
                } else if claim.pending_count > 0 {
                    if let Err(error) = crate::console_lifecycle::publish_recovered_close(
                        &registry,
                        &claim,
                        machine_name,
                        OMP_RUNTIME_SOURCE,
                    ) {
                        tracing::warn!(%error, run_id = %claim.run_id, "Failed to publish recovered OMP Console close");
                        continue;
                    }
                }
                if let Err(error) =
                    registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)
                {
                    tracing::warn!(%error, run_id = %claim.run_id, "OMP recovery claim remains retryable");
                    continue;
                }
                if let Some(launch_id) = claim.launch_id.as_deref() {
                    if let Err(error) = settle_omp_claims_for_launch(
                        &registry,
                        launch_id,
                        machine_name,
                        local_db_path.clone(),
                        "run_cancelled",
                        "queued OMP user turn was not started before Machine Agent recovery",
                    )
                    .await
                    {
                        tracing::warn!(%error, launch_id, "OMP recovered invocation retains unsettled claims");
                    }
                }
            }
            ClaimLiveness::Live => {
                if cleanup_only {
                    if !cleanup_recovered_process_group(
                        &claim.run_id,
                        &claim,
                        claim.process_group_id,
                    )
                    .await
                    {
                        tracing::warn!(
                            run_id = %claim.run_id,
                            process_group_id = ?claim.process_group_id,
                            "Could not clean up an OMP process left by a terminal or failed claim"
                        );
                    }
                    continue;
                }
                let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live OMP Console claim without stdout path untouched");
                    continue;
                };
                let stderr_path = claim
                    .stderr_path
                    .as_deref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
                let session_file = claim
                    .result
                    .as_ref()
                    .and_then(|result| result.get("session_file"))
                    .and_then(Value::as_str)
                    .map(PathBuf::from)
                    .or_else(|| claim.source_path.as_deref().map(PathBuf::from));
                let Some(session_file) = session_file else {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live OMP Console claim without exact session file untouched");
                    continue;
                };
                let provider_thread_id = claim.provider_thread_id.clone().or_else(|| {
                    crate::omp_session::read_session_header(&session_file)
                        .ok()
                        .map(|header| header.native_id)
                });
                let Some(provider_thread_id) =
                    provider_thread_id.as_deref().filter(|id| !id.is_empty())
                else {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live OMP Console claim without provider identity untouched");
                    continue;
                };
                if claim.provider_thread_id.is_none() {
                    match registry.mark_provider_binding(
                        &claim.run_id,
                        provider_thread_id,
                        Some(&session_file.to_string_lossy()),
                    ) {
                        Ok(updated) => claim = updated,
                        Err(error) => {
                            tracing::warn!(%error, run_id = %claim.run_id, "Could not restore OMP provider identity");
                            continue;
                        }
                    }
                }
                let Some(run_dir) = stdout_path.parent() else {
                    continue;
                };
                let fifo = run_dir.join(crate::console_rpc::RPC_STDIN);
                if !fifo.try_exists().unwrap_or(false) {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live OMP Console claim without input FIFO untouched");
                    continue;
                }
                let session_dir = claim
                    .result
                    .as_ref()
                    .and_then(|result| result.get("session_dir").and_then(Value::as_str))
                    .map(PathBuf::from)
                    .or_else(|| session_file.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| PathBuf::from("."));
                let source_anchor_id = claim
                    .result
                    .as_ref()
                    .and_then(|result| result.get("source_anchor_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let sink = OmpPrintSink {
                    run: ConsoleRun {
                        provider: &OMP_CONSOLE,
                        session_id: claim.session_id.clone(),
                        thread_id: claim.thread_id.clone(),
                        turn_id: claim.turn_id.clone(),
                        run_id: claim.run_id.clone(),
                        client_request_id: claim.client_request_id.clone(),
                        launch_id: claim.launch_id.clone().unwrap_or_default(),
                        process_group_id: claim.process_group_id,
                        machine_name: machine_name.to_string(),
                        local_db_path: local_db_path.clone(),
                        runtime_events_outbox_dir:
                            crate::config::get_agent_runtime_events_outbox_dir()?,
                    },
                    stdout_path: stdout_path.clone(),
                    session_dir,
                    session_file,
                    provider_thread_id: Some(provider_thread_id.to_string()),
                    source_anchor_id,
                    binding_emitted: false,
                };
                let input = Arc::new(crate::console_rpc::ConsoleRpcInput::new(fifo));
                let invocation = match crate::console_lifecycle::ConsoleInvocation::from_claim(
                    &claim, input,
                ) {
                    Ok(invocation) => {
                        invocation
                            .set_self_starting(crate::console_lifecycle::SelfStart::ForPendingWork);
                        Arc::new(invocation)
                    }
                    Err(error) => {
                        tracing::warn!(%error, run_id = %claim.run_id, "Cannot reconstruct OMP Console invocation");
                        continue;
                    }
                };
                #[cfg(test)]
                let test_monitor_launch_id = claim.launch_id.clone().unwrap_or_default();
                if let Err(error) = crate::console_lifecycle::adopt_recovered_invocation(
                    "omp",
                    &claim,
                    Some(provider_thread_id),
                    &invocation,
                    inventory.as_ref(),
                    local_db_path.as_deref(),
                    None,
                ) {
                    tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered OMP Console ownership");
                    continue;
                }
                let monitor_task = tokio::spawn(async move {
                    monitor_recovered_omp_claim(claim, stderr_path, sink, invocation).await;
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

/// The claim of a running OMP turn, checked against the live process so that no
/// control reaches another process or another turn.
fn live_omp_turn(
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<(crate::turn_claims::TurnClaim, i32)> {
    let registry = crate::turn_claims::default_registry()?;
    let claim = registry.read(run_id)?;
    if claim.session_id != session_id
        || claim.thread_id != thread_id
        || claim.turn_id.as_deref() != Some(turn_id)
        || claim.provider != "omp"
    {
        anyhow::bail!(
            "OMP Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if claim.adapter.as_deref() != Some(OMP_PRINT_ADAPTER) || claim.state != "spawned" {
        anyhow::bail!("OMP Console turn is not active");
    }
    let pid = claim.pid.context("OMP Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("OMP Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("OMP Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("OMP Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("OMP Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("OMP Console provider process-group identity changed");
    }
    Ok((claim, pgid))
}

/// Stop the reply that is streaming and let OMP continue the same run with the
/// messages it holds; its running tools go on in the background. OMP does
/// nothing when it holds none, so a message it took a moment earlier is not cut.
pub async fn deliver_queued_omp_input(
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<()> {
    let (claim, _) = live_omp_turn(run_id, session_id, thread_id, turn_id)?;
    if start_unacknowledged(&claim) {
        anyhow::bail!("OMP has not started this turn yet");
    }
    let stdout_path = claim
        .stdout_path
        .as_deref()
        .context("OMP Console turn has no stdout path")?;
    let fifo = Path::new(stdout_path).with_file_name(crate::console_rpc::RPC_STDIN);
    crate::console_rpc::write_command(&fifo, &json!({"type": "abort_and_deliver_queue"})).await
}

pub async fn interrupt_omp_print_turn(
    run_id: &str,
    session_id: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<()> {
    let (_, pgid) = live_omp_turn(run_id, session_id, thread_id, turn_id)?;
    let registry = crate::turn_claims::default_registry()?;
    // Decide on the claim as Stop marked it, not as first read.
    let claim = registry.mark_cancel_requested(run_id)?;
    let stdout_path = claim
        .stdout_path
        .as_deref()
        .context("OMP Console turn has no stdout path")?;
    let fifo = Path::new(stdout_path).with_file_name(crate::console_rpc::RPC_STDIN);
    // A start OMP has not acknowledged has no response to abort, and a command
    // written before `ready` is what wedges OMP's stdin: stop the group at
    // once, without an abort write or a grace for SIGINT.
    let (abort_result, signal_error) = if start_unacknowledged(&claim) {
        (Ok(()), None)
    } else {
        let abort_result = crate::console_rpc::abort_and_wait(&fifo, Path::new(stdout_path)).await;
        let result = unsafe { libc::killpg(pgid, libc::SIGINT) };
        let signal_error = if result != 0 {
            let error = std::io::Error::last_os_error();
            (error.raw_os_error() != Some(libc::ESRCH)).then_some(error)
        } else {
            None
        };
        tokio::time::sleep(Duration::from_millis(750)).await;
        (abort_result, signal_error)
    };
    let cleanup_verified = cleanup_live_claim(run_id).await;
    if let (Some(launch_id), Some(invocation)) = (
        claim.launch_id.as_deref(),
        claim
            .launch_id
            .as_deref()
            .and_then(crate::console_lifecycle::lookup_launch),
    ) {
        match sink_for_claim(&claim, "omp", None, true) {
            Ok(sink) => {
                settle_omp_invocation_turns(
                    &invocation,
                    &sink,
                    "run_cancelled",
                    "OMP Console invocation was interrupted by the user",
                    None,
                )
                .await;
            }
            Err(error) => tracing::warn!(
                launch_id,
                %error,
                "Could not settle OMP queued turns during interrupt"
            ),
        }
    }
    if !cleanup_verified {
        anyhow::bail!("OMP Console process-group cleanup was not verified");
    }
    if let Err(error) = abort_result {
        return Err(error).context("aborting the OMP Console response");
    }
    if let Some(error) = signal_error {
        return Err(error).context("interrupting OMP Console process group");
    }
    Ok(())
}

async fn monitor_omp_print(
    child: &mut Child,
    stderr_path: &Path,
    mut sink: OmpPrintSink,
    invocation: Arc<ConsoleInvocation>,
    mut async_work_placeholder: bool,
) {
    let mut projection = OmpStreamProjection::default();
    let mut offset = 0_u64;
    let mut pending_bytes = Vec::new();
    let mut decoder = crate::console_rpc::RpcFrameDecoder::default();
    let mut seq = 0_u64;
    let mut observed_run = invocation.latest_turn().run_id;
    // "thinking" is posted on a signal from OMP (it acknowledged the prompt,
    // or started a run), never on the engine's own write: a prompt OMP never
    // takes must not read as Thinking (2026-10-01: 1h47m of it).
    let mut thinking_posted = false;
    let mut last_trigger = json!({"kind": "unknown", "task_ids": [], "summary": ""});
    let mut deferred_updates = Vec::<(PendingItem, bool)>::new();
    let mut closing_idle = None;

    loop {
        if invocation.state() == InvocationState::Closed {
            let _ = invocation.close_input().await;
            let run_id = invocation.latest_turn().run_id;
            let cleanup_verified = cleanup_owned_child(child, &run_id).await;
            if !cleanup_verified {
                tracing::error!(
                    process_group_id = invocation.process_identity().1,
                    "OMP Console process group survived lifecycle close"
                );
            }
            // The turn that closed the invocation is reported only now, with
            // its provider stopped. A Machine Agent that stops right after a
            // terminal then leaves no provider holding the session, and one
            // that stops before it finds a spawned claim at its next start.
            if let Some(outcome) = closing_idle.take() {
                complete_idle(&invocation, &sink, outcome).await;
            }
            settle_omp_invocation_turns(
                &invocation,
                &sink,
                "run_failed",
                "OMP invocation closed before a queued user turn started",
                None,
            )
            .await;
            if !cleanup_verified {
                invocation.handoff_conversation_lock_for_restart();
                if let Ok(claims) = crate::turn_claims::default_registry() {
                    let binding = invocation.latest_turn();
                    let _ = claims
                        .record_shutdown_survived(&binding.run_id, invocation.pending_count());
                }
            } else {
                crate::console_rpc::compact_retained_stdout_log(&sink.stdout_path);
            }
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return;
        }

        let current_binding = invocation.latest_turn();
        if current_binding.run_id != observed_run {
            sink = sink.for_binding(&current_binding);
            sink.binding_emitted = true;
            observed_run = current_binding.run_id.clone();
            projection.begin_turn();
            projection.prompt_delivery_reported = false;
            thinking_posted = false;
            if current_binding.origin == TurnOrigin::Wake {
                projection.prompt_acknowledged = true;
            }
        }

        // Observe exit before reading stdout, so the read sees everything an
        // exited process wrote before its exit is handled.
        let exit_status = child.try_wait();
        let lines = match crate::console_adapter::read_growth(
            &sink.stdout_path,
            &mut offset,
            &mut pending_bytes,
        ) {
            Ok(lines) => lines,
            Err(error) => {
                fail_omp_invocation(
                    child,
                    stderr_path,
                    &invocation,
                    &sink,
                    error.to_string(),
                    None,
                )
                .await;
                return;
            }
        };
        let had_lines = !lines.is_empty();
        let mut pending_message_update: Option<(TurnBinding, u64, Value, OmpStreamProjection)> =
            None;
        for (line_idx, bytes) in lines.into_iter().enumerate() {
            if line_idx > 0 && line_idx % 256 == 0 {
                tokio::task::yield_now().await;
            }
            let event = match decoder.decode_line(&bytes) {
                crate::console_rpc::DecodedRpcLine::Frame { value, .. } => {
                    seq += 1;
                    value
                }
                crate::console_rpc::DecodedRpcLine::Incomplete => continue,
                crate::console_rpc::DecodedRpcLine::Malformed(error) => {
                    seq += 1;
                    sink.post_decode_gap(seq, &error).await;
                    continue;
                }
            };
            if let Err(error) = projection.apply(Some(&invocation.provider_thread_id), &event) {
                fail_omp_invocation(
                    child,
                    stderr_path,
                    &invocation,
                    &sink,
                    error.to_string(),
                    None,
                )
                .await;
                return;
            }
            // Said the moment OMP takes the prompt, even when the turn ends in
            // the same read: the message was delivered either way.
            report_prompt_delivery(&sink, &mut projection, Some(&invocation));
            if !crate::qa_fault::mutant("omp-console-thinking-forward") {
                projection.thinking.observe(seq, &event);
            }
            if let Some(provider_thread_id) = projection.provider_thread_id.as_deref() {
                sink.provider_thread_id = Some(provider_thread_id.to_string());
            }
            if let Err(error) = sink.ensure_transcript_binding().await {
                fail_omp_invocation(
                    child,
                    stderr_path,
                    &invocation,
                    &sink,
                    error.to_string(),
                    None,
                )
                .await;
                return;
            }
            sink.post_live_status(&event, &projection, seq).await;

            let updates = omp_async_job_updates(&event, projection.live.closed_call_started_at());
            if !updates.is_empty() || is_omp_async_result(&event) {
                projection.has_pending_async_work = None;
            }
            if let Some(trigger) = omp_async_trigger(&event, &updates) {
                last_trigger = trigger;
            }
            let mut should_close = false;
            if should_replace_async_placeholder(
                invocation.state(),
                async_work_placeholder,
                &updates,
            ) {
                should_close =
                    apply_pending_placeholder_replacement(&invocation, &sink, updates).await;
                async_work_placeholder = false;
            } else {
                for (item, is_pending) in updates {
                    if !is_pending && invocation.state() == InvocationState::Parked {
                        deferred_updates.push((item, is_pending));
                    } else if apply_pending_update(&invocation, &sink, item, is_pending).await {
                        should_close = true;
                        break;
                    }
                }
            }
            if should_close {
                break;
            }

            if event.get("type").and_then(Value::as_str) == Some("response")
                && event.get("command").and_then(Value::as_str) == Some("get_state")
                && event.get("success").and_then(Value::as_bool) == Some(true)
            {
                match projection.has_pending_async_work {
                    Some(true) if invocation.pending_count() == 0 => {
                        if !async_work_placeholder
                            && apply_pending_update(
                                &invocation,
                                &sink,
                                async_work_placeholder_item(),
                                true,
                            )
                            .await
                        {
                            break;
                        } else {
                            async_work_placeholder = true;
                        }
                    }
                    Some(false) => {
                        if apply_pending_snapshot(&invocation, &sink, Vec::new(), Vec::new()).await
                        {
                            async_work_placeholder = false;
                            break;
                        }
                        async_work_placeholder = false;
                    }
                    _ => {}
                }
            }

            if event.get("type").and_then(Value::as_str) == Some("agent_start") {
                if let Some(wake) = invocation.response_started(last_trigger.clone()) {
                    sink.for_binding(&invocation.latest_turn())
                        .post_wake_signal(&wake)
                        .await;
                    let has_real_deferred = deferred_updates
                        .iter()
                        .any(|(item, _)| item.id != OMP_ASYNC_WORK_PLACEHOLDER_ID);
                    for (item, is_pending) in std::mem::take(&mut deferred_updates) {
                        if apply_pending_update(&invocation, &sink, item, is_pending).await {
                            break;
                        }
                    }
                    if async_work_placeholder && has_real_deferred {
                        remove_async_work_placeholder(&invocation, &sink).await;
                        async_work_placeholder = false;
                    }
                }
                let current_binding = invocation.latest_turn();
                if current_binding.run_id != observed_run {
                    sink = sink.for_binding(&current_binding);
                    sink.binding_emitted = true;
                    observed_run = current_binding.run_id.clone();
                    sink.post_phase("thinking", None, seq).await;
                    thinking_posted = true;
                }
            }

            if crate::console_rpc::is_non_text_rpc_message_update(&event) {
                // Non-text thinking/toolcall deltas strip to an empty assistant
                // message and do not advance live_text.
            } else if event.get("type").and_then(Value::as_str) == Some("message_update") {
                if let Some((binding, routed)) = invocation.route_stream_event(seq, event.clone()) {
                    if let Some((prev_binding, prev_seq, prev_routed, prev_proj)) =
                        pending_message_update.take()
                    {
                        if prev_binding.run_id != binding.run_id
                            || prev_proj.assistant_message_index
                                != projection.assistant_message_index
                        {
                            sink.for_binding(&prev_binding)
                                .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                                .await;
                        }
                    }
                    pending_message_update = Some((binding, seq, routed, projection.clone()));
                }
            } else {
                if let Some((prev_binding, prev_seq, prev_routed, prev_proj)) =
                    pending_message_update.take()
                {
                    sink.for_binding(&prev_binding)
                        .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                        .await;
                }
                if let Some((binding, routed)) = invocation.route_stream_event(seq, event.clone()) {
                    sink.for_binding(&binding)
                        .post_stream_event(seq, &routed, &projection)
                        .await;
                }
            }

            let terminal_prompt_error = is_terminal_prompt_result_error(&event);
            if (event.get("type").and_then(Value::as_str) == Some("agent_end")
                && agent_end_is_terminal(&event))
                || terminal_prompt_error
                || is_local_command_result(&event)
            {
                let cancelled = crate::turn_claims::default_registry()
                    .and_then(|claims| claims.read(&invocation.latest_turn().run_id))
                    .ok()
                    .is_some_and(|claim| claim.cancel_requested_at.is_some());
                // Reconcile an unknown sentinel and empty registries from OMP's
                // authoritative bit. Once real job IDs are known, updates own
                // the inventory; a query here can observe a later wake turn.
                if !terminal_prompt_error
                    && (invocation.pending_count() == 0 || async_work_placeholder)
                {
                    reconcile_omp_async_work_state(
                        child,
                        stderr_path,
                        &sink,
                        &invocation,
                        &mut async_work_placeholder,
                    )
                    .await;
                }
                let source_bound = sink.ensure_transcript_binding().await.unwrap_or(false);
                let source_drained = sink
                    .wait_for_source_drained(&projection, source_bound)
                    .await;
                if source_bound {
                    sink.wake_transcript_shipper().await;
                }
                let (terminal_state, reason) = terminal_state_for_projection(
                    &projection,
                    Some(true),
                    cancelled,
                    None,
                    pending_bytes.is_empty(),
                    source_bound,
                    source_drained,
                );
                let stderr = reason.or_else(|| stderr_tail(stderr_path));
                match invocation.idle(IdleSignal {
                    terminal_state: terminal_state.to_string(),
                    exit_code: None,
                    stderr,
                    terminal_reason: projection.auth_failure_reason,
                }) {
                    Some(outcome) if outcome.invocation_state == InvocationState::Closed => {
                        closing_idle = Some(outcome)
                    }
                    Some(outcome) => {
                        complete_idle(&invocation, &sink, outcome).await;
                    }
                    None => {}
                }
                if invocation.state() == InvocationState::Closed {
                    break;
                }
            }

            if event.get("type").and_then(Value::as_str) == Some("session_settled") {
                for (item, is_pending) in std::mem::take(&mut deferred_updates) {
                    if apply_pending_update(&invocation, &sink, item, is_pending).await {
                        break;
                    }
                }
                apply_pending_snapshot(&invocation, &sink, Vec::new(), Vec::new()).await;
                async_work_placeholder = false;
                if invocation.state() == InvocationState::Closed {
                    break;
                }
            }
        }
        if let Some((prev_binding, prev_seq, prev_routed, prev_proj)) =
            pending_message_update.take()
        {
            sink.for_binding(&prev_binding)
                .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                .await;
        }
        // Thinking is stripped from the stream event above; post it once per
        // batch, labelled, so the host can show it without calling it the reply.
        if let Some((thinking_seq, text)) = projection.thinking.take_unposted() {
            sink.for_binding(&invocation.latest_turn())
                .publish_thinking(
                    "omp_print_stream",
                    projection.provider_thread_id.as_deref(),
                    thinking_seq,
                    text,
                );
        }

        if had_lines {
            if let Ok(registry) = crate::turn_claims::default_registry() {
                let _ = registry.mark_projection_checkpoint(
                    &sink.run_id,
                    offset
                        .saturating_sub(pending_bytes.len() as u64)
                        .saturating_sub(decoder.buffered_bytes()),
                    seq,
                );
            }
        }
        if invocation.state() == InvocationState::Closed {
            continue;
        }
        // A written prompt ends in OMP's acknowledgement, its rejection, or
        // its exit (below); none of them needs a clock.
        if !thinking_posted && projection.prompt_acknowledged {
            sink.post_phase("thinking", None, seq).await;
            thinking_posted = true;
        }
        refresh_owned_processes(&sink.run_id);
        match exit_status {
            Ok(Some(status)) => {
                fail_omp_invocation(
                    child,
                    stderr_path,
                    &invocation,
                    &sink,
                    format!("OMP process exited unexpectedly ({status})"),
                    status.code(),
                )
                .await;
                return;
            }
            Ok(None) => {
                // Decided only after this pass read every line OMP wrote.
                if invocation.try_drain_close() {
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(error) => {
                fail_omp_invocation(
                    child,
                    stderr_path,
                    &invocation,
                    &sink,
                    error.to_string(),
                    None,
                )
                .await;
                return;
            }
        }
    }
}

fn record_invocation_claim_state(invocation: &ConsoleInvocation) {
    let binding = invocation.latest_turn();
    if let Ok(claims) = crate::turn_claims::default_registry() {
        let _ = claims.record_invocation_pending_items(&binding.run_id, invocation.pending_items());
        let _ = claims.record_invocation_state(
            &binding.run_id,
            invocation.state().as_str(),
            invocation.pending_count(),
        );
    }
}
async fn settle_omp_turn_claim(
    claims: &crate::turn_claims::TurnClaimRegistry,
    binding: &TurnBinding,
    sink: &OmpPrintSink,
    terminal_state: &str,
    reason: &str,
    exit_code: Option<i32>,
    pending_count: usize,
    auth_failure_reason: Option<&'static str>,
) {
    let Ok(claim) = claims.read(&binding.run_id) else {
        return;
    };
    if claim.state == "terminal" || claim.state == "failed" {
        let _ = claims.record_invocation_state(&binding.run_id, "closed", pending_count);
        return;
    }
    sink.for_binding(binding)
        .post_terminal_with_lifecycle(
            terminal_state,
            exit_code,
            (!reason.is_empty()).then(|| reason.to_string()),
            Some("closed"),
            Some(pending_count),
            auth_failure_reason,
        )
        .await;
}
async fn settle_omp_recorded_claim(
    claim: &crate::turn_claims::TurnClaim,
    sink: &OmpPrintSink,
    terminal_state: &str,
    reason: Option<&str>,
    exit_code: Option<i32>,
    auth_failure_reason: Option<&'static str>,
) {
    if let Ok(registry) = crate::turn_claims::default_registry() {
        settle_omp_turn_claim(
            &registry,
            &turn_binding_from_claim(claim),
            sink,
            terminal_state,
            reason.unwrap_or(""),
            exit_code,
            claim.pending_count,
            auth_failure_reason,
        )
        .await;
    }
}

async fn settle_omp_invocation_turns(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
    terminal_state: &str,
    reason: &str,
    exit_code: Option<i32>,
) {
    let Ok(claims) = crate::turn_claims::default_registry() else {
        return;
    };
    let pending_count = invocation.pending_count();
    let latest = invocation.latest_turn();
    let active = invocation.take_active_turn();
    let queued = invocation.take_queued_turn();
    let active_run = active.as_ref().map(|binding| binding.run_id.as_str());
    let queued_run = queued.as_ref().map(|binding| binding.run_id.as_str());

    if let Some(binding) = active.as_ref() {
        settle_omp_turn_claim(
            &claims,
            binding,
            sink,
            terminal_state,
            reason,
            exit_code,
            pending_count,
            None,
        )
        .await;
    }
    if let Some(binding) = queued
        .as_ref()
        .filter(|binding| active_run != Some(binding.run_id.as_str()))
    {
        let queued_reason = format!("queued OMP user turn was not started: {reason}");
        settle_omp_turn_claim(
            &claims,
            binding,
            sink,
            terminal_state,
            &queued_reason,
            exit_code,
            pending_count,
            None,
        )
        .await;
    }
    if Some(latest.run_id.as_str()) != active_run && Some(latest.run_id.as_str()) != queued_run {
        settle_omp_turn_claim(
            &claims,
            &latest,
            sink,
            terminal_state,
            reason,
            exit_code,
            pending_count,
            None,
        )
        .await;
    }
}
fn turn_binding_from_claim(claim: &crate::turn_claims::TurnClaim) -> TurnBinding {
    TurnBinding {
        run_id: claim.run_id.clone(),
        turn_id: claim.turn_id.clone(),
        client_request_id: claim.client_request_id.clone(),
        origin: if claim.origin.as_deref() == Some("wake") {
            TurnOrigin::Wake
        } else {
            TurnOrigin::User
        },
    }
}

async fn settle_omp_claims_for_launch(
    registry: &crate::turn_claims::TurnClaimRegistry,
    launch_id: &str,
    machine_name: &str,
    local_db_path: Option<PathBuf>,
    terminal_state: &str,
    reason: &str,
) -> Result<()> {
    for claim in registry.list_all()? {
        if claim.adapter.as_deref() != Some(OMP_PRINT_ADAPTER)
            || claim.launch_id.as_deref() != Some(launch_id)
            || claim.state == "pending"
        {
            continue;
        }
        if claim.state == "terminal" || claim.state == "failed" {
            if let Err(error) =
                registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)
            {
                tracing::warn!(%error, run_id = %claim.run_id, "OMP invocation claim remains retryable");
            }
            continue;
        }
        let sink = match sink_for_claim(&claim, machine_name, local_db_path.clone(), true) {
            Ok(sink) => sink,
            Err(error) => {
                if let Err(write_error) =
                    registry.mark_terminal(&claim.run_id, "run_failed", Some(error.to_string()))
                {
                    tracing::warn!(%write_error, run_id = %claim.run_id, "OMP failed claim remains retryable");
                }
                if let Err(write_error) =
                    registry.record_invocation_state(&claim.run_id, "closed", claim.pending_count)
                {
                    tracing::warn!(%write_error, run_id = %claim.run_id, "OMP failed invocation remains retryable");
                }
                continue;
            }
        };
        settle_omp_turn_claim(
            registry,
            &turn_binding_from_claim(&claim),
            &sink,
            terminal_state,
            reason,
            None,
            claim.pending_count,
            None,
        )
        .await;
    }
    Ok(())
}

async fn remove_async_work_placeholder(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
) -> bool {
    let (changed, close) = invocation.remove_pending_item(OMP_ASYNC_WORK_PLACEHOLDER_ID);
    if changed || close {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            sink.for_binding(&binding)
                .post_delegation_snapshot(snapshot)
                .await;
        }
        record_invocation_claim_state(invocation);
    }
    close
}
async fn reconcile_omp_async_work_state(
    child: &mut Child,
    stderr_path: &Path,
    sink: &OmpPrintSink,
    invocation: &ConsoleInvocation,
    async_work_placeholder: &mut bool,
) {
    let state_id = format!("longhouse-async-state-{}", Uuid::new_v4());
    let state_start = std::fs::metadata(&sink.stdout_path)
        .map(|metadata| metadata.len())
        .unwrap_or_default();
    let fifo = sink
        .stdout_path
        .with_file_name(crate::console_rpc::RPC_STDIN);
    if crate::console_rpc::write_command(&fifo, &json!({"id": state_id, "type": "get_state"}))
        .await
        .is_err()
    {
        return;
    }
    let Ok(state) = wait_for_rpc_response(
        child,
        &sink.stdout_path,
        stderr_path,
        state_start,
        &state_id,
    )
    .await
    else {
        return;
    };
    let has_pending = state
        .pointer("/data/hasPendingAsyncWork")
        .and_then(Value::as_bool);
    let is_settled = state.pointer("/data/isSettled").and_then(Value::as_bool);
    if has_pending == Some(false) || (has_pending.is_none() && is_settled == Some(true)) {
        apply_pending_snapshot(invocation, sink, Vec::new(), Vec::new()).await;
        *async_work_placeholder = false;
    } else if (has_pending == Some(true) || is_settled == Some(false))
        && invocation.pending_count() == 0
        && !*async_work_placeholder
    {
        apply_pending_update(invocation, sink, async_work_placeholder_item(), true).await;
        *async_work_placeholder = true;
    }
}

async fn apply_pending_update(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
    item: PendingItem,
    is_pending: bool,
) -> bool {
    let (changed, close) = invocation.update_pending_item(item, is_pending);
    if changed || close {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            sink.for_binding(&binding)
                .post_delegation_snapshot(snapshot)
                .await;
        }
        record_invocation_claim_state(invocation);
    }
    if close {
        settle_omp_invocation_turns(
            invocation,
            sink,
            "run_failed",
            "OMP invocation closed while pending work was reconciled",
            None,
        )
        .await;
    }
    close
}
async fn apply_pending_snapshot(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
    items: Vec<PendingItem>,
    recent_items: Vec<PendingItem>,
) -> bool {
    let (changed, close) = invocation.replace_pending(items, recent_items);
    if changed || close {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            sink.for_binding(&binding)
                .post_delegation_snapshot(snapshot)
                .await;
        }
        record_invocation_claim_state(invocation);
    }
    if close {
        settle_omp_invocation_turns(
            invocation,
            sink,
            "run_failed",
            "OMP invocation closed while pending work was reconciled",
            None,
        )
        .await;
    }
    close
}
async fn apply_pending_placeholder_replacement(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
    updates: Vec<(PendingItem, bool)>,
) -> bool {
    let (changed, close) =
        invocation.replace_pending_placeholder(OMP_ASYNC_WORK_PLACEHOLDER_ID, updates);
    if changed || close {
        if let Some((binding, snapshot)) = invocation.delegation_snapshot() {
            sink.for_binding(&binding)
                .post_delegation_snapshot(snapshot)
                .await;
        }
        record_invocation_claim_state(invocation);
    }
    if close {
        settle_omp_invocation_turns(
            invocation,
            sink,
            "run_failed",
            "OMP invocation closed while replacing its async-work placeholder",
            None,
        )
        .await;
    }
    close
}
async fn complete_idle(
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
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
                outcome.signal.terminal_reason,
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
        // A parked invocation is waiting for the next prompt or a background
        // job, not thinking. Leaving the last thinking phase in the status slot
        // kept its lease alive through background work. The delegation axis
        // names what is still running; the next wake turn publishes thinking.
        turn_sink.publish_phase("idle", None, None);
    }
    if outcome.invocation_state == InvocationState::Closed {
        let _ = invocation.close_input().await;
        true
    } else {
        false
    }
}

async fn fail_omp_invocation(
    child: &mut Child,
    stderr_path: &Path,
    invocation: &ConsoleInvocation,
    sink: &OmpPrintSink,
    error: String,
    exit_code: Option<i32>,
) {
    let run_id = invocation.latest_turn().run_id;
    let _ = invocation.close_input().await;
    let cleanup_verified = cleanup_owned_child(child, &run_id).await;
    let cancel_requested = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(&run_id))
        .ok()
        .is_some_and(|claim| claim.cancel_requested_at.is_some());
    let terminal_state = if cancel_requested && cleanup_verified {
        "run_cancelled"
    } else {
        "run_failed"
    };
    let mut reason = if terminal_state == "run_cancelled" {
        "OMP Console invocation was interrupted by the user".to_string()
    } else {
        error
    };
    if !cleanup_verified {
        invocation.handoff_conversation_lock_for_restart();
        reason.push_str("; owned process-group cleanup was not verified");
    }
    settle_omp_invocation_turns(invocation, sink, terminal_state, &reason, exit_code).await;
    invocation.process_exited();
    crate::console_lifecycle::unregister(&invocation.launch_id);
    if !cleanup_verified {
        tracing::error!(
            process_group_id = invocation.process_identity().1,
            stderr = ?stderr_tail(stderr_path),
            "OMP Console failure cleanup was not verified"
        );
    }
}

async fn monitor_recovered_omp_claim(
    claim: crate::turn_claims::TurnClaim,
    stderr_path: PathBuf,
    mut sink: OmpPrintSink,
    invocation: Arc<ConsoleInvocation>,
) {
    let mut projection = replay_projection(
        &sink.stdout_path,
        claim.projected_stdout_offset,
        sink.provider_thread_id.as_deref(),
    );
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut decoder = crate::console_rpc::RpcFrameDecoder::default();
    let mut seq = claim.projected_seq;
    // A wake turn has no prompt of ours to acknowledge; the live monitor
    // treats it the same way.
    if claim.origin.as_deref() == Some("wake") {
        projection.prompt_acknowledged = true;
    }
    // A prompt that is written but not yet acknowledged is OMP's to take or
    // refuse, or its exit ends the turn; a start that never wrote one was
    // settled before this monitor began. Neither needs a clock.
    let mut thinking_posted = false;
    let mut observed_run = invocation.latest_turn().run_id;

    loop {
        if invocation.state() == InvocationState::Closed {
            let _ = invocation.close_input().await;
            let latest = crate::turn_claims::default_registry()
                .and_then(|registry| registry.read(&invocation.latest_turn().run_id))
                .unwrap_or_else(|_| claim.clone());
            if cleanup_recovered_process_group(&latest.run_id, &latest, sink.process_group_id).await
            {
                invocation.process_exited();
                record_invocation_claim_state(&invocation);
                crate::console_lifecycle::unregister(&invocation.launch_id);
            } else {
                tracing::warn!(
                    run_id = %latest.run_id,
                    process_group_id = invocation.process_identity().1,
                    "Recovered OMP invocation closed but its process group was not verified"
                );
            }
            return;
        }
        let binding = invocation.latest_turn();
        if binding.run_id != observed_run {
            sink = sink.for_binding(&binding);
            sink.binding_emitted = false;
            observed_run = binding.run_id;
            projection.prompt_delivery_reported = false;
            thinking_posted = false;
        }
        if let Err(error) = publish_stdout_growth(
            &mut sink,
            &stderr_path,
            &mut projection,
            &mut offset,
            &mut pending,
            &mut decoder,
            &mut seq,
            Some(&invocation),
        )
        .await
        {
            let outcome = invocation.idle(IdleSignal {
                terminal_state: "run_failed".to_string(),
                exit_code: None,
                stderr: Some(error.to_string()),
                terminal_reason: None,
            });
            if let Some(outcome) = outcome {
                complete_idle(&invocation, &sink, outcome).await;
            }
            tracing::warn!(%error, run_id = %invocation.latest_turn().run_id, "Recovered OMP stream monitor failed");
        }
        if !thinking_posted && projection.prompt_acknowledged {
            if invocation.state() != InvocationState::Closed {
                sink.for_binding(&invocation.latest_turn())
                    .post_phase("thinking", None, seq)
                    .await;
            }
            thinking_posted = true;
        }
        let latest = crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&invocation.latest_turn().run_id))
            .unwrap_or_else(|_| claim.clone());
        refresh_owned_processes(&latest.run_id);
        if crate::console_adapter::claim_process_liveness(&latest) == ClaimLiveness::Gone {
            settle_recovered_dead_claim(&latest, &stderr_path, &sink).await;
            invocation.process_exited();
            crate::console_lifecycle::unregister(&invocation.launch_id);
            return;
        }
        if invocation.try_drain_close() {
            continue;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn settle_recovered_dead_claim(
    claim: &crate::turn_claims::TurnClaim,
    stderr_path: &Path,
    sink: &OmpPrintSink,
) {
    let mut sink = sink.clone();
    let mut projection = replay_projection(
        &sink.stdout_path,
        claim.projected_stdout_offset,
        sink.provider_thread_id.as_deref(),
    );
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut decoder = crate::console_rpc::RpcFrameDecoder::default();
    let mut seq = claim.projected_seq;
    let stream_error = publish_stdout_growth(
        &mut sink,
        stderr_path,
        &mut projection,
        &mut offset,
        &mut pending,
        &mut decoder,
        &mut seq,
        None,
    )
    .await
    .err()
    .map(|error| error.to_string());
    let source_bound = sink.ensure_transcript_binding().await.unwrap_or(false);
    let source_drained = sink
        .wait_for_source_drained(&projection, source_bound)
        .await;
    if source_bound {
        sink.wake_transcript_shipper().await;
    }
    let cleanup_verified =
        cleanup_recovered_process_group(&claim.run_id, claim, sink.process_group_id).await;
    let cancel_requested = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(&claim.run_id))
        .ok()
        .and_then(|current| current.cancel_requested_at)
        .or(claim.cancel_requested_at.clone())
        .is_some();
    let (terminal_state, reason) = if cleanup_verified {
        terminal_state_for_projection(
            &projection,
            None,
            cancel_requested,
            stream_error.as_deref(),
            pending.is_empty(),
            source_bound,
            source_drained,
        )
    } else {
        (
            "run_failed",
            Some("OMP recovered process-group cleanup was not verified".to_string()),
        )
    };
    let terminal_reason = if terminal_state == "run_failed" {
        reason.or_else(|| stderr_tail(stderr_path))
    } else {
        reason
    };
    settle_omp_recorded_claim(
        claim,
        &sink,
        terminal_state,
        terminal_reason.as_deref(),
        None,
        cleanup_verified
            .then_some(projection.auth_failure_reason)
            .flatten(),
    )
    .await;
}

/// `--no-ui` (headless extensions under `--mode rpc`) is newer than `--mode rpc`
/// itself: OMP 18.2.9 has the mode and rejects the flag ("unknown flag") before
/// it reads a prompt, so every Console turn on such a build died in seconds.
/// Ask the installed binary instead of assuming, and keep the answer for a few
/// minutes so a turn does not pay for a second process start. A binary that
/// cannot be asked is assumed current: the launch then fails loudly on its own.
/// The cache is keyed on the executable's identity (canonical path, length and
/// mtime), not on the name: `omp` on PATH changes under a running engine when
/// OMP is updated or a Nix profile switches, and the old answer must not survive.
fn omp_supports_no_ui(omp_bin: &str) -> bool {
    const TTL: Duration = Duration::from_secs(600);
    type ExecutableIdentity = (PathBuf, u64, SystemTime);
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<ExecutableIdentity, (Instant, bool)>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    // Without an identity there is no safe key: ask every time.
    let identity = executable_identity(omp_bin);
    if let Some(identity) = &identity {
        if let Some((asked_at, supported)) =
            cache.lock().ok().and_then(|c| c.get(identity).copied())
        {
            if asked_at.elapsed() < TTL {
                return supported;
            }
        }
    }
    let mut probe = std::process::Command::new(omp_bin);
    ManagedIdentity::scrub(&mut probe);
    let supported = probe
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| help_advertises_no_ui(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or(true);
    if let Some(identity) = identity {
        if let Ok(mut cache) = cache.lock() {
            cache.retain(|_, (asked_at, _)| asked_at.elapsed() < TTL);
            cache.insert(identity, (Instant::now(), supported));
        }
    }
    supported
}

/// The file a launch of `omp_bin` runs, as (canonical path, length, mtime).
/// Resolves a bare name the way the engine resolves provider binaries.
fn executable_identity(omp_bin: &str) -> Option<(PathBuf, u64, SystemTime)> {
    let resolved = crate::omp_helm_launcher::resolve_binary(Some(omp_bin.to_string())).ok()?;
    let path = std::fs::canonicalize(resolved).ok()?;
    let metadata = std::fs::metadata(&path).ok()?;
    Some((path, metadata.len(), metadata.modified().ok()?))
}

fn help_advertises_no_ui(help: &str) -> bool {
    help.lines()
        .any(|line| line.trim_start().starts_with("--no-ui"))
}

fn strip_omp_thinking_suffix(model: &str) -> &str {
    match model.rsplit_once(':') {
        Some((base, suffix))
            if matches!(
                suffix.to_ascii_lowercase().as_str(),
                "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "auto"
            ) =>
        {
            base.trim()
        }
        _ => model,
    }
}

pub fn build_omp_args(
    model: Option<&str>,
    effort: Option<&str>,
    profile: Option<&str>,
    session_dir: Option<&Path>,
    session_file: Option<&Path>,
    config_overlay: Option<&Path>,
    headless_extensions: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["--mode".into(), "rpc".into()];
    args.extend(crate::console_permission::console_argv("omp"));
    if headless_extensions {
        // Extensions run headless: no extension_ui_request dialogs for a host.
        args.push("--no-ui".into());
    }
    if let Some(session_dir) = session_dir {
        args.extend([
            "--session-dir".into(),
            session_dir.to_string_lossy().into_owned(),
        ]);
    }
    if let Some(session_file) = session_file {
        args.extend([
            "--resume".into(),
            session_file.to_string_lossy().into_owned(),
        ]);
        args.push("--continue".into());
    }
    if let Some(config_overlay) = config_overlay {
        args.extend([
            "--config".into(),
            config_overlay.to_string_lossy().into_owned(),
        ]);
    }
    if let Some(profile) = profile.map(str::trim).filter(|value| !value.is_empty()) {
        args.extend(["--profile".into(), profile.into()]);
    }
    let clean_effort = effort.map(str::trim).filter(|value| !value.is_empty());
    if let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) {
        let wire_model = if clean_effort.is_some() {
            strip_omp_thinking_suffix(model)
        } else {
            model
        };
        if !wire_model.is_empty() {
            args.extend(["--model".into(), wire_model.into()]);
        }
    }
    if let Some(effort) = clean_effort {
        args.extend(["--thinking".into(), effort.to_ascii_lowercase()]);
    }
    // The prompt and its images (one user message) go over stdin as an RPC
    // `prompt` command; see `console_rpc`.
    args
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OmpStreamProjection {
    identity_confirmed: bool,
    provider_thread_id: Option<String>,
    assistant_message_index: u64,
    final_assistant_id: Option<String>,
    final_assistant_timestamp: Option<i64>,
    /// OMP elided content from the final RPC frame, so its text is not a
    /// complete copy of the native transcript.
    final_assistant_elided: bool,
    current_assistant: Option<crate::console_rpc::ReplyText>,
    final_stop_reason: Option<String>,
    turn_settled: bool,
    session_settled: bool,
    has_pending_async_work: Option<bool>,
    native_error: Option<String>,
    auth_failure_reason: Option<&'static str>,
    /// The error OMP's session store reported in this turn, if any.
    persistence_notice: Option<String>,
    /// OMP refused the prompt before accepting it: no run will follow.
    rpc_rejected: bool,
    /// OMP accepted the prompt (its `response`, or the run it started). A
    /// prompt that is written and never acknowledged is not a turn: nothing
    /// will follow, whatever the provider process is doing.
    prompt_acknowledged: bool,
    /// The current binding's acknowledgement was reported (claim marker and
    /// `prompt_delivered` event). Reset only when the binding changes.
    prompt_delivery_reported: bool,
    /// The thinking of the message in flight, posted on its own, labelled.
    thinking: crate::console_rpc::ThinkingTracker,
    /// What OMP says is open now: calls, a retry, unread messages.
    live: OmpLive,
    /// The last event changed `live`, so the session's status is restated.
    live_changed: bool,
}

impl OmpStreamProjection {
    fn begin_turn(&mut self) {
        self.current_assistant = None;
        self.final_assistant_id = None;
        self.final_assistant_timestamp = None;
        self.final_assistant_elided = false;
        self.final_stop_reason = None;
        self.turn_settled = false;
        self.session_settled = false;
        self.has_pending_async_work = None;
        self.native_error = None;
        self.auth_failure_reason = None;
        self.persistence_notice = None;
        self.rpc_rejected = false;
        self.prompt_acknowledged = false;
    }

    fn apply(&mut self, expected_provider_thread_id: Option<&str>, event: &Value) -> Result<()> {
        self.live_changed = self.live.observe(event);
        match event.get("type").and_then(Value::as_str) {
            Some("session") => {
                let observed = event
                    .get("id")
                    .and_then(Value::as_str)
                    .context("OMP JSON stream session header has no id")?;
                anyhow::ensure!(expected_provider_thread_id.is_none_or(|expected| expected == observed), "OMP JSON stream session id {observed} does not match the exact resume identity");
                self.provider_thread_id = Some(observed.to_string());
                self.identity_confirmed = true;
            }
            Some("agent_start") => {
                self.begin_turn();
                self.prompt_acknowledged = true;
            }
            Some("message_start") => {
                if event
                    .get("message")
                    .and_then(|message| message.get("role"))
                    .and_then(Value::as_str)
                    == Some("assistant")
                {
                    self.current_assistant = Some(crate::console_rpc::ReplyText::from_message(
                        event.get("message").unwrap_or(&Value::Null),
                    ));
                    self.assistant_message_index += 1;
                    self.final_assistant_id = None;
                    self.final_assistant_timestamp = None;
                    self.final_assistant_elided = false;
                    self.final_stop_reason = None;
                    // A retry after a refused attempt is a new attempt; a
                    // refusal that holds is reported again by its message_end.
                    self.native_error = None;
                }
            }
            Some("message_update") => {
                if let Some(current) = self.current_assistant.as_mut() {
                    current.observe_update(event);
                }
            }
            Some("message_end") => {
                let message = event
                    .get("message")
                    .context("OMP message_end has no message")?;
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    self.current_assistant =
                        Some(crate::console_rpc::ReplyText::from_message(message));
                    self.final_assistant_id =
                        message.get("id").and_then(Value::as_str).map(str::to_owned);
                    self.final_assistant_timestamp =
                        message.get("timestamp").and_then(Value::as_i64);
                    self.final_assistant_elided = message_has_rpc_elision(message);
                    self.final_stop_reason = message
                        .get("stopReason")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    // A provider refusal (a 401, a quota) ends the assistant
                    // message with no content and its reason here.
                    if self.final_stop_reason.as_deref() == Some("error") {
                        if let Some(error) = message
                            .get("errorMessage")
                            .and_then(Value::as_str)
                            .filter(|text| !text.trim().is_empty())
                        {
                            self.native_error = Some(error.to_string());
                        }
                    }
                }
            }
            Some("prompt_result") => {
                if event.get("status").and_then(Value::as_str) == Some("error") {
                    if let Some(error) = event
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                    {
                        self.native_error = Some(error.to_string());
                        self.auth_failure_reason =
                            crate::provider_auth::omp_prompt_result_reason(error);
                    }
                }
            }
            Some("response") => {
                let ok = event.get("success").and_then(Value::as_bool) == Some(true);
                if event.get("command").and_then(Value::as_str) == Some("get_state") && ok {
                    self.has_pending_async_work = event
                        .pointer("/data/hasPendingAsyncWork")
                        .and_then(Value::as_bool);
                }
                if event.get("id").and_then(Value::as_str)
                    == Some(crate::console_rpc::RPC_IDENTITY_ID)
                    && ok
                {
                    let observed = event
                        .pointer("/data/sessionId")
                        .and_then(Value::as_str)
                        .context("OMP get_state reported no sessionId")?;
                    anyhow::ensure!(
                        expected_provider_thread_id.is_none_or(|expected| expected == observed),
                        "OMP RPC session id {observed} does not match the exact resume identity"
                    );
                    self.provider_thread_id = Some(observed.to_string());
                    self.identity_confirmed = true;
                } else if event.get("command").and_then(Value::as_str) == Some("prompt") && ok {
                    self.prompt_acknowledged = true;
                } else if event.get("command").and_then(Value::as_str) == Some("prompt") && !ok {
                    self.rpc_rejected = true;
                    self.native_error = Some(
                        event
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("OMP refused the prompt")
                            .to_string(),
                    );
                }
            }
            Some("session_settled") => self.session_settled = true,
            Some("notice")
                if event.get("source").and_then(Value::as_str) == Some("session-persistence") =>
            {
                // OMP's session store reports at two levels. A warning is always a
                // move: OMP left the bound file to another writer (the session is
                // open in another omp process, or the file was replaced or
                // contested) and continues as a fork, a new native id in a new
                // file. The managed session is bound to the identity it started
                // with, so the turn ends here, with OMP's own account of why. An
                // error is kept for a source that then does not drain. Info, the
                // only other level OMP defines, explains no failure.
                let message = event.get("message").and_then(Value::as_str);
                let message = message.unwrap_or("OMP session-persistence notice");
                match event.get("level").and_then(Value::as_str) {
                    Some("warning") => anyhow::bail!("{SESSION_MOVED}: {message}"),
                    Some("error") => self.persistence_notice = Some(message.to_string()),
                    _ => {}
                }
            }
            Some("agent_settled" | "session_stop" | "turn_end") => {}
            Some("agent_end") => {
                let is_terminal = agent_end_is_terminal(event);
                if is_terminal {
                    self.turn_settled = true;
                }
            }
            Some("error") => {
                self.native_error = event
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| event.get("errorMessage").and_then(Value::as_str))
                    .map(str::to_string)
            }
            _ => {}
        }
        Ok(())
    }
    fn expects_drained_assistant(&self) -> bool {
        self.turn_settled
            && self.native_error.is_none()
            && self.persistence_notice.is_none()
            && (self.live_text().is_some_and(|text| !text.trim().is_empty())
                || self.final_assistant_elided)
            && matches!(self.final_stop_reason.as_deref(), Some("stop" | "length"))
    }

    fn live_text(&self) -> Option<&str> {
        self.current_assistant
            .as_ref()
            .map(crate::console_rpc::ReplyText::as_str)
    }
}

fn terminal_reason_code(
    terminal_state: &str,
    detail: Option<&str>,
    auth_failure_reason: Option<&'static str>,
) -> &'static str {
    let session_moved = terminal_state == "run_failed"
        && detail.is_some_and(|text| text.starts_with(SESSION_MOVED));
    if terminal_state == "run_failed" {
        if let Some(reason) = auth_failure_reason {
            return reason;
        }
    }
    match terminal_state {
        _ if session_moved => "provider_session_moved",
        "run_completed" => "run_completed",
        "run_cancelled" => "run_cancelled",
        _ => "run_failed",
    }
}

fn message_has_rpc_elision(message: &Value) -> bool {
    message.get(RPC_ELIDED_KEYS_FIELD).is_some()
        || message.get("content").is_some_and(value_has_rpc_elision)
}

fn value_has_rpc_elision(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains(RPC_ELISION_MARKER),
        Value::Array(items) => items.iter().any(value_has_rpc_elision),
        Value::Object(map) => {
            map.contains_key(RPC_ELIDED_KEYS_FIELD) || map.values().any(value_has_rpc_elision)
        }
        _ => false,
    }
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(content)) => content
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// If a steer lands while a command is still running, OMP moves the command
/// to the background, may answer the steer twice, and delivers the command's
/// result as an `async-result` notice instead of a tool row. All of that is
/// correct, not a duplicate to filter.
fn is_omp_async_result(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("custom_message")
        && (event.get("customType").and_then(Value::as_str) == Some("async-result")
            || event.pointer("/message/customType").and_then(Value::as_str) == Some("async-result"))
}

fn omp_async_details(event: &Value) -> Option<&Value> {
    event
        .pointer("/details/async")
        .or_else(|| event.pointer("/result/details/async"))
        .or_else(|| event.pointer("/message/details/async"))
        .or_else(|| event.pointer("/data/details/async"))
        .or_else(|| event.pointer("/data/async"))
}

fn omp_async_result_jobs(event: &Value) -> Option<&[Value]> {
    event
        .pointer("/details/jobs")
        .or_else(|| event.pointer("/message/details/jobs"))
        .or_else(|| event.pointer("/data/details/jobs"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
}

fn omp_pending_item(
    details: &Value,
    job_type: Option<&str>,
    state: Option<&str>,
) -> Option<(PendingItem, bool)> {
    let id = details
        .get("jobId")
        .or_else(|| details.get("job_id"))
        .or_else(|| details.get("id"))
        .and_then(Value::as_str)?;
    let job_type = job_type.or_else(|| details.get("type").and_then(Value::as_str));
    let agent_id = details
        .get("agent_id")
        .or_else(|| details.get("agentId"))
        .and_then(Value::as_str);
    let normalized = crate::omp_helm_launcher::normalize_async_job(
        job_type,
        agent_id,
        state,
        details.get("queued").and_then(Value::as_bool) == Some(true),
    )?;
    let description = details
        .get("description")
        .or_else(|| details.get("label"))
        .or_else(|| details.get("summary"))
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((
        PendingItem {
            id: id.to_string(),
            kind: normalized.kind.to_string(),
            status: normalized.status.to_string(),
            description,
            ..Default::default()
        },
        normalized.running,
    ))
}

/// What a live event says about OMP's background jobs. A restated message says
/// nothing new: OMP over a Cursor model writes "backgrounded, running" for a
/// call long after that job ended, and reading it reopened three finished jobs
/// for the rest of a turn (2026-12-28).
///
/// `call_started_at` is when the call this event closed had started. OMP moves a
/// command to the background after a minute, so without it every job read a
/// minute younger than it was.
fn omp_async_job_updates(
    event: &Value,
    call_started_at: Option<DateTime<Utc>>,
) -> Vec<(PendingItem, bool)> {
    if crate::omp_live::restates_history(event) {
        return Vec::new();
    }
    let listed = crate::omp_live::listed_jobs(event);
    if !listed.is_empty() {
        return listed
            .iter()
            .filter_map(|job| {
                omp_pending_item(job, None, job.get("status").and_then(Value::as_str))
            })
            .collect();
    }
    if is_omp_async_result(event) {
        if let Some(jobs) = omp_async_result_jobs(event) {
            return jobs
                .iter()
                .filter_map(|job| omp_pending_item(job, None, Some("completed")))
                .collect();
        }
        if let Some(details) = omp_async_details(event) {
            return omp_pending_item(details, None, Some("completed"))
                .into_iter()
                .collect();
        }
        return omp_pending_item(event, None, Some("completed"))
            .into_iter()
            .collect();
    }
    let script = omp_async_job_script(event);
    omp_async_details(event)
        .and_then(|details| {
            omp_pending_item(
                details,
                details.get("type").and_then(Value::as_str),
                details.get("state").and_then(Value::as_str),
            )
        })
        .map(|(mut item, pending)| {
            if item.description.is_none() {
                item.description = script.clone();
            }
            item.started_at = call_started_at.map(|at| at.to_rfc3339());
            (item, pending)
        })
        .into_iter()
        .collect()
}

/// OMP's tool-result `details.trace.script` names the command a bash job is
/// running; the async job details themselves carry only `jobId` and `type`.
fn omp_async_job_script(event: &Value) -> Option<String> {
    let script = event
        .pointer("/message/details/trace/script")
        .or_else(|| event.pointer("/details/trace/script"))
        .or_else(|| event.pointer("/data/details/trace/script"))
        .and_then(Value::as_str)?;
    let compact = script.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        return None;
    }
    Some(compact.chars().take(120).collect())
}

fn omp_async_trigger(event: &Value, updates: &[(PendingItem, bool)]) -> Option<Value> {
    if !is_omp_async_result(event) && updates.iter().all(|(_, pending)| *pending) {
        return None;
    }
    let task_ids = updates
        .iter()
        .filter(|(_, pending)| !pending)
        .map(|(item, _)| item.id.clone())
        .collect::<Vec<_>>();
    let summary = updates
        .iter()
        .find(|(_, pending)| !pending)
        .and_then(|(item, _)| item.description.as_deref())
        .or_else(|| event.get("message").and_then(Value::as_str))
        .or_else(|| event.get("content").and_then(Value::as_str))
        .unwrap_or("OMP asynchronous job completed")
        .chars()
        .take(180)
        .collect::<String>();
    Some(json!({
        "kind": "async_job_completed",
        "task_ids": task_ids,
        "summary": summary,
    }))
}

/// OMP reports pre-invocation failures (missing API key, model resolution,
/// bad prompt) as `prompt_result` with `status: "error"` and either
/// `agentInvoked: false` or `sessionSettled: true`, without emitting
/// `agent_end` or exiting the persistent RPC process.
/// A prompt OMP answered without the model: a command with a text-mode
/// handler (`/rename x`) reports `prompt_result` with `agentInvoked: false`
/// and no error, and no `agent_end` follows. The turn is over.
fn is_local_command_result(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("prompt_result")
        && event.get("agentInvoked").and_then(Value::as_bool) == Some(false)
        && event.get("status").and_then(Value::as_str) != Some("error")
}

fn is_terminal_prompt_result_error(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("prompt_result")
        && event.get("status").and_then(Value::as_str) == Some("error")
        && (event.get("agentInvoked").and_then(Value::as_bool) == Some(false)
            || event.get("sessionSettled").and_then(Value::as_bool) == Some(true))
}

fn terminal_state_for_projection(
    projection: &OmpStreamProjection,
    process_succeeded: Option<bool>,
    cancel_requested: bool,
    stream_error: Option<&str>,
    output_drained: bool,
    source_bound: bool,
    source_drained: bool,
) -> (&'static str, Option<String>) {
    let evidence = crate::console_rpc::RpcTurnEvidence {
        cancelled: cancel_requested,
        error: stream_error.or(projection.native_error.as_deref()),
        exit_failed: process_succeeded == Some(false),
        output_drained,
        source_bound,
        source_drain_error: (!source_drained).then(|| {
            projection
                .persistence_notice
                .as_deref()
                .unwrap_or("OMP native session source did not drain completely")
        }),
        identity_confirmed: projection.identity_confirmed,
    };
    if let Some(outcome) = evidence.terminal_override("OMP") {
        return outcome;
    }
    if !projection.turn_settled {
        return (
            "run_failed",
            Some("OMP exited before its native turn settled".into()),
        );
    }
    if projection
        .live_text()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
        && !projection.final_assistant_elided
    {
        return (
            "run_failed",
            Some("OMP settled without a final assistant message".into()),
        );
    }
    if !matches!(
        projection.final_stop_reason.as_deref(),
        Some("stop" | "length")
    ) {
        return (
            "run_failed",
            Some("OMP settled without a successful assistant stop reason".into()),
        );
    }
    ("run_completed", None)
}

/// Report OMP's acknowledgement of the current binding's prompt once: the
/// claim marker the run's terminal event reads, and the `prompt_delivered`
/// event. Called the moment the projection shows it, before any terminal the
/// same read may post.
fn report_prompt_delivery(
    sink: &OmpPrintSink,
    projection: &mut OmpStreamProjection,
    invocation: Option<&Arc<ConsoleInvocation>>,
) {
    if !projection.prompt_acknowledged || projection.prompt_delivery_reported {
        return;
    }
    match invocation {
        Some(invocation) => sink
            .for_binding(&invocation.latest_turn())
            .post_prompt_delivered(),
        None => sink.post_prompt_delivered(),
    }
    projection.prompt_delivery_reported = true;
}

async fn publish_stdout_growth(
    sink: &mut OmpPrintSink,
    stderr_path: &Path,
    projection: &mut OmpStreamProjection,
    offset: &mut u64,
    pending: &mut Vec<u8>,
    decoder: &mut crate::console_rpc::RpcFrameDecoder,
    seq: &mut u64,
    invocation: Option<&Arc<ConsoleInvocation>>,
) -> Result<()> {
    // An acknowledgement already in the replayed stdout is reported before
    // anything this read may settle: the terminal event carries it.
    report_prompt_delivery(sink, projection, invocation);
    let lines = crate::console_adapter::read_growth(&sink.stdout_path, offset, pending)?;
    let had_lines = !lines.is_empty();
    let mut async_work_placeholder = invocation.is_some_and(|invocation| {
        invocation
            .pending_items()
            .iter()
            .any(|item| item.id == OMP_ASYNC_WORK_PLACEHOLDER_ID)
    });
    let mut last_trigger = json!({"kind": "unknown", "task_ids": [], "summary": ""});
    let mut pending_message_update: Option<(OmpPrintSink, u64, Value, OmpStreamProjection)> = None;
    for bytes in lines {
        let event: Value = match decoder.decode_line(&bytes) {
            crate::console_rpc::DecodedRpcLine::Frame { value, .. } => {
                *seq += 1;
                value
            }
            crate::console_rpc::DecodedRpcLine::Incomplete => continue,
            crate::console_rpc::DecodedRpcLine::Malformed(error) => {
                *seq += 1;
                sink.post_decode_gap(*seq, &error).await;
                anyhow::bail!("OMP JSON stream record {} is malformed: {error}", *seq);
            }
        };
        projection.apply(sink.provider_thread_id.as_deref(), &event)?;
        report_prompt_delivery(sink, projection, invocation);
        projection.thinking.observe(*seq, &event);
        if sink.provider_thread_id.is_none() {
            sink.provider_thread_id = projection.provider_thread_id.clone();
        }
        let _ = sink.ensure_transcript_binding().await?;
        let binding = invocation.map(|invocation| invocation.latest_turn());
        let event_sink = binding
            .as_ref()
            .map(|binding| sink.for_binding(binding))
            .unwrap_or_else(|| sink.clone());
        event_sink.post_live_status(&event, projection, *seq).await;

        let updates = omp_async_job_updates(&event, projection.live.closed_call_started_at());
        if !updates.is_empty() || is_omp_async_result(&event) {
            projection.has_pending_async_work = None;
        }
        if let Some(trigger) = omp_async_trigger(&event, &updates) {
            last_trigger = trigger;
        }
        if let Some(invocation) = invocation {
            if should_replace_async_placeholder(
                invocation.state(),
                async_work_placeholder,
                &updates,
            ) {
                async_work_placeholder =
                    !apply_pending_placeholder_replacement(invocation, sink, updates).await;
            } else {
                for (item, is_pending) in updates {
                    async_work_placeholder |=
                        item.id == OMP_ASYNC_WORK_PLACEHOLDER_ID && is_pending;
                    if apply_pending_update(invocation, sink, item, is_pending).await {
                        break;
                    }
                }
            }
            if event.get("type").and_then(Value::as_str) == Some("agent_start") {
                if let Some(wake) = invocation.response_started(last_trigger.clone()) {
                    sink.for_binding(&invocation.latest_turn())
                        .post_wake_signal(&wake)
                        .await;
                }
            }
            if event.get("type").and_then(Value::as_str) == Some("response")
                && event.get("command").and_then(Value::as_str) == Some("get_state")
                && event.get("success").and_then(Value::as_bool) == Some(true)
            {
                match projection.has_pending_async_work {
                    Some(true) if invocation.pending_count() == 0 => {
                        async_work_placeholder = true;
                        apply_pending_update(invocation, sink, async_work_placeholder_item(), true)
                            .await;
                    }
                    Some(false) => {
                        async_work_placeholder = false;
                        apply_pending_snapshot(invocation, sink, Vec::new(), Vec::new()).await;
                    }
                    _ => {}
                }
            }
        }
        if let Some(invocation) = invocation {
            if crate::console_rpc::is_non_text_rpc_message_update(&event) {
                // Skip non-text delta events.
            } else if event.get("type").and_then(Value::as_str) == Some("message_update") {
                if let Some((binding, routed)) = invocation.route_stream_event(*seq, event.clone())
                {
                    let bound_sink = sink.for_binding(&binding);
                    if let Some((prev_sink, prev_seq, prev_routed, prev_proj)) =
                        pending_message_update.take()
                    {
                        if prev_sink.run_id != bound_sink.run_id
                            || prev_proj.assistant_message_index
                                != projection.assistant_message_index
                        {
                            prev_sink
                                .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                                .await;
                        }
                    }
                    pending_message_update = Some((bound_sink, *seq, routed, projection.clone()));
                }
            } else {
                if let Some((prev_sink, prev_seq, prev_routed, prev_proj)) =
                    pending_message_update.take()
                {
                    prev_sink
                        .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                        .await;
                }
                if let Some((binding, routed)) = invocation.route_stream_event(*seq, event.clone())
                {
                    sink.for_binding(&binding)
                        .post_stream_event(*seq, &routed, projection)
                        .await;
                }
            }
            if (event.get("type").and_then(Value::as_str) == Some("agent_end")
                && agent_end_is_terminal(&event))
                || is_terminal_prompt_result_error(&event)
                || is_local_command_result(&event)
            {
                let binding = invocation.latest_turn();
                let cancel_requested = crate::turn_claims::default_registry()
                    .and_then(|registry| registry.read(&binding.run_id))
                    .ok()
                    .is_some_and(|claim| claim.cancel_requested_at.is_some());
                let mut turn_sink = sink.for_binding(&binding);
                let source_bound = turn_sink.ensure_transcript_binding().await.unwrap_or(false);
                let source_drained = turn_sink
                    .wait_for_source_drained(projection, source_bound)
                    .await;
                sink.source_anchor_id = turn_sink.source_anchor_id.clone();
                if source_bound {
                    turn_sink.wake_transcript_shipper().await;
                }
                let (terminal_state, reason) = terminal_state_for_projection(
                    projection,
                    Some(true),
                    cancel_requested,
                    None,
                    pending.is_empty(),
                    source_bound,
                    source_drained,
                );
                if let Some(outcome) = invocation.idle(IdleSignal {
                    terminal_state: terminal_state.to_string(),
                    exit_code: None,
                    stderr: reason.or_else(|| stderr_tail(stderr_path)),
                    terminal_reason: projection.auth_failure_reason,
                }) {
                    complete_idle(invocation, sink, outcome).await;
                }
            }
            if event.get("type").and_then(Value::as_str) == Some("session_settled") {
                apply_pending_snapshot(invocation, sink, Vec::new(), Vec::new()).await;
                async_work_placeholder = false;
            }
        } else if !crate::console_rpc::is_non_text_rpc_message_update(&event) {
            if event.get("type").and_then(Value::as_str) == Some("message_update") {
                if let Some((prev_sink, prev_seq, prev_routed, prev_proj)) =
                    pending_message_update.take()
                {
                    if prev_sink.run_id != event_sink.run_id
                        || prev_proj.assistant_message_index != projection.assistant_message_index
                    {
                        prev_sink
                            .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                            .await;
                    }
                }
                pending_message_update = Some((event_sink, *seq, event, projection.clone()));
            } else {
                if let Some((prev_sink, prev_seq, prev_routed, prev_proj)) =
                    pending_message_update.take()
                {
                    prev_sink
                        .post_stream_event(prev_seq, &prev_routed, &prev_proj)
                        .await;
                }
                event_sink.post_stream_event(*seq, &event, projection).await;
            }
        }
    }
    if let Some((prev_sink, prev_seq, prev_routed, prev_proj)) = pending_message_update.take() {
        prev_sink
            .post_stream_event(prev_seq, &prev_routed, &prev_proj)
            .await;
    }
    if let Some((thinking_seq, text)) = projection.thinking.take_unposted() {
        let thinking_sink = match invocation {
            Some(invocation) => sink.for_binding(&invocation.latest_turn()),
            None => sink.clone(),
        };
        thinking_sink.publish_thinking(
            "omp_print_stream",
            projection.provider_thread_id.as_deref(),
            thinking_seq,
            text,
        );
    }
    let _ = sink.ensure_transcript_binding().await?;
    if had_lines {
        let run_id = invocation
            .map(|invocation| invocation.latest_turn().run_id)
            .unwrap_or_else(|| sink.run_id.clone());
        if let Ok(registry) = crate::turn_claims::default_registry() {
            let _ = registry.mark_projection_checkpoint(
                &run_id,
                offset
                    .saturating_sub(pending.len() as u64)
                    .saturating_sub(decoder.buffered_bytes()),
                *seq,
            );
        }
    }
    Ok(())
}

fn replay_projection(path: &Path, limit: u64, expected: Option<&str>) -> OmpStreamProjection {
    let mut projection = OmpStreamProjection::default();
    let Ok(file) = File::open(path) else {
        return projection;
    };
    let mut bytes = Vec::new();
    if file.take(limit).read_to_end(&mut bytes).is_err() {
        return projection;
    }
    let mut decoder = crate::console_rpc::RpcFrameDecoder::default();
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let crate::console_rpc::DecodedRpcLine::Frame { value, .. } = decoder.decode_line(line) {
            let _ = projection.apply(expected, &value);
        }
    }
    projection
}

fn last_assistant_record_id(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    for line in bytes
        .rsplit(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if record.get("type").and_then(Value::as_str) == Some("message")
            && record.pointer("/message/role").and_then(Value::as_str) == Some("assistant")
        {
            if let Some(id) = record
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn matches_projection_assistant(record: &Value, projection: &OmpStreamProjection) -> bool {
    if record.get("type").and_then(Value::as_str) != Some("message")
        || record.pointer("/message/role").and_then(Value::as_str) != Some("assistant")
    {
        return false;
    }
    if let Some(expected_id) = projection.final_assistant_id.as_deref() {
        if record.get("id").and_then(Value::as_str) != Some(expected_id) {
            return false;
        }
    }
    if let Some(expected_ts) = projection.final_assistant_timestamp {
        if record.pointer("/message/timestamp").and_then(Value::as_i64) != Some(expected_ts) {
            return false;
        }
    }
    let native_text = record
        .pointer("/message")
        .map(message_text)
        .unwrap_or_default();
    let native_stop_reason = record
        .pointer("/message/stopReason")
        .and_then(Value::as_str);
    let text_matches = if projection.final_assistant_elided {
        !native_text.trim().is_empty()
    } else {
        projection.live_text() == Some(native_text.as_str())
    };
    text_matches && matches!(native_stop_reason, Some("stop" | "length"))
}

enum SourceDrainStatus {
    Drained,
    NotDrained(&'static str),
}

struct MatchedAssistant {
    id: Option<String>,
}

impl OmpPrintSink {
    fn for_binding(&self, binding: &TurnBinding) -> Self {
        let mut sink = self.clone();
        sink.run = self.run.for_binding(binding);
        sink
    }
    async fn ensure_transcript_binding(&mut self) -> Result<bool> {
        if self.binding_emitted {
            return Ok(self.provider_thread_id.is_some());
        }
        anyhow::ensure!(
            crate::omp_session::session_file_path_in_session_dir(
                &self.session_dir,
                &self.session_file,
            ),
            "OMP Console source escaped its exact invocation scope"
        );
        let expected = self
            .provider_thread_id
            .as_deref()
            .context("OMP Console has no reported native identity")?;
        let metadata = match std::fs::symlink_metadata(&self.session_file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("reading OMP native source metadata"),
        };
        if metadata.len() == 0 {
            return Ok(false);
        }
        let claim = crate::managed_source_claim::read_claim(&self.session_id)?
            .context("OMP Console has no exact source reservation")?;
        let header = crate::omp_session::verify_session_header(
            &self.session_file,
            expected,
            Some(&claim.cwd),
        )?;
        crate::managed_source_claim::confirm_identity(
            &self.session_id,
            "omp",
            &self.session_file,
            &header.native_id,
            None,
            None,
        )
        .with_context(|| {
            format!(
                "binding the OMP console source {} to {}",
                self.session_file.display(),
                header.native_id
            )
        })?;
        crate::turn_claims::default_registry()?.mark_provider_binding(
            &self.run_id,
            &header.native_id,
            Some(&self.session_file.to_string_lossy()),
        )?;
        self.post_binding(&header.native_id).await;
        self.binding_emitted = true;
        Ok(true)
    }

    async fn wait_for_source_drained(
        &mut self,
        projection: &OmpStreamProjection,
        source_bound: bool,
    ) -> bool {
        if !source_bound {
            return false;
        }
        let deadline = projection
            .expects_drained_assistant()
            .then(|| Instant::now() + SOURCE_DRAIN_GRACE);
        loop {
            match self.source_drain_status(projection) {
                Ok(SourceDrainStatus::Drained) => return true,
                Ok(SourceDrainStatus::NotDrained(reason)) => {
                    if deadline.is_some_and(|until| Instant::now() < until) {
                        tokio::time::sleep(SOURCE_DRAIN_POLL).await;
                        continue;
                    }
                    tracing::warn!(
                        session_id = %self.session_id,
                        run_id = %self.run_id,
                        session_file = %self.session_file.display(),
                        reason,
                        source_anchor_id = ?self.source_anchor_id,
                        final_assistant_id = ?projection.final_assistant_id,
                        final_assistant_timestamp = ?projection.final_assistant_timestamp,
                        final_stop_reason = ?projection.final_stop_reason,
                        has_assistant_text = projection
                            .live_text()
                            .is_some_and(|text| !text.trim().is_empty()),
                        "OMP native session source did not drain"
                    );
                    return false;
                }
                Err(error) => {
                    if deadline.is_some_and(|until| Instant::now() < until) {
                        tokio::time::sleep(SOURCE_DRAIN_POLL).await;
                        continue;
                    }
                    tracing::warn!(
                        session_id = %self.session_id,
                        run_id = %self.run_id,
                        session_file = %self.session_file.display(),
                        %error,
                        source_anchor_id = ?self.source_anchor_id,
                        final_assistant_id = ?projection.final_assistant_id,
                        final_assistant_timestamp = ?projection.final_assistant_timestamp,
                        "OMP native session source drain check failed"
                    );
                    return false;
                }
            }
        }
    }

    fn source_drain_status(
        &mut self,
        projection: &OmpStreamProjection,
    ) -> Result<SourceDrainStatus> {
        let bytes = std::fs::read(&self.session_file)?;
        if bytes.is_empty() || !bytes.ends_with(b"\n") {
            return Ok(SourceDrainStatus::NotDrained("empty_or_unterminated"));
        }
        let header = crate::omp_session::read_session_header(&self.session_file)?;
        if self.provider_thread_id.as_deref() != Some(header.native_id.as_str()) {
            return Ok(SourceDrainStatus::NotDrained("header_mismatch"));
        }
        // OMP can atomically rewrite its native JSONL (title updates, metadata
        // pruning, compaction), shifting or shrinking byte offsets. Validate the
        // file in a single pass and anchor on the prior assistant entry id
        // rather than a byte offset.
        let mut anchor_seen = false;
        let mut matched_after_anchor: Option<MatchedAssistant> = None;
        let mut matched_any: Option<MatchedAssistant> = None;
        for line in bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let record: Value = serde_json::from_slice(line)
                .context("OMP native source contains an incomplete record")?;
            let record_id = record
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            if matches_projection_assistant(&record, projection) {
                if anchor_seen {
                    matched_after_anchor = Some(MatchedAssistant {
                        id: record_id.clone(),
                    });
                }
                matched_any = Some(MatchedAssistant {
                    id: record_id.clone(),
                });
            }
            if self.source_anchor_id.is_some() && record_id == self.source_anchor_id {
                anchor_seen = true;
            }
        }
        let require_after_anchor = self.source_anchor_id.is_some() && anchor_seen;
        let matched = if require_after_anchor {
            matched_after_anchor
        } else {
            matched_any
        };
        let Some(matched) = matched else {
            let reason = if require_after_anchor {
                "no_match_after_anchor"
            } else {
                "no_matching_assistant"
            };
            return Ok(SourceDrainStatus::NotDrained(reason));
        };
        if let Some(id) = matched.id {
            self.source_anchor_id = Some(id);
        }
        Ok(SourceDrainStatus::Drained)
    }

    #[cfg(test)]
    fn source_is_drained(&mut self, projection: &OmpStreamProjection) -> Result<bool> {
        Ok(matches!(
            self.source_drain_status(projection)?,
            SourceDrainStatus::Drained
        ))
    }

    async fn post_binding(&self, provider_thread_id: &str) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": provider_thread_id,
            "source_path": self.session_file.to_string_lossy(),
        })));
    }
    /// Tell hosted that OMP took this run's prompt, so the message reads as
    /// delivered. Durable and keyed per run: a recovered monitor that posts it
    /// again changes nothing. The claim keeps the fact for the run's terminal
    /// event, which hosted may read first.
    fn post_prompt_delivered(&self) {
        if let Err(error) = crate::turn_claims::default_registry()
            .and_then(|registry| registry.record_prompt_accepted(&self.run_id))
        {
            tracing::warn!(%error, run_id = %self.run_id, "Could not record the OMP prompt as accepted");
        }
        self.post_event(&self.run_event(
            "progress_signal",
            "prompt-delivered",
            self.with_transport(json!({
                "progress_kind": PROMPT_DELIVERED_PROGRESS,
                "thread_id": self.thread_id,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "provider_thread_id": self.provider_thread_id,
            })),
        ));
    }
    async fn post_phase(&self, phase: &str, tool_name: Option<String>, activity_seq: u64) {
        self.publish_phase(
            phase,
            tool_name.as_deref(),
            Some(("activity_seq", json!(activity_seq))),
        );
    }
    /// Restate the session's status when `event` changed what is open. Every
    /// statement carries the whole of it, so the newest one is enough.
    ///
    /// `agent_start` is left to the caller: it may belong to a wake whose run
    /// is not bound yet, and this would put its phase on the run that ended.
    async fn post_live_status(&self, event: &Value, projection: &OmpStreamProjection, seq: u64) {
        if !projection.live_changed
            || event.get("type").and_then(Value::as_str) == Some("agent_start")
        {
            return;
        }
        let Some((phase, tool)) = projection.live.phase() else {
            return;
        };
        let mut live_work = projection.live.snapshot();
        // Over RPC a held message can also go in now (`deliver_queued_omp_input`).
        live_work["can_deliver_now"] = json!(live_work["unread_inputs"] != json!(0));
        self.set_live_work(live_work);
        self.post_phase(phase, tool, seq).await;
    }
    async fn post_stream_event(&self, seq: u64, event: &Value, projection: &OmpStreamProjection) {
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("stdout:{seq}"),
            self.with_transport(json!({
                "progress_kind": "omp_print_stream",
                "seq": seq,
                "thread_id": self.thread_id,
                "turn_id": self.turn_id,
                "client_request_id": self.client_request_id,
                "provider_thread_id": self.provider_thread_id,
                "assistant_message_index": projection.assistant_message_index,
                "event": crate::console_rpc::runtime_stream_event(event),
                "live_text": projection.live_text(),
            })),
        ));
    }
    async fn post_decode_gap(&self, seq: u64, error: &str) {
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("decode-gap:{seq}"),
            self.with_transport(json!({
                "progress_kind": "omp_print_decode_gap",
                "seq": seq,
                "error": error,
            })),
        ));
    }

    async fn post_delegation_snapshot(&self, snapshot: Value) {
        self.post_event(&self.delegation_event(OMP_RUNTIME_SOURCE, "omp-console", snapshot));
    }

    async fn post_wake_signal(&self, wake: &WakeRequest) {
        self.post_event(&self.wake_event(OMP_RUNTIME_SOURCE, wake));
    }

    async fn post_terminal_with_lifecycle(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        reason: Option<String>,
        invocation_state: Option<&str>,
        pending_count: Option<usize>,
        auth_failure_reason: Option<&'static str>,
    ) {
        self.persist_local_phase("finished", None, Utc::now());
        let mut payload = self.terminal_payload(
            terminal_state,
            terminal_reason_code(terminal_state, reason.as_deref(), auth_failure_reason),
            exit_code,
            reason.as_deref(),
        );
        payload["provider_thread_id"] = json!(self.provider_thread_id);
        payload["source_path"] = json!(self.session_file.to_string_lossy());
        if crate::turn_claims::default_registry()
            .and_then(|registry| registry.read(&self.run_id))
            .is_ok_and(|claim| claim.prompt_fence == crate::turn_claims::PromptFence::Accepted)
        {
            payload["prompt_delivered"] = json!(true);
        }
        let payload = self.with_invocation(payload, invocation_state, pending_count);
        self.hand_off_terminal(terminal_state, payload);
    }
    async fn wake_transcript_shipper(&self) {
        let Ok(socket_path) = crate::config::get_agent_transcript_wake_socket_path() else {
            return;
        };
        if !socket_path.exists() {
            return;
        }
        let payload = json!({"provider":"omp","path":self.session_file,"phase":"idle","session_id":self.session_id,"run_id":self.run_id,"turn_id":self.turn_id,"provider_turn_id":self.provider_thread_id,"client_request_id":self.client_request_id,"wake_reason":"turn_completed","observed_at_ms":Utc::now().timestamp_millis(),"file_len_hint":std::fs::metadata(&self.session_file).ok().map(|metadata| metadata.len())});
        let bytes = payload.to_string().into_bytes();
        let _ = tokio::task::spawn_blocking(move || {
            let mut stream = std::os::unix::net::UnixStream::connect(socket_path)?;
            stream.set_write_timeout(Some(Duration::from_millis(50)))?;
            stream.write_all(&bytes)
        })
        .await;
    }
}

#[must_use]
async fn cleanup_process_group(process_group_id: Option<i32>) -> bool {
    let Some(pgid) = process_group_id else {
        return false;
    };
    let gone = crate::console_adapter::cleanup_process_group("omp-print", Some(pgid)).await;
    gone && !crate::process_group::running_member_off_runtime(pgid).await
}

fn live_process_group_is_safe(claim: &crate::turn_claims::TurnClaim, pgid: i32) -> bool {
    if !claim.process_group_is_from_this_boot()
        || claim.process_group_id != Some(pgid)
        || !claim
            .pid
            .zip(claim.process_start_time.as_deref())
            .is_some_and(|(pid, expected_start)| {
                crate::process_identity::try_collect_process_fact(pid)
                    .is_some_and(|fact| fact.lstart == expected_start)
            })
    {
        return false;
    }
    claim.pid.and_then(crate::process_group::leader_group_for) == Some(pgid)
}

async fn cleanup_live_claim(run_id: &str) -> bool {
    let Ok(registry) = crate::turn_claims::default_registry() else {
        return false;
    };
    let Ok(claim) = registry.read(run_id) else {
        return false;
    };
    let Some(pgid) = claim.process_group_id else {
        let _ = cleanup_recorded_processes(&claim.owned_processes).await;
        return false;
    };
    let group_cleanup_verified = if live_process_group_is_safe(&claim, pgid) {
        cleanup_process_group(Some(pgid)).await
    } else {
        // Never signal a group after its recorded leader/birth identity stops
        // proving ownership. Recorded PIDs are still cleaned up individually.
        !crate::process_group::running_member_off_runtime(pgid).await
    };
    let recorded_cleanup_verified = cleanup_recorded_processes(&claim.owned_processes).await;
    // The OMP leader is this engine's child, reaped by its invocation loop, so
    // it can still be an unreaped zombie here; that is a stopped group (the
    // factory saw interrupts answered 502 for exactly this, 2026-10-08/09).
    group_cleanup_verified
        && recorded_cleanup_verified
        && !crate::process_group::running_member_off_runtime(pgid).await
}
async fn cleanup_owned_child(child: &mut Child, run_id: &str) -> bool {
    // Reap while the group is stopped: until its leader is reaped the group
    // still reads as present, and the stop would wait out its own zombie.
    let (_, reaped) = tokio::join!(
        cleanup_live_claim(run_id),
        tokio::time::timeout(Duration::from_secs(2), child.wait())
    );
    if !reaped.is_ok_and(|result| result.is_ok()) {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    cleanup_live_claim(run_id).await
}

fn refresh_owned_processes(run_id: &str) {
    let Ok(registry) = crate::turn_claims::default_registry() else {
        return;
    };
    let Ok(claim) = registry.read(run_id) else {
        return;
    };
    let (Some(pid), Some(process_group_id)) = (claim.pid, claim.process_group_id) else {
        return;
    };
    // Runs every 100 ms per live Console turn. Ownership needs only the
    // pid/ppid/pgid table and the owned pids' start times, two process-table
    // reads with no argv. Reading every process's argv twice per poll was the
    // engine's largest cost while an OMP turn ran (cinder, 2026-10-11).
    let Some(tree) = crate::process_identity::try_collect_process_tree() else {
        return;
    };
    let owned: Vec<crate::process_identity::ProcessTreeEntry> =
        crate::process_identity::owned_processes(&tree, pid, Some(process_group_id))
            .into_iter()
            .map(|(entry, _)| *entry)
            .collect();
    // Recorded children are probed too, so exited ones can be dropped.
    let mut pids: Vec<u32> = owned.iter().map(|entry| entry.pid).collect();
    pids.push(pid);
    pids.extend(claim.owned_processes.iter().map(|identity| identity.pid));
    let Some(starts) = crate::process_identity::try_collect_process_start_keys(&pids) else {
        return;
    };
    let Some(root_start) = starts.get(&pid) else {
        return;
    };
    if claim
        .process_start_time
        .as_deref()
        .is_some_and(|expected| root_start != expected)
    {
        return;
    }
    let mut observed = vec![crate::turn_claims::OwnedProcessIdentity {
        pid,
        process_group_id,
        process_start_time: Some(root_start.clone()),
    }];
    observed.extend(owned.iter().filter_map(|entry| {
        starts
            .get(&entry.pid)
            .map(|start| crate::turn_claims::OwnedProcessIdentity {
                pid: entry.pid,
                process_group_id: entry.pgid,
                process_start_time: Some(start.clone()),
            })
    }));
    let exited: Vec<crate::turn_claims::OwnedProcessIdentity> = claim
        .owned_processes
        .iter()
        .filter(|identity| {
            identity
                .process_start_time
                .as_deref()
                .is_some_and(|recorded| {
                    starts.get(&identity.pid).map(String::as_str) != Some(recorded)
                })
        })
        .cloned()
        .collect();
    // Nothing new and nothing exited: skip the locked claim rewrite.
    if exited.is_empty()
        && observed
            .iter()
            .all(|identity| claim.owned_processes.contains(identity))
    {
        return;
    }
    let _ = registry.record_owned_processes(run_id, observed, &exited);
}

fn recorded_process_matches(
    identity: &crate::turn_claims::OwnedProcessIdentity,
) -> Result<Option<bool>> {
    let Some(expected_start) = identity.process_start_time.as_deref() else {
        return Ok(Some(false));
    };
    match crate::process_identity::inspect_process_fact(identity.pid) {
        // An unreaped zombie has exited; only its parent's wait is pending. A
        // stopped (`T`) process has not, so this is not `is_stopped_or_zombie`.
        crate::process_identity::ProcessFactLookup::Present(fact) => Ok(Some(
            fact.lstart == expected_start && !fact.stat.starts_with('Z'),
        )),
        crate::process_identity::ProcessFactLookup::Absent => Ok(Some(false)),
        crate::process_identity::ProcessFactLookup::Unavailable => {
            Err(anyhow::anyhow!("process identity probe unavailable"))
        }
    }
}

async fn cleanup_recorded_processes(
    owned_processes: &[crate::turn_claims::OwnedProcessIdentity],
) -> bool {
    let mut live = Vec::new();
    let mut identity_failure = false;
    for identity in owned_processes {
        match recorded_process_matches(identity) {
            Ok(Some(true)) => live.push(identity.clone()),
            Ok(Some(false)) => {}
            Ok(None) => {}
            Err(_) => identity_failure = true,
        }
    }
    for identity in &live {
        unsafe {
            libc::kill(identity.pid as libc::pid_t, libc::SIGTERM);
        }
    }
    let deadline = Instant::now() + crate::process_group::DEFAULT_GRACE;
    loop {
        live.retain(|identity| match recorded_process_matches(identity) {
            Ok(Some(matches)) => matches,
            Ok(None) => false,
            Err(_) => {
                identity_failure = true;
                false
            }
        });
        if live.is_empty() {
            return !identity_failure;
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    for identity in &live {
        match recorded_process_matches(identity) {
            Ok(Some(true)) => unsafe {
                libc::kill(identity.pid as libc::pid_t, libc::SIGKILL);
            },
            Ok(Some(false)) | Ok(None) => {}
            Err(_) => identity_failure = true,
        }
    }
    let deadline = Instant::now() + crate::process_group::KILL_CONFIRM_BUDGET;
    loop {
        live.retain(|identity| match recorded_process_matches(identity) {
            Ok(Some(matches)) => matches,
            Ok(None) => false,
            Err(_) => {
                identity_failure = true;
                false
            }
        });
        if live.is_empty() {
            return !identity_failure;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn recovered_process_group_is_safe(claim: &crate::turn_claims::TurnClaim, pgid: i32) -> bool {
    if !claim.process_group_is_from_this_boot() {
        return false;
    }
    if claim.process_group_id != Some(pgid) {
        return false;
    }
    let (Some(pid), Some(expected_start)) = (claim.pid, claim.process_start_time.as_deref()) else {
        return false;
    };
    crate::process_identity::try_collect_process_fact(pid)
        .is_some_and(|fact| fact.lstart == expected_start)
        && crate::process_group::leader_group_for(pid) == Some(pgid)
}

async fn cleanup_recovered_process_group(
    run_id: &str,
    fallback_claim: &crate::turn_claims::TurnClaim,
    process_group_id: Option<i32>,
) -> bool {
    // Descendant refreshes and terminal projection can race teardown. Always
    // reload the claim so cleanup consumes the final owned-process inventory.
    let claim = crate::turn_claims::default_registry()
        .and_then(|registry| registry.read(run_id))
        .unwrap_or_else(|_| fallback_claim.clone());
    let Some(pgid) = claim.process_group_id.or(process_group_id) else {
        return false;
    };
    let group_cleanup_verified = if recovered_process_group_is_safe(&claim, pgid) {
        cleanup_process_group(Some(pgid)).await
    } else {
        !crate::process_group::running_member_off_runtime(pgid).await
    };
    // A dead leader or surviving old group must not short-circuit the exact
    // PID/birth-identity cleanup for descendants that changed process group.
    let recorded_cleanup_verified = cleanup_recorded_processes(&claim.owned_processes).await;
    group_cleanup_verified
        && recorded_cleanup_verified
        && !crate::process_group::running_member_off_runtime(pgid).await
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
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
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
    use tokio::process::Command;

    /// Start a turn and wait until OMP has its prompt (or delivery failed),
    /// the moment the old synchronous start returned.
    async fn start_delivered(config: OmpPrintRunConfig) -> Result<OmpPrintRunSummary> {
        delivered(start_omp_print_turn(config).await?).await
    }

    fn golden_omp_sink(home: &crate::console_sink_golden::GoldenHome) -> OmpPrintSink {
        use crate::console_sink_golden::*;
        OmpPrintSink {
            run: ConsoleRun {
                provider: &OMP_CONSOLE,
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
            session_file: home.temp.path().join("sessions/native.jsonl"),
            provider_thread_id: Some(PROVIDER_THREAD.to_string()),
            source_anchor_id: None,
            binding_emitted: false,
        }
    }

    /// OMP serializes `message_start` from the partial message after the
    /// provider has already written the first chunk into it, then sends that
    /// chunk again as the first `text_delta`. Seen on 2026-12-09 with the real
    /// OMP on the scripted model: the live reply read "PROOFSTARTPROOFSTART".
    #[test]
    fn a_first_chunk_in_message_start_and_its_delta_is_shown_once() {
        let start = json!({"type": "message_start", "message": {"role": "assistant", "content": [
            {"type": "text", "text": "PROOFSTART"}
        ]}});
        // RPC mode: every update restates the message.
        let mut projection = OmpStreamProjection::default();
        projection.apply(None, &start).unwrap();
        for (kind, delta, so_far) in [
            ("text_start", "", "PROOFSTART"),
            ("text_delta", "PROOFSTART", "PROOFSTART"),
            ("text_delta", " one two", "PROOFSTART one two"),
        ] {
            let update = json!({"type": "message_update",
                "message": {"role": "assistant", "content": [{"type": "text", "text": so_far}]},
                "assistantMessageEvent": {"type": kind, "contentIndex": 0, "delta": delta}});
            projection.apply(None, &update).unwrap();
        }
        assert_eq!(projection.live_text(), Some("PROOFSTART one two"));

        // A stream whose updates carry only the delta.
        let mut projection = OmpStreamProjection::default();
        projection.apply(None, &start).unwrap();
        for (kind, delta) in [
            ("text_start", ""),
            ("text_delta", "PROOFSTART"),
            ("text_delta", " one two"),
        ] {
            let update = json!({"type": "message_update", "message": {"role": "assistant"},
                "assistantMessageEvent": {"type": kind, "contentIndex": 0, "delta": delta}});
            projection.apply(None, &update).unwrap();
        }
        assert_eq!(projection.live_text(), Some("PROOFSTART one two"));
    }

    /// The reply message of a real `omp/19.4.9 --mode rpc` turn on the
    /// scripted model (cube-proof, 2026-12-09): `message_start` already holds
    /// the text its first `text_delta` sends again. The live text must only
    /// ever be a start of the saved reply, with the stream's own updates and
    /// with the restated message stripped from them.
    #[test]
    fn a_real_omp_stream_never_shows_text_twice() {
        let events: Vec<Value> =
            include_str!("../tests/fixtures/omp_rpc/first-chunk-in-message-start.jsonl")
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
        let saved = message_text(&events.last().unwrap()["message"]);
        assert!(saved.starts_with("text\n<system-reminder>"));
        for strip_message in [false, true] {
            let mut projection = OmpStreamProjection::default();
            for event in &events {
                let mut event = event.clone();
                if strip_message && event["type"] == "message_update" {
                    event["message"] = json!({"role": "assistant"});
                }
                projection.apply(None, &event).unwrap();
                let live = projection.live_text().unwrap();
                assert!(
                    saved.starts_with(live),
                    "after {} live text is not a start of the saved reply: {:?}",
                    event["assistantMessageEvent"]["type"],
                    &live[..live.len().min(80)]
                );
            }
            assert_eq!(projection.live_text(), Some(saved.as_str()));
        }
    }

    #[test]
    fn console_sink_golden_omp() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("omp");
        let sink = golden_omp_sink(&home);
        let projection = OmpStreamProjection {
            assistant_message_index: 3,
            current_assistant: Some("partial answer".into()),
            ..OmpStreamProjection::default()
        };
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_binding(PROVIDER_THREAD).await;
            sink.post_phase("running", Some("bash".to_string()), 7)
                .await;
            sink.post_stream_event(
                1,
                &json!({"type": "message_update", "delta": "x"}),
                &projection,
            )
            .await;
            sink.post_decode_gap(2, "bad json").await;
            sink.post_delegation_snapshot(
                json!({"observed_at": "2026-10-07T00:00:00Z", "agents": []}),
            )
            .await;
            sink.post_wake_signal(&WakeRequest {
                invocation_id: LAUNCH.to_string(),
                wake_id: "golden-wake".to_string(),
                provider_thread_id: PROVIDER_THREAD.to_string(),
                trigger: json!({"kind": "async_job"}),
            })
            .await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal_with_lifecycle(
                "run_failed",
                Some(1),
                Some("401 Unauthorized".to_string()),
                Some("parked"),
                Some(1),
                None,
            )
            .await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("omp", &captured);
    }

    #[tokio::test]
    #[ignore = "requires an authenticated stock omp and spends provider tokens"]
    async fn installed_omp_completes_and_resumes_through_production_console_adapter() {
        // A fresh launch must let stock OMP create and report its native
        // source; cold resume must use that exact provider-authored file.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
            std::env::remove_var(crate::omp_session::OMP_SESSION_DIR_ENV);
            std::env::remove_var(crate::omp_session::OMP_DATA_DIR_ENV);
            std::env::remove_var(crate::omp_session::OMP_CONFIG_DIR_ENV);
        }
        let omp_bin = std::env::var("LONGHOUSE_OMP_BIN").unwrap_or_else(|_| "omp".to_string());
        let model = std::env::var("LONGHOUSE_OMP_CANARY_MODEL")
            .unwrap_or_else(|_| "openrouter/deepseek/deepseek-v4.1-flash".to_string());
        let marker = format!("LH_OMP_CONSOLE_{}", Uuid::new_v4().simple());
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let session_root = crate::omp_session::session_dir_for_launch(temp.path(), None).unwrap();
        struct Turn {
            summary: OmpPrintRunSummary,
            provider_thread_id: String,
        }

        #[allow(clippy::too_many_arguments)]
        async fn run_turn(
            omp_bin: &str,
            model: &str,
            cwd: &Path,
            session_dir: Option<&Path>,
            session_id: &str,
            thread_id: &str,
            prompt: String,
            resume: Option<(String, PathBuf)>,
        ) -> Turn {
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
                        "omp",
                    )
                    .unwrap(),
                crate::turn_claims::ClaimOutcome::Acquired
            ));
            let (resume_provider_thread_id, resume_session_file) = match resume {
                Some((native_id, path)) => (Some(native_id), Some(path)),
                None => (None, None),
            };
            let summary = start_delivered(OmpPrintRunConfig {
                session_id: session_id.to_string(),
                thread_id: thread_id.to_string(),
                turn_id: Some(turn_id),
                run_id,
                client_request_id: Some(client_request_id),
                cwd: cwd.to_path_buf(),
                omp_bin: omp_bin.to_string(),
                prompt,
                image_paths: Vec::new(),
                model: Some(model.to_string()),
                effort: None,
                profile: None,
                session_dir: session_dir.map(Path::to_path_buf),
                resume_provider_thread_id,
                resume_session_file,
                origin: "user".to_string(),
                wake_id: None,
                invocation_id: None,
                machine_name: "omp-console-canary".to_string(),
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
                    assert_eq!(
                        claim.result.as_ref().unwrap()["terminal_state"],
                        "run_completed",
                        "stdout={}\nstderr={}",
                        std::fs::read_to_string(&summary.stdout_path).unwrap_or_default(),
                        std::fs::read_to_string(&summary.stderr_path).unwrap_or_default(),
                    );
                    let provider_thread_id = claim.provider_thread_id.expect("OMP binding");
                    return Turn {
                        summary,
                        provider_thread_id,
                    };
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "OMP Console canary timed out: stderr={}",
                    std::fs::read_to_string(&summary.stderr_path).unwrap_or_default()
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let first = run_turn(
            &omp_bin,
            &model,
            temp.path(),
            None,
            &session_id,
            &thread_id,
            format!("Remember {marker}. Reply with exactly {marker} and nothing else. Do not use tools."),
            None,
        )
        .await;
        let first_file = PathBuf::from(&first.summary.session_file);
        assert!(std::fs::read_to_string(&first_file)
            .unwrap()
            .contains(&marker));
        assert!(
            !first
                .summary
                .argv
                .iter()
                .any(|argument| argument == "--resume"),
            "fresh Console launch must let OMP create its native session"
        );
        assert!(
            !first
                .summary
                .argv
                .iter()
                .any(|argument| argument == "--session-dir"),
            "unredirected Console launch must let OMP file in its canonical-cwd bucket"
        );
        assert!(
            crate::omp_session::session_file_path_in_session_dir(&session_root, &first_file),
            "fresh OMP source must live in a bucket under the archive root"
        );
        assert_eq!(
            first_file.parent(),
            Some(Path::new(&first.summary.session_dir)),
            "summary session_dir narrows to the canonical-cwd bucket"
        );
        assert_ne!(
            Path::new(&first.summary.session_dir),
            session_root.as_path(),
            "transcript must be inside the cwd bucket, not flat in the root"
        );
        let workspace = temp.path().display().to_string();
        crate::omp_session::verify_exact_session_file(
            &first_file,
            &first.provider_thread_id,
            Some(workspace.as_str()),
        )
        .expect("fresh OMP source has the provider's exact native header");

        let second = run_turn(
            &omp_bin,
            &model,
            temp.path(),
            None,
            &session_id,
            &thread_id,
            "Reply with exactly the marker from the previous turn and nothing else. Do not use tools."
                .to_string(),
            Some((first.provider_thread_id.clone(), first_file.clone())),
        )
        .await;
        assert_eq!(second.provider_thread_id, first.provider_thread_id);
        assert_eq!(second.summary.session_file, first.summary.session_file);
        let first_file_arg = first_file.to_string_lossy();
        assert!(second
            .summary
            .argv
            .windows(2)
            .any(|pair| { pair[0] == "--resume" && pair[1] == first_file_arg.as_ref() }));
        assert!(
            second
                .summary
                .argv
                .iter()
                .any(|argument| argument == "--continue"),
            "exact cold resume must continue the retained native session"
        );
        let history = std::fs::read_to_string(&first_file).unwrap();
        assert!(history.matches(&marker).count() >= 3, "{history}");

        for turn in [&first, &second] {
            let _ = crate::console_adapter::cleanup_process_group(
                "omp-console-canary",
                turn.summary.process_group_id,
            )
            .await;
        }
        let _ = std::fs::remove_dir_all(&first.summary.session_dir);
        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    // 2026-12-15 cube-ws: a host IO stall held OMP in one startup step past
    // the ready deadline. The stderr it left is this, verbatim.
    const STALLED_START_STDERR: &str = "Still starting after 15s \u{2014} phase: capability:extension-modules:native\n  logs: /home/u/.omp/logs/omp.2026-12-15.3131936.log \u{b7} re-run with PI_DEBUG_STARTUP=1 for streaming phase markers\n";

    #[test]
    fn provider_error_line_skips_the_startup_log_hint() {
        assert_eq!(
            provider_error_line(STALLED_START_STDERR).as_deref(),
            Some("Still starting after 15s \u{2014} phase: capability:extension-modules:native")
        );
    }

    #[tokio::test]
    async fn the_ready_wait_ends_on_ready_however_late() {
        let temp = tempfile::tempdir().unwrap();
        let stdout_path = temp.path().join("stdout.log");
        std::fs::write(&stdout_path, "").unwrap();
        // Ready arrives late, as it did behind cube's stalled disk.
        let started = Instant::now();
        let mut child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(r#"sleep 0.4; printf '{"type":"ready"}\n' > "$0"; exec sleep 30"#)
            .arg(&stdout_path)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        wait_for_rpc_ready(&mut child, &stdout_path).await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(400));
        assert!(
            child.try_wait().unwrap().is_none(),
            "ready, not exit, ended the wait"
        );
        let _ = child.kill().await;
    }

    #[tokio::test]
    async fn the_ready_wait_ends_when_the_process_exits() {
        let temp = tempfile::tempdir().unwrap();
        let stdout_path = temp.path().join("stdout.log");
        std::fs::write(&stdout_path, "").unwrap();
        let mut child = tokio::process::Command::new("false").spawn().unwrap();
        let error = wait_for_rpc_ready(&mut child, &stdout_path)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("OMP exited (exit status: 1) before it was ready"),
            "{error}"
        );
    }

    #[test]
    fn provider_error_line_names_the_failure_not_the_stack() {
        let tail = "192939 |         throw new Error(`Cannot resume`);\n                       ^\nerror: Cannot resume session \"/s.jsonl\": the session file holds no entries.\n      at #mt (/$bunfs/root/omp:192939:15)\n";
        assert_eq!(
            provider_error_line(tail).as_deref(),
            Some("error: Cannot resume session \"/s.jsonl\": the session file holds no entries.")
        );
        assert_eq!(
            provider_error_line("plain last line\n").as_deref(),
            Some("plain last line")
        );
        assert_eq!(provider_error_line(" \n"), None);
        assert_eq!(
            provider_error_line("Session refused\n    at open (/omp:1:1)\n").as_deref(),
            Some("Session refused")
        );
        // 2026-12-11 cinder: OMP printed the missing-model line followed by a CLI search hint.
        let model_not_found = "Failed to load extension ~/.omp/plugins/sol-pi/index.ts\nModel \"global.openai.gpt-6.3-astra\" not found\n\nRun `omp models find <pattern>` to search, or `omp models` to list all.\n";
        assert_eq!(
            provider_error_line(model_not_found).as_deref(),
            Some("Model \"global.openai.gpt-6.3-astra\" not found")
        );
        // If only a hint line was emitted, keep it rather than returning None.
        assert_eq!(
            provider_error_line("Run `omp models` to list all.\n").as_deref(),
            Some("Run `omp models` to list all.")
        );
    }
    use crate::console_lifecycle::conformance::{
        self, LifecycleScenario, ScenarioFuture, ScenarioOutcome, ScenarioRunner,
    };
    #[test]
    fn stock_omp_console_builds_rpc_args_for_exact_resume() {
        let overlay = Path::new("/run/omp-helm-config.yml");
        let args = build_omp_args(
            Some("gpt-5.2"),
            None,
            Some("work"),
            Some(Path::new("/sessions")),
            Some(Path::new("/sessions/exact.jsonl")),
            Some(overlay),
            true,
        );
        assert_eq!(
            args,
            vec![
                "--mode",
                "rpc",
                "--auto-approve",
                "--no-ui",
                "--session-dir",
                "/sessions",
                "--resume",
                "/sessions/exact.jsonl",
                "--continue",
                "--config",
                "/run/omp-helm-config.yml",
                "--profile",
                "work",
                "--model",
                "gpt-5.2",
            ]
        );
        // The prompt (and any image) is a stdin command, never argv.
        assert!(!args
            .iter()
            .any(|arg| arg == "-p" || arg == "--" || arg.starts_with('@')));
        assert!(!args.iter().any(|arg| matches!(
            arg.as_str(),
            "--no-tools" | "--no-extensions" | "--no-skills"
        )));

        let default_fresh = build_omp_args(None, None, None, None, None, Some(overlay), true);
        assert_eq!(
            default_fresh,
            vec![
                "--mode",
                "rpc",
                "--auto-approve",
                "--no-ui",
                "--config",
                "/run/omp-helm-config.yml"
            ]
        );

        let with_effort = build_omp_args(
            Some("cursor/gemini-4-neon:low"),
            Some("high"),
            None,
            None,
            None,
            Some(overlay),
            true,
        );
        assert!(with_effort
            .windows(2)
            .any(|w| w == ["--model", "cursor/gemini-4-neon"]));
        assert!(with_effort.windows(2).any(|w| w == ["--thinking", "high"]));
    }

    #[test]
    fn help_text_decides_whether_no_ui_is_advertised() {
        let current = "      --mode=<value>   Output mode: text, json, rpc, or rpc-ui\n      --no-ui          With --mode rpc: run extensions headless\n";
        let old = "      --mode=<value>   Output mode: text, json, rpc, or rpc-ui\n      --no-tools       Disable all built-in tools\n";
        assert!(help_advertises_no_ui(current));
        assert!(!help_advertises_no_ui(old));
        // A mention in prose is not the flag.
        assert!(!help_advertises_no_ui("use --no-ui to hide dialogs"));
    }

    const NO_UI_HELP_LINE: &str = "      --no-ui          With --mode rpc: run extensions headless";
    const OLD_HELP_LINE: &str = "      --no-tools       Disable all built-in tools";

    /// A fake `omp` whose `--help` prints one flag line. The length differs
    /// between the two lines so a same-second rewrite still changes identity.
    fn write_fake_omp_help(path: &Path, flag_line: &str) {
        std::fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{flag_line}'\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn no_ui_probe_follows_the_executable_replaced_at_the_same_path() {
        let temp = tempfile::tempdir().unwrap();
        let fake_omp = temp.path().join("omp");
        write_fake_omp_help(&fake_omp, NO_UI_HELP_LINE);
        let path = fake_omp.to_string_lossy().into_owned();
        assert!(omp_supports_no_ui(&path));
        // Same path, new file: the cached answer for the old identity must not
        // be reused, and this happens well inside the 600 s TTL.
        write_fake_omp_help(&fake_omp, OLD_HELP_LINE);
        assert!(!omp_supports_no_ui(&path));
    }

    #[test]
    fn no_ui_probe_answers_independently_for_different_executables() {
        let temp = tempfile::tempdir().unwrap();
        let with_ui = temp.path().join("with-ui");
        let without_ui = temp.path().join("without-ui");
        std::fs::create_dir_all(&with_ui).unwrap();
        std::fs::create_dir_all(&without_ui).unwrap();
        write_fake_omp_help(&with_ui.join("omp"), NO_UI_HELP_LINE);
        write_fake_omp_help(&without_ui.join("omp"), OLD_HELP_LINE);
        let new_path = with_ui.join("omp").to_string_lossy().into_owned();
        let old_path = without_ui.join("omp").to_string_lossy().into_owned();
        assert!(omp_supports_no_ui(&new_path));
        assert!(!omp_supports_no_ui(&old_path));
        assert!(omp_supports_no_ui(&new_path));
    }

    #[test]
    fn a_local_command_result_ends_the_turn_and_an_error_still_fails() {
        assert!(is_local_command_result(
            &json!({"type":"prompt_result","id":"1","agentInvoked":false})
        ));
        assert!(!is_local_command_result(
            &json!({"type":"prompt_result","agentInvoked":true})
        ));
        assert!(!is_local_command_result(
            &json!({"type":"prompt_result","agentInvoked":false,"status":"error"})
        ));
    }

    #[test]
    fn provider_auth_reason_uses_structured_prompt_result_fixtures() {
        let cases = [
            (
                include_str!("../tests/fixtures/provider_auth/omp-missing-key.json"),
                crate::provider_auth::AUTH_MISSING,
            ),
            (
                include_str!("../tests/fixtures/provider_auth/omp-invalid-key.json"),
                crate::provider_auth::AUTH_INVALID,
            ),
            (
                include_str!("../tests/fixtures/provider_auth/omp-helper-failed.json"),
                crate::provider_auth::AUTH_HELPER_FAILED,
            ),
        ];
        for (fixture, expected_reason) in cases {
            let event: Value = serde_json::from_str(fixture).unwrap();
            let mut projection = OmpStreamProjection::default();
            projection.apply(None, &event).unwrap();
            assert_eq!(projection.auth_failure_reason, Some(expected_reason));
            assert_eq!(
                terminal_reason_code(
                    "run_failed",
                    projection.native_error.as_deref(),
                    projection.auth_failure_reason,
                ),
                expected_reason
            );
        }

        let generic = json!({
            "type": "prompt_result",
            "status": "error",
            "error": {"message": "401 Unauthorized"}
        });
        let mut projection = OmpStreamProjection::default();
        projection.apply(None, &generic).unwrap();
        assert_eq!(projection.auth_failure_reason, None);
        assert_eq!(
            terminal_reason_code("run_failed", projection.native_error.as_deref(), None),
            "run_failed"
        );
        assert_eq!(
            terminal_reason_code(
                "run_completed",
                None,
                Some(crate::provider_auth::AUTH_MISSING)
            ),
            "run_completed"
        );
    }

    #[test]
    fn a_retry_that_succeeds_after_a_refused_attempt_is_not_a_failure() {
        let mut projection = OmpStreamProjection {
            identity_confirmed: true,
            ..OmpStreamProjection::default()
        };
        for event in [
            json!({"type":"agent_start"}),
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            json!({"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"429 slow down"}}),
            json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
            json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}}),
            json!({"type":"agent_end"}),
            json!({"type":"session_settled"}),
        ] {
            projection.apply(None, &event).unwrap();
        }
        assert_eq!(projection.native_error, None);
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, true).0,
            "run_completed"
        );
    }

    #[test]
    fn session_settled_is_distinct_from_response_end() {
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("01a0e975-6956-7480-b292-42c7635c1b83"),
                &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "01a0e975-6956-7480-b292-42c7635c1b83"}}),
            )
            .unwrap();
        assert!(projection.identity_confirmed);
        assert!(OmpStreamProjection::default()
            .apply(
                Some("other"),
                &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "01a0e975-6956-7480-b292-42c7635c1b83"}}),
            )
            .is_err());
        projection
            .apply(None, &json!({"type": "agent_start"}))
            .unwrap();
        assert!(!projection.turn_settled);
        projection
            .apply(None, &json!({"type": "session_settled"}))
            .unwrap();
        assert!(projection.session_settled);
        assert!(!projection.turn_settled);
        projection
            .apply(None, &json!({"type": "agent_end"}))
            .unwrap();
        assert!(projection.turn_settled);
        let mut refused = OmpStreamProjection::default();
        refused
            .apply(None, &json!({"id": "longhouse-prompt", "type": "response", "command": "prompt", "success": false, "error": "no model"}))
            .unwrap();
        assert!(refused.rpc_rejected);
        assert_eq!(refused.native_error.as_deref(), Some("no model"));
    }
    #[test]
    fn async_placeholder_replacement_merges_two_jobs() {
        let launch_id = Uuid::new_v4().to_string();
        let provider_thread_id = Uuid::new_v4().to_string();
        let invocation = Arc::new(ConsoleInvocation::new(
            "omp",
            provider_thread_id,
            launch_id,
            1,
            1,
            TurnBinding {
                run_id: "run-1".to_string(),
                turn_id: None,
                client_request_id: None,
                origin: TurnOrigin::User,
            },
            Arc::new(crate::console_rpc::ConsoleRpcInput::new(PathBuf::new())),
        ));
        invocation.set_self_starting(crate::console_lifecycle::SelfStart::ForPendingWork);
        invocation.replace_pending(vec![async_work_placeholder_item()], vec![]);
        let job1 = PendingItem {
            id: "job-1".to_string(),
            kind: "shell".to_string(),
            status: "running".to_string(),
            description: Some("first background command".to_string()),
            ..Default::default()
        };
        let job2 = PendingItem {
            id: "job-2".to_string(),
            kind: "shell".to_string(),
            status: "running".to_string(),
            description: Some("second background command".to_string()),
            ..Default::default()
        };
        let updates = vec![(job1.clone(), true), (job2.clone(), true)];

        assert!(should_replace_async_placeholder(
            InvocationState::Responding,
            true,
            &updates
        ));
        let (changed, close) =
            invocation.replace_pending_placeholder(OMP_ASYNC_WORK_PLACEHOLDER_ID, updates);
        assert!(changed);
        assert!(!close);
        assert_eq!(invocation.pending_count(), 2);
        assert_eq!(
            invocation.remove_pending_item(OMP_ASYNC_WORK_PLACEHOLDER_ID),
            (false, false)
        );

        let idle = invocation
            .idle(IdleSignal {
                terminal_state: "run_completed".to_string(),
                exit_code: Some(0),
                stderr: None,
                terminal_reason: None,
            })
            .unwrap();
        assert_eq!(idle.invocation_state, InvocationState::Parked);

        let (changed, close) = invocation.update_pending_item(
            PendingItem {
                status: "completed".to_string(),
                ..job1
            },
            false,
        );
        assert!(changed);
        assert!(!close);
        assert_eq!(invocation.pending_count(), 1);
        assert_eq!(invocation.state(), InvocationState::Parked);

        let (changed, close) = invocation.update_pending_item(
            PendingItem {
                status: "completed".to_string(),
                ..job2
            },
            false,
        );
        assert!(changed);
        // OMP is about to answer the finished job with a run of its own, so
        // the drain starts the quiet fence instead of closing.
        assert!(!close);
        assert_eq!(invocation.pending_count(), 0);
        assert_eq!(invocation.state(), InvocationState::Parked);
        assert!(!invocation.try_drain_close());
        std::thread::sleep(crate::console_lifecycle::drain_fence() + Duration::from_millis(50));
        assert!(invocation.try_drain_close());
        assert_eq!(invocation.state(), InvocationState::Closed);
    }

    #[test]
    fn ordinary_agent_end_is_terminal_but_explicit_continuation_is_not() {
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                None,
                &json!({"type":"session","id":"01a08857-826d-72f6-b816-672b54116504"}),
            )
            .unwrap();
        projection
            .apply(None, &json!({"type":"agent_start"}))
            .unwrap();
        projection.apply(None, &json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stopReason":"stop"}})).unwrap();
        projection
            .apply(None, &json!({"type":"agent_settled"}))
            .unwrap();
        projection
            .apply(None, &json!({"type":"session_stop"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, true).0,
            "run_failed"
        );
        projection
            .apply(None, &json!({"type":"agent_end","willContinue":true}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, true).0,
            "run_failed"
        );
        projection
            .apply(
                None,
                &json!({"type":"agent_end","isTerminal":false,"willContinue":false}),
            )
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, false)
                .0,
            "run_failed"
        );
        projection
            .apply(None, &json!({"type":"agent_end"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, true).0,
            "run_completed"
        );
    }

    fn write_fake_omp(path: &Path) {
        std::fs::write(
            path,
            r##"#!/usr/bin/env python3
import base64
import json
import os
import signal
import subprocess
import sys
import threading
import time
import uuid
args = sys.argv[1:]
if "--help" in args:
    print("--no-ui")
    sys.exit(0)
if "--version" in args:
    print("18.7.0")
    sys.exit(0)
# Pre-ready behaviours, chosen by model name: exit naming a reason, or start
# and never become ready (a stalled host, a wedged provider).
model = args[args.index("--model") + 1] if "--model" in args else ""
if model == "fail-before-ready":
    print("error: model fail-before-ready is not configured", file=sys.stderr)
    sys.exit(3)
if model == "hang-before-ready":
    time.sleep(3600)
    sys.exit(0)

if "--resume" in args:
    source = args[args.index("--resume") + 1]
    if not os.path.isfile(source) or os.path.getsize(source) == 0:
        print("strict resume requires an existing native source", file=sys.stderr)
        sys.exit(23)
    with open(source, "r", encoding="utf-8") as stream:
        session_header = json.loads(stream.readline())
    if session_header.get("type") != "session" or not session_header.get("id"):
        print("strict resume requires a valid native session header", file=sys.stderr)
        sys.exit(24)
    native_id = session_header["id"]
else:
    if "--session-dir" in args:
        session_dir = args[args.index("--session-dir") + 1]
    else:
        xdg = os.environ.get("XDG_DATA_HOME") or os.path.join(os.environ.get("HOME", "/tmp"), ".local", "share")
        omp_data = os.path.join(xdg, "omp")
        profile = args[args.index("--profile") + 1] if "--profile" in args else os.environ.get("OMP_PROFILE", "")
        if os.path.isdir(omp_data):
            root = os.path.join(omp_data, "profiles", profile, "sessions") if profile else os.path.join(omp_data, "sessions")
        else:
            home_omp = os.path.join(os.environ.get("HOME", "/tmp"), ".omp")
            root = os.path.join(home_omp, "profiles", profile, "agent", "sessions") if profile else os.path.join(home_omp, "agent", "sessions")
        bucket = "--" + os.path.realpath(os.getcwd()).strip("/").replace("/", "-") + "--"
        session_dir = os.path.join(root, bucket)
        os.makedirs(session_dir, exist_ok=True)
    native_id = str(uuid.uuid4())
    source = os.path.join(
        session_dir,
        "2026-10-06T10-00-00-000Z_" + native_id + ".jsonl",
    )
    session_header = {}
    # A fresh native source is lazy: get_state names it before first input.
header = {
    "type": "session",
    "version": 3,
    "id": native_id,
    "timestamp": "2026-09-09T22:43:51.533Z",
    "cwd": os.getcwd(),
}
with open(source + ".starts", "a", encoding="utf-8") as stream:
    stream.write(str(os.getpid()) + "\n")
write_lock = threading.Lock()
protocol_version = 1
chunk_sequence = 0
RPC_FRAME_LIMIT = 1024 * 1024
RPC_CHUNK_PAYLOAD = 256 * 1024
pending_jobs = set()
if session_header.get("longhouse_test_pending"):
    pending_jobs.add("job-0")
active_response = None
def out(event):
    global chunk_sequence
    with write_lock:
        payload = json.dumps(event, separators=(",", ":")).encode("utf-8")
        if protocol_version == 2 and len(payload) + 1 > RPC_FRAME_LIMIT:
            chunk_sequence += 1
            pieces = [payload[i:i + RPC_CHUNK_PAYLOAD] for i in range(0, len(payload), RPC_CHUNK_PAYLOAD)]
            for index, piece in enumerate(pieces):
                chunk = {
                    "type": "rpc_chunk",
                    "chunkId": "rpc-" + str(chunk_sequence),
                    "index": index,
                    "count": len(pieces),
                    "byteLength": len(payload),
                    "data": base64.b64encode(piece).decode("ascii"),
                }
                print(json.dumps(chunk, separators=(",", ":")), flush=True)
        else:
            print(payload.decode("utf-8"), flush=True)
def append_native(message):
    if not os.path.exists(source):
        with open(source, "x", encoding="utf-8") as stream:
            stream.write(json.dumps(header, separators=(",", ":")) + "\n")
    with open(source, "a", encoding="utf-8") as stream:
        stream.write(json.dumps({
            "type": "message",
            "id": message["id"],
            "message": message,
        }, separators=(",", ":")) + "\n")
def user_message(text):
    append_native({
        "id": str(uuid.uuid4()),
        "role": "user",
        "content": [{"type": "text", "text": text}],
    })
def assistant_message(text, start=True):
    message_id = str(uuid.uuid4())
    message = {
        "role": "assistant",
        "content": [{"type": "text", "text": text}],
        "stopReason": "stop",
    }
    append_native(dict(message, id=message_id))
    if start:
        out({"type": "agent_start"})
    out({"type": "message_start", "message": {"role": "assistant", "content": []}})
    out({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": text}})
    out({"type": "message_end", "message": dict(message, id=message_id)})
    out({"type": "agent_end", "isTerminal": True, "willContinue": False})
def start_job(job_id):
    pending_jobs.add(job_id)
    out({
        "type": "tool_execution_end",
        "toolName": "bash",
        "result": {"details": {"async": {"state": "running", "jobId": job_id, "type": "bash"}}},
    })
def finish_job(job_id):
    pending_jobs.discard(job_id)
    out({"type": "custom_message", "customType": "async-result", "content": "background command finished", "details": {"jobs": [{"jobId": job_id, "type": "bash", "label": "background command"}]}})
def finish_in_background(job_id, keep_pending, delay=0.2):
    time.sleep(delay)
    finish_job(job_id)
    out({"type": "agent_start"})
    if keep_pending:
        start_job("job-2")
    assistant_message("background task completed", start=False)
    if not keep_pending:
        out({"type": "session_settled"})
# A slow provider start: a number of seconds in `<this script>.ready_delay`.
delay_file = os.path.abspath(sys.argv[0]) + ".ready_delay"
if os.path.isfile(delay_file):
    time.sleep(float(open(delay_file).read()))
out({
    "type": "ready",
    "protocolVersion": 1,
    "supportedProtocolVersions": [1, 2],
    "maxFrameBytes": RPC_FRAME_LIMIT,
    "maxReassembledFrameBytes": 64 * 1024 * 1024,
})
for line in sys.stdin:
    command = json.loads(line)
    kind = command["type"]
    if kind == "negotiate_protocol":
        if command.get("protocolVersion") == 2:
            protocol_version = 2
            with open(os.path.abspath(sys.argv[0]) + ".protocol", "w", encoding="utf-8") as stream:
                stream.write("2")
            out({
                "id": command.get("id"),
                "type": "response",
                "command": "negotiate_protocol",
                "success": True,
                "data": {"protocolVersion": 2},
            })
        else:
            out({
                "id": command.get("id"),
                "type": "response",
                "command": "negotiate_protocol",
                "success": False,
                "error": "Unsupported RPC protocol version",
            })
    elif kind == "get_state":
        out({
            "id": command.get("id"),
            "type": "response",
            "command": "get_state",
            "success": True,
            "data": {
                "sessionId": native_id,
                "sessionFile": source,
                "hasPendingAsyncWork": bool(pending_jobs),
                "model": {"provider": "anthropic", "id": "claude-opus-5-5"},
                "thinkingLevel": "medium",
            },
        })
    elif kind == "get_available_models":
        out({
            "id": command.get("id"),
            "type": "response",
            "command": "get_available_models",
            "success": True,
            "data": {
                "models": [
                    {"provider": "anthropic", "id": "claude-opus-5-5"},
                    {"provider": "anthropic", "id": "claude-sonnet-5-5"},
                    {"provider": "openai", "id": "gpt-5.4"},
                ]
            },
        })
    elif kind == "set_model":
        with open(source + ".rpc.log", "a", encoding="utf-8") as stream:
            stream.write(json.dumps(command) + "\n")
        if command.get("modelId") == "bad-model":
            out({
                "id": command.get("id"),
                "type": "response",
                "command": "set_model",
                "success": False,
                "error": f"Model not found: {command.get('provider')}/{command.get('modelId')}",
            })
        else:
            out({
                "id": command.get("id"),
                "type": "response",
                "command": "set_model",
                "success": True,
                "data": {"provider": command.get("provider"), "id": command.get("modelId")},
            })
    elif kind == "set_thinking_level":
        with open(source + ".rpc.log", "a", encoding="utf-8") as stream:
            stream.write(json.dumps(command) + "\n")
        out({"type": "thinking_level_changed", "thinkingLevel": command.get("level")})
        out({
            "id": command.get("id"),
            "type": "response",
            "command": "set_thinking_level",
            "success": True,
        })
    elif kind == "abort":
        # As stock OMP: the stopped reply is recorded, then the abort answered.
        time.sleep(0.1)
        append_native({"id":str(uuid.uuid4()),"role":"assistant","content":[],"stopReason":"aborted","errorMessage":"Interrupted by user"})
        out({"id":command.get("id"),"type":"response","command":"abort","success":True})
    elif kind == "abort_and_deliver_queue":
        out({"id":command.get("id"),"type":"response","command":kind,"success":True,"data":{"aborted":True}})
        cut = {"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}}],"stopReason":"aborted","errorMessage":"Interrupted by user"}
        append_native(dict(cut, id=str(uuid.uuid4())))
        out({"type":"message_end","message":cut})
        out({"type":"agent_end","isTerminal":False,"yielded":False})
        out({"type":"agent_start"})
        out({"type":"queue_update","steering":[],"followUp":[]})
        user_message("are you there")
        assistant_message("yes", start=False)
        out({"type":"session_settled"})
    elif kind == "set_event_filter":
        # As a build without the command answers. Nothing may depend on it.
        with open(os.path.abspath(sys.argv[0]) + ".filter", "w", encoding="utf-8") as stream:
            stream.write(json.dumps(command))
        out({"id":command.get("id"),"type":"response","command":"set_event_filter","success":False,"error":"Unknown command: set_event_filter"})
    elif kind == "steer":
        with open(source + ".steer.log", "a", encoding="utf-8") as stream:
            stream.write(command["message"])
        out({"id":command.get("id"),"type":"response","command":"steer","success":True})
        if prompt == "scenario=restart-active" and active_response is not None:
            user_message("steer: " + command["message"])
            assistant_message("steered after restart", start=False)
            active_response = None
    elif kind == "prompt":
        prompt = command["message"]
        out({"id":command.get("id"),"type":"response","command":"prompt","success":True})
        if prompt == "scenario=prompt-error-no-agent-end":
            msg = "No API key found for openrouter.\n\nUse /login, set an API key environment variable, or create /tmp/agent.db"
            out({"id":command.get("id"),"type":"response","command":"prompt","success":False,"error":msg})
            out({"type":"prompt_result","id":command.get("id"),"agentInvoked":False,"status":"error","sessionSettled":True,"error":{"message":msg,"retryable":False}})
            continue
        if prompt == "scenario=slow-exit":
            signal.signal(signal.SIGTERM, lambda *_: (time.sleep(0.3), os._exit(0)))
        if prompt == "scenario=moved":
            moved = source + ".moved.jsonl"
            out({"type":"notice","level":"warning","source":"session-persistence","message":"Session " + source + " is open for writing in another omp process, so this session now saves to " + moved + " instead of mixing its entries into that file."})
            source = moved
        if prompt == "scenario=large-rpc-frame":
            user_message(prompt)
            out({"type": "agent_start"})
            out({"type": "message_start", "message": {"role": "assistant", "content": []}})
            message_id = str(uuid.uuid4())
            final_text = "large reply complete"
            final_message = {
                "id": message_id,
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "x" * (1024 * 1024 + 1024)},
                    {"type": "text", "text": final_text},
                ],
                "stopReason": "stop",
            }
            append_native(final_message)
            out({"type": "message_end", "message": final_message})
            out({"type": "turn_end", "message": final_message, "toolResults": []})
            out({"type": "agent_end", "isTerminal": True, "willContinue": False})
            out({"type": "session_settled"})
        elif prompt == "scenario=sentinel":
            user_message(prompt)
            pending_jobs.discard("job-0")
            out({"type":"agent_start"})
            start_job("job-1")
            assistant_message(prompt, start=False)
            threading.Thread(target=finish_in_background, args=("job-1", False, 1.0), daemon=True).start()
        elif prompt == "scenario=network-retry":
            # Stock OMP 19.4.8 on a dropped provider connection: each failed
            # attempt ends with a non-terminal agent_end and a retry, up to the
            # `retry.maxRetries` of its settings (10 unless the --config
            # overlay says otherwise), then a terminal agent_end.
            max_retries = 10
            if "--config" in args:
                with open(args[args.index("--config") + 1], encoding="utf-8") as stream:
                    for setting in stream:
                        if setting.strip().startswith("maxRetries:"):
                            max_retries = int(setting.split(":", 1)[1])
            reset = "ECONNRESET: The socket connection was closed unexpectedly. For more information, pass `verbose: true` in the second argument to fetch()"
            user_message(prompt)
            out({"type":"agent_start"})
            out({"type":"turn_start"})
            for attempt in range(max_retries + 1):
                if attempt:
                    out({"type":"agent_start"})
                    out({"type":"turn_start"})
                failed = {"role":"assistant","content":[],"stopReason":"error","errorMessage":reset}
                append_native(dict(failed, id=str(uuid.uuid4())))
                out({"type":"message_start","message":failed})
                out({"type":"message_end","message":failed})
                out({"type":"turn_end","message":failed,"toolResults":[]})
                with open(source + ".attempts", "w", encoding="utf-8") as stream:
                    stream.write(str(attempt + 1))
                if attempt < max_retries:
                    out({"type":"auto_retry_start","attempt":attempt + 1,"maxAttempts":max_retries,"delayMs":1,"errorMessage":reset})
                    out({"type":"agent_end","isTerminal":False,"yielded":False})
            out({"type":"auto_retry_end","success":False,"attempt":max_retries,"finalError":reset})
            out({"type":"agent_end","isTerminal":True,"yielded":True})
        elif prompt == "scenario=held-message":
            user_message(prompt)
            out({"type":"agent_start"})
            out({"type":"message_start","message":{"role":"assistant","content":[]}})
            out({"type":"tool_execution_start","toolCallId":"call-1","toolName":"bash","args":{"command":"sleep 600"}})
            out({"type":"queue_update","steering":["are you there"],"followUp":[]})
        elif prompt == "scenario=dropped-long-reply":
            # Stock OMP 19.7.1 on a Cursor model, 2026-12-28: every tool call
            # runs inside one reply, the stream drops while the model waits for
            # a job, and OMP then restates each call as it was first answered.
            user_message(prompt)
            out({"type":"agent_start"})
            out({"type":"message_start","message":{"role":"assistant","content":[]}})
            started = {"async":{"state":"running","jobId":"job-1","type":"bash"}}
            out({"type":"tool_execution_start","toolCallId":"call-1","toolName":"bash","args":{"command":"make build"}})
            out({"type":"tool_execution_end","toolCallId":"call-1","toolName":"bash","result":{"content":[{"type":"text","text":"backgrounded"}],"details":started}})
            out({"type":"tool_execution_start","toolCallId":"call-2","toolName":"job","args":{"op":"wait"}})
            out({"type":"tool_execution_end","toolCallId":"call-2","toolName":"job","result":{"content":[],"details":{"op":"wait","jobs":[{"id":"job-1","type":"bash","status":"completed","label":"make build"}]}}})
            failed = {"id":str(uuid.uuid4()),"role":"assistant","content":[{"type":"toolCall","id":"call-1","name":"bash","arguments":{}},{"type":"toolCall","id":"call-2","name":"job","arguments":{}}],"stopReason":"error","errorMessage":"stream closed"}
            append_native(failed)
            out({"type":"message_end","message":failed})
            restated = {"role":"toolResult","toolCallId":"call-1","toolName":"bash","content":[{"type":"text","text":"backgrounded"}],"details":started}
            append_native(dict(restated, id=str(uuid.uuid4())))
            out({"type":"message_start","message":restated})
            out({"type":"message_end","message":restated})
            out({"type":"turn_end","message":failed,"toolResults":[restated]})
            out({"type":"auto_retry_start","attempt":1,"maxAttempts":3,"delayMs":1,"errorMessage":"stream closed"})
            out({"type":"agent_end","isTerminal":False,"messages":[failed,restated]})
            out({"type":"agent_start"})
            out({"type":"message_start","message":{"role":"assistant","content":[]}})
            out({"type":"tool_execution_start","toolCallId":"call-3","toolName":"read","args":{"path":"build.log"}})
            held = "are you there"
            out({"type":"queue_update","steering":[held],"followUp":[]})
            gate = source + ".release-reply"
            gate_deadline = time.monotonic() + 30
            while not os.path.exists(gate) and time.monotonic() < gate_deadline:
                time.sleep(0.01)
            out({"type":"tool_execution_end","toolCallId":"call-3","toolName":"read","result":{"content":[{"type":"text","text":"ok"}]}})
            out({"type":"queue_update","steering":[],"followUp":[]})
            assistant_message("the build passed", start=False)
            out({"type":"session_settled"})
        elif active_response is not None:
            first_message = {
                "id": active_response["id"],
                "role": "assistant",
                "content": [{"type": "text", "text": active_response["text"]}],
                "stopReason": "stop",
            }
            append_native(first_message)
            out({"type":"message_end","message":first_message})
            out({"type":"agent_end","isTerminal":True,"willContinue":False})
            if prompt == "scenario=queued-closed":
                with open(source + ".queued", "w", encoding="utf-8") as stream:
                    stream.write("queued")
                for waiting_line in sys.stdin:
                    waiting = json.loads(waiting_line)
                    if waiting["type"] == "get_state":
                        out({"id": waiting.get("id"), "type": "response", "command": "get_state", "success": True, "data": {"sessionId": native_id, "sessionFile": source, "hasPendingAsyncWork": False}})
                continue
            elif prompt == "scenario=queued-failure":
                sys.exit(7)
            user_message(prompt)
            assistant_message(prompt)
            out({"type":"session_settled"})
            active_response = None
        elif prompt == "scenario=restart-active":
            user_message(prompt)
            start_job("job-1")
            active_response = {"id": str(uuid.uuid4()), "text": "before restart steer"}
            out({"type":"agent_start"})
            out({"type":"message_start","message":{"role":"assistant","content":[]}})
            out({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"before restart steer"}})
            with open(source + ".active", "w", encoding="utf-8") as stream:
                stream.write("active")
        elif pending_jobs and prompt == "scenario=keep-parked":
            user_message(prompt)
            assistant_message(prompt)
        elif pending_jobs:
            for job_id in list(pending_jobs):
                finish_job(job_id)
            user_message(prompt)
            assistant_message(prompt)
            out({"type":"session_settled"})
        elif prompt == prompt in ("scenario=responding", "scenario=thinking"):
            user_message(prompt)
            active_response = {"id": str(uuid.uuid4()), "text": "first response"}
            with open(source + ".active", "w", encoding="utf-8") as stream:
                stream.write("active")
            out({"type":"agent_start"})
            out({"type":"message_start","message":{"role":"assistant","content":[]}})
            if prompt == "scenario=thinking":
                out({"type":"message_update","assistantMessageEvent":{"type":"thinking_start"}})
                out({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"weighing "}})
                out({"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"the options"}})
                # The status slot keeps only the newest preview, so hold the reply
                # text back until the test says it has seen the thinking preview.
                gate = source + ".release-reply"
                gate_deadline = time.monotonic() + 30
                while not os.path.exists(gate) and time.monotonic() < gate_deadline:
                    time.sleep(0.01)
            out({"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"first response"}})
        elif prompt.startswith(("scenario=background", "scenario=stop", "scenario=user", "scenario=wake", "scenario=drain", "scenario=restart")):
            user_message(prompt)
            out({"type":"agent_start"})
            start_job("job-1")
            if prompt == "scenario=stop":
                background = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
                with open(source + ".bgpid", "w", encoding="utf-8") as stream:
                    stream.write(str(background.pid))
            assistant_message(prompt, start=False)
            if prompt.startswith("scenario=wake"):
                threading.Thread(target=finish_in_background, args=("job-1", True), daemon=True).start()
            elif prompt.startswith("scenario=drain"):
                threading.Thread(target=finish_in_background, args=("job-1", False), daemon=True).start()
        else:
            user_message(prompt)
            assistant_message(prompt)
            out({"type":"session_settled"})
"##,
        )
        .unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[test]
    fn recovered_cleanup_rejects_reused_pid_identity_without_signalling() {
        let pid = std::process::id();
        let process_group_id = unsafe { libc::getpgid(pid as libc::pid_t) };
        let identity = crate::turn_claims::OwnedProcessIdentity {
            pid,
            process_group_id,
            process_start_time: Some("not-the-current-process".into()),
        };
        assert_eq!(recorded_process_matches(&identity).unwrap(), Some(false));
    }

    #[tokio::test]
    async fn recovered_cleanup_signals_matching_pid_after_process_group_change() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        use std::process::Command as StdCommand;

        let mut child = StdCommand::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id();
        let fact = crate::process_identity::try_collect_process_fact(pid).unwrap();
        let actual_group = unsafe { libc::getpgid(pid as libc::pid_t) };
        let recorded = crate::turn_claims::OwnedProcessIdentity {
            pid,
            process_group_id: if actual_group == 1 { 2 } else { 1 },
            process_start_time: Some(fact.lstart),
        };
        let reused_pid = crate::turn_claims::OwnedProcessIdentity {
            pid: std::process::id(),
            process_group_id: actual_group,
            process_start_time: Some("not-the-current-process".into()),
        };
        let waiter = std::thread::spawn(move || child.wait().unwrap());

        assert!(cleanup_recorded_processes(&[reused_pid, recorded]).await);
        assert!(!waiter.join().unwrap().success());
    }

    #[tokio::test]
    async fn recovered_cleanup_still_consumes_owned_pids_when_group_is_untrusted() {
        // Spawns a subprocess or reads the process table: hold the shared
        // agent-state lock, so a concurrent test cannot empty PATH or move a
        // global tree under it.
        let _guard = crate::console_adapter::agent_state_guard();
        use std::process::Command as StdCommand;

        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let current_pid = std::process::id();
        let current_pgid = unsafe { libc::getpgid(current_pid as libc::pid_t) };
        let mut child = StdCommand::new("sleep").arg("30").spawn().unwrap();
        let child_pid = child.id();
        let child_fact = crate::process_identity::try_collect_process_fact(child_pid).unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                current_pid,
                current_pgid,
                Some("not-the-current-process".into()),
                OMP_PRINT_ADAPTER,
                "launch",
                None,
                "/tmp/stdout.log",
                "/tmp/stderr.log",
                json!({}),
            )
            .unwrap();
        let claim = registry
            .record_owned_processes(
                &run_id,
                vec![crate::turn_claims::OwnedProcessIdentity {
                    pid: child_pid,
                    process_group_id: current_pgid,
                    process_start_time: Some(child_fact.lstart),
                }],
                &[],
            )
            .unwrap();
        let waiter = std::thread::spawn(move || child.wait().unwrap());

        assert!(!cleanup_recovered_process_group(&run_id, &claim, Some(current_pgid)).await);
        assert!(!waiter.join().unwrap().success());
    }

    #[tokio::test]
    async fn live_cleanup_consumes_owned_pids_after_leader_identity_is_lost() {
        use std::process::Command as StdCommand;

        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }
        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let current_pid = std::process::id();
        let current_pgid = unsafe { libc::getpgid(current_pid as libc::pid_t) };
        let mut child = StdCommand::new("sleep").arg("30").spawn().unwrap();
        let child_pid = child.id();
        let child_fact = crate::process_identity::try_collect_process_fact(child_pid).unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                current_pid,
                current_pgid,
                Some("not-the-current-process".into()),
                OMP_PRINT_ADAPTER,
                "launch",
                None,
                "/tmp/stdout.log",
                "/tmp/stderr.log",
                json!({}),
            )
            .unwrap();
        registry
            .record_owned_processes(
                &run_id,
                vec![crate::turn_claims::OwnedProcessIdentity {
                    pid: child_pid,
                    process_group_id: current_pgid,
                    process_start_time: Some(child_fact.lstart),
                }],
                &[],
            )
            .unwrap();
        let waiter = std::thread::spawn(move || child.wait().unwrap());

        assert!(!cleanup_live_claim(&run_id).await);
        assert!(!waiter.join().unwrap().success());
        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }
    #[tokio::test]
    async fn live_cleanup_reaps_owned_child_before_verifying_group_death() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }
        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let mut child = Command::new("sleep");
        child.arg("30");
        unsafe {
            child.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = child.spawn().unwrap();
        let child_pid = child.id().unwrap();
        let process_group_id = i32::try_from(child_pid).unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                child_pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(child_pid)),
                OMP_PRINT_ADAPTER,
                "launch",
                None,
                "/tmp/stdout.log",
                "/tmp/stderr.log",
                json!({}),
            )
            .unwrap();
        refresh_owned_processes(&run_id);

        assert!(cleanup_owned_child(&mut child, &run_id).await);
        assert!(child.try_wait().unwrap().is_some());

        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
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
                "OMP Console fake turn did not settle"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    async fn wait_for_process_group_exit(process_group_id: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while crate::process_group::group_is_alive(process_group_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "OMP Console process group {process_group_id} did not exit"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn lifecycle_config(
        temp: &Path,
        fake_omp: &Path,
        session_id: &str,
        thread_id: &str,
        run_id: &str,
        prompt: &str,
        resume_provider_thread_id: Option<String>,
        resume_session_file: Option<PathBuf>,
        origin: &str,
        wake_id: Option<String>,
        invocation_id: Option<String>,
    ) -> OmpPrintRunConfig {
        OmpPrintRunConfig {
            session_id: session_id.to_string(),
            thread_id: thread_id.to_string(),
            turn_id: None,
            run_id: run_id.to_string(),
            client_request_id: Some(format!("canary-{run_id}")),
            cwd: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .unwrap()
                .to_path_buf(),
            omp_bin: fake_omp.to_string_lossy().into_owned(),
            prompt: prompt.to_string(),
            image_paths: Vec::new(),
            model: None,
            effort: None,
            profile: None,
            session_dir: Some(temp.join("omp-sessions")),
            resume_provider_thread_id,
            resume_session_file,
            origin: origin.to_string(),
            wake_id,
            invocation_id,
            machine_name: "omp-lifecycle-test".into(),
            local_db_path: Some(temp.join("agent.db")),
        }
    }

    /// Claim and start one user turn against the fake OMP in `temp`, resuming
    /// `resume`'s native session when given.
    async fn start_fake_turn(
        temp: &Path,
        prompt: &str,
        resume: Option<&OmpPrintRunSummary>,
    ) -> (Result<OmpPrintRunSummary>, String) {
        let fake_omp = temp.join("omp");
        if !fake_omp.exists() {
            write_fake_omp(&fake_omp);
        }
        let new_id = || Uuid::new_v4().to_string();
        let session_id = resume.map_or_else(new_id, |first| first.session_id.clone());
        let thread_id = resume.map_or_else(new_id, |first| first.thread_id.clone());
        let run_id = new_id();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run_id, &session_id, &thread_id, Some(&run_id), None, "omp")
            .unwrap();
        let started = start_delivered(lifecycle_config(
            temp,
            &fake_omp,
            &session_id,
            &thread_id,
            &run_id,
            prompt,
            resume.and_then(|first| first.provider_thread_id.clone()),
            resume.map(|first| PathBuf::from(&first.session_file)),
            "user",
            None,
            None,
        ))
        .await;
        (started, run_id)
    }

    /// The fake's marker says a response is in flight; the claim says the engine
    /// has read OMP's acknowledgement. Stop sends no `abort` before the latter.
    async fn wait_for_active_response(started: &OmpPrintRunSummary) {
        let marker = PathBuf::from(format!("{}.active", started.session_file));
        let claims = crate::turn_claims::default_registry().unwrap();
        let acknowledged = || {
            claims
                .read(&started.run_id)
                .is_ok_and(|claim| claim.prompt_fence == crate::turn_claims::PromptFence::Accepted)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(marker.exists() && acknowledged()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake OMP did not start its in-flight response"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn runtime_events() -> Vec<Value> {
        crate::execution_journal::captured(
            &crate::config::get_agent_runtime_events_outbox_dir().unwrap(),
        )
    }

    async fn wait_for_runtime_event(session_id: &str, kind: &str) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(event) = runtime_events()
                .into_iter()
                .find(|event| event["session_id"] == session_id && event["kind"] == kind)
            {
                return event;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "OMP did not emit {kind}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn progress_text_count(events: &[Value], session_id: &str, run_id: &str, text: &str) -> usize {
        events
            .iter()
            .filter(|event| {
                event["session_id"] == session_id
                    && event["run_id"] == run_id
                    && event["kind"] == "progress_signal"
                    && event["payload"]["event"]["type"] == "message_update"
                    && event["payload"]["live_text"] == text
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
                "OMP did not emit {text:?} for run {run_id}"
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
                "OMP projection cursor did not reach the durable stdout end"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn run_omp_scenario(scenario: LifecycleScenario) -> ScenarioFuture {
        Box::pin(async move {
            match scenario {
                LifecycleScenario::Plain
                | LifecycleScenario::Background
                | LifecycleScenario::WakePending
                | LifecycleScenario::UserSend
                | LifecycleScenario::WakeDrained
                | LifecycleScenario::Restart
                | LifecycleScenario::StopWhileParked => {
                    run_omp_scenario_inner(scenario).await;
                    ScenarioOutcome::Passed
                }
                LifecycleScenario::WakeUserSend
                | LifecycleScenario::WakeUnboundDrained
                | LifecycleScenario::WakeImmediateUnbound
                | LifecycleScenario::CompletionDuringReply => {
                    ScenarioOutcome::Unsupported("not_in_phase_one_table")
                }
            }
        })
    }

    async fn run_omp_scenario_inner(scenario: LifecycleScenario) {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let fake_omp = temp.path().join("omp");
        write_fake_omp(&fake_omp);
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let first_run_id = Uuid::new_v4().to_string();
        let session_dir = temp.path().join("omp-sessions");
        let (resume_provider_thread_id, resume_session_file) =
            if scenario == LifecycleScenario::WakeDrained {
                std::fs::create_dir_all(&session_dir).unwrap();
                let provider_thread_id = Uuid::new_v4().to_string();
                let session_file = session_dir.join("sentinel.jsonl");
                let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_path_buf();
                let header = json!({
                    "type": "session",
                    "version": 3,
                    "id": provider_thread_id,
                    "timestamp": "2026-09-09T22:43:51.533Z",
                    "cwd": cwd,
                    "longhouse_test_pending": true,
                });
                std::fs::write(&session_file, format!("{header}\n")).unwrap();
                (Some(provider_thread_id), Some(session_file))
            } else {
                (None, None)
            };
        let first_prompt = match scenario {
            LifecycleScenario::Plain => "plain",
            LifecycleScenario::Background => "scenario=background",
            LifecycleScenario::WakePending => "scenario=wake",
            LifecycleScenario::UserSend => "scenario=user",
            LifecycleScenario::WakeDrained => "scenario=sentinel",
            LifecycleScenario::Restart => "scenario=restart",
            LifecycleScenario::StopWhileParked => "scenario=stop",
            _ => unreachable!(),
        };
        let claims = crate::turn_claims::default_registry().unwrap();
        claims
            .claim(&first_run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let first = start_delivered(lifecycle_config(
            temp.path(),
            &fake_omp,
            &session_id,
            &thread_id,
            &first_run_id,
            first_prompt,
            resume_provider_thread_id.clone(),
            resume_session_file.clone(),
            "user",
            None,
            None,
        ))
        .await
        .unwrap();
        let first_claim = wait_for_terminal(&first_run_id).await;
        assert_eq!(
            first_claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed",
            "scenario {scenario:?}: {first_claim:?}"
        );
        let first_pid = first.pid.unwrap();
        let first_pgid = first.process_group_id.unwrap();

        match scenario {
            LifecycleScenario::Plain => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("closed"));
                assert_eq!(first_claim.pending_count, 0);
                wait_for_process_group_exit(first_pgid).await;
                crate::process_group::assert_group_gone(first_pgid, "stopped").await;
                let terminal = runtime_events()
                    .into_iter()
                    .find(|event| {
                        event["kind"] == "terminal_signal"
                            && event["run_id"] == first_run_id
                            && event["session_id"] == session_id
                    })
                    .expect("plain terminal event");
                assert_eq!(terminal["payload"]["invocation"]["state"], "closed");
                assert_eq!(terminal["payload"]["invocation"]["pending_count"], 0);
            }
            LifecycleScenario::Background | LifecycleScenario::UserSend => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                assert_eq!(first_claim.pending_count, 1);
                assert!(crate::process_group::group_is_alive(first_pgid));
                let delegation = wait_for_runtime_event(&session_id, "delegation_signal").await;
                assert_eq!(delegation["payload"]["delegation"]["count"], 1);

                let second_run_id = Uuid::new_v4().to_string();
                claims
                    .claim(&second_run_id, &session_id, &thread_id, None, None, "omp")
                    .unwrap();
                let second = start_delivered(lifecycle_config(
                    temp.path(),
                    &fake_omp,
                    &session_id,
                    &thread_id,
                    &second_run_id,
                    "cleanup pending work",
                    first.provider_thread_id.clone(),
                    Some(PathBuf::from(&first.session_file)),
                    "user",
                    None,
                    None,
                ))
                .await
                .unwrap();
                assert_eq!(second.pid, Some(first_pid));
                assert_eq!(second.launch_id, first.launch_id);
                let second_claim = wait_for_terminal(&second_run_id).await;
                assert_eq!(second_claim.origin.as_deref(), Some("user"));
                assert!(second_claim.adopted_parked_invocation);
                assert_eq!(second_claim.invocation_state.as_deref(), Some("closed"));
                assert!(std::fs::read_to_string(&first.session_file)
                    .unwrap()
                    .contains("cleanup pending work"));
                wait_for_process_group_exit(first_pgid).await;
                crate::process_group::assert_group_gone(first_pgid, "stopped").await;
            }
            LifecycleScenario::StopWhileParked => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                assert_eq!(first_claim.pending_count, 1);
                let _ = wait_for_runtime_event(&session_id, "delegation_signal").await;
                let background_pid: u32 =
                    std::fs::read_to_string(format!("{}.bgpid", first.session_file))
                        .unwrap()
                        .parse()
                        .unwrap();
                assert!(
                    crate::process_identity::try_collect_process_fact(background_pid).is_some()
                );
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let stopped =
                    close_parked_omp_invocation(&first_claim, invocation, "omp-lifecycle-test")
                        .await
                        .unwrap()
                        .expect("parked OMP invocation should close");
                assert_eq!(stopped.stopped.len(), 1);
                assert_eq!(stopped.stopped[0].id, "job-1");
                let closed_claim = claims.read(&first_run_id).unwrap();
                assert_eq!(closed_claim.invocation_state.as_deref(), Some("closed"));
                assert_eq!(closed_claim.pending_count, 1);
                assert_eq!(closed_claim.pending_items[0].id, "job-1");
                wait_for_process_group_exit(first_pgid).await;
                assert!(
                    crate::process_identity::try_collect_process_fact(background_pid).is_none()
                );
                let closed = wait_for_runtime_event(&session_id, "invocation_closed").await;
                assert_eq!(closed["run_id"], first_run_id);
                assert_eq!(closed["provider"], "omp");
                assert_eq!(closed["source"], OMP_RUNTIME_SOURCE);
                assert_eq!(closed["payload"]["invocation_id"], first.launch_id);
                assert_eq!(closed["payload"]["reason"], "user_stop");
                assert_eq!(closed["payload"]["stopped"][0]["id"], "job-1");
                let empty = runtime_events()
                    .into_iter()
                    .find(|event| {
                        event["session_id"] == session_id
                            && event["kind"] == "delegation_signal"
                            && event["dedupe_key"]
                                == format!("close:{}:delegation", first.launch_id)
                    })
                    .expect("empty delegation snapshot after close");
                assert_eq!(empty["payload"]["delegation"]["count"], 0);

                let resumed_run_id = Uuid::new_v4().to_string();
                claims
                    .claim(&resumed_run_id, &session_id, &thread_id, None, None, "omp")
                    .unwrap();
                let resumed = start_delivered(lifecycle_config(
                    temp.path(),
                    &fake_omp,
                    &session_id,
                    &thread_id,
                    &resumed_run_id,
                    "fresh turn after stop",
                    first.provider_thread_id.clone(),
                    Some(PathBuf::from(&first.session_file)),
                    "user",
                    None,
                    None,
                ))
                .await
                .unwrap();
                assert_ne!(resumed.pid, Some(first_pid));
                assert_ne!(resumed.launch_id, first.launch_id);
                assert_eq!(resumed.provider_thread_id, first.provider_thread_id);
                assert_eq!(
                    wait_for_terminal(&resumed_run_id)
                        .await
                        .invocation_state
                        .as_deref(),
                    Some("closed")
                );
                wait_for_process_group_exit(resumed.process_group_id.unwrap()).await;
            }
            LifecycleScenario::WakePending | LifecycleScenario::WakeDrained => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                if matches!(scenario, LifecycleScenario::WakeDrained) {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let real_job = runtime_events().into_iter().find(|event| {
                            event["session_id"] == session_id
                                && event["kind"] == "delegation_signal"
                                && event["payload"]["delegation"]["items"]
                                    .as_array()
                                    .is_some_and(|items| {
                                        items.iter().any(|item| item["id"] == "job-1")
                                    })
                        });
                        if real_job.is_some() {
                            break;
                        }
                        assert!(
                            tokio::time::Instant::now() < deadline,
                            "OMP did not replace its async-work placeholder with job-1"
                        );
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
                let wake = wait_for_runtime_event(&session_id, "wake_signal").await;
                assert_eq!(wake["source"], OMP_RUNTIME_SOURCE);
                assert_eq!(wake["payload"]["invocation_id"], first.launch_id);
                assert_eq!(
                    wake["payload"]["provider_thread_id"].as_str(),
                    first.provider_thread_id.as_deref()
                );
                assert_eq!(wake["payload"]["trigger"]["task_ids"][0], "job-1");
                let wake_run_id = Uuid::new_v4().to_string();
                claims
                    .claim(&wake_run_id, &session_id, &thread_id, None, None, "omp")
                    .unwrap();
                let wake_turn = start_delivered(lifecycle_config(
                    temp.path(),
                    &fake_omp,
                    &session_id,
                    &thread_id,
                    &wake_run_id,
                    "",
                    first.provider_thread_id.clone(),
                    Some(PathBuf::from(&first.session_file)),
                    "wake",
                    wake["payload"]["wake_id"].as_str().map(str::to_string),
                    wake["payload"]["invocation_id"]
                        .as_str()
                        .map(str::to_string),
                ))
                .await
                .unwrap();
                let wake_claim = wait_for_terminal(&wake_run_id).await;
                assert_eq!(wake_claim.origin.as_deref(), Some("wake"));
                assert!(wake_claim.adopted_parked_invocation);
                if matches!(scenario, LifecycleScenario::WakePending) {
                    assert_eq!(wake_claim.invocation_state.as_deref(), Some("parked"));
                    assert_eq!(wake_claim.pending_count, 1);
                    assert_eq!(wake_turn.pid, Some(first_pid));
                    let cleanup_run_id = Uuid::new_v4().to_string();
                    claims
                        .claim(&cleanup_run_id, &session_id, &thread_id, None, None, "omp")
                        .unwrap();
                    let cleanup = start_delivered(lifecycle_config(
                        temp.path(),
                        &fake_omp,
                        &session_id,
                        &thread_id,
                        &cleanup_run_id,
                        "cleanup pending work",
                        first.provider_thread_id.clone(),
                        Some(PathBuf::from(&first.session_file)),
                        "user",
                        None,
                        None,
                    ))
                    .await
                    .unwrap();
                    assert_eq!(cleanup.pid, Some(first_pid));
                    assert_eq!(
                        wait_for_terminal(&cleanup_run_id)
                            .await
                            .invocation_state
                            .as_deref(),
                        Some("closed")
                    );
                    wait_for_process_group_exit(first_pgid).await;
                } else {
                    assert_eq!(wake_claim.invocation_state.as_deref(), Some("closed"));
                    assert_eq!(wake_turn.launch_id, first.launch_id);
                    wait_for_process_group_exit(first_pgid).await;
                    crate::process_group::assert_group_gone(first_pgid, "stopped").await;
                    let resumed_run_id = Uuid::new_v4().to_string();
                    claims
                        .claim(&resumed_run_id, &session_id, &thread_id, None, None, "omp")
                        .unwrap();
                    let resumed = start_delivered(lifecycle_config(
                        temp.path(),
                        &fake_omp,
                        &session_id,
                        &thread_id,
                        &resumed_run_id,
                        "resume after drain",
                        first.provider_thread_id.clone(),
                        Some(PathBuf::from(&first.session_file)),
                        "user",
                        None,
                        None,
                    ))
                    .await
                    .unwrap();
                    assert_ne!(resumed.pid, Some(first_pid));
                    assert_eq!(resumed.provider_thread_id, first.provider_thread_id);
                    assert_eq!(
                        wait_for_terminal(&resumed_run_id)
                            .await
                            .invocation_state
                            .as_deref(),
                        Some("closed")
                    );
                }
            }
            LifecycleScenario::Restart => {
                assert_eq!(first_claim.invocation_state.as_deref(), Some("parked"));
                assert!(crate::process_group::group_is_alive(first_pgid));
                let owner_file = crate::config::get_longhouse_home()
                    .unwrap()
                    .join("managed-local/conversation-locks/owners/omp")
                    .join(format!("{first_pid}.json"));
                assert!(
                    owner_file.is_file(),
                    "live OMP Console process must have an owner file before restart"
                );
                crate::console_lifecycle::handoff_locks_for_daemon_restart();
                crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
                crate::console_lifecycle::unregister(&first.launch_id);
                assert!(
                    owner_file.is_file(),
                    "graceful restart handoff must preserve OMP owner file"
                );
                assert_eq!(
                    recover_omp_print_turns("omp-lifecycle-test", None)
                        .await
                        .unwrap(),
                    1
                );
                assert!(
                    owner_file.is_file(),
                    "recovery must keep OMP owner file published"
                );
                assert!(
                    crate::process_group::group_is_alive(first_pgid),
                    "Machine Agent recovery must leave the OMP provider alive"
                );
                let recovered = claims.read(&first_run_id).unwrap();
                assert_eq!(recovered.invocation_state.as_deref(), Some("parked"));
                let invocation = crate::console_lifecycle::lookup_launch(&first.launch_id).unwrap();
                let stopped =
                    close_parked_omp_invocation(&recovered, invocation, "omp-lifecycle-test")
                        .await
                        .unwrap()
                        .expect("Stop after recovery should close the parked invocation");
                assert_eq!(stopped.stopped[0].id, "job-1");
                wait_for_process_group_exit(first_pgid).await;
                assert!(
                    !owner_file.exists(),
                    "closing recovered OMP invocation must clean up its owner file"
                );
                let closed = wait_for_runtime_event(&session_id, "invocation_closed").await;
                assert_eq!(closed["payload"]["reason"], "user_stop");
                assert_eq!(closed["payload"]["stopped"][0]["id"], "job-1");
            }
            _ => unreachable!(),
        }
        restore_test_longhouse_home(previous_home);
    }

    /// Claim a fresh turn whose fake OMP runs as `model`, and start it.
    async fn start_fake_model_turn(
        temp: &Path,
        model: &str,
    ) -> (OmpPrintRunSummary, String, String, String, String) {
        let fake_omp = temp.join("omp");
        write_fake_omp(&fake_omp);
        let new_id = || Uuid::new_v4().to_string();
        let (session_id, thread_id, run_id, turn_id) = (new_id(), new_id(), new_id(), new_id());
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                None,
                "omp",
            )
            .unwrap();
        let mut config = lifecycle_config(
            temp,
            &fake_omp,
            &session_id,
            &thread_id,
            &run_id,
            "hello",
            None,
            None,
            "user",
            None,
            None,
        );
        config.turn_id = Some(turn_id.clone());
        config.model = Some(model.to_string());
        let acknowledged = start_omp_print_turn(config)
            .await
            .expect("an OMP turn is acknowledged once its process is spawned");
        (acknowledged, session_id, thread_id, run_id, turn_id)
    }

    /// OMP refusing to start is a launch failure, never a timeout. The turn
    /// was acknowledged at spawn, so the failure reaches hosted as the run's
    /// terminal event, `provider_launch_failed`, in OMP's own words.
    #[tokio::test]
    async fn a_provider_that_exits_before_ready_ends_the_run_as_a_launch_failure() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (acknowledged, session_id, _, run_id, _) =
            start_fake_model_turn(temp.path(), "fail-before-ready").await;
        assert!(acknowledged.pid.is_some());
        assert!(
            !acknowledged.prompt_delivered,
            "acknowledged at spawn, before OMP holds the prompt"
        );
        let error = delivered(acknowledged).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("model fail-before-ready is not configured"),
            "{error}"
        );
        let terminal = wait_for_runtime_event(&session_id, "terminal_signal").await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
        assert_eq!(
            terminal["payload"]["terminal_reason"],
            "provider_launch_failed"
        );
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&run_id)
            .unwrap();
        assert_eq!(claim.state, "terminal");
        assert_eq!(
            prompt_delivered_events(&run_id),
            0,
            "never read as delivered"
        );
        restore_test_longhouse_home(previous_home);
    }

    /// A start that never becomes ready is not killed by a clock. It stays a
    /// running turn the user can see, and Stop ends it as cancelled.
    #[tokio::test]
    async fn stop_ends_a_start_that_never_becomes_ready_as_cancelled() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (acknowledged, session_id, thread_id, run_id, turn_id) =
            start_fake_model_turn(temp.path(), "hang-before-ready").await;
        let process_group_id = acknowledged.process_group_id.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(crate::process_group::group_is_alive(process_group_id));
        interrupt_omp_print_turn(&run_id, &session_id, &thread_id, &turn_id)
            .await
            .unwrap();
        delivered(acknowledged).await.unwrap_err();
        let terminal = wait_for_runtime_event(&session_id, "terminal_signal").await;
        assert_eq!(terminal["payload"]["terminal_state"], "run_cancelled");
        wait_for_process_group_exit(process_group_id).await;
        restore_test_longhouse_home(previous_home);
    }

    #[tokio::test]
    async fn console_lifecycle_conformance_runs_phase_one_scenarios() {
        let adapters: [(&str, ScenarioRunner); 1] = [("omp", run_omp_scenario)];
        conformance::run_phase_one(&adapters).await;
    }
    /// The model's thinking is stripped from the posted stream event, so it
    /// is posted on its own through the status slot, labelled `thinking`, and
    /// never as reply text.
    #[tokio::test]
    async fn thinking_is_posted_labelled_through_the_status_slot_and_not_as_reply_text() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (started, run_id) = start_fake_turn(temp.path(), "scenario=thinking", None).await;
        let started = started.unwrap();
        let session_id = started.session_id.clone();
        let slot_path = crate::status_slot::slot_path(
            &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
            &session_id,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let preview = loop {
            let preview = std::fs::read(&slot_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .and_then(|slot| slot.get("preview").cloned())
                // The fake streams the thinking as two deltas, so the slot can
                // briefly hold only the first; wait for the whole thought.
                .filter(|preview| {
                    preview["kind"] == "thinking" && preview["live_text"] == "weighing the options"
                });
            if let Some(preview) = preview {
                break preview;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the full thinking preview never reached the status slot"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(preview["live_text"], "weighing the options");
        assert_eq!(preview["progress_kind"], "omp_print_stream");
        // Thinking has been observed; now let the provider print its reply.
        std::fs::write(format!("{}.release-reply", started.session_file), "").unwrap();
        wait_for_progress_text(&session_id, &run_id, "first response").await;
        let events = runtime_events();
        assert!(
            events
                .iter()
                .filter(|event| event["session_id"] == session_id.as_str())
                .all(|event| !event["payload"]["live_text"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("weighing")),
            "thinking text must never ride a reply-text stream event"
        );
        crate::console_lifecycle::stop_test_monitor(&started.launch_id).await;
        crate::console_lifecycle::unregister(&started.launch_id);
        let _ = cleanup_process_group(started.process_group_id).await;
        restore_test_longhouse_home(previous_home);
    }

    /// A provider that takes seconds to print `ready` is a slow start, not a
    /// failed one: the launch waits for it and the run completes. The host's
    /// `session.turn.start` budget for OMP (45 s in `console_turns.py`) is sized
    /// to this launch's own bounds, so a start that takes this long must reply
    /// success rather than error.
    #[tokio::test]
    async fn a_slow_provider_start_is_waited_for_not_failed() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let fake_omp = temp.path().join("omp");
        write_fake_omp(&fake_omp);
        std::fs::write(temp.path().join("omp.ready_delay"), "3").unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let began = Instant::now();
        let started = start_delivered(lifecycle_config(
            temp.path(),
            &fake_omp,
            &session_id,
            &thread_id,
            &run_id,
            "scenario=responding",
            None,
            None,
            "user",
            None,
            None,
        ))
        .await
        .unwrap();
        assert!(
            began.elapsed() >= Duration::from_secs(3),
            "the launch returned before the provider was ready"
        );
        let process_group_id = started.process_group_id.unwrap();
        crate::console_lifecycle::stop_test_monitor(&started.launch_id).await;
        crate::console_lifecycle::unregister(&started.launch_id);
        let _ = cleanup_process_group(Some(process_group_id)).await;
        restore_test_longhouse_home(previous_home);
    }

    #[tokio::test]
    async fn console_restart_contract() {
        run_omp_restart_contract().await;
    }

    async fn run_omp_restart_contract() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let fake_omp = temp.path().join("omp");
        write_fake_omp(&fake_omp);

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let claims = crate::turn_claims::default_registry().unwrap();
        claims
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let started = start_delivered(lifecycle_config(
            temp.path(),
            &fake_omp,
            &session_id,
            &thread_id,
            &run_id,
            "scenario=restart-active",
            None,
            None,
            "user",
            None,
            None,
        ))
        .await
        .unwrap();
        wait_for_active_response(&started).await;
        wait_for_progress_text(&session_id, &run_id, "before restart steer").await;
        wait_for_projected_stdout(&run_id, Path::new(&started.stdout_path)).await;
        crate::console_lifecycle::stop_test_monitor(&started.launch_id).await;
        crate::console_lifecycle::unregister(&started.launch_id);
        let process_group_id = started.process_group_id.unwrap();
        assert!(crate::process_group::group_is_alive(process_group_id));

        assert_eq!(
            recover_omp_print_turns("omp-lifecycle-test", Some(temp.path().join("agent.db")),)
                .await
                .unwrap(),
            1
        );
        assert!(crate::process_group::group_is_alive(process_group_id));
        steer_omp_print_turn(&run_id, &session_id, "steer after recovery", &[])
            .await
            .unwrap();
        let completed = wait_for_terminal(&run_id).await;
        assert_eq!(
            completed.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(completed.invocation_state.as_deref(), Some("parked"));
        let events = runtime_events();
        assert_eq!(
            progress_text_count(&events, &session_id, &run_id, "before restart steer"),
            1,
            "recovery must not replay output already projected by the first engine"
        );
        assert_eq!(
            progress_text_count(&events, &session_id, &run_id, "steered after restart"),
            1,
            "the recovered engine must project output from the same provider"
        );
        let invocation = crate::console_lifecycle::lookup_launch(&started.launch_id).unwrap();
        let stopped = close_parked_omp_invocation(&completed, invocation, "omp-lifecycle-test")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stopped.stopped[0].id, "job-1");
        wait_for_process_group_exit(process_group_id).await;
        crate::process_group::assert_group_gone(process_group_id, "stopped").await;

        let mismatch_session = Uuid::new_v4().to_string();
        let mismatch_thread = Uuid::new_v4().to_string();
        let mismatch_run = Uuid::new_v4().to_string();
        claims
            .claim(
                &mismatch_run,
                &mismatch_session,
                &mismatch_thread,
                None,
                None,
                "omp",
            )
            .unwrap();
        let mismatch = start_delivered(lifecycle_config(
            temp.path(),
            &fake_omp,
            &mismatch_session,
            &mismatch_thread,
            &mismatch_run,
            "scenario=restart-active",
            None,
            None,
            "user",
            None,
            None,
        ))
        .await
        .unwrap();
        wait_for_active_response(&mismatch).await;
        wait_for_progress_text(&mismatch_session, &mismatch_run, "before restart steer").await;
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
                OMP_PRINT_ADAPTER,
                &mismatch.launch_id,
                claim.provider_thread_id.as_deref(),
                claim.stdout_path.as_deref().unwrap(),
                claim.stderr_path.as_deref().unwrap(),
                claim.result.clone().unwrap(),
            )
            .unwrap();
        assert_eq!(
            recover_omp_print_turns("omp-lifecycle-test", Some(temp.path().join("agent.db")),)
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
        restore_test_longhouse_home(previous_home);
    }
    #[tokio::test]
    async fn async_work_placeholder_is_replaced_by_real_job_then_drains() {
        run_omp_scenario_inner(LifecycleScenario::WakeDrained).await;
    }
    #[tokio::test]
    async fn user_turn_while_responding_queues_in_same_omp_invocation() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, first_run_id) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let first = first.unwrap();
        wait_for_active_response(&first).await;

        let (second, second_run_id) =
            start_fake_turn(temp.path(), "second queued prompt", Some(&first)).await;
        let second = second.unwrap();

        assert_eq!(second.pid, first.pid);
        assert_eq!(second.launch_id, first.launch_id);
        let first_claim = wait_for_terminal(&first_run_id).await;
        assert_eq!(
            first_claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(first_claim.invocation_state.as_deref(), Some("responding"));
        let second_claim = wait_for_terminal(&second_run_id).await;
        assert_eq!(second_claim.origin.as_deref(), Some("user"));
        assert!(!second_claim.adopted_parked_invocation);
        assert_eq!(
            second_claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(second_claim.invocation_state.as_deref(), Some("closed"));
        let transcript = std::fs::read_to_string(&first.session_file).unwrap();
        assert!(transcript.contains("scenario=responding"));
        assert!(transcript.contains("second queued prompt"));
        wait_for_process_group_exit(first.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous_home);
    }
    #[tokio::test]
    async fn queued_user_turn_fails_if_invocation_exits_before_its_response() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, _) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let first = first.unwrap();
        wait_for_active_response(&first).await;

        let (queued, queued_run_id) =
            start_fake_turn(temp.path(), "scenario=queued-failure", Some(&first)).await;
        let queued = queued.unwrap();
        assert_eq!(queued.pid, first.pid);

        let queued_claim = wait_for_terminal(&queued_run_id).await;
        assert_eq!(
            queued_claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        assert!(
            queued_claim
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("queued OMP user turn was not started"),
            "{queued_claim:?}"
        );
        assert_eq!(queued_claim.invocation_state.as_deref(), Some("closed"));
        wait_for_process_group_exit(first.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous_home);
    }
    #[tokio::test]
    async fn monitor_closed_branch_settles_queued_user_turn() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, first_run_id) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let first = first.unwrap();
        wait_for_active_response(&first).await;

        let (queued, queued_run_id) =
            start_fake_turn(temp.path(), "scenario=queued-closed", Some(&first)).await;
        let queued = queued.unwrap();
        assert_eq!(queued.pid, first.pid);
        let queued_marker = PathBuf::from(format!("{}.queued", first.session_file));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !queued_marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake OMP did not accept the queued prompt"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let first_claim = wait_for_terminal(&first_run_id).await;
        assert_eq!(first_claim.invocation_state.as_deref(), Some("responding"));
        let invocation =
            crate::console_lifecycle::lookup("omp", first.provider_thread_id.as_deref().unwrap())
                .unwrap();
        assert!(invocation.take_active_turn().is_none());

        let queued_claim = wait_for_terminal(&queued_run_id).await;
        assert_eq!(
            queued_claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        assert!(
            queued_claim
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("OMP invocation closed before a queued user turn started"),
            "{queued_claim:?}"
        );
        assert_eq!(queued_claim.invocation_state.as_deref(), Some("closed"));
        wait_for_process_group_exit(first.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous_home);
    }
    #[tokio::test]
    async fn queue_precondition_failure_does_not_kill_the_active_omp_invocation() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, first_run_id) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let first = first.unwrap();
        wait_for_active_response(&first).await;

        let (queued, queued_run_id) =
            start_fake_turn(temp.path(), "scenario=queued-closed", Some(&first)).await;
        let queued = queued.unwrap();
        assert_eq!(queued.pid, first.pid);
        let queued_marker = PathBuf::from(format!("{}.queued", first.session_file));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !queued_marker.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "fake OMP did not accept the queued prompt"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let first_claim = wait_for_terminal(&first_run_id).await;
        assert_eq!(first_claim.invocation_state.as_deref(), Some("responding"));
        let invocation =
            crate::console_lifecycle::lookup("omp", first.provider_thread_id.as_deref().unwrap())
                .unwrap();
        assert!(invocation.has_queued_user_turn(&queued_run_id));

        let (rejected, rejected_run_id) =
            start_fake_turn(temp.path(), "third user turn", Some(&first)).await;
        assert!(rejected.is_err());
        assert!(crate::process_group::group_is_alive(
            first.process_group_id.unwrap()
        ));
        assert_eq!(invocation.state(), InvocationState::Responding);
        assert!(invocation.has_queued_user_turn(&queued_run_id));

        let rejected_claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&rejected_run_id)
            .unwrap();
        assert_eq!(rejected_claim.state, "terminal");
        assert_eq!(
            rejected_claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        assert!(rejected_claim.pid.is_none());
        assert!(rejected_claim.process_group_id.is_none());
        assert!(rejected_claim.owned_processes.is_empty());

        assert!(invocation.take_active_turn().is_none());
        let queued_claim = wait_for_terminal(&queued_run_id).await;
        assert_eq!(
            queued_claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        wait_for_process_group_exit(first.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous_home);
    }

    #[tokio::test]
    async fn omp_console_negotiates_rpc_v2_and_reassembles_a_large_final_message() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = set_test_longhouse_home(temp.path().join("longhouse"));
        let fake_omp = temp.path().join("omp");
        write_fake_omp(&fake_omp);

        let (started, run_id) =
            start_fake_turn(temp.path(), "scenario=large-rpc-frame", None).await;
        let summary = started.unwrap();
        let claim = wait_for_terminal(&run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed",
            "chunked OMP frame failed: {claim:?}"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.protocol", fake_omp.display())).unwrap_or_default(),
            "2",
            "OMP RPC protocol v2 was not negotiated"
        );
        let transcript = std::fs::read_to_string(&summary.session_file).unwrap();
        assert!(transcript.contains("large reply complete"));
        wait_for_process_group_exit(summary.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous_home);
    }

    #[tokio::test]
    async fn fake_stock_omp_completes_and_continues_through_exact_native_file() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        let previous_user_home = std::env::var_os("HOME");
        let previous_xdg = std::env::var_os("XDG_DATA_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
            std::env::set_var("HOME", temp.path());
            std::env::remove_var("XDG_DATA_HOME");
            std::env::remove_var(crate::omp_session::OMP_SESSION_DIR_ENV);
            std::env::remove_var(crate::omp_session::OMP_DATA_DIR_ENV);
            std::env::remove_var(crate::omp_session::OMP_CONFIG_DIR_ENV);
        }
        let fake_omp = temp.path().join("omp");
        write_fake_omp(&fake_omp);
        let expected_root = temp.path().join(".omp/profiles/work/agent/sessions");
        let local_db_path = temp.path().join("agent.db");
        let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let first_run = Uuid::new_v4().to_string();
        let second_run = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(&first_run, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let first = start_delivered(OmpPrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: first_run.clone(),
            client_request_id: Some("omp-first".into()),
            cwd: cwd.clone(),
            omp_bin: fake_omp.to_string_lossy().into_owned(),
            prompt: "--OMP_FIRST".into(),
            image_paths: Vec::new(),
            model: Some("gpt-5.2".into()),
            effort: None,
            profile: Some("work".into()),
            session_dir: None,
            resume_provider_thread_id: None,
            resume_session_file: None,
            origin: "user".into(),
            wake_id: None,
            invocation_id: None,
            machine_name: "omp-test".into(),
            local_db_path: Some(local_db_path.clone()),
        })
        .await
        .unwrap();
        assert!(
            !first.argv.iter().any(|argument| argument == "--resume"),
            "a fresh Console session must use native provider creation"
        );
        assert!(
            !first
                .argv
                .iter()
                .any(|argument| argument == "--session-dir"),
            "an unredirected Console launch must leave the cwd bucket to OMP: {:?}",
            first.argv
        );
        assert!(
            first.argv.iter().any(|argument| argument == "--config"),
            "a Console launch must pin autoResume off via --config: {:?}",
            first.argv
        );
        assert!(
            Path::new(&first.session_file).starts_with(&expected_root),
            "transcript must live under the profile archive root: {}",
            first.session_file
        );
        assert_ne!(
            Path::new(&first.session_dir),
            expected_root.as_path(),
            "session_dir narrows to the canonical-cwd bucket inside the archive root"
        );
        let first_claim = wait_for_terminal(&first_run).await;
        wait_for_process_group_exit(first.process_group_id.unwrap()).await;
        assert_eq!(
            first_claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        let native_id = first_claim.provider_thread_id.clone().unwrap();
        assert!(uuid::Uuid::parse_str(&native_id).is_ok());
        // The console turn owns a local claim, which is what discovery reads
        // once the daemon projects it; the archive database is no longer written
        // on this path.
        let claim = crate::managed_source_claim::read_claim(&first.session_id)
            .expect("read claim")
            .expect("a console turn must claim its source");
        assert_eq!(claim.state, crate::managed_source_claim::ClaimState::Bound);
        assert_eq!(claim.native_session_id.as_deref(), Some(native_id.as_str()));
        assert_eq!(
            first_claim.result.as_ref().unwrap()["session_dir"].as_str(),
            Some(first.session_dir.as_str())
        );
        assert_eq!(
            first_claim.source_path.as_deref(),
            Some(first.session_file.as_str())
        );
        assert_eq!(
            Path::new(&first.session_file).parent().unwrap(),
            Path::new(&first.session_dir)
        );
        assert_eq!(
            std::fs::read_dir(&first.session_dir)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(
                    |entry| entry.path().extension().and_then(|value| value.to_str())
                        == Some("jsonl")
                )
                .count(),
            1
        );
        // RPC mode: the prompt (even one that looks like a flag) is a stdin
        // command, never argv.
        assert!(first.argv.windows(2).any(|pair| pair == ["--mode", "rpc"]));
        assert!(!first.argv.iter().any(|arg| arg == "--OMP_FIRST"));
        assert_ne!(
            unsafe { libc::killpg(first.process_group_id.unwrap(), 0) },
            0
        );

        registry
            .claim(&second_run, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let second = start_delivered(OmpPrintRunConfig {
            session_id,
            thread_id,
            turn_id: None,
            run_id: second_run.clone(),
            client_request_id: Some("omp-second".into()),
            cwd,
            omp_bin: fake_omp.to_string_lossy().into_owned(),
            prompt: "OMP_SECOND".into(),
            image_paths: Vec::new(),
            model: Some("gpt-5.2".into()),
            effort: None,
            profile: Some("work".into()),
            session_dir: None,
            resume_provider_thread_id: Some(native_id.clone()),
            resume_session_file: Some(PathBuf::from(&first.session_file)),
            origin: "user".into(),
            wake_id: None,
            invocation_id: None,
            machine_name: "omp-test".into(),
            local_db_path: Some(local_db_path),
        })
        .await
        .unwrap();
        let second_claim = wait_for_terminal(&second_run).await;
        assert_eq!(
            second_claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        assert_eq!(
            second.provider_thread_id.as_deref(),
            Some(native_id.as_str())
        );
        assert!(
            !second
                .argv
                .iter()
                .any(|argument| argument == "--session-dir"),
            "an unredirected Console resume must omit --session-dir: {:?}",
            second.argv
        );
        assert!(second
            .argv
            .windows(2)
            .any(|pair| pair[0] == "--resume" && pair[1] == first.session_file));
        let source = std::fs::read_to_string(&first.session_file).unwrap();
        assert_eq!(source.matches("OMP_FIRST").count(), 2);
        assert_eq!(source.matches("OMP_SECOND").count(), 2);

        if let Some(home) = previous_user_home {
            unsafe {
                std::env::set_var("HOME", home);
            }
        }
        if let Some(xdg) = previous_xdg {
            unsafe {
                std::env::set_var("XDG_DATA_HOME", xdg);
            }
        }
        if let Some(home) = previous_home {
            unsafe {
                std::env::set_var("LONGHOUSE_HOME", home);
            }
        } else {
            unsafe {
                std::env::remove_var("LONGHOUSE_HOME");
            }
        }
    }

    /// A stock OMP whose startup takes a moment, with the two behaviours seen on
    /// 2026-10-01. `mode` is one of:
    /// - `wedge_if_early`: bytes already pending on stdin when it starts make it
    ///   answer `get_state` and then never read stdin again (what stock OMP 18.4.5
    ///   does on macOS); commands written after `ready` work.
    /// - `never_acknowledge`: it answers `get_state` and reads the prompt but
    ///   never responds to it and never starts a run.
    fn write_stalling_fake_omp(path: &Path, mode: &str) {
        std::fs::write(
            path,
            format!(
                r##"#!/usr/bin/env python3
import json
import os
import select
import sys
import time
import uuid
args = sys.argv[1:]
if "--help" in args:
    print("--no-ui")
    sys.exit(0)
if "--version" in args:
    print("18.7.0")
    sys.exit(0)
def out(event):
    print(json.dumps(event, separators=(",", ":")), flush=True)
time.sleep(0.05)
early = bool(select.select([sys.stdin], [], [], 0)[0])

MODE = "{mode}"
session_dir = args[args.index("--session-dir") + 1]
if "--resume" in args:
    source = args[args.index("--resume") + 1]
    if not os.path.isfile(source) or os.path.getsize(source) == 0:
        print("strict resume requires an existing native source", file=sys.stderr)
        sys.exit(23)
    with open(source, "r", encoding="utf-8") as stream:
        native_id = json.loads(stream.readline())["id"]
else:
    native_id = str(uuid.uuid4())
    source = os.path.join(
        session_dir,
        "2026-10-06T10-00-00-000Z_" + native_id + ".jsonl",
    )
out({{"type":"ready"}})
for line in sys.stdin:
    command = json.loads(line)
    kind = command["type"]
    if kind == "get_state":
        out({{"id":command.get("id"),"type":"response","command":"get_state","success":True,"data":{{"sessionId":native_id,"sessionFile":source}}}})
        if MODE == "wedge_if_early" and early:
            time.sleep(3600)
    elif kind == "prompt":
        if MODE == "never_acknowledge":
            time.sleep(3600)
        prompt = command["message"]
        out({{"id":command.get("id"),"type":"response","command":"prompt","success":True}})
        if not os.path.exists(source):
            with open(source, "x", encoding="utf-8") as stream:
                stream.write(json.dumps({{"type":"session","version":3,"id":native_id,"timestamp":"2026-10-06T22:43:51.533Z","cwd":os.getcwd()}}) + "\n")
        with open(source, "a", encoding="utf-8") as stream:
            stream.write(json.dumps({{"type":"message","id":"u1","message":{{"role":"user","content":[{{"type":"text","text":prompt}}]}}}}) + "\n")
            stream.write(json.dumps({{"type":"message","id":"a1","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"stopReason":"stop"}}}}) + "\n")
        for event in [
            {{"type":"agent_start"}},
            {{"type":"message_start","message":{{"role":"assistant","content":[]}}}},
            {{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}],"stopReason":"stop"}}}},
            {{"type":"agent_end","isTerminal":True,"willContinue":False}},
            {{"type":"session_settled"}},
        ]:
            out(event)
"##
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    fn stalling_fake_config(
        temp: &Path,
        mode: &str,
        prompt: String,
    ) -> (OmpPrintRunConfig, String) {
        let fake_omp = temp.join("omp");
        write_stalling_fake_omp(&fake_omp, mode);
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                None,
                "omp",
            )
            .unwrap();
        (
            OmpPrintRunConfig {
                session_id,
                thread_id,
                turn_id: Some(turn_id),
                run_id: run_id.clone(),
                client_request_id: Some("omp-stall".into()),
                cwd: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .parent()
                    .unwrap()
                    .to_path_buf(),
                omp_bin: fake_omp.to_string_lossy().into_owned(),
                prompt,
                image_paths: Vec::new(),
                model: None,
                effort: None,
                profile: None,
                session_dir: Some(temp.join("omp-sessions")),
                resume_provider_thread_id: None,
                resume_session_file: None,
                origin: "user".into(),
                wake_id: None,
                invocation_id: None,
                machine_name: "omp-test".into(),
                local_db_path: Some(temp.join("agent.db")),
            },
            run_id,
        )
    }

    fn set_test_longhouse_home(path: PathBuf) -> Option<std::ffi::OsString> {
        let previous = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", path);
        }
        previous
    }

    fn restore_test_longhouse_home(previous: Option<std::ffi::OsString>) {
        match previous {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    #[tokio::test]
    async fn a_large_prompt_is_not_written_until_omp_reports_ready() {
        // The 2026-10-01 incident: a 617 KB image prompt written at spawn wedged a
        // stock OMP's stdin for good (reproduced on the bench, 450 KB, OMP 18.4.5).
        // The fake wedges exactly when bytes are pending before `ready`, so this only
        // completes if the adapter holds every command until the `ready` frame.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (config, run_id) =
            stalling_fake_config(temp.path(), "wedge_if_early", "x".repeat(300_000));

        let started = start_delivered(config).await.unwrap();
        let claim = wait_for_terminal(&run_id).await;
        wait_for_process_group_exit(started.process_group_id.unwrap()).await;

        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed",
            "{:?}",
            claim.error
        );
        assert!(Uuid::parse_str(started.provider_thread_id.as_deref().unwrap()).is_ok());
        assert_eq!(
            claim.prompt_fence,
            crate::turn_claims::PromptFence::Accepted,
            "the claim records the prompt as accepted"
        );
        assert_eq!(
            prompt_delivered_events(&run_id),
            1,
            "OMP's acknowledgement is reported once, so the message reads delivered"
        );
        assert_eq!(
            claim.terminal_event.as_ref().unwrap()["payload"]["prompt_delivered"],
            true,
            "the terminal says so too, whichever event hosted reads first"
        );
        restore_test_longhouse_home(previous);
    }

    fn prompt_delivered_events(run_id: &str) -> usize {
        runtime_events()
            .iter()
            .filter(|event| {
                event["run_id"] == run_id
                    && event["kind"] == "progress_signal"
                    && event["payload"]["progress_kind"] == PROMPT_DELIVERED_PROGRESS
            })
            .count()
    }

    #[tokio::test]
    async fn a_prompt_omp_never_acknowledges_never_reads_as_thinking() {
        // The 2026-10-01 incident, other half: the provider stayed alive and
        // idle, never answered the prompt, and the run read Thinking for
        // 1h47m. No clock decides OMP is wedged; instead "thinking" waits for
        // OMP's acknowledgement, so the turn shows as running with nothing
        // claimed, and Stop ends it.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (config, run_id) =
            stalling_fake_config(temp.path(), "never_acknowledge", "hello".into());
        let (session_id, thread_id) = (config.session_id.clone(), config.thread_id.clone());
        let turn_id = config.turn_id.clone().unwrap();

        let started = start_delivered(config).await.unwrap();
        let process_group_id = started.process_group_id.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        let slot_path = crate::status_slot::slot_path(
            &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
            &session_id,
        );
        let phase = std::fs::read(&slot_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|slot| slot.get("phase").cloned());
        assert_ne!(
            phase,
            Some(json!("thinking")),
            "an unacknowledged prompt read as thinking"
        );
        assert!(crate::process_group::group_is_alive(process_group_id));
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&run_id)
            .unwrap();
        assert_eq!(
            claim.prompt_fence,
            crate::turn_claims::PromptFence::WriteIntended,
            "the pre-write fence was recorded before writing to OMP's stdin"
        );
        assert_eq!(
            prompt_delivered_events(&run_id),
            0,
            "never read as delivered"
        );

        interrupt_omp_print_turn(&run_id, &session_id, &thread_id, &turn_id)
            .await
            .unwrap();
        wait_for_process_group_exit(process_group_id).await;
        let terminal = wait_for_terminal(&run_id).await;
        let event = terminal.terminal_event.unwrap();
        assert_eq!(event["payload"]["terminal_state"], "run_cancelled");
        assert!(
            event["payload"].get("prompt_delivered").is_none(),
            "a Stop before OMP took the message leaves it not delivered"
        );
        restore_test_longhouse_home(previous);
    }

    #[test]
    fn prompt_acknowledgement_is_the_response_or_the_run_it_started() {
        let mut by_response = OmpStreamProjection::default();
        assert!(!by_response.prompt_acknowledged);
        by_response
            .apply(None, &json!({"id": "longhouse-prompt", "type": "response", "command": "prompt", "success": true}))
            .unwrap();
        assert!(by_response.prompt_acknowledged);
        assert!(!by_response.rpc_rejected);

        let mut by_run = OmpStreamProjection::default();
        by_run.apply(None, &json!({"type": "agent_start"})).unwrap();
        assert!(by_run.prompt_acknowledged);

        // The identity response is not the prompt's.
        let mut identity_only = OmpStreamProjection::default();
        identity_only
            .apply(None, &json!({"id": crate::console_rpc::RPC_IDENTITY_ID, "type": "response", "command": "get_state", "success": true, "data": {"sessionId": "s"}}))
            .unwrap();
        assert!(!identity_only.prompt_acknowledged);
    }

    /// A fresh OMP start as the Machine Agent left it: acknowledged at spawn,
    /// its process alive in its own group, its stdout holding `stdout`.
    fn acknowledged_start_claim(
        temp: &Path,
        stdout: &str,
    ) -> (crate::turn_claims::TurnClaim, tokio::process::Child) {
        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        registry
            .claim(
                &run_id,
                &Uuid::new_v4().to_string(),
                &Uuid::new_v4().to_string(),
                Some(&Uuid::new_v4().to_string()),
                None,
                "omp",
            )
            .unwrap();
        let run_dir = temp.join(&run_id);
        std::fs::create_dir_all(&run_dir).unwrap();
        let stdout_path = run_dir.join("stdout.log");
        std::fs::write(&stdout_path, stdout).unwrap();
        let mut provider = Command::new("sleep");
        provider.arg("30");
        unsafe {
            provider.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let provider = provider.spawn().unwrap();
        let pid = provider.id().unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                i32::try_from(pid).unwrap(),
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                OMP_PRINT_ADAPTER,
                &Uuid::new_v4().to_string(),
                None,
                &stdout_path.to_string_lossy(),
                &run_dir.join("stderr.log").to_string_lossy(),
                json!({
                    "session_file": null,
                    "session_dir": temp.join("sessions"),
                    "prompt_delivered": false,
                }),
            )
            .unwrap();
        refresh_owned_processes(&run_id);
        (registry.read(&run_id).unwrap(), provider)
    }

    #[tokio::test]
    async fn only_a_start_whose_prompt_never_reached_omp_counts_as_undelivered() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let ready = "{\"type\":\"ready\"}\n";
        let (claim, mut provider) = acknowledged_start_claim(temp.path(), ready);
        assert!(start_never_delivered(&claim), "spawned, nothing written");

        let mut written = claim.clone();
        written.prompt_fence = crate::turn_claims::PromptFence::WriteIntended;
        assert!(
            !start_never_delivered(&written),
            "a written prompt is OMP's to take, however long that takes"
        );

        let mut joined = claim.clone();
        joined.result = Some(json!({"session_file": "/tmp/s.jsonl"}));
        assert!(
            !start_never_delivered(&joined),
            "a turn that joined a live invocation was written before its reply"
        );

        std::fs::write(
            claim.stdout_path.as_deref().unwrap(),
            format!("{ready}{{\"id\":\"longhouse-prompt\",\"type\":\"response\",\"command\":\"prompt\",\"success\":true}}\n"),
        )
        .unwrap();
        assert!(
            !start_never_delivered(&claim),
            "OMP's acknowledgement outranks a marker the restart lost"
        );
        let _ = provider.kill().await;
        restore_test_longhouse_home(previous);
    }

    #[tokio::test]
    async fn recovery_ends_an_acknowledged_start_that_never_had_its_prompt() {
        // The Machine Agent acknowledged the turn at spawn and stopped before
        // writing the prompt. Hosted counts the turn as started, so recovery
        // stops OMP and posts the terminal event that says the message was not
        // delivered, instead of leaving the turn active forever.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (claim, mut provider) = acknowledged_start_claim(temp.path(), "{\"type\":\"ready\"}\n");
        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .record_invocation_turn(&claim.run_id, "user", false)
            .unwrap();

        recover_omp_print_turns("omp-recovery-test", None)
            .await
            .unwrap();

        let settled = registry.read(&claim.run_id).unwrap();
        assert_eq!(settled.state, "terminal");
        let terminal = settled.terminal_event.as_ref().unwrap();
        assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
        assert_eq!(terminal["payload"]["terminal_reason"], LAUNCH_FAILED_REASON);
        // Recovery stopped it; reap it as its parent would, then nothing of
        // its group is left.
        let _ = provider.wait().await;
        wait_for_process_group_exit(claim.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous);
    }

    #[tokio::test]
    async fn a_recovered_turn_reports_omps_acknowledgement_before_its_terminal() {
        // OMP took the prompt, then the Machine Agent restarted and found OMP
        // gone. The terminal recovery posts must say the message was
        // delivered, because hosted may read it before `prompt_delivered`.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let acknowledged = "{\"type\":\"ready\"}\n{\"id\":\"longhouse-prompt\",\"type\":\"response\",\"command\":\"prompt\",\"success\":true}\n";
        let (claim, mut provider) = acknowledged_start_claim(temp.path(), acknowledged);
        let registry = crate::turn_claims::default_registry().unwrap();
        let session_dir = temp.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();
        registry
            .set_pending_omp_source(&claim.run_id, "native-thread", &session_dir.join("s.jsonl"))
            .unwrap();
        registry
            .record_invocation_turn(&claim.run_id, "user", false)
            .unwrap();
        registry
            .record_prompt_write_intended(&claim.run_id)
            .unwrap();
        let _ = provider.kill().await;
        let _ = provider.wait().await;

        recover_omp_print_turns("omp-recovery-test", None)
            .await
            .unwrap();

        let settled = registry.read(&claim.run_id).unwrap();
        assert_eq!(settled.state, "terminal");
        assert_eq!(
            settled.prompt_fence,
            crate::turn_claims::PromptFence::Accepted
        );
        assert_eq!(
            settled.terminal_event.as_ref().unwrap()["payload"]["prompt_delivered"],
            true
        );
        assert_eq!(prompt_delivered_events(&claim.run_id), 1);
        restore_test_longhouse_home(previous);
    }

    #[tokio::test]
    async fn recovery_ends_a_start_stopped_before_delivery_as_cancelled() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (claim, mut provider) = acknowledged_start_claim(temp.path(), "");
        let registry = crate::turn_claims::default_registry().unwrap();
        registry.mark_cancel_requested(&claim.run_id).unwrap();

        recover_omp_print_turns("omp-recovery-test", None)
            .await
            .unwrap();

        let settled = registry.read(&claim.run_id).unwrap();
        assert_eq!(settled.state, "terminal");
        assert_eq!(
            settled.result.as_ref().unwrap()["terminal_state"],
            "run_cancelled"
        );
        // Recovery stopped it; reap it as its parent would, then nothing of
        // its group is left.
        let _ = provider.wait().await;
        wait_for_process_group_exit(claim.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous);
    }

    #[tokio::test]
    async fn a_recovered_written_prompt_has_no_deadline_and_no_thinking_before_omp_takes_it() {
        // Claimed two hours ago and still unacknowledged: under the old 30 s
        // clock this turn failed the moment recovery saw it. OMP holds the
        // bytes, so recovery follows it, says nothing about thinking, and the
        // provider's exit is what ends it.
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let stdout_path = temp.path().join("stdout.log");
        std::fs::write(&stdout_path, "{\"type\":\"ready\"}\n").unwrap();
        let session_dir = temp.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();
        let session_file = session_dir.join("session.jsonl");
        std::fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"id\":\"native-thread\",\"cwd\":\"{}\"}}\n",
                temp.path().display()
            ),
        )
        .unwrap();
        let fifo = temp.path().join(crate::console_rpc::RPC_STDIN);
        crate::console_rpc::create_fifo(&fifo).unwrap();
        let mut provider = Command::new("sleep");
        provider.arg("2");
        unsafe {
            provider.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut provider = provider.spawn().unwrap();
        let pid = provider.id().unwrap();
        // Reap it when it exits, as the Machine Agent's own child would be: an
        // unreaped zombie still reads as a running provider.
        let reaper = tokio::spawn(async move { provider.wait().await });
        let process_group_id = i32::try_from(pid).unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                process_group_id,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                OMP_PRINT_ADAPTER,
                "launch",
                Some("native-thread"),
                &stdout_path.to_string_lossy(),
                "/tmp/stderr.log",
                json!({
                    "session_file": session_file,
                    "session_dir": session_dir,
                    "prompt_delivered": false,
                }),
            )
            .unwrap();
        registry
            .record_invocation_turn(&run_id, "user", false)
            .unwrap();
        registry.record_prompt_write_intended(&run_id).unwrap();
        refresh_owned_processes(&run_id);
        let mut claim = registry.read(&run_id).unwrap();
        claim.claimed_at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        assert!(!start_never_delivered(&claim));
        let sink = OmpPrintSink {
            run: ConsoleRun {
                provider: &OMP_CONSOLE,
                session_id: session_id.clone(),
                thread_id,
                turn_id: None,
                run_id: run_id.clone(),
                client_request_id: None,
                launch_id: "launch".into(),
                process_group_id: Some(process_group_id),
                machine_name: "omp-test".into(),
                local_db_path: Some(temp.path().join("agent.db")),
                runtime_events_outbox_dir: crate::config::get_agent_runtime_events_outbox_dir()
                    .unwrap(),
            },
            stdout_path: stdout_path.clone(),
            session_dir,
            session_file,
            provider_thread_id: Some("native-thread".to_string()),
            source_anchor_id: None,
            binding_emitted: true,
        };
        std::fs::create_dir_all(&sink.runtime_events_outbox_dir).unwrap();
        let invocation = Arc::new(
            ConsoleInvocation::from_claim(
                &claim,
                Arc::new(crate::console_rpc::ConsoleRpcInput::new(fifo)),
            )
            .unwrap(),
        );
        let monitor = tokio::spawn(monitor_recovered_omp_claim(
            claim,
            temp.path().join("stderr.log"),
            sink,
            invocation,
        ));
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(
            registry.read(&run_id).unwrap().state,
            "spawned",
            "no clock ended a prompt OMP holds"
        );
        let slot_path = crate::status_slot::slot_path(
            &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
            &session_id,
        );
        let phase = std::fs::read(&slot_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|slot| slot.get("phase").cloned());
        assert_ne!(phase, Some(json!("thinking")));

        monitor.await.unwrap();
        assert_eq!(
            registry.read(&run_id).unwrap().state,
            "terminal",
            "the provider's exit ended it"
        );
        let _ = reaper.await;
        restore_test_longhouse_home(previous);
    }

    /// A Machine Agent of its own: dropping the runtime stops every monitor
    /// where it stands, as the process exiting does.
    fn machine_agent_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// Whether the group is still running, after which nothing of it is.
    fn stop_if_running(process_group_id: i32) -> bool {
        let running = crate::process_group::group_has_running_member(process_group_id);
        unsafe {
            libc::killpg(process_group_id, libc::SIGKILL);
        }
        running
    }

    #[test]
    fn a_machine_agent_stopped_at_the_terminal_leaves_no_provider_behind() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let machine_agent = machine_agent_runtime();
        // This provider takes 300 ms to exit once asked, so a terminal recorded
        // before the stop is observed while the provider still runs.
        let process_group_id = machine_agent.block_on(async {
            let (started, run_id) = start_fake_turn(temp.path(), "scenario=slow-exit", None).await;
            let claim = wait_for_terminal(&run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed",
                "{:?}",
                claim.error
            );
            assert_eq!(claim.invocation_state.as_deref(), Some("closed"));
            started.unwrap().process_group_id.unwrap()
        });
        drop(machine_agent);

        assert!(
            !stop_if_running(process_group_id),
            "the provider outlived the Machine Agent that reported its turn terminal"
        );
        restore_test_longhouse_home(previous);
    }

    #[test]
    fn recovery_stops_a_provider_left_running_behind_a_closed_terminal_claim() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let registry = crate::turn_claims::default_registry().unwrap();
        // The first Machine Agent is killed with its provider mid-response.
        let killed = machine_agent_runtime();
        let (started, run_id) = killed.block_on(async {
            let (started, run_id) = start_fake_turn(temp.path(), "scenario=responding", None).await;
            let started = started.unwrap();
            wait_for_active_response(&started).await;
            (started, run_id)
        });
        drop(killed);
        crate::console_lifecycle::unregister(&started.launch_id);
        let process_group_id = started.process_group_id.unwrap();
        let claim = registry.read(&run_id).unwrap();
        // An earlier turn of the same invocation is terminal, and this one still
        // runs in the provider: recovery reattaches to it and stops nothing.
        let earlier_run_id = Uuid::new_v4().to_string();
        registry
            .claim(
                &earlier_run_id,
                &claim.session_id,
                &claim.thread_id,
                None,
                None,
                "omp",
            )
            .unwrap();
        registry
            .mark_spawned_invocation(
                &earlier_run_id,
                claim.pid.unwrap(),
                process_group_id,
                claim.process_start_time.clone(),
                OMP_PRINT_ADAPTER,
                &started.launch_id,
                claim.provider_thread_id.as_deref(),
                &started.stdout_path,
                &started.stderr_path,
                claim.result.clone().unwrap(),
            )
            .unwrap();
        registry
            .mark_terminal(&earlier_run_id, "run_completed", None)
            .unwrap();

        let restarted = machine_agent_runtime();
        restarted.block_on(async {
            assert_eq!(
                recover_omp_print_turns("omp-recovery-test", None)
                    .await
                    .unwrap(),
                1
            );
            assert!(crate::process_group::group_has_running_member(
                process_group_id
            ));
            crate::console_lifecycle::stop_test_monitor(&started.launch_id).await;
            crate::console_lifecycle::unregister(&started.launch_id);

            // A terminal, closed claim whose provider still runs: left by a
            // Machine Agent that died between recording one and stopping the other.
            registry
                .mark_terminal(&run_id, "run_completed", None)
                .unwrap();
            registry
                .record_invocation_state(&run_id, "closed", 0)
                .unwrap();
            recover_omp_print_turns("omp-recovery-test", None)
                .await
                .unwrap();
        });

        assert!(
            !stop_if_running(process_group_id),
            "the next Machine Agent start left the orphaned provider running"
        );
        restore_test_longhouse_home(previous);
    }

    #[tokio::test]
    async fn a_session_omp_moved_to_another_file_fails_the_turn_with_omps_reason() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));

        let (started, run_id) = start_fake_turn(temp.path(), "scenario=moved", None).await;
        let claim = wait_for_terminal(&run_id).await;
        wait_for_process_group_exit(started.unwrap().process_group_id.unwrap()).await;

        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        let reason = claim.error.clone().unwrap_or_default();
        assert!(
            reason.starts_with("OMP stopped saving to this session's file: Session ")
                && reason.contains("is open for writing in another omp process"),
            "{reason}"
        );
        assert_eq!(
            claim.terminal_event.unwrap()["payload"]["terminal_reason"],
            "provider_session_moved"
        );
        restore_test_longhouse_home(previous);
    }

    /// A provider connection that keeps dropping ends the Console turn after
    /// the bounded retry budget, with the provider's own error, and the next
    /// turn runs. On OMP's default budget the turn held the session for 8+
    /// minutes and the next Longhouse turn queued behind it
    /// (Terminal Truth `omp/console:error_network`, 2026-12-08).
    #[tokio::test]
    async fn a_dropped_provider_connection_fails_the_turn_after_a_bounded_retry_and_the_next_turn_runs(
    ) {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));

        let (first, first_run_id) =
            start_fake_turn(temp.path(), "scenario=network-retry", None).await;
        let first = first.unwrap();
        let claim = wait_for_terminal(&first_run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_failed"
        );
        let reason = claim.error.clone().unwrap_or_default();
        assert!(reason.starts_with("ECONNRESET"), "{reason}");
        let attempts = std::fs::read_to_string(format!("{}.attempts", first.session_file)).unwrap();
        assert_eq!(attempts, "4", "one attempt and three retries");

        let (second, second_run_id) =
            start_fake_turn(temp.path(), "are you back", Some(&first)).await;
        let second = second.unwrap();
        let claim = wait_for_terminal(&second_run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        wait_for_process_group_exit(second.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous);
    }

    /// The 2026-12-28 incident end to end: while OMP retries a dropped reply,
    /// the slot names the one call that runs, and the finished job neither
    /// counts as running nor keeps the run open after the answer.
    #[tokio::test]
    async fn a_dropped_long_reply_states_only_what_runs_and_its_finished_job_stays_finished() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (started, run_id) =
            start_fake_turn(temp.path(), "scenario=dropped-long-reply", None).await;
        let started = started.unwrap();
        let slot_path = crate::status_slot::slot_path(
            &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
            &started.session_id,
        );
        let expected = json!({
            "open_calls": ["call-3"],
            "retry": null,
            "unread_inputs": 1,
            "steer_point": "reply_end",
            "can_deliver_now": true,
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut seen = Value::Null;
        while seen != expected {
            assert!(
                tokio::time::Instant::now() < deadline,
                "last stated: {seen}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
            seen = std::fs::read(&slot_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .map(|slot| slot.pointer("/payload/live_work").cloned().unwrap_or(slot))
                .unwrap_or_default();
        }
        let jobs = runtime_events()
            .into_iter()
            .rfind(|event| event["kind"] == "delegation_signal")
            .expect("the job was reported");
        assert!(
            !jobs["payload"].to_string().contains("\"running\""),
            "the finished job reads as running: {jobs}"
        );
        std::fs::write(format!("{}.release-reply", started.session_file), "").unwrap();
        let claim = wait_for_terminal(&run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        wait_for_process_group_exit(started.process_group_id.unwrap()).await;
        let filter: Value = serde_json::from_slice(
            &std::fs::read(temp.path().join("omp.filter")).expect("the event filter was sent"),
        )
        .unwrap();
        assert_eq!(filter["messageUpdates"], "delta");
        restore_test_longhouse_home(previous);
    }

    /// The signal that ends the process waits for OMP to record the stop.
    #[tokio::test]
    async fn stop_lets_omp_record_the_stopped_reply_before_the_signal() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (started, run_id) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let started = started.unwrap();
        wait_for_active_response(&started).await;
        interrupt_omp_print_turn(&run_id, &started.session_id, &started.thread_id, &run_id)
            .await
            .unwrap();
        let transcript = std::fs::read_to_string(&started.session_file).unwrap();
        assert!(
            transcript.contains("\"stopReason\":\"aborted\""),
            "{transcript}"
        );
        restore_test_longhouse_home(previous);
    }

    /// "Stop and send now": the reply is cut, the held message goes in, and the
    /// run it entered is the one that completes.
    #[tokio::test]
    async fn a_held_message_is_delivered_now_inside_the_same_run() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (started, run_id) = start_fake_turn(temp.path(), "scenario=held-message", None).await;
        let started = started.unwrap();
        let slot_path = crate::status_slot::slot_path(
            &crate::status_slot::status_slot_dir(&crate::config::get_agent_dir().unwrap()),
            &started.session_id,
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&slot_path)
            .is_ok_and(|slot| slot.contains("\"can_deliver_now\":true"))
        {
            assert!(tokio::time::Instant::now() < deadline, "never held");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let claim = crate::turn_claims::default_registry()
            .unwrap()
            .read(&run_id)
            .unwrap();
        let turn_id = claim.turn_id.clone().unwrap();
        assert!(
            deliver_queued_omp_input(&run_id, &started.session_id, "another-thread", &turn_id)
                .await
                .is_err(),
            "a control for another thread reached this one"
        );
        deliver_queued_omp_input(&run_id, &started.session_id, &claim.thread_id, &turn_id)
            .await
            .unwrap();
        let claim = wait_for_terminal(&run_id).await;
        assert_eq!(
            claim.result.as_ref().unwrap()["terminal_state"],
            "run_completed"
        );
        wait_for_process_group_exit(started.process_group_id.unwrap()).await;
        restore_test_longhouse_home(previous);
    }

    #[test]
    fn a_session_persistence_notice_is_read_by_its_fields_not_its_wording() {
        // Emitted by OMP 18.9.1 in rpc mode; only the two session paths are replaced.
        let moved: Value = serde_json::from_str(
            r#"{"type":"notice","level":"warning","message":"Session ~/.local/share/omp/sessions/<directory>/<bound>.jsonl is open for writing in another omp process, so this session now saves to ~/.local/share/omp/sessions/<directory>/<fork>.jsonl instead of mixing its entries into that file.","source":"session-persistence"}"#,
        )
        .unwrap();
        let mut reworded = moved.clone();
        reworded["message"] = json!("Session relocated.");
        for (notice, message) in [
            (&moved, moved["message"].as_str().unwrap()),
            (&reworded, "Session relocated."),
        ] {
            let error = OmpStreamProjection::default()
                .apply(None, notice)
                .unwrap_err();
            assert_eq!(error.to_string(), format!("{SESSION_MOVED}: {message}"));
        }

        // Any other notice of the session store is what a source that then
        // does not drain fails with.
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(None, &json!({"type": "notice", "level": "error", "message": "Session persistence failed: disk full.", "source": "session-persistence"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, false),
            (
                "run_failed",
                Some("Session persistence failed: disk full.".to_string())
            )
        );
        // The notice belongs to the turn it arrived in, and an info notice
        // explains nothing: the next turn's failure to drain is its own.
        projection
            .apply(None, &json!({"type": "agent_start"}))
            .unwrap();
        projection
            .apply(None, &json!({"type": "notice", "level": "info", "message": "Session saved.", "source": "session-persistence"}))
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, false),
            (
                "run_failed",
                Some("OMP native session source did not drain completely".to_string())
            )
        );
    }

    #[test]
    fn recovery_stops_a_provider_left_running_behind_a_failed_or_unfollowable_claim() {
        use std::os::unix::process::CommandExt;
        for failed in [true, false] {
            let _home_guard = crate::console_adapter::longhouse_home_test_guard();
            let temp = tempfile::tempdir().unwrap();
            let previous = set_test_longhouse_home(temp.path().join("longhouse"));
            let registry = crate::turn_claims::default_registry().unwrap();
            let new_id = || Uuid::new_v4().to_string();
            let run_id = new_id();
            registry
                .claim(&run_id, &new_id(), &new_id(), None, None, "omp")
                .unwrap();
            let mut provider = std::process::Command::new("sleep")
                .arg("30")
                .process_group(0)
                .spawn()
                .unwrap();
            let process_group_id = i32::try_from(provider.id()).unwrap();
            // Spawned, and the Machine Agent died before the provider named its
            // session file: nothing can follow this turn.
            registry
                .mark_spawned_invocation(
                    &run_id,
                    provider.id(),
                    process_group_id,
                    crate::turn_claims::process_start_time_for_pid(Some(provider.id())),
                    OMP_PRINT_ADAPTER,
                    "launch",
                    None,
                    "/gone/stdout.log",
                    "/gone/stderr.log",
                    json!({}),
                )
                .unwrap();
            if failed {
                // Or the launch failed and its provider's stop was never verified.
                registry.mark_failed(&run_id, "launch failed").unwrap();
            }

            machine_agent_runtime()
                .block_on(recover_omp_print_turns("omp-recovery-test", None))
                .unwrap();

            assert!(!stop_if_running(process_group_id), "failed={failed}");
            let _ = provider.wait();
            restore_test_longhouse_home(previous);
        }
    }

    /// The claim an earlier turn left for `session_id` on `first`'s native
    /// session, with `pid` as its provider. Returns its run id.
    fn earlier_claim(
        first: &OmpPrintRunSummary,
        session_id: &str,
        pid: u32,
        process_start_time: Option<String>,
    ) -> String {
        let registry = crate::turn_claims::default_registry().unwrap();
        let run_id = Uuid::new_v4().to_string();
        registry
            .claim(&run_id, session_id, &first.thread_id, None, None, "omp")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                pid,
                i32::MAX,
                process_start_time,
                OMP_PRINT_ADAPTER,
                "earlier-launch",
                first.provider_thread_id.as_deref(),
                "/gone/stdout.log",
                "/gone/stderr.log",
                json!({}),
            )
            .unwrap();
        run_id
    }

    /// This test process, as a process that is certainly alive. Its group is
    /// never looked up.
    fn live_process() -> (u32, Option<String>) {
        let pid = std::process::id();
        (
            pid,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
        )
    }

    /// One completed turn, whatever `leave` then adds to the registry, and a
    /// resume of that session: the resumed turn completes, or the launch error.
    async fn resume_after(leave: impl FnOnce(&OmpPrintRunSummary)) -> Result<()> {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, first_run_id) = start_fake_turn(temp.path(), "plain", None).await;
        let first = first.unwrap();
        wait_for_terminal(&first_run_id).await;
        leave(&first);

        let (second, second_run_id) = start_fake_turn(temp.path(), "again", Some(&first)).await;

        if let Ok(second) = &second {
            let claim = wait_for_terminal(&second_run_id).await;
            assert_eq!(
                claim.result.as_ref().unwrap()["terminal_state"],
                "run_completed"
            );
            wait_for_process_group_exit(second.process_group_id.unwrap()).await;
        }
        restore_test_longhouse_home(previous);
        second.map(|_| ())
    }

    #[tokio::test]
    async fn a_session_whose_file_omp_never_wrote_starts_afresh() {
        // The first turn's OMP died before it wrote its session file.
        resume_after(|first| {
            std::fs::remove_file(&first.session_file).unwrap();
        })
        .await
        .expect("a session file OMP never wrote failed the next turn at launch");
    }

    #[tokio::test]
    async fn a_live_claim_of_another_session_does_not_block_a_resume() {
        resume_after(|first| {
            let (pid, start) = live_process();
            earlier_claim(first, &Uuid::new_v4().to_string(), pid, start);
        })
        .await
        .expect("another session's claim blocked the resume");
    }

    #[tokio::test]
    async fn a_surviving_descendant_of_an_exited_omp_does_not_block_a_resume() {
        resume_after(|first| {
            let run_id = earlier_claim(first, &first.session_id, u32::MAX, Some("gone".into()));
            let (pid, process_start_time) = live_process();
            crate::turn_claims::default_registry()
                .unwrap()
                .record_owned_processes(
                    &run_id,
                    vec![crate::turn_claims::OwnedProcessIdentity {
                        pid,
                        process_group_id: i32::MAX,
                        process_start_time,
                    }],
                    &[],
                )
                .unwrap();
        })
        .await
        .expect("a descendant of an OMP that has exited blocked the resume");
    }

    /// A recorded pid that is in use, with no recorded start time: nothing says
    /// whether it is still that OMP.
    fn unprovable_earlier_claim(first: &OmpPrintRunSummary) -> String {
        earlier_claim(first, &first.session_id, live_process().0, None)
    }

    #[tokio::test]
    async fn a_resume_is_refused_while_an_earlier_omp_cannot_be_shown_to_have_exited() {
        let error = resume_after(|first| {
            unprovable_earlier_claim(first);
        })
        .await
        .expect_err("a second OMP was started beside one that may still run");
        assert!(error.to_string().contains("could not confirm"), "{error:#}");
    }

    #[tokio::test]
    async fn a_claim_from_another_boot_does_not_block_a_resume() {
        resume_after(|first| {
            let root = crate::config::get_agent_dir().unwrap().join("turn-claims");
            let mut recorded =
                crate::execution_journal::peek(&root, &unprovable_earlier_claim(first))
                    .unwrap()
                    .unwrap();
            assert!(recorded.boot_id.is_some());
            recorded.boot_id = Some("another-boot".into());
            crate::execution_journal::save(&root, recorded).unwrap();
        })
        .await
        .expect("a claim no process can have survived blocked the resume");
    }

    #[tokio::test]
    async fn a_resume_does_not_start_a_second_omp_while_the_first_still_runs() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let (first, _) = start_fake_turn(temp.path(), "scenario=responding", None).await;
        let first = first.unwrap();
        wait_for_active_response(&first).await;
        // A restarted Machine Agent follows this turn from its claim alone: no
        // invocation is registered for the next message to join, and the kernel
        // dropped the old process's conversation lock. This process still holds
        // that flock, so unlinking the lock files stands in for the restart.
        crate::console_lifecycle::unregister(&first.launch_id);
        std::fs::remove_dir_all(
            crate::config::get_longhouse_home()
                .unwrap()
                .join("managed-local")
                .join("conversation-locks"),
        )
        .unwrap();

        let (second, _) = start_fake_turn(temp.path(), "again", Some(&first)).await;

        let starts = std::fs::read_to_string(format!("{}.starts", first.session_file)).unwrap();
        for started in [Some(&first), second.as_ref().ok()].into_iter().flatten() {
            stop_if_running(started.process_group_id.unwrap());
        }
        let error = second.expect_err("a second OMP was started on a session still in use");
        assert!(error.to_string().contains("is still running"), "{error:#}");
        assert_eq!(starts.lines().count(), 1, "{starts}");
        restore_test_longhouse_home(previous);
    }

    #[test]
    fn one_unwritable_parked_claim_does_not_abort_other_omp_recovery() {
        let _guard = crate::console_adapter::agent_state_guard();
        let temp = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        temp_env::with_var("LONGHOUSE_HOME", Some(temp.path()), || {
            runtime.block_on(async {
                let registry = crate::turn_claims::default_registry().unwrap();
                let bad = uuid::Uuid::new_v4().to_string();
                let good = uuid::Uuid::new_v4().to_string();
                for run_id in [&bad, &good] {
                    registry
                        .claim(
                            run_id,
                            &uuid::Uuid::new_v4().to_string(),
                            &uuid::Uuid::new_v4().to_string(),
                            None,
                            None,
                            "omp",
                        )
                        .unwrap();
                    registry
                        .mark_spawned_invocation(
                            run_id,
                            u32::MAX,
                            i32::MAX,
                            Some("old-birth".into()),
                            OMP_PRINT_ADAPTER,
                            run_id,
                            None,
                            "/gone/stdout.log",
                            "/gone/stderr.log",
                            serde_json::json!({"session_file": "/gone/session.jsonl"}),
                        )
                        .unwrap();
                }
                // A turn queued in the good invocation never started.
                let queued = uuid::Uuid::new_v4().to_string();
                let parked = registry.read(&good).unwrap();
                registry
                    .claim(
                        &queued,
                        &parked.session_id,
                        &parked.thread_id,
                        None,
                        None,
                        "omp",
                    )
                    .unwrap();
                registry
                    .mark_spawned_invocation(
                        &queued,
                        u32::MAX,
                        i32::MAX,
                        Some("old-birth".into()),
                        OMP_PRINT_ADAPTER,
                        &good,
                        None,
                        "/gone/stdout.log",
                        "/gone/stderr.log",
                        parked.result.clone().unwrap(),
                    )
                    .unwrap();
                for run_id in [&bad, &good] {
                    registry
                        .record_invocation_state(run_id, "parked", 2)
                        .unwrap();
                    registry
                        .mark_terminal(run_id, "run_completed", None)
                        .unwrap();
                }
                let lock_path = crate::config::get_agent_dir()
                    .unwrap()
                    .join("turn-claims")
                    .join(format!(".{bad}.lock"));
                std::fs::remove_file(&lock_path).unwrap();
                std::fs::create_dir(&lock_path).unwrap();
                recover_omp_print_turns("omp-recovery-test", None)
                    .await
                    .unwrap();
                assert_eq!(
                    registry.read(&bad).unwrap().invocation_state.as_deref(),
                    Some("parked")
                );
                assert_eq!(
                    registry.read(&good).unwrap().invocation_state.as_deref(),
                    Some("closed")
                );
                assert_eq!(
                    registry.read(&queued).unwrap().result.unwrap()["terminal_state"],
                    "run_cancelled"
                );
            });
        });
    }

    #[tokio::test]
    async fn rpc_stream_thousand_deltas_coalesces_to_single_outbox_preview_file() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("omp-budget");
        let mut sink = golden_omp_sink(&home);
        sink.binding_emitted = true;
        std::fs::create_dir_all(sink.session_file.parent().unwrap()).unwrap();
        std::fs::write(
            &sink.session_file,
            format!("{{\"type\":\"session\",\"id\":\"{PROVIDER_THREAD}\"}}\n"),
        )
        .unwrap();

        let mut raw_stdout = String::new();
        for i in 0..500 {
            raw_stdout.push_str(&format!(
                "{{\"type\":\"message_update\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\"}},\"assistantMessageEvent\":{{\"type\":\"thinking_delta\",\"delta\":\"t{i}\"}}}}\n"
            ));
        }
        for i in 0..400 {
            raw_stdout.push_str(&format!(
                "{{\"type\":\"message_update\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\"}},\"assistantMessageEvent\":{{\"type\":\"toolcall_delta\",\"delta\":\"c{i}\"}}}}\n"
            ));
        }
        for i in 0..100 {
            raw_stdout.push_str(&format!(
                "{{\"type\":\"message_update\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\"}},\"assistantMessageEvent\":{{\"type\":\"text_delta\",\"delta\":\"w{i} \"}}}}\n"
            ));
        }
        std::fs::write(&sink.stdout_path, raw_stdout.as_bytes()).unwrap();

        let mut projection = OmpStreamProjection {
            current_assistant: Some(Default::default()),
            ..OmpStreamProjection::default()
        };
        let mut offset = 0_u64;
        let mut pending = Vec::new();
        let mut decoder = crate::console_rpc::RpcFrameDecoder::default();
        let mut seq = 0_u64;
        let stderr_path = home.temp.path().join("stderr.log");
        publish_stdout_growth(
            &mut sink,
            &stderr_path,
            &mut projection,
            &mut offset,
            &mut pending,
            &mut decoder,
            &mut seq,
            None,
        )
        .await
        .unwrap();

        let files: Vec<_> = std::fs::read_dir(home.outbox())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
            .collect();
        assert_eq!(seq, 1000);
        assert_eq!(
            files.len(),
            1,
            "1,000 RPC delta lines must coalesce to 1 outbox file, got {}",
            files.len()
        );
        let event: Value =
            serde_json::from_slice(&std::fs::read(files[0].path()).unwrap()).unwrap();
        assert_eq!(event["payload"]["seq"], json!(1000));
        assert!(event["payload"]["live_text"]
            .as_str()
            .unwrap()
            .ends_with("w99 "));
    }

    #[tokio::test]
    async fn prompt_result_error_without_agent_end_fails_immediately_instead_of_hanging() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let longhouse_home = temp.path().join("longhouse");
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", &longhouse_home);
        }

        let (started, run_id) =
            start_fake_turn(temp.path(), "scenario=prompt-error-no-agent-end", None).await;
        let summary = started.unwrap();
        let claim = wait_for_terminal(&run_id).await;
        if let Some(pgid) = summary.process_group_id {
            wait_for_process_group_exit(pgid).await;
        }
        let terminal = claim.terminal_event.expect("terminal event recorded");
        assert_eq!(terminal["payload"]["terminal_state"], "run_failed");
        assert_eq!(
            terminal["payload"]["terminal_reason"],
            crate::provider_auth::AUTH_MISSING
        );
        assert!(
            terminal["payload"]["stderr_tail"]
                .as_str()
                .unwrap_or_default()
                .contains("No API key found for openrouter"),
            "unexpected terminal payload: {terminal}"
        );

        match previous_home {
            Some(home) => unsafe { std::env::set_var("LONGHOUSE_HOME", home) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    fn drain_test_sink(session_file: PathBuf, anchor: Option<String>) -> OmpPrintSink {
        let dir = session_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        OmpPrintSink {
            run: ConsoleRun {
                provider: &OMP_CONSOLE,
                session_id: "00000000-0000-0000-0000-000000000001".into(),
                thread_id: "00000000-0000-0000-0000-000000000002".into(),
                turn_id: Some("00000000-0000-0000-0000-000000000003".into()),
                run_id: "00000000-0000-0000-0000-000000000004".into(),
                client_request_id: None,
                launch_id: "launch-drain-test".into(),
                process_group_id: None,
                machine_name: "omp-test".into(),
                local_db_path: None,
                runtime_events_outbox_dir: dir.join("outbox"),
            },
            stdout_path: dir.join("stdout.log"),
            session_dir: dir,
            session_file,
            provider_thread_id: Some("native-omp-drain".into()),
            source_anchor_id: anchor,
            binding_emitted: true,
        }
    }

    fn omp_jsonl_lines(records: &[Value]) -> String {
        let mut out = String::new();
        for record in records {
            out.push_str(&serde_json::to_string(record).unwrap());
            out.push('\n');
        }
        out
    }

    #[tokio::test]
    async fn an_elided_omp_rpc_frame_completes_from_the_native_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let timestamp = 1797380418294_i64;
        let final_text = "Verification run after final edits\nState & next step";
        let records = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": "native-omp-drain",
                "timestamp": "2026-12-16T00:10:16.978Z",
                "cwd": temp.path().display().to_string(),
            }),
            json!({
                "type": "message",
                "id": "8d0c11f6",
                "timestamp": "2026-12-16T00:37:03.657Z",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": final_text}],
                    "stopReason": "stop",
                    "timestamp": timestamp,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&records)).unwrap();

        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({"type": "session", "id": "native-omp-drain"}),
            )
            .unwrap();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "thinking", "thinking": "x"},
                            "…[41 items elided for RPC frame]",
                        ],
                        "stopReason": "stop",
                        "timestamp": timestamp,
                    },
                }),
            )
            .unwrap();
        projection
            .apply(Some("native-omp-drain"), &json!({"type": "agent_end"}))
            .unwrap();
        assert!(projection.final_assistant_elided);
        assert!(projection.expects_drained_assistant());

        let mut sink = drain_test_sink(session_file, None);
        assert!(sink.wait_for_source_drained(&projection, true).await);
        assert_eq!(sink.source_anchor_id.as_deref(), Some("8d0c11f6"));
        let (state, reason) =
            terminal_state_for_projection(&projection, Some(true), false, None, true, true, true);
        assert_eq!(state, "run_completed", "{reason:?}");

        // Without the elision marker an empty RPC reply still fails; real
        // provider errors must not be masked by the transcript.
        let mut unelided = OmpStreamProjection::default();
        unelided
            .apply(
                Some("native-omp-drain"),
                &json!({"type": "session", "id": "native-omp-drain"}),
            )
            .unwrap();
        unelided
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": ""}],
                        "stopReason": "stop",
                        "timestamp": timestamp,
                    },
                }),
            )
            .unwrap();
        assert!(!unelided.final_assistant_elided);
        assert_eq!(
            terminal_state_for_projection(&unelided, Some(true), false, None, true, true, true).0,
            "run_failed"
        );
    }

    #[test]
    fn source_is_drained_survives_atomic_rewrite_that_shifts_and_shrinks_offsets() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "native-omp-drain",
            "timestamp": "2026-12-09T21:24:18.565Z",
            "cwd": temp.path().display().to_string(),
        });
        let long_padding = "x".repeat(2000);
        let prior_records = vec![
            header.clone(),
            json!({
                "type": "message",
                "id": "prev-assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": format!("prior reply {long_padding}")}],
                    "stopReason": "stop",
                    "timestamp": 1796856000000_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&prior_records)).unwrap();
        let anchor = last_assistant_record_id(&session_file);
        assert_eq!(anchor.as_deref(), Some("prev-assistant"));

        // OMP rewrites the file with a leading title line and shorter earlier
        // records so total length shrinks and old byte offsets land mid-line.
        let rewritten_records = vec![
            json!({"type": "title", "v": 1, "title": "Work summary", "updatedAt": "2026-12-09T22:54:00.000Z"}),
            header,
            json!({
                "type": "message",
                "id": "prev-assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "prior reply"}],
                    "stopReason": "stop",
                    "timestamp": 1796856000000_i64,
                },
            }),
            json!({
                "type": "message",
                "id": "turn-2-assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Updated the configuration."}],
                    "stopReason": "stop",
                    "timestamp": 1796856837821_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&rewritten_records)).unwrap();

        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Updated the configuration."}],
                        "stopReason": "stop",
                        "timestamp": 1796856837821_i64,
                    },
                }),
            )
            .unwrap();

        let mut sink = drain_test_sink(session_file, anchor);
        assert!(sink.source_is_drained(&projection).unwrap());
        assert_eq!(sink.source_anchor_id.as_deref(), Some("turn-2-assistant"));
    }

    #[test]
    fn source_is_drained_survives_compaction_that_drops_prior_anchor() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "native-omp-drain",
            "timestamp": "2026-12-09T21:24:18.565Z",
            "cwd": temp.path().display().to_string(),
        });
        let compacted = vec![
            header,
            json!({
                "type": "message",
                "id": "compacted-turn",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Compacted reply."}],
                    "stopReason": "stop",
                    "timestamp": 1796857000000_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&compacted)).unwrap();

        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Compacted reply."}],
                        "stopReason": "stop",
                        "timestamp": 1796857000000_i64,
                    },
                }),
            )
            .unwrap();

        let mut sink = drain_test_sink(session_file, Some("pruned-anchor-id".into()));
        assert!(sink.source_is_drained(&projection).unwrap());
        assert_eq!(sink.source_anchor_id.as_deref(), Some("compacted-turn"));
    }

    #[test]
    fn source_is_drained_rejects_unpersisted_duplicate_reply_and_incomplete_json() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "native-omp-drain",
            "timestamp": "2026-12-09T21:24:18.565Z",
            "cwd": temp.path().display().to_string(),
        });
        let records = vec![
            header,
            json!({
                "type": "message",
                "id": "turn-1",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Done."}],
                    "stopReason": "stop",
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&records)).unwrap();
        let anchor = last_assistant_record_id(&session_file);
        assert_eq!(anchor.as_deref(), Some("turn-1"));

        // Turn 2 produced the same text "Done." on stdout, but OMP never
        // persisted it to the bound JSONL file.
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Done."}],
                        "stopReason": "stop",
                    },
                }),
            )
            .unwrap();

        let mut sink = drain_test_sink(session_file.clone(), anchor);
        assert!(!sink.source_is_drained(&projection).unwrap());

        // Appending a truncated JSON line still fails the drain check.
        let mut corrupted = std::fs::read_to_string(&session_file).unwrap();
        corrupted.push_str("{\"type\":\"message\",\"id\":\"broken\"\n");
        std::fs::write(&session_file, corrupted).unwrap();
        assert!(sink.source_is_drained(&projection).is_err());
    }

    #[test]
    fn source_is_drained_rejects_mismatched_timestamp_and_id() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let records = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": "native-omp-drain",
                "timestamp": "2026-12-09T21:24:18.565Z",
                "cwd": temp.path().display().to_string(),
            }),
            json!({
                "type": "message",
                "id": "msg-native-1",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Done."}],
                    "stopReason": "stop",
                    "timestamp": 1000_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&records)).unwrap();

        // Identical text, different timestamp: rejected even with no anchor.
        let mut wrong_ts = OmpStreamProjection::default();
        wrong_ts
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Done."}],
                        "stopReason": "stop",
                        "timestamp": 2000_i64,
                    },
                }),
            )
            .unwrap();
        let mut sink = drain_test_sink(session_file.clone(), None);
        assert!(!sink.source_is_drained(&wrong_ts).unwrap());

        // Identical text and timestamp, mismatched stream message id: rejected.
        let mut wrong_id = OmpStreamProjection::default();
        wrong_id
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "id": "msg-native-other",
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Done."}],
                        "stopReason": "stop",
                        "timestamp": 1000_i64,
                    },
                }),
            )
            .unwrap();
        assert!(!sink.source_is_drained(&wrong_id).unwrap());
    }

    #[test]
    fn terminal_state_reports_unbound_source_before_drain_failure() {
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Reply."}],
                        "stopReason": "stop",
                    },
                }),
            )
            .unwrap();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({"type": "agent_end", "isTerminal": true}),
            )
            .unwrap();
        assert_eq!(
            terminal_state_for_projection(&projection, Some(true), false, None, true, false, false),
            (
                "run_failed",
                Some("OMP completed without an exact native session file".to_string()),
            )
        );
    }

    #[tokio::test]
    async fn wait_for_source_drained_waits_briefly_for_late_native_flush() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "native-omp-drain",
            "timestamp": "2026-12-09T21:24:18.565Z",
            "cwd": temp.path().display().to_string(),
        });
        std::fs::write(&session_file, omp_jsonl_lines(&[header])).unwrap();

        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Flushed shortly after stdout."}],
                        "stopReason": "stop",
                        "timestamp": 1796859000000_i64,
                    },
                }),
            )
            .unwrap();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({"type": "agent_end", "isTerminal": true}),
            )
            .unwrap();

        let delayed_file = session_file.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let mut file = OpenOptions::new().append(true).open(&delayed_file).unwrap();
            let line = serde_json::to_string(&json!({
                "type": "message",
                "id": "late-flush-id",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Flushed shortly after stdout."}],
                    "stopReason": "stop",
                    "timestamp": 1796859000000_i64,
                },
            }))
            .unwrap();
            writeln!(file, "{line}").unwrap();
        });

        let mut sink = drain_test_sink(session_file, None);
        assert!(sink.wait_for_source_drained(&projection, true).await);
        assert_eq!(sink.source_anchor_id.as_deref(), Some("late-flush-id"));
        writer.await.unwrap();
    }

    #[test]
    fn existing_run_omits_source_anchor_for_wake_binding_and_round_trips_claim() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous = set_test_longhouse_home(temp.path().join("longhouse"));
        let registry = crate::turn_claims::default_registry().unwrap();

        let session_dir = temp.path().join("sessions");
        std::fs::create_dir_all(&session_dir).unwrap();
        let session_file = session_dir.join("2026-12-09T21-24-18-565Z_native-omp-drain.jsonl");
        let records = vec![
            json!({
                "type": "session",
                "version": 3,
                "id": "native-omp-drain",
                "timestamp": "2026-12-09T21:24:18.565Z",
                "cwd": temp.path().display().to_string(),
            }),
            json!({
                "type": "message",
                "id": "wake-reply-id",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Background task finished."}],
                    "stopReason": "stop",
                    "timestamp": 1796859100000_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&records)).unwrap();

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let prev_run_id = Uuid::new_v4().to_string();
        let stdout_path = temp.path().join("stdout.log");
        let stderr_path = temp.path().join("stderr.log");
        let fifo = temp.path().join("rpc-stdin");
        registry
            .claim(&prev_run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &prev_run_id,
                std::process::id(),
                std::process::id() as i32,
                None,
                OMP_PRINT_ADAPTER,
                "launch-roundtrip",
                Some("native-omp-drain"),
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                json!({
                    "session_file": session_file,
                    "session_dir": session_dir,
                    "argv": ["omp", "--mode", "rpc"],
                }),
            )
            .unwrap();
        let prev_claim = registry.read(&prev_run_id).unwrap();
        let invocation = ConsoleInvocation::from_claim(
            &prev_claim,
            Arc::new(crate::console_rpc::ConsoleRpcInput::new(fifo)),
        )
        .unwrap();

        // User follow-up captures the pre-turn tail anchor and round-trips it through the claim.
        let user_run = existing_run(&invocation, true).unwrap();
        assert_eq!(user_run.source_anchor_id.as_deref(), Some("wake-reply-id"));
        let user_run_id = Uuid::new_v4().to_string();
        let user_config = lifecycle_config(
            temp.path(),
            &temp.path().join("fake-omp"),
            &session_id,
            &thread_id,
            &user_run_id,
            "next user turn",
            Some("native-omp-drain".into()),
            Some(session_file.clone()),
            "user",
            None,
            None,
        );
        registry
            .claim(&user_run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &user_run_id,
                user_run.pid,
                user_run.process_group_id,
                None,
                OMP_PRINT_ADAPTER,
                &invocation.launch_id,
                Some(&invocation.provider_thread_id),
                &user_run.stdout_path.to_string_lossy(),
                &user_run.stderr_path.to_string_lossy(),
                invocation_spawn_result(&user_config, &invocation, &user_run),
            )
            .unwrap();
        let recovered_user_sink = sink_for_claim(
            &registry.read(&user_run_id).unwrap(),
            "omp-test",
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            recovered_user_sink.source_anchor_id.as_deref(),
            Some("wake-reply-id")
        );

        // Wake binding omits the tail anchor so crash recovery still drains the already-persisted wake reply.
        let wake_run = existing_run(&invocation, false).unwrap();
        assert_eq!(wake_run.source_anchor_id, None);
        let wake_run_id = Uuid::new_v4().to_string();
        let wake_config = lifecycle_config(
            temp.path(),
            &temp.path().join("fake-omp"),
            &session_id,
            &thread_id,
            &wake_run_id,
            "",
            Some("native-omp-drain".into()),
            Some(session_file.clone()),
            "wake",
            Some("wake-1".into()),
            Some(invocation.launch_id.clone()),
        );
        registry
            .claim(&wake_run_id, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &wake_run_id,
                wake_run.pid,
                wake_run.process_group_id,
                None,
                OMP_PRINT_ADAPTER,
                &invocation.launch_id,
                Some(&invocation.provider_thread_id),
                &wake_run.stdout_path.to_string_lossy(),
                &wake_run.stderr_path.to_string_lossy(),
                invocation_spawn_result(&wake_config, &invocation, &wake_run),
            )
            .unwrap();
        let mut recovered_wake_sink = sink_for_claim(
            &registry.read(&wake_run_id).unwrap(),
            "omp-test",
            None,
            true,
        )
        .unwrap();
        assert_eq!(recovered_wake_sink.source_anchor_id, None);

        let mut wake_projection = OmpStreamProjection::default();
        wake_projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Background task finished."}],
                        "stopReason": "stop",
                        "timestamp": 1796859100000_i64,
                    },
                }),
            )
            .unwrap();
        assert!(recovered_wake_sink
            .source_is_drained(&wake_projection)
            .unwrap());

        restore_test_longhouse_home(previous);
    }

    #[test]
    fn source_is_drained_matches_real_omp_v19_wire_and_native_shape() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let native_records = vec![
            json!({
                "type": "title",
                "v": 1,
                "title": "",
                "updatedAt": "2026-12-09T21:24:18.565Z",
                "pad": "                                        ",
            }),
            json!({
                "type": "session",
                "version": 3,
                "id": "native-omp-drain",
                "timestamp": "2026-12-09T21:24:18.565Z",
                "cwd": temp.path().display().to_string(),
            }),
            json!({
                "type": "message",
                "id": "a6c0dafb",
                "parentId": "95e3ad10",
                "timestamp": "2026-12-09T22:53:31.996Z",
                "runtime": {"version": "19.4.4"},
                "message": {
                    "role": "assistant",
                    "content": [{"type": "toolCall", "id": "call_1", "name": "read", "arguments": {"path": "README.md"}}],
                    "stopReason": "toolUse",
                    "timestamp": 1796856805837_i64,
                    "completedAt": 1796856811995_i64,
                },
            }),
            json!({
                "type": "custom",
                "customType": "tool_execution_start",
                "id": "233233a5",
                "parentId": "a6c0dafb",
                "timestamp": "2026-12-09T22:53:32.002Z",
                "data": {"toolCallId": "call_1", "toolName": "read"},
            }),
            json!({
                "type": "message",
                "id": "a76a2bea",
                "parentId": "233233a5",
                "timestamp": "2026-12-09T22:54:00.622Z",
                "runtime": {"version": "19.4.4"},
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Finished verifying the build."}],
                    "api": "test-stream",
                    "provider": "test-provider",
                    "model": "test-model",
                    "usage": {"input": 2, "output": 12, "totalTokens": 14},
                    "stopReason": "stop",
                    "timestamp": 1796856837821_i64,
                    "duration": 2799.16,
                    "ttft": 1751.68,
                    "completedAt": 1796856840622_i64,
                },
            }),
            json!({
                "type": "custom",
                "customType": "session_exit",
                "id": "4d16e18f",
                "parentId": "a76a2bea",
                "timestamp": "2026-12-09T22:54:00.835Z",
                "data": {"reason": "sigterm", "kind": "signal"},
                "runtime": {"version": "19.4.4"},
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&native_records)).unwrap();

        // Real OMP 19.x RPC message_end omits message.id and carries top-level
        // messageId ("msg-13") plus the identical numeric message.timestamp.
        let mut projection = OmpStreamProjection::default();
        projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "messageId": "msg-13",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Finished verifying the build."}],
                        "api": "test-stream",
                        "provider": "test-provider",
                        "model": "test-model",
                        "usage": {"input": 2, "output": 12, "totalTokens": 14},
                        "stopReason": "stop",
                        "timestamp": 1796856837821_i64,
                        "duration": 2799.16,
                        "ttft": 1751.68,
                        "completedAt": 1796856840622_i64,
                    },
                }),
            )
            .unwrap();
        assert_eq!(projection.final_assistant_id, None);
        assert_eq!(projection.final_assistant_timestamp, Some(1796856837821));

        let mut sink = drain_test_sink(session_file, Some("a6c0dafb".into()));
        assert!(sink.source_is_drained(&projection).unwrap());
        assert_eq!(sink.source_anchor_id.as_deref(), Some("a76a2bea"));
    }

    #[test]
    fn source_is_drained_advances_anchor_past_first_turn_when_wake_reply_already_landed() {
        let temp = tempfile::tempdir().unwrap();
        let session_file = temp.path().join("native.jsonl");
        let header = json!({
            "type": "session",
            "version": 3,
            "id": "native-omp-drain",
            "timestamp": "2026-12-09T21:24:18.565Z",
            "cwd": temp.path().display().to_string(),
        });
        let records = vec![
            header,
            json!({
                "type": "message",
                "id": "turn-0",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Earlier"}],
                    "stopReason": "stop",
                    "timestamp": 1000_i64,
                },
            }),
            json!({
                "type": "message",
                "id": "turn-1",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "First reply"}],
                    "stopReason": "stop",
                    "timestamp": 2000_i64,
                },
            }),
            json!({
                "type": "message",
                "id": "wake-1",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Wake reply"}],
                    "stopReason": "stop",
                    "timestamp": 3000_i64,
                },
            }),
        ];
        std::fs::write(&session_file, omp_jsonl_lines(&records)).unwrap();

        let mut sink = drain_test_sink(session_file, Some("turn-0".into()));

        let mut first_projection = OmpStreamProjection::default();
        first_projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "First reply"}],
                        "stopReason": "stop",
                        "timestamp": 2000_i64,
                    },
                }),
            )
            .unwrap();
        assert!(sink.source_is_drained(&first_projection).unwrap());
        assert_eq!(sink.source_anchor_id.as_deref(), Some("turn-1"));

        let mut wake_projection = OmpStreamProjection::default();
        wake_projection
            .apply(
                Some("native-omp-drain"),
                &json!({
                    "type": "message_end",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "Wake reply"}],
                        "stopReason": "stop",
                        "timestamp": 3000_i64,
                    },
                }),
            )
            .unwrap();
        assert!(sink.source_is_drained(&wake_projection).unwrap());
        assert_eq!(sink.source_anchor_id.as_deref(), Some("wake-1"));
    }

    #[test]
    fn omp_async_job_updates_describe_the_job_from_its_tool_script() {
        let event = json!({
            "type": "message",
            "message": {
                "role": "toolResult",
                "details": {
                    "async": {"state": "running", "jobId": "echo-2", "type": "bash"},
                    "trace": {"script": "echo \"=== CALENDAR ===\"\nzeta-knowledge calendar --hours 54 --plain"}
                }
            }
        });
        let updates = omp_async_job_updates(&event, None);
        assert_eq!(updates.len(), 1);
        let (item, pending) = &updates[0];
        assert!(pending);
        assert_eq!(item.id, "echo-2");
        assert_eq!(
            item.description.as_deref(),
            Some("echo \"=== CALENDAR ===\" zeta-knowledge calendar --hours 54 --plain")
        );
    }

    /// On 2026-12-31 a command that had run 2m 40s read "1m 40s": the job was
    /// timed from OMP's move to the background, a minute into the call.
    #[test]
    fn a_command_moved_to_the_background_is_timed_from_when_it_started() {
        let mut projection = OmpStreamProjection::default();
        let started =
            json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "bash"});
        projection.apply(None, &started).unwrap();
        let seen = Utc::now();
        std::thread::sleep(Duration::from_millis(5));
        let moved = json!({
            "type": "tool_execution_end", "toolCallId": "c1", "toolName": "bash",
            "result": {"details": {"async": {"state": "running", "jobId": "audit", "type": "bash"}}},
        });
        projection.apply(None, &moved).unwrap();
        let updates = omp_async_job_updates(&moved, projection.live.closed_call_started_at());
        let (item, pending) = &updates[0];
        assert!(pending);
        let at = DateTime::parse_from_rfc3339(item.started_at.as_deref().unwrap()).unwrap();
        assert!(at <= seen, "{at} is after the start was read at {seen}");

        // The next event closed no call, so it lends its time to nothing.
        projection
            .apply(None, &json!({"type": "turn_start"}))
            .unwrap();
        assert_eq!(projection.live.closed_call_started_at(), None);
    }

    #[tokio::test]
    async fn parked_omp_switches_model_and_thinking_level_and_preserves_state_across_restart() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        let prev_user_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
            std::env::set_var("HOME", temp.path().join("userhome"));
        }
        struct RestoreEnv(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                        None => std::env::remove_var("LONGHOUSE_HOME"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }
        let _restore = RestoreEnv(prev_home, prev_user_home);

        let fake = temp.path().join("fake-omp");
        write_fake_omp(&fake);
        let session_dir = temp.path().join("omp-sessions");
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();

        let make_cfg = |run_id: &str,
                        prompt: &str,
                        resume_id: Option<String>,
                        resume_file: Option<PathBuf>,
                        model: Option<&str>,
                        effort: Option<&str>| OmpPrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run_id.to_string(),
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            omp_bin: fake.to_string_lossy().to_string(),
            prompt: prompt.to_string(),
            image_paths: Vec::new(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            profile: None,
            session_dir: Some(session_dir.clone()),
            resume_provider_thread_id: resume_id,
            resume_session_file: resume_file,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "omp-model-test".to_string(),
            local_db_path: None,
        };

        let wait_parked = |run_id: String| {
            let reg = crate::turn_claims::default_registry().unwrap();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let claim = reg.read(&run_id).unwrap();
                    if claim.state == "terminal"
                        && claim.invocation_state.as_deref() == Some("parked")
                    {
                        return claim;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "run {run_id} never parked: {claim:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        };

        // Turn 1: launch with Default (`None`, `None`) and park with background job.
        let run1 = Uuid::new_v4().to_string();
        registry
            .claim(&run1, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let first = start_omp_print_turn(make_cfg(&run1, "scenario=user", None, None, None, None))
            .await
            .unwrap();
        let claim1 = wait_parked(run1.clone()).await;
        let native_id = claim1.provider_thread_id.clone().unwrap();
        let session_file = PathBuf::from(claim1.source_path.clone().unwrap());
        let rpc_log_path = PathBuf::from(format!("{}.rpc.log", session_file.display()));
        let read_rpcs = || -> Vec<Value> {
            std::fs::read_to_string(&rpc_log_path)
                .unwrap_or_default()
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        };

        // Turn 2: switch to explicit `provider/model` + `high` on parked OMP.
        let run2 = Uuid::new_v4().to_string();
        registry
            .claim(&run2, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let second = start_omp_print_turn(make_cfg(
            &run2,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("anthropic/claude-sonnet-5-5"),
            Some("high"),
        ))
        .await
        .unwrap();
        assert_eq!(second.pid, first.pid);
        let rpcs = read_rpcs();
        assert_eq!(rpcs.len(), 2, "{rpcs:?}");
        assert_eq!(rpcs[0]["type"], "set_model");
        assert_eq!(rpcs[0]["provider"], "anthropic");
        assert_eq!(rpcs[0]["modelId"], "claude-sonnet-5-5");
        assert_eq!(rpcs[1]["type"], "set_thinking_level");
        assert_eq!(rpcs[1]["level"], "high");
        wait_parked(run2.clone()).await;

        // Turn 3 (rejected): bad model fails explicitly and restores previous known model.
        let run3_bad = Uuid::new_v4().to_string();
        registry
            .claim(&run3_bad, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let err = start_omp_print_turn(make_cfg(
            &run3_bad,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("anthropic/bad-model"),
            Some("high"),
        ))
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("Model not found"), "{err:#}");

        // Turn 3b: bare model id (`gpt-5.4`) resolves via `get_available_models`
        // AND re-sends `set_thinking_level` because OMP can clamp thinking level
        // when switching models!
        let before_bare = read_rpcs().len();
        let run3_bare = Uuid::new_v4().to_string();
        registry
            .claim(&run3_bare, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let bare = start_omp_print_turn(make_cfg(
            &run3_bare,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("gpt-5.4"),
            Some("high"),
        ))
        .await
        .unwrap();
        assert_eq!(bare.pid, first.pid);
        let rpcs = read_rpcs();
        assert_eq!(rpcs.len(), before_bare + 2, "{rpcs:?}");
        assert_eq!(rpcs[before_bare]["type"], "set_model");
        assert_eq!(rpcs[before_bare]["provider"], "openai");
        assert_eq!(rpcs[before_bare]["modelId"], "gpt-5.4");
        assert_eq!(rpcs[before_bare + 1]["type"], "set_thinking_level");
        assert_eq!(rpcs[before_bare + 1]["level"], "high");
        wait_parked(run3_bare.clone()).await;

        // Graceful daemon restart: owner record and `applied-settings.json` survive!
        let owner_path = temp
            .path()
            .join("longhouse/managed-local/conversation-locks/owners/omp")
            .join(format!("{}.json", first.pid.unwrap()));
        assert!(owner_path.is_file());
        crate::console_lifecycle::handoff_locks_for_daemon_restart();
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        crate::console_lifecycle::unregister(&first.launch_id);
        assert!(
            owner_path.is_file(),
            "OMP owner file must survive restart handoff"
        );
        assert_eq!(
            recover_omp_print_turns("omp-model-test", None)
                .await
                .unwrap(),
            1
        );

        // Turn 4 (after restart): reset back to Default (`None`, `None`) uses
        // initial default observed from `get_state` (`anthropic/claude-opus-5-5`, `medium`).
        let before_reset = read_rpcs().len();
        let run4 = Uuid::new_v4().to_string();
        registry
            .claim(&run4, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let fourth = start_omp_print_turn(make_cfg(
            &run4,
            "finish now",
            Some(native_id.clone()),
            Some(session_file.clone()),
            None,
            None,
        ))
        .await
        .unwrap();
        assert_eq!(fourth.pid, first.pid);
        let rpcs = read_rpcs();
        assert_eq!(rpcs.len(), before_reset + 2, "{rpcs:?}");
        assert_eq!(rpcs[before_reset]["type"], "set_model");
        assert_eq!(rpcs[before_reset]["provider"], "anthropic");
        assert_eq!(rpcs[before_reset]["modelId"], "claude-opus-5-5");
        assert_eq!(rpcs[before_reset + 1]["type"], "set_thinking_level");
        assert_eq!(rpcs[before_reset + 1]["level"], "medium");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let claim = registry.read(&run4).unwrap();
            if claim.invocation_state.as_deref() == Some("closed") {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "OMP invocation did not close: {claim:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
    }

    #[tokio::test]
    async fn adopt_parked_omp_invocation_not_parked_race_never_kills_live_process() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        struct RestoreEnv(Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                        None => std::env::remove_var("LONGHOUSE_HOME"),
                    }
                }
            }
        }
        let _restore = RestoreEnv(prev_home);

        // Spawn a real long-lived sleeper in its own process group so we can
        // prove `InvocationNotParked` NEVER signals or kills it.
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");
        crate::console_sink::own_process_group(&mut cmd, || Ok(()));
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        let pgid = pid as i32;

        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let launch_id = Uuid::new_v4().to_string();
        let native_id = Uuid::new_v4().to_string();
        let run1 = Uuid::new_v4().to_string();
        let run2 = Uuid::new_v4().to_string();
        let run_dir = temp.path().join("run1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let stdout_path = run_dir.join("stdout.log");
        let stderr_path = run_dir.join("stderr.log");
        std::fs::write(&stdout_path, b"").unwrap();
        std::fs::write(&stderr_path, b"").unwrap();
        let fifo = run_dir.join(crate::console_rpc::RPC_STDIN);
        crate::console_rpc::create_fifo(&fifo).unwrap();
        AppliedSettings::initial(None, None).save(&run_dir).unwrap();

        let registry = crate::turn_claims::default_registry().unwrap();
        registry
            .claim(&run1, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run1,
                pid,
                pgid,
                crate::turn_claims::process_start_time_for_pid(Some(pid)),
                OMP_PRINT_ADAPTER,
                &launch_id,
                Some(&native_id),
                &stdout_path.to_string_lossy(),
                &stderr_path.to_string_lossy(),
                json!({
                    "session_dir": temp.path(),
                    "session_file": temp.path().join("s.jsonl"),
                    "argv": ["omp"],
                }),
            )
            .unwrap();
        registry
            .claim(&run2, &session_id, &thread_id, None, None, "omp")
            .unwrap();

        // Build an invocation that is ALREADY `Responding` (simulating a
        // provider-started wake racing right before `send_user_input`).
        let input = Arc::new(crate::console_rpc::ConsoleRpcInput::new(fifo));
        let invocation = Arc::new(ConsoleInvocation::new(
            "omp",
            native_id.clone(),
            launch_id.clone(),
            pid,
            pgid,
            TurnBinding {
                run_id: run1.clone(),
                turn_id: None,
                client_request_id: None,
                origin: TurnOrigin::User,
            },
            input,
        ));
        let cfg = OmpPrintRunConfig {
            session_id: session_id.clone(),
            thread_id,
            turn_id: None,
            run_id: run2,
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            omp_bin: "omp".to_string(),
            prompt: "hello".to_string(),
            image_paths: Vec::new(),
            model: None,
            effort: None,
            profile: None,
            session_dir: None,
            resume_provider_thread_id: Some(native_id),
            resume_session_file: None,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "test".to_string(),
            local_db_path: None,
        };
        let err = adopt_parked_turn(&cfg, invocation).await.unwrap_err();
        assert!(
            err.is::<crate::console_lifecycle::InvocationNotParked>(),
            "expected InvocationNotParked, got {err:#}"
        );
        assert!(
            crate::process_group::group_is_alive(pgid),
            "InvocationNotParked race must NEVER kill the live OMP process group"
        );
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn omp_cold_resume_parked_default_followup_works_without_effort_suffix() {
        let _guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("LONGHOUSE_HOME");
        let prev_user_home = std::env::var_os("HOME");
        let user_home = temp.path().join("userhome");
        std::fs::create_dir_all(user_home.join(".omp/agent")).unwrap();
        // Shape matching real `~/.omp/agent/config.yml` without a `:effort` suffix.
        std::fs::write(
            user_home.join(".omp/agent/config.yml"),
            "modelRoles:\n  default: anthropic/claude-opus-5-5\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
            std::env::set_var("HOME", &user_home);
        }
        struct RestoreEnv(Option<std::ffi::OsString>, Option<std::ffi::OsString>);
        impl Drop for RestoreEnv {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(v) => std::env::set_var("LONGHOUSE_HOME", v),
                        None => std::env::remove_var("LONGHOUSE_HOME"),
                    }
                    match &self.1 {
                        Some(v) => std::env::set_var("HOME", v),
                        None => std::env::remove_var("HOME"),
                    }
                }
            }
        }
        let _restore = RestoreEnv(prev_home, prev_user_home);

        let fake = temp.path().join("fake-omp");
        write_fake_omp(&fake);
        let session_dir = temp.path().join("omp-sessions");
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let registry = crate::turn_claims::default_registry().unwrap();

        let make_cfg = |run_id: &str,
                        prompt: &str,
                        resume_id: Option<String>,
                        resume_file: Option<PathBuf>,
                        model: Option<&str>,
                        effort: Option<&str>| OmpPrintRunConfig {
            session_id: session_id.clone(),
            thread_id: thread_id.clone(),
            turn_id: None,
            run_id: run_id.to_string(),
            client_request_id: None,
            cwd: temp.path().to_path_buf(),
            omp_bin: fake.to_string_lossy().to_string(),
            prompt: prompt.to_string(),
            image_paths: Vec::new(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            profile: None,
            session_dir: Some(session_dir.clone()),
            resume_provider_thread_id: resume_id,
            resume_session_file: resume_file,
            origin: "user".to_string(),
            wake_id: None,
            invocation_id: None,
            machine_name: "omp-resume-default-test".to_string(),
            local_db_path: None,
        };

        let wait_claim = |run_id: String, expected_inv: &'static str| {
            let reg = crate::turn_claims::default_registry().unwrap();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let claim = reg.read(&run_id).unwrap();
                    if claim.state == "terminal"
                        && claim.invocation_state.as_deref() == Some(expected_inv)
                    {
                        return claim;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "run {run_id} never reached {expected_inv}: {claim:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            }
        };

        // Turn 1: fresh session with Default model/effort completes and closes.
        let run1 = Uuid::new_v4().to_string();
        registry
            .claim(&run1, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let first = start_omp_print_turn(make_cfg(&run1, "scenario=plain", None, None, None, None))
            .await
            .unwrap();
        let claim1 = wait_claim(run1.clone(), "closed").await;
        crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
        let native_id = claim1.provider_thread_id.clone().unwrap();
        let session_file = PathBuf::from(claim1.source_path.clone().unwrap());

        // Turn 2: cold resume with Default model/effort parks on background work.
        let run2 = Uuid::new_v4().to_string();
        registry
            .claim(&run2, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let second = start_omp_print_turn(make_cfg(
            &run2,
            "scenario=user",
            Some(native_id.clone()),
            Some(session_file.clone()),
            None,
            None,
        ))
        .await
        .unwrap();
        wait_claim(run2.clone(), "parked").await;

        // Turn 3: ordinary follow-up with Default model/effort on the parked
        // resumed session must succeed even though config.yml has no `:effort`.
        let run3 = Uuid::new_v4().to_string();
        registry
            .claim(&run3, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        start_omp_print_turn(make_cfg(
            &run3,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            None,
            None,
        ))
        .await
        .unwrap();
        wait_claim(run3.clone(), "parked").await;

        // Turn 4: switching model while effort stays Default must also succeed
        // and not leave effort as Unknown for Turn 5.
        let run4 = Uuid::new_v4().to_string();
        registry
            .claim(&run4, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        start_omp_print_turn(make_cfg(
            &run4,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("openai/gpt-5.4"),
            None,
        ))
        .await
        .unwrap();
        wait_claim(run4.clone(), "parked").await;

        // Turn 5: setting an explicit effort works, then resetting back to
        // Default refuses cleanly because no default effort is known.
        let run5 = Uuid::new_v4().to_string();
        registry
            .claim(&run5, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        start_omp_print_turn(make_cfg(
            &run5,
            "scenario=keep-parked",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("openai/gpt-5.4"),
            Some("high"),
        ))
        .await
        .unwrap();
        wait_claim(run5.clone(), "parked").await;

        let run6 = Uuid::new_v4().to_string();
        registry
            .claim(&run6, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let reset_err = start_omp_print_turn(make_cfg(
            &run6,
            "scenario=parked_reset_refused",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("openai/gpt-5.4"),
            None,
        ))
        .await
        .unwrap_err();
        assert!(
            format!("{reset_err:#}").contains("reasoning effort"),
            "expected explicit refusal when resetting explicit effort without known default: {reset_err:#}"
        );

        let _ = crate::console_lifecycle::lookup("omp", &native_id)
            .expect("parked OMP worker must stay live after reset refusal");

        // Follow-up with explicit effort finishes cleanly on the same live worker.
        let run7 = Uuid::new_v4().to_string();
        registry
            .claim(&run7, &session_id, &thread_id, None, None, "omp")
            .unwrap();
        let final_turn = start_omp_print_turn(make_cfg(
            &run7,
            "finish now",
            Some(native_id.clone()),
            Some(session_file.clone()),
            Some("openai/gpt-5.4"),
            Some("high"),
        ))
        .await
        .unwrap();
        assert_eq!(final_turn.pid, second.pid);
        wait_claim(run7, "closed").await;
        crate::console_lifecycle::stop_test_monitor(&second.launch_id).await;
    }
}
