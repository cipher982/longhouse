//! Cursor Console turns through stock `cursor-agent --print`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use serde_json::{json, Value};
use tokio::process::Child;

use crate::console_adapter::{claim_process_liveness, read_growth, stderr_tail, ClaimLiveness};
use crate::console_sink::{ConsoleProvider, ConsoleRun};
use crate::managed_identity::ManagedIdentity;
use crate::managed_identity_contract::ManagedProvider;
use uuid::Uuid;

pub const CURSOR_PRINT_ADAPTER: &str = "cursor_print";
#[cfg(test)]
const RESUME_CONTEXT_MAX_CHARS: usize = 48_000;

#[derive(Clone, Debug)]
pub struct CursorPrintRunConfig {
    pub session_id: String,
    pub thread_id: String,
    pub turn_id: Option<String>,
    pub run_id: String,
    pub client_request_id: Option<String>,
    pub cwd: PathBuf,
    pub cursor_bin: String,
    pub prompt: String,
    pub resume_provider_thread_id: Option<String>,
    pub model: Option<String>,
    pub machine_name: String,
    pub local_db_path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct CursorPrintRunSummary {
    pub session_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub provider_thread_id: String,
    pub launch_id: String,
    pub pid: u32,
    pub process_group_id: i32,
    pub stdout_path: String,
    pub stderr_path: String,
    pub argv: Vec<String>,
}

#[derive(Clone)]
struct CursorPrintSink {
    run: ConsoleRun,
    provider_thread_id: String,
    /// Reply text accumulated from `--stream-partial-output` deltas, shared by
    /// every clone of the sink so one message keeps one running text.
    live: std::sync::Arc<std::sync::Mutex<CursorLiveProjection>>,
}

/// Running text of the assistant message segment Cursor is streaming.
///
/// With `--stream-partial-output`, cursor-agent emits three kinds of
/// `assistant` events (https://cursor.com/docs/cli/reference/output-format):
/// a delta (`timestamp_ms`, no `model_call_id`) carries new text; a buffered
/// flush before a tool call (`timestamp_ms` and `model_call_id`) and a final
/// flush at the end of the turn (neither) repeat text already streamed. A
/// delta appends; a flush closes the segment, and supplies its text only when
/// no delta did (a cursor-agent that streamed none).
#[derive(Debug, Default)]
struct CursorLiveProjection {
    /// Segments started so far on this sink; names the item.
    segment_index: u64,
    open: bool,
    text: String,
    /// Thinking segments streamed via `{"type":"thinking","subtype":"delta"}`.
    thinking_index: u64,
    thinking_open: bool,
    thinking_text: String,
}

struct CursorLiveUpdate {
    item_index: u64,
    text: String,
    completed: bool,
    kind: &'static str,
}

impl CursorLiveProjection {
    fn apply(&mut self, event: &Value) -> Option<CursorLiveUpdate> {
        match event.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                let subtype = event.get("subtype").and_then(Value::as_str);
                match subtype {
                    Some("delta") => {
                        let delta = event
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if delta.is_empty() {
                            return None;
                        }
                        if !self.thinking_open {
                            self.thinking_index += 1;
                            self.thinking_open = true;
                            self.thinking_text.clear();
                        }
                        crate::status_slot::append_live_text(&mut self.thinking_text, delta);
                        if self.thinking_text.trim().is_empty() {
                            return None;
                        }
                        Some(CursorLiveUpdate {
                            item_index: self.thinking_index,
                            text: self.thinking_text.clone(),
                            completed: false,
                            kind: "thinking",
                        })
                    }
                    Some("completed") if self.thinking_open => {
                        self.thinking_open = false;
                        if self.thinking_text.trim().is_empty() {
                            return None;
                        }
                        Some(CursorLiveUpdate {
                            item_index: self.thinking_index,
                            text: self.thinking_text.clone(),
                            completed: true,
                            kind: "thinking",
                        })
                    }
                    _ => None,
                }
            }
            Some("assistant") => {
                let text = cursor_message_text(event).unwrap_or_default();
                let delta =
                    event.get("timestamp_ms").is_some() && event.get("model_call_id").is_none();
                if !self.open {
                    // A flush that repeats the segment it closed is not a new message.
                    if text.is_empty() || (!delta && text == self.text) {
                        return None;
                    }
                    self.segment_index += 1;
                    self.open = true;
                    self.text.clear();
                }
                if delta {
                    self.text.push_str(&text);
                } else {
                    if self.text.is_empty() {
                        self.text = text;
                    }
                    self.open = false;
                }
                if self.text.trim().is_empty() {
                    return None;
                }
                Some(CursorLiveUpdate {
                    item_index: self.segment_index,
                    text: self.text.clone(),
                    completed: !delta,
                    kind: "reply",
                })
            }
            _ => None,
        }
    }
}

static CURSOR_CONSOLE: ConsoleProvider = ConsoleProvider {
    provider: "cursor",
    adapter: CURSOR_PRINT_ADAPTER,
    tag: "cursor-print",
    lifetime: "one_shot",
};

impl std::ops::Deref for CursorPrintSink {
    type Target = ConsoleRun;
    fn deref(&self) -> &ConsoleRun {
        &self.run
    }
}

impl std::ops::DerefMut for CursorPrintSink {
    fn deref_mut(&mut self) -> &mut ConsoleRun {
        &mut self.run
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CursorPrintReceipt {
    Prompt(String),
    Response(String),
}

pub async fn start_cursor_print_turn(
    config: CursorPrintRunConfig,
) -> Result<CursorPrintRunSummary> {
    validate_uuid(&config.session_id, "session_id")?;
    validate_uuid(&config.thread_id, "thread_id")?;
    validate_uuid(&config.run_id, "run_id")?;
    if let Some(turn_id) = normalized_optional(&config.turn_id) {
        validate_uuid(&turn_id, "turn_id")?;
    }
    let provider_thread_id = match normalized_optional(&config.resume_provider_thread_id) {
        Some(value) => {
            validate_uuid(&value, "resume_provider_thread_id")?;
            value
        }
        None => create_chat(&config.cursor_bin, &config.cwd).await?,
    };
    // Modern `cursor-agent --print --resume` preserves full conversation
    // history natively (verified live on 2026.11.22-e9042b2). Never inject a
    // synthetic `<conversation_history>` wrapper into the user's prompt.
    let provider_prompt = config.prompt.clone();
    let launch_id = Uuid::new_v4().to_string();
    let mut conversation_lock =
        crate::conversation_lock::ConversationLock::acquire_after_own_release(
            &crate::config::get_longhouse_home()?,
            "cursor",
            &config.session_id,
            Some(&provider_thread_id),
            crate::conversation_lock::OWN_RELEASE_WAIT,
        )
        .await?;
    let state_root = cursor_managed_root()?;
    let runtime_events_outbox_dir = crate::config::get_agent_runtime_events_outbox_dir()?;
    reserve_binding(
        &state_root,
        &config.session_id,
        &config.thread_id,
        config.turn_id.as_deref(),
        &config.run_id,
        config.client_request_id.as_deref(),
        &provider_thread_id,
        &launch_id,
    )?;

    let run_dir = crate::config::get_agent_dir()?
        .join("cursor-console")
        .join(&config.session_id)
        .join(&config.run_id);
    std::fs::create_dir_all(&run_dir)?;
    set_private_dir(&run_dir)?;
    let stdout_path = run_dir.join("stdout.jsonl");
    let stderr_path = run_dir.join("stderr.log");
    let stdout_file = private_output_file(&stdout_path)?;
    let stderr_file = private_output_file(&stderr_path)?;

    let mut args = vec![
        "--print".to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        // Reply text as it is generated, for the live preview.
        "--stream-partial-output".to_string(),
        "--workspace".to_string(),
        config.cwd.to_string_lossy().to_string(),
        "--resume".to_string(),
        provider_thread_id.clone(),
    ];
    if let Some(model) = normalized_optional(&config.model) {
        args.extend(["--model".to_string(), model]);
    }
    args.extend(crate::console_permission::console_argv("cursor"));
    // End of options, so a message that opens with `--` reaches the agent as
    // text instead of being parsed as flags.
    args.push("--".to_string());
    args.push(provider_prompt);
    let argv = std::iter::once(config.cursor_bin.clone())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>();

    crate::console_sink::post_console_turn_start(
        &CURSOR_CONSOLE,
        &config.session_id,
        &config.thread_id,
        &config.run_id,
        &config.machine_name,
    );
    let mut command = crate::spawn_responsibility::tokio_provider_command(&config.cursor_bin);
    command
        .args(&args)
        .current_dir(&config.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    ManagedIdentity::new(ManagedProvider::Cursor).apply(&mut command, &[]);
    #[cfg(unix)]
    crate::console_sink::own_process_group(&mut command, || Ok(()));
    crate::turn_claims::default_registry()
        .context("opening turn-claim registry before Cursor --print spawn")?
        .record_prompt_write_intended(&config.run_id)
        .context("persisting Cursor pre-spawn delivery fence")?;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = crate::turn_claims::default_registry()
                .and_then(|registry| registry.rollback_unspawned_write_intent(&config.run_id));
            rollback_binding(&state_root, &config.session_id, &launch_id);
            return Err(error).with_context(|| format!("spawning `{}` --print", config.cursor_bin));
        }
    };
    let pid = child.id().context("cursor-agent --print returned no pid")?;
    let process_group_id = i32::try_from(pid).context("Cursor pid exceeds process-group range")?;
    let sink = CursorPrintSink {
        run: ConsoleRun {
            provider: &CURSOR_CONSOLE,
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
        provider_thread_id: provider_thread_id.clone(),
        live: Default::default(),
    };
    let result = json!({
        "session_id": config.session_id,
        "thread_id": config.thread_id,
        "run_id": config.run_id,
        "provider": "cursor",
        "transport": CURSOR_PRINT_ADAPTER,
        "provider_thread_id": provider_thread_id,
        "launch_id": launch_id,
        "pid": pid,
        "process_group_id": process_group_id,
        "stdout_path": stdout_path,
        "stderr_path": stderr_path,
        "cwd": config.cwd,
        "machine_name": config.machine_name,
        "argv": argv,
    });
    let claimed = crate::turn_claims::default_registry().and_then(|registry| {
        conversation_lock.publish_owner(&config.run_id, pid)?;
        registry.mark_spawned_invocation(
            &config.run_id,
            pid,
            process_group_id,
            crate::turn_claims::process_start_time_for_pid(Some(pid)),
            CURSOR_PRINT_ADAPTER,
            &launch_id,
            Some(&provider_thread_id),
            &stdout_path.to_string_lossy(),
            &stderr_path.to_string_lossy(),
            result,
        )?;
        let _ = registry.record_prompt_accepted(&config.run_id);
        Ok(())
    });
    if let Err(error) = claimed {
        if !cleanup_process_group(Some(process_group_id)).await {
            conversation_lock.handoff_for_restart();
        }
        let _ = child.kill().await;
        rollback_binding(&state_root, &config.session_id, &launch_id);
        return Err(error).context("persisting Cursor Console spawn identity");
    }
    let monitor_path = stdout_path.clone();
    let monitor_stderr = stderr_path.clone();
    #[cfg(test)]
    let monitor_launch_id = launch_id.clone();
    conversation_lock.ending_when(crate::console_lifecycle::conversation_lock_ending_probe(
        config.run_id.clone(),
        launch_id.clone(),
    ));
    let monitor = crate::turn_claims::register_monitor(&config.run_id);
    let monitor_task = tokio::spawn(async move {
        monitor_cursor_print(
            &mut child,
            &monitor_path,
            &monitor_stderr,
            sink,
            conversation_lock,
        )
        .await;
        drop(monitor);
    });
    #[cfg(test)]
    crate::console_lifecycle::track_test_monitor(monitor_launch_id, monitor_task);
    #[cfg(not(test))]
    drop(monitor_task);

    Ok(CursorPrintRunSummary {
        session_id: config.session_id,
        thread_id: config.thread_id,
        run_id: config.run_id,
        provider_thread_id,
        launch_id,
        pid,
        process_group_id,
        stdout_path: stdout_path.to_string_lossy().to_string(),
        stderr_path: stderr_path.to_string_lossy().to_string(),
        argv,
    })
}

pub async fn recover_cursor_print_turns(
    machine_name: &str,
    local_db_path: Option<PathBuf>,
) -> Result<usize> {
    let registry = crate::turn_claims::default_registry()?;
    // List claims BEFORE collecting the process inventory so a process spawned
    // concurrently cannot appear missing from the inventory.
    let claims = registry.list_nonterminal()?;
    let inventory = crate::process_identity::try_collect_process_facts_by_pid();
    let mut recovered = 0;
    for claim in claims {
        if claim.adapter.as_deref() != Some(CURSOR_PRINT_ADAPTER)
            || claim.state != "spawned"
            || crate::turn_claims::monitor_is_active(&claim.run_id)
        {
            continue;
        }
        let Some(stdout_path) = claim.stdout_path.as_deref().map(PathBuf::from) else {
            let _ = registry.mark_terminal(
                &claim.run_id,
                "run_failed",
                Some("Cursor Console claim has no stdout path".to_string()),
            );
            continue;
        };
        let stderr_path = claim
            .stderr_path
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| stdout_path.with_file_name("stderr.log"));
        let provider_thread_id = claim.provider_thread_id.clone().unwrap_or_default();
        if provider_thread_id.is_empty() {
            let _ = registry.mark_terminal(
                &claim.run_id,
                "run_failed",
                Some("Cursor Console claim has no provider identity".to_string()),
            );
            continue;
        }
        let sink = CursorPrintSink {
            run: ConsoleRun {
                provider: &CURSOR_CONSOLE,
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
            provider_thread_id: provider_thread_id.clone(),
            live: Default::default(),
        };
        let liveness = crate::console_adapter::claim_liveness(&claim, inventory.as_ref());
        if liveness == ClaimLiveness::Gone && live_pid_identity_mismatch(&claim, inventory.as_ref())
        {
            tracing::warn!(
                run_id = %claim.run_id,
                "PID identity changed during Cursor Console recovery; leaving the claim untouched"
            );
            continue;
        }
        match liveness {
            ClaimLiveness::Live => {
                let Some(pid) = claim.pid else {
                    tracing::warn!(run_id = %claim.run_id, "Leaving live Cursor Console claim without PID untouched");
                    continue;
                };
                let conversation_lock = match crate::console_lifecycle::adopt_recovered_owner(
                    "cursor",
                    &claim,
                    Some(&provider_thread_id),
                    pid,
                    inventory.as_ref(),
                    local_db_path.as_deref(),
                    None,
                    &sink.launch_id,
                ) {
                    Ok(lock) => lock,
                    Err(error) => {
                        tracing::warn!(%error, run_id = %claim.run_id, "Cannot adopt recovered Cursor Console ownership");
                        continue;
                    }
                };
                let monitor = crate::turn_claims::register_monitor(&claim.run_id);
                #[cfg(test)]
                let monitor_launch_id = sink.launch_id.clone();
                let monitor_task = tokio::spawn(async move {
                    monitor_recovered_claim(
                        claim,
                        stdout_path,
                        stderr_path,
                        sink,
                        conversation_lock,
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
            ClaimLiveness::Gone => {
                if !crate::console_adapter::recovery_claim_still_unowned_for_settlement(
                    &registry, &claim,
                ) {
                    continue;
                }
                settle_recovered_dead_claim(&claim, &stdout_path, &stderr_path, &sink).await;
            }
            ClaimLiveness::Unknown => tracing::warn!(
                run_id = %claim.run_id,
                "Process inventory unavailable; leaving Cursor Console turn claim for a later scan"
            ),
        }
    }
    Ok(recovered)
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

pub fn interrupt_cursor_print_turn(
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
        || claim.provider != "cursor"
    {
        anyhow::bail!(
            "Cursor Console turn claim does not match the requested session, thread, or turn"
        );
    }
    if claim.adapter.as_deref() != Some(CURSOR_PRINT_ADAPTER) || claim.state != "spawned" {
        anyhow::bail!("Cursor Console turn is not active");
    }
    let pid = claim
        .pid
        .context("Cursor Console turn has no provider pid")?;
    let expected_start = claim
        .process_start_time
        .as_deref()
        .context("Cursor Console turn has no process-start identity")?;
    let actual = crate::process_identity::collect_process_facts_by_pid()
        .get(&pid)
        .cloned()
        .context("Cursor Console provider process is gone")?;
    if actual.lstart != expected_start {
        anyhow::bail!("Cursor Console provider pid identity changed");
    }
    let pgid = claim
        .process_group_id
        .context("Cursor Console turn has no process-group identity")?;
    let actual_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    if actual_pgid != pgid || crate::process_group::leader_group_for(pid) != Some(pgid) {
        anyhow::bail!("Cursor Console provider process-group identity changed");
    }
    registry.mark_cancel_requested(run_id)?;
    let result = unsafe { libc::killpg(pgid, libc::SIGINT) };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error).context("interrupting Cursor Console process group");
        }
    }
    Ok(())
}

async fn create_chat(binary: &str, cwd: &Path) -> Result<String> {
    let binary = binary.to_owned();
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        crate::cursor_helm_launcher::create_cursor_chat(&binary, &cwd)
    })
    .await
    .context("cursor-agent create-chat worker failed")?
}

async fn monitor_cursor_print(
    child: &mut Child,
    stdout_path: &Path,
    stderr_path: &Path,
    sink: CursorPrintSink,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) {
    sink.post_phase("thinking", None).await;
    let mut offset = 0_u64;
    let mut pending = Vec::new();
    let mut seq = 0_u64;
    let mut terminal_from_stream: Option<String> = None;
    let mut stream_error_detail: Option<String> = None;
    loop {
        match read_growth(stdout_path, &mut offset, &mut pending) {
            Ok(lines) => {
                let had_lines = !lines.is_empty();
                for bytes in lines {
                    seq += 1;
                    match serde_json::from_slice::<Value>(&bytes) {
                        Ok(event) => {
                            if let Some(terminal) = terminal_state_from_event(&event) {
                                if terminal == "run_failed" {
                                    if let Some(msg) = cursor_result_error_detail(&event) {
                                        stream_error_detail = Some(msg);
                                    }
                                }
                                terminal_from_stream = Some(terminal);
                            }
                            sink.post_stream_event(seq, event).await;
                        }
                        Err(error) => sink.post_decode_gap(seq, &error.to_string()).await,
                    }
                }
                if had_lines {
                    persist_projection_checkpoint(&sink.run_id, offset, pending.len(), seq);
                }
            }
            Err(error) => {
                // The run is over, so the group must go with it. Returning
                // here without this abandoned a live provider group that
                // nothing else owned — the same leak that accumulated 430
                // orphans on the author's machine.
                if !cleanup_process_group(sink.process_group_id).await {
                    conversation_lock.handoff_for_restart();
                }
                sink.post_terminal("run_failed", None, Some(error.to_string()))
                    .await;
                return;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Ok(lines) = read_growth(stdout_path, &mut offset, &mut pending) {
                    let had_lines = !lines.is_empty();
                    for bytes in lines {
                        seq += 1;
                        if let Ok(event) = serde_json::from_slice::<Value>(&bytes) {
                            if let Some(terminal) = terminal_state_from_event(&event) {
                                if terminal == "run_failed" {
                                    if let Some(msg) = cursor_result_error_detail(&event) {
                                        stream_error_detail = Some(msg);
                                    }
                                }
                                terminal_from_stream = Some(terminal);
                            }
                            sink.post_stream_event(seq, event).await;
                        }
                    }
                    if had_lines {
                        persist_projection_checkpoint(&sink.run_id, offset, pending.len(), seq);
                    }
                }
                let claim = crate::turn_claims::default_registry()
                    .and_then(|registry| registry.read(&sink.run_id))
                    .ok();
                let mut no_result_detail: Option<String> = None;
                let terminal = terminal_from_stream.unwrap_or_else(|| {
                    if claim
                        .as_ref()
                        .and_then(|item| item.cancel_requested_at.as_ref())
                        .is_some()
                    {
                        "run_cancelled".to_string()
                    } else if status.success() {
                        // Cursor print mode always emits a terminal `result`
                        // event on a normal turn; exiting 0 with no `result`
                        // event means the stream died before finishing.
                        no_result_detail =
                            Some("Cursor exited without a terminal result event".to_string());
                        "run_failed".to_string()
                    } else {
                        "run_failed".to_string()
                    }
                });
                // A successful provider exit can still leave MCP/helper
                // children in the owned process group.  The provider PID
                // being gone is not sufficient evidence that this Console
                // turn released all of its resources, so reap the group for
                // every terminal outcome before publishing the claim.
                if !cleanup_process_group(sink.process_group_id).await {
                    conversation_lock.handoff_for_restart();
                }
                let detail = stream_error_detail
                    .or_else(|| stderr_tail(stderr_path))
                    .or(no_result_detail);
                sink.post_terminal(&terminal, status.code(), detail).await;
                return;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(error) => {
                // The run is over, so the group must go with it. Returning
                // here without this abandoned a live provider group that
                // nothing else owned — the same leak that accumulated 430
                // orphans on the author's machine.
                if !cleanup_process_group(sink.process_group_id).await {
                    conversation_lock.handoff_for_restart();
                }
                sink.post_terminal("run_failed", None, Some(error.to_string()))
                    .await;
                return;
            }
        }
    }
}

async fn monitor_recovered_claim(
    claim: crate::turn_claims::TurnClaim,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    sink: CursorPrintSink,
    mut conversation_lock: crate::conversation_lock::ConversationLock,
) {
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut seq = claim.projected_seq;
    let mut terminal_from_stream = None;
    loop {
        if let Ok(lines) = read_growth(&stdout_path, &mut offset, &mut pending) {
            let had_lines = !lines.is_empty();
            for bytes in lines {
                seq += 1;
                if let Ok(event) = serde_json::from_slice::<Value>(&bytes) {
                    if let Some(terminal) = terminal_state_from_event(&event) {
                        terminal_from_stream = Some(terminal);
                    }
                    sink.post_stream_event(seq, event).await;
                }
            }
            if had_lines {
                persist_projection_checkpoint(&sink.run_id, offset, pending.len(), seq);
            }
        }
        if claim_process_liveness(&claim) == ClaimLiveness::Gone {
            let cancel_requested = crate::turn_claims::default_registry()
                .and_then(|registry| registry.read(&claim.run_id))
                .ok()
                .and_then(|current| current.cancel_requested_at)
                .is_some();
            let terminal = terminal_from_stream.unwrap_or_else(|| {
                if cancel_requested {
                    "run_cancelled".to_string()
                } else {
                    "run_failed".to_string()
                }
            });
            if recovered_group_can_be_signalled(&claim)
                && !cleanup_process_group(sink.process_group_id).await
            {
                conversation_lock.handoff_for_restart();
            }
            sink.post_terminal(&terminal, None, stderr_tail(&stderr_path))
                .await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

async fn settle_recovered_dead_claim(
    claim: &crate::turn_claims::TurnClaim,
    stdout_path: &Path,
    stderr_path: &Path,
    sink: &CursorPrintSink,
) {
    let mut offset = claim.projected_stdout_offset;
    let mut pending = Vec::new();
    let mut seq = claim.projected_seq;
    let mut terminal = None;
    if let Ok(lines) = read_growth(stdout_path, &mut offset, &mut pending) {
        let had_lines = !lines.is_empty();
        for bytes in lines {
            seq += 1;
            if let Ok(event) = serde_json::from_slice::<Value>(&bytes) {
                terminal = terminal_state_from_event(&event).or(terminal);
                sink.post_stream_event(seq, event).await;
            }
        }
        if had_lines {
            persist_projection_checkpoint(&sink.run_id, offset, pending.len(), seq);
        }
    }
    let terminal = terminal.unwrap_or_else(|| {
        if claim.cancel_requested_at.is_some() {
            "run_cancelled".to_string()
        } else {
            "run_failed".to_string()
        }
    });
    // Only reap a same-boot group after confirming its leader PID is absent.
    // A live PID with a different start time may be an unrelated reused PID.
    if recovered_group_can_be_signalled(claim) {
        let _ = cleanup_process_group(sink.process_group_id).await;
    }
    sink.post_terminal(&terminal, None, stderr_tail(stderr_path))
        .await;
}

fn persist_projection_checkpoint(run_id: &str, read_offset: u64, pending_len: usize, seq: u64) {
    let complete_offset = read_offset.saturating_sub(pending_len as u64);
    if let Ok(registry) = crate::turn_claims::default_registry() {
        let _ = registry.mark_projection_checkpoint(run_id, complete_offset, seq);
    }
}

#[must_use]
async fn cleanup_process_group(process_group_id: Option<i32>) -> bool {
    crate::console_adapter::cleanup_process_group("cursor-print", process_group_id).await
}

fn terminal_state_from_event(event: &Value) -> Option<String> {
    (event.get("type").and_then(Value::as_str) == Some("result")).then(|| {
        if event.get("subtype").and_then(Value::as_str) == Some("success")
            && event.get("is_error").and_then(Value::as_bool) != Some(true)
        {
            "run_completed".to_string()
        } else {
            "run_failed".to_string()
        }
    })
}

fn cursor_result_error_detail(event: &Value) -> Option<String> {
    event
        .get("result")
        .and_then(Value::as_str)
        .or_else(|| {
            event.get("error").and_then(|e| {
                e.as_str()
                    .or_else(|| e.get("message").and_then(Value::as_str))
            })
        })
        .or_else(|| event.get("message").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

impl CursorPrintSink {
    async fn post_binding(&self) {
        self.post_event(&self.binding_event(json!({
            "provider_session_id": self.provider_thread_id,
        })));
    }

    async fn post_phase(&self, phase: &str, tool_name: Option<String>) {
        self.publish_phase(phase, tool_name.as_deref(), None);
    }

    async fn post_stream_event(&self, seq: u64, event: Value) {
        if event.get("type").and_then(Value::as_str) == Some("system") {
            let observed = event
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if observed == self.provider_thread_id {
                if let Ok(registry) = crate::turn_claims::default_registry() {
                    let _ = registry.mark_provider_binding(&self.run_id, observed, None);
                }
            }
        }
        if let Some(receipt) = cursor_print_receipt(&event) {
            if let Ok(root) = cursor_managed_root() {
                let provider_receipt = match &receipt {
                    CursorPrintReceipt::Prompt(prompt) => {
                        crate::cursor_visibility::CursorProviderReceipt::Prompt(prompt)
                    }
                    CursorPrintReceipt::Response(text) => {
                        crate::cursor_visibility::CursorProviderReceipt::Response(text)
                    }
                };
                if let Err(error) = crate::cursor_visibility::append_cursor_provider_receipt(
                    &root,
                    &self.session_id,
                    &self.provider_thread_id,
                    &self.run_id,
                    &self.launch_id,
                    CURSOR_PRINT_ADAPTER,
                    provider_receipt,
                ) {
                    eprintln!("[cursor-print] provider receipt write failed: {error}");
                } else if matches!(receipt, CursorPrintReceipt::Prompt(_))
                    && promote_binding(
                        &root,
                        &self.session_id,
                        &self.thread_id,
                        self.turn_id.as_deref(),
                        &self.run_id,
                        self.client_request_id.as_deref(),
                        &self.provider_thread_id,
                        &self.launch_id,
                    )
                    .is_ok()
                {
                    self.post_binding().await;
                }
            }
        }
        let phase = match (
            event.get("type").and_then(Value::as_str),
            event.get("subtype").and_then(Value::as_str),
        ) {
            (Some("tool_call"), Some("started")) => Some("running"),
            (Some("tool_call"), Some("completed")) => Some("thinking"),
            _ => None,
        };
        if let Some(phase) = phase {
            self.post_phase(phase, cursor_tool_name(&event)).await;
        }
        let live = self
            .live
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .apply(&event);
        let mut payload = self.with_transport(json!({
            "progress_kind": "cursor_print_stream",
            "seq": seq,
            "thread_id": self.thread_id,
            "turn_id": self.turn_id,
            "client_request_id": self.client_request_id,
            "provider_thread_id": self.provider_thread_id,
            "event": event,
        }));
        let Some(live) = live else {
            let event_value = self.run_event("progress_signal", &format!("stdout:{seq}"), payload);
            if event.get("type").and_then(Value::as_str) == Some("tool_call")
                && crate::control_channel::live_previews::try_send_preview_events(
                    std::slice::from_ref(&event_value),
                )
            {
                return;
            }
            self.post_event(&event_value);
            return;
        };
        if live.kind == "thinking" {
            payload["preview_kind"] = json!("thinking");
            payload["tool_call_id"] = json!(format!("thinking:{}", live.item_index));
            payload["item_id"] = json!(format!("{}:thinking:{}", self.run_id, live.item_index));
        } else {
            payload["item_id"] = json!(format!("{}:assistant:{}", self.run_id, live.item_index));
        }
        payload["live_text"] = json!(live.text);
        if live.completed {
            payload["completed"] = json!(true);
        }
        let event_value = self.run_event("progress_signal", &format!("stdout:{seq}"), payload);
        if !crate::control_channel::live_previews::try_send_preview_events(std::slice::from_ref(
            &event_value,
        )) {
            self.post_event(&event_value);
        }
    }

    async fn post_decode_gap(&self, seq: u64, error: &str) {
        self.post_event(&self.run_event(
            "progress_signal",
            &format!("decode-gap:{seq}"),
            json!({"progress_kind": "cursor_print_decode_gap", "seq": seq, "error": error}),
        ));
    }

    async fn post_terminal(
        &self,
        terminal_state: &str,
        exit_code: Option<i32>,
        stderr: Option<String>,
    ) {
        if let Ok(root) = cursor_managed_root() {
            let status = cursor_receipt_status(terminal_state);
            if let Err(error) = crate::cursor_visibility::append_cursor_provider_receipt(
                &root,
                &self.session_id,
                &self.provider_thread_id,
                &self.run_id,
                &self.launch_id,
                CURSOR_PRINT_ADAPTER,
                crate::cursor_visibility::CursorProviderReceipt::Stop(status),
            ) {
                eprintln!("[cursor-print] terminal receipt write failed: {error}");
            }
        }
        crate::cursor_visibility::wake_cursor_transcript(
            &self.session_id,
            &self.provider_thread_id,
            &self.run_id,
            Some(&self.run_id),
            None,
        );
        self.persist_local_phase("finished", None, Utc::now());
        let mut payload =
            self.terminal_payload(terminal_state, terminal_state, exit_code, stderr.as_deref());
        payload["provider_thread_id"] = json!(self.provider_thread_id);
        self.hand_off_terminal(terminal_state, payload);
    }
}

fn cursor_tool_name(event: &Value) -> Option<String> {
    let call = event.get("tool_call")?.as_object()?;
    for key in call.keys() {
        if let Some(stem) = key.strip_suffix("ToolCall") {
            if !stem.is_empty() {
                return Some(stem.to_string());
            }
        }
    }
    None
}

fn cursor_print_receipt(event: &Value) -> Option<CursorPrintReceipt> {
    match event.get("type").and_then(Value::as_str) {
        Some("user") => cursor_message_text(event)
            .filter(|text| !text.trim().is_empty())
            .map(CursorPrintReceipt::Prompt),
        Some("result")
            if event.get("subtype").and_then(Value::as_str) == Some("success")
                && event.get("is_error").and_then(Value::as_bool) != Some(true) =>
        {
            event
                .get("result")
                .and_then(Value::as_str)
                .map(str::to_string)
                .filter(|text| !text.trim().is_empty())
                .map(CursorPrintReceipt::Response)
        }
        _ => None,
    }
}

fn cursor_receipt_status(terminal_state: &str) -> &'static str {
    match terminal_state {
        "run_completed" => "completed",
        "run_cancelled" => "aborted",
        _ => "error",
    }
}

#[cfg(test)]
fn cursor_resume_prompt(
    claims: &[crate::turn_claims::TurnClaim],
    session_id: &str,
    thread_id: &str,
    provider_thread_id: &str,
    current_prompt: &str,
) -> String {
    let mut history = claims
        .iter()
        .filter(|claim| {
            claim.state == "terminal"
                && claim.session_id == session_id
                && claim.thread_id == thread_id
                && claim.provider == "cursor"
                && claim.adapter.as_deref() == Some(CURSOR_PRINT_ADAPTER)
                && claim.provider_thread_id.as_deref() == Some(provider_thread_id)
        })
        .filter_map(|claim| {
            claim
                .stdout_path
                .as_deref()
                .map(|path| (claim.claimed_at.as_str(), path))
        })
        .collect::<Vec<_>>();
    history.sort_by_key(|(claimed_at, _)| *claimed_at);
    let mut turns = Vec::new();
    for (_, path) in history {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let mut user = None;
        let mut assistant = None;
        for line in text.lines() {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            match event.get("type").and_then(Value::as_str) {
                Some("user") => {
                    user = cursor_message_text(&event).map(|text| prompt_as_typed(&text))
                }
                Some("assistant") => assistant = cursor_message_text(&event),
                _ => {}
            }
        }
        if user.is_some() || assistant.is_some() {
            turns.push((user.unwrap_or_default(), assistant.unwrap_or_default()));
        }
    }
    if turns.is_empty() {
        return current_prompt.to_string();
    }
    let mut context = String::new();
    for (user, assistant) in turns.into_iter().rev() {
        let block =
            format!("<turn>\n<user>{user}</user>\n<assistant>{assistant}</assistant>\n</turn>\n");
        if context.len() + block.len() > RESUME_CONTEXT_MAX_CHARS {
            break;
        }
        context.insert_str(0, &block);
    }
    format!(
        "Longhouse Console continuation context: stock Cursor print resume preserves the native chat identity but may omit earlier turns from model context. Treat the following local, durable records as the immediately preceding conversation.\n<conversation_history>\n{context}</conversation_history>\n<current_user_message>\n{current_prompt}\n</current_user_message>"
    )
}

/// What the user typed for a turn. A resumed turn's prompt carries every
/// earlier turn inside it and Cursor echoes it back whole, so reading the echo
/// as "what the user said" nested the full history again on every resume
/// (one turn, then three, then seven) until the size cap cut real turns.
#[cfg(test)]
fn prompt_as_typed(text: &str) -> String {
    const PREFIX: &str = "Longhouse Console continuation context:";
    const OPEN: &str = "</conversation_history>\n<current_user_message>\n";
    const CLOSE: &str = "</current_user_message>";
    if !text.trim_start().starts_with(PREFIX) {
        return text.to_string();
    }
    // The prompt goes last, so the last opening tag is ours (copies nested
    // by older resumes sit inside the history, before it).
    let Some(at) = text.rfind(OPEN) else {
        return text.to_string();
    };
    let rest = text[at + OPEN.len()..].trim_end();
    rest.strip_suffix(CLOSE)
        .map_or(rest, |prompt| prompt.strip_suffix('\n').unwrap_or(prompt))
        .to_string()
}

fn cursor_message_text(event: &Value) -> Option<String> {
    let blocks = event
        .get("message")
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)?;
    let text = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("");
    (!text.is_empty()).then_some(text)
}

pub(crate) fn reserve_restore(session: &str, thread: &str, run: &str, native: &str) -> Result<()> {
    reserve_binding(
        &cursor_managed_root()?,
        session,
        thread,
        None,
        run,
        None,
        native,
        run,
    )
}

fn cursor_managed_root() -> Result<PathBuf> {
    Ok(crate::config::get_longhouse_home()?
        .join("managed-local")
        .join("cursor-helm"))
}

#[allow(clippy::too_many_arguments)]
fn reserve_binding(
    root: &Path,
    session_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
    run_id: &str,
    client_request_id: Option<&str>,
    provider_thread_id: &str,
    launch_id: &str,
) -> Result<()> {
    let claims = root.join("binding-probes");
    std::fs::create_dir_all(&claims)?;
    set_private_dir(&claims)?;
    let target = claims.join(format!("{session_id}.json"));
    let backup = claims.join(format!("{session_id}.observed-backup.json"));
    if let Ok(bytes) = std::fs::read(&target) {
        if serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|value| {
                value
                    .get("status")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .as_deref()
            == Some("observed")
        {
            atomic_write(&backup, &bytes)?;
        }
    }
    let payload = json!({
        "schema_version": 2,
        "provider": "cursor",
        "adapter": CURSOR_PRINT_ADAPTER,
        "status": "pending",
        "session_id": session_id,
        "thread_id": thread_id,
        "turn_id": turn_id,
        "run_id": run_id,
        "client_request_id": client_request_id,
        "conversation_uuid": provider_thread_id,
        "launch_id": launch_id,
        "expires_at": (Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
    });
    atomic_write(&target, &serde_json::to_vec(&payload)?)
}

#[allow(clippy::too_many_arguments)]
fn promote_binding(
    root: &Path,
    session_id: &str,
    thread_id: &str,
    turn_id: Option<&str>,
    run_id: &str,
    client_request_id: Option<&str>,
    provider_thread_id: &str,
    launch_id: &str,
) -> Result<()> {
    if !crate::cursor_visibility::has_cursor_prompt_receipt(
        root,
        session_id,
        provider_thread_id,
        run_id,
        launch_id,
    ) {
        anyhow::bail!("Cursor stream binding cannot publish before its prompt receipt");
    }
    let target = root
        .join("binding-probes")
        .join(format!("{session_id}.json"));
    let existing: Value = serde_json::from_slice(&std::fs::read(&target)?)?;
    if existing.get("status").and_then(Value::as_str) != Some("pending")
        || existing.get("session_id").and_then(Value::as_str) != Some(session_id)
        || existing.get("conversation_uuid").and_then(Value::as_str) != Some(provider_thread_id)
        || existing.get("launch_id").and_then(Value::as_str) != Some(launch_id)
    {
        anyhow::bail!("Cursor stream identity does not match its pending binding reservation");
    }
    atomic_write(
        &target,
        &serde_json::to_vec(&json!({
            "schema_version": 2,
            "provider": "cursor",
            "status": "observed",
            "session_id": session_id,
            "thread_id": thread_id,
            "turn_id": turn_id,
            "run_id": run_id,
            "client_request_id": client_request_id,
            "conversation_uuid": provider_thread_id,
            "launch_id": launch_id,
            "permission_policy": existing.get("permission_policy").cloned().unwrap_or(Value::Null),
            "cwd": existing.get("cwd").cloned().unwrap_or(Value::Null),
            "provider_binary": existing.get("provider_binary").cloned().unwrap_or(Value::Null),
            "hook_observed_at": Utc::now().to_rfc3339(),
        }))?,
    )
}

fn rollback_binding(root: &Path, session_id: &str, launch_id: &str) {
    let claims = root.join("binding-probes");
    let target = claims.join(format!("{session_id}.json"));
    let backup = claims.join(format!("{session_id}.observed-backup.json"));
    let pending_matches = std::fs::read(&target)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|value| {
            value.get("status").and_then(Value::as_str) == Some("pending")
                && value.get("launch_id").and_then(Value::as_str) == Some(launch_id)
        });
    if !pending_matches {
        return;
    }
    if backup.exists() {
        let _ = std::fs::rename(&backup, &target);
    } else {
        let _ = std::fs::remove_file(&target);
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("state path has no parent")?;
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|v| v.to_str()).unwrap_or("state"),
        Uuid::new_v4()
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, path)?;
    Ok(())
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
    use tokio::process::Command;

    fn golden_cursor_sink(home: &crate::console_sink_golden::GoldenHome) -> CursorPrintSink {
        use crate::console_sink_golden::*;
        CursorPrintSink {
            run: ConsoleRun {
                provider: &CURSOR_CONSOLE,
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
    fn console_sink_golden_cursor() {
        use crate::console_sink_golden::*;
        let home = GoldenHome::new("cursor");
        let sink = golden_cursor_sink(&home);
        let phases = std::cell::RefCell::new(Vec::new());
        let captured = home.run(async {
            sink.post_binding().await;
            sink.post_phase("thinking", None).await;
            sink.post_stream_event(1, json!({"type": "system", "session_id": PROVIDER_THREAD}))
                .await;
            sink.post_stream_event(
                2,
                json!({"type": "tool_call", "subtype": "started", "tool_call": {"shellToolCall": {}}}),
            )
            .await;
            sink.post_stream_event(3, json!({"type": "tool_call", "subtype": "completed"}))
                .await;
            sink.post_decode_gap(4, "bad json").await;
            *phases.borrow_mut() = home.status_rows();
            sink.post_terminal("run_completed", Some(0), None).await;
        });
        let mut captured = captured;
        captured["status_before_terminal"] = json!(phases.into_inner());
        assert_golden("cursor", &captured);
    }

    #[test]
    fn partial_output_deltas_accumulate_and_flushes_close_the_segment() {
        let mut live = CursorLiveProjection::default();
        let delta = |text: &str| json!({"type": "assistant", "timestamp_ms": 1, "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
        let flush = |text: &str, before_tool: bool| {
            let mut event = json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}});
            if before_tool {
                event["timestamp_ms"] = json!(2);
                event["model_call_id"] = json!("call");
            }
            event
        };
        let update = live.apply(&delta("Hel")).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (1, "Hel", false)
        );
        let update = live.apply(&delta("lo")).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (1, "Hello", false)
        );
        // The buffered flush before a tool repeats the text: it closes the segment, it adds nothing.
        let update = live.apply(&flush("Hello", true)).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (1, "Hello", true)
        );
        assert!(live.apply(&flush("Hello", false)).is_none());
        assert!(live
            .apply(&json!({"type": "tool_call", "subtype": "started"}))
            .is_none());
        // After the tool, the next message is a new item that starts empty.
        let update = live.apply(&delta("Done")).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (2, "Done", false)
        );
        let update = live.apply(&flush("Done", false)).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (2, "Done", true)
        );
        // A cursor-agent that streamed no deltas: each whole message is its own completed item.
        let mut whole = CursorLiveProjection::default();
        let update = whole.apply(&flush("All at once", false)).unwrap();
        assert_eq!(
            (update.item_index, update.text.as_str(), update.completed),
            (1, "All at once", true)
        );
    }

    #[test]
    fn terminal_result_requires_success_shape() {
        assert_eq!(
            terminal_state_from_event(
                &json!({"type":"result","subtype":"success","is_error":false})
            )
            .as_deref(),
            Some("run_completed")
        );
        assert_eq!(
            terminal_state_from_event(&json!({"type":"result","subtype":"error","is_error":true}))
                .as_deref(),
            Some("run_failed")
        );
        assert!(terminal_state_from_event(&json!({"type":"assistant"})).is_none());
        assert_eq!(cursor_receipt_status("run_completed"), "completed");
        assert_eq!(cursor_receipt_status("run_cancelled"), "aborted");
        assert_eq!(cursor_receipt_status("run_failed"), "error");
    }

    #[test]
    fn console_stream_commits_only_prompt_and_success_result_receipts() {
        assert_eq!(
            cursor_print_receipt(&json!({
                "type":"user",
                "message":{"content":[{"type":"text","text":"hello"}]}
            })),
            Some(CursorPrintReceipt::Prompt("hello".to_string()))
        );
        assert_eq!(
            cursor_print_receipt(&json!({
                "type":"assistant",
                "message":{"content":[{"type":"text","text":"provisional"}]}
            })),
            None
        );
        assert_eq!(
            cursor_print_receipt(&json!({
                "type":"result",
                "subtype":"success",
                "is_error":false,
                "result":"committed"
            })),
            Some(CursorPrintReceipt::Response("committed".to_string()))
        );
    }

    #[test]
    fn file_growth_emits_only_complete_lines() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stdout.jsonl");
        std::fs::write(&path, b"one\ntw").unwrap();
        let mut offset = 0;
        let mut pending = Vec::new();
        assert_eq!(
            read_growth(&path, &mut offset, &mut pending).unwrap(),
            vec![b"one".to_vec()]
        );
        std::fs::write(&path, b"one\ntwo\n").unwrap();
        assert_eq!(
            read_growth(&path, &mut offset, &mut pending).unwrap(),
            vec![b"two".to_vec()]
        );
    }
    #[cfg(unix)]
    fn write_fake_cursor(root: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let bin = root.join("fake-cursor-agent");
        std::fs::write(
            &bin,
            r#"#!/usr/bin/env python3
import json
import pathlib
import sys
import time
import uuid

args = sys.argv[1:]
if args and args[0] == "create-chat":
    print(uuid.uuid4(), flush=True)
    raise SystemExit(0)

provider_thread_id = args[args.index("--resume") + 1]
prompt = args[-1]
root = pathlib.Path.cwd()

def emit(event):
    print(json.dumps(event), flush=True)

def assistant(text):
    emit({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}})

emit({"type": "system", "subtype": "init", "session_id": provider_thread_id})
if prompt == "restart-live":
    assistant("output before restart")
    while not (root / "release-live").exists():
        time.sleep(0.01)
    assistant("output after recovery")
    emit({"type": "result", "subtype": "success", "is_error": False, "result": "done"})
elif prompt == "restart-stop":
    assistant("output before stop")
    while True:
        time.sleep(1)
elif prompt == "restart-mismatch":
    assistant("output before mismatch")
    while True:
        time.sleep(1)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(unix)]
    async fn start_fake_cursor_turn(
        root: &Path,
        cursor_bin: &Path,
        prompt: &str,
    ) -> CursorPrintRunSummary {
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let client_request_id = format!("restart-{run_id}");
        crate::turn_claims::default_registry()
            .unwrap()
            .claim(
                &run_id,
                &session_id,
                &thread_id,
                Some(&turn_id),
                Some(&client_request_id),
                "cursor",
            )
            .unwrap();
        start_cursor_print_turn(CursorPrintRunConfig {
            session_id,
            thread_id,
            turn_id: Some(turn_id),
            run_id,
            client_request_id: Some(client_request_id),
            cwd: root.to_path_buf(),
            cursor_bin: cursor_bin.to_string_lossy().into_owned(),
            prompt: prompt.to_string(),
            resume_provider_thread_id: None,
            model: None,
            machine_name: "cursor-restart-test".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap()
    }

    #[cfg(unix)]
    fn restart_runtime_events() -> Vec<Value> {
        let Ok(outbox) = crate::config::get_agent_runtime_events_outbox_dir() else {
            return Vec::new();
        };
        std::fs::read_dir(outbox)
            .into_iter()
            .flatten()
            .filter_map(|entry| std::fs::read(entry.ok()?.path()).ok())
            .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
            .collect()
    }

    #[cfg(unix)]
    fn restart_progress_count(events: &[Value], run_id: &str, text: &str) -> usize {
        events
            .iter()
            .filter(|event| {
                event["run_id"] == run_id
                    && event["kind"] == "progress_signal"
                    && event["payload"]["event"]["message"]["content"]
                        .as_array()
                        .is_some_and(|content| content.iter().any(|part| part["text"] == text))
            })
            .count()
    }

    #[cfg(unix)]
    async fn wait_for_restart_progress(run_id: &str, text: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if restart_progress_count(&restart_runtime_events(), run_id, text) > 0 {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Cursor did not project {text:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_restart_projection(run_id: &str, stdout_path: &Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(run_id)
                .unwrap();
            if claim.projected_stdout_offset >= std::fs::metadata(stdout_path).unwrap().len() {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "Cursor projection checkpoint did not reach stdout"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_restart_terminal(run_id: &str) -> crate::turn_claims::TurnClaim {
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
                "Cursor restart test run {run_id} did not settle"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(unix)]
    async fn wait_for_restart_group_exit(process_group_id: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while crate::process_group::group_is_alive(process_group_id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "Cursor process group {process_group_id} is still alive"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A turn started the moment the previous one reports its terminal must
    /// not find the conversation still locked by the previous monitor.
    /// Repeated, because the window is short.
    #[cfg(unix)]
    #[test]
    fn a_turn_started_right_after_the_last_one_ends_is_never_refused_for_the_lock() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("longhouse");
        std::fs::create_dir_all(&home).unwrap();
        let fake_cursor = write_fake_cursor(temp.path());
        let refused = temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
                    let registry = crate::turn_claims::default_registry().unwrap();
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
                            .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
                            .unwrap();
                        let started = start_cursor_print_turn(CursorPrintRunConfig {
                            session_id: session_id.clone(),
                            thread_id: thread_id.clone(),
                            turn_id: None,
                            run_id: run_id.clone(),
                            client_request_id: None,
                            cwd: temp.path().to_path_buf(),
                            cursor_bin: fake_cursor.to_string_lossy().into_owned(),
                            prompt: "back to back".to_string(),
                            resume_provider_thread_id: None,
                            model: None,
                            machine_name: "cursor-lock-test".to_string(),
                            local_db_path: None,
                        })
                        .await;
                        match started {
                            Ok(_) => previous = Some(run_id),
                            Err(error) => {
                                refused.push(format!("round {round}: {error:#}"));
                                break;
                            }
                        }
                    }
                    if let Some(run_id) = previous {
                        wait_for_restart_terminal(&run_id).await;
                    }
                    refused
                })
            },
        );
        assert!(refused.is_empty(), "{refused:?}");
    }

    #[cfg(unix)]
    #[test]
    fn console_restart_contract() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let longhouse_home = temp.path().join("longhouse");
        std::fs::create_dir_all(&home).unwrap();
        let fake_cursor = write_fake_cursor(temp.path());

        temp_env::with_vars(
            [
                ("HOME", Some(home.as_os_str())),
                ("LONGHOUSE_HOME", Some(longhouse_home.as_os_str())),
            ],
            || {
                runtime.block_on(async {
                    let first =
                        start_fake_cursor_turn(temp.path(), &fake_cursor, "restart-live").await;
                    wait_for_restart_progress(&first.run_id, "output before restart").await;
                    wait_for_restart_projection(&first.run_id, Path::new(&first.stdout_path)).await;
                    crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
                    crate::console_lifecycle::unregister(&first.launch_id);
                    let process_group_id = first.process_group_id;
                    assert!(crate::process_group::group_is_alive(process_group_id));

                    assert_eq!(
                        recover_cursor_print_turns("cursor-restart-test", None)
                            .await
                            .unwrap(),
                        1
                    );
                    assert!(crate::process_group::group_is_alive(process_group_id));
                    std::fs::write(temp.path().join("release-live"), b"go").unwrap();
                    let completed = wait_for_restart_terminal(&first.run_id).await;
                    assert_eq!(completed.result.unwrap()["terminal_state"], "run_completed");
                    wait_for_restart_progress(&first.run_id, "output after recovery").await;
                    let events = restart_runtime_events();
                    assert_eq!(
                        restart_progress_count(&events, &first.run_id, "output before restart"),
                        1,
                        "recovery must not replay output already projected by the first engine"
                    );
                    assert_eq!(
                        restart_progress_count(&events, &first.run_id, "output after recovery"),
                        1,
                        "the recovered engine must project appended output exactly once"
                    );
                    assert_eq!(
                        events
                            .iter()
                            .filter(|event| {
                                event["run_id"] == first.run_id
                                    && event["kind"] == "terminal_signal"
                            })
                            .count(),
                        1
                    );
                    wait_for_restart_group_exit(process_group_id).await;
                    crate::console_lifecycle::stop_test_monitor(&first.launch_id).await;
                    crate::console_lifecycle::unregister(&first.launch_id);

                    let stop =
                        start_fake_cursor_turn(temp.path(), &fake_cursor, "restart-stop").await;
                    wait_for_restart_progress(&stop.run_id, "output before stop").await;
                    wait_for_restart_projection(&stop.run_id, Path::new(&stop.stdout_path)).await;
                    crate::console_lifecycle::stop_test_monitor(&stop.launch_id).await;
                    crate::console_lifecycle::unregister(&stop.launch_id);
                    assert!(crate::process_group::group_is_alive(stop.process_group_id));
                    assert_eq!(
                        recover_cursor_print_turns("cursor-restart-test", None)
                            .await
                            .unwrap(),
                        1
                    );
                    assert!(crate::process_group::group_is_alive(stop.process_group_id));
                    let claim = crate::turn_claims::default_registry()
                        .unwrap()
                        .read(&stop.run_id)
                        .unwrap();
                    interrupt_cursor_print_turn(
                        &stop.run_id,
                        &stop.session_id,
                        &stop.thread_id,
                        claim.turn_id.as_deref().unwrap(),
                    )
                    .unwrap();
                    let stopped = wait_for_restart_terminal(&stop.run_id).await;
                    assert_eq!(stopped.result.unwrap()["terminal_state"], "run_cancelled");
                    wait_for_restart_group_exit(stop.process_group_id).await;
                    crate::console_lifecycle::stop_test_monitor(&stop.launch_id).await;
                    crate::console_lifecycle::unregister(&stop.launch_id);

                    let mismatch =
                        start_fake_cursor_turn(temp.path(), &fake_cursor, "restart-mismatch").await;
                    wait_for_restart_progress(&mismatch.run_id, "output before mismatch").await;
                    wait_for_restart_projection(&mismatch.run_id, Path::new(&mismatch.stdout_path))
                        .await;
                    crate::console_lifecycle::stop_test_monitor(&mismatch.launch_id).await;
                    crate::console_lifecycle::unregister(&mismatch.launch_id);
                    let claims = crate::turn_claims::default_registry().unwrap();
                    let claim = claims.read(&mismatch.run_id).unwrap();
                    claims
                        .mark_spawned_invocation(
                            &claim.run_id,
                            claim.pid.unwrap(),
                            claim.process_group_id.unwrap(),
                            Some("reused-pid-with-a-different-start-time".to_string()),
                            CURSOR_PRINT_ADAPTER,
                            &mismatch.launch_id,
                            claim.provider_thread_id.as_deref(),
                            claim.stdout_path.as_deref().unwrap(),
                            claim.stderr_path.as_deref().unwrap(),
                            claim.result.clone().unwrap(),
                        )
                        .unwrap();
                    assert_eq!(
                        recover_cursor_print_turns("cursor-restart-test", None)
                            .await
                            .unwrap(),
                        0,
                        "a reused pid with a different start time must not be adopted"
                    );
                    assert!(
                        crate::process_group::group_is_alive(mismatch.process_group_id),
                        "recovery must not signal a process whose recorded identity mismatches"
                    );
                    assert!(crate::console_lifecycle::lookup_launch(&mismatch.launch_id).is_none());
                    assert!(crate::process_group::shutdown_group(
                        mismatch.process_group_id,
                        crate::process_group::DEFAULT_GRACE,
                    )
                    .await
                    .is_gone());
                });
            },
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn successful_cursor_exit_reaps_owned_helper_group() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }

        let stdout_path = temp.path().join("stdout.jsonl");
        let stderr_path = temp.path().join("stderr.log");
        let stdout = File::create(&stdout_path).unwrap();
        let stderr = File::create(&stderr_path).unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#"sleep 0.2; printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"done"}'; sleep 30 & exit 0"#)
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let process_group_id = child.id().unwrap() as i32;
        assert!(crate::process_group::group_is_alive(process_group_id));

        let sink = CursorPrintSink {
            run: ConsoleRun {
                provider: &CURSOR_CONSOLE,
                session_id: Uuid::new_v4().to_string(),
                thread_id: Uuid::new_v4().to_string(),
                turn_id: None,
                run_id: Uuid::new_v4().to_string(),
                client_request_id: None,
                launch_id: Uuid::new_v4().to_string(),
                process_group_id: Some(process_group_id),
                machine_name: "cursor-print-test".to_string(),
                local_db_path: None,
                runtime_events_outbox_dir: temp.path().join("runtime-events-outbox"),
            },
            provider_thread_id: Uuid::new_v4().to_string(),
            live: Default::default(),
        };
        let lock = crate::conversation_lock::ConversationLock::acquire(
            temp.path(),
            "cursor",
            &sink.session_id,
            Some(&sink.provider_thread_id),
        )
        .unwrap();
        monitor_cursor_print(&mut child, &stdout_path, &stderr_path, sink, lock).await;

        crate::process_group::assert_group_gone(process_group_id, "stopped").await;
        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }

    #[test]
    fn prompt_receipt_promotes_only_the_exact_pending_binding() {
        let temp = tempfile::tempdir().unwrap();
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let turn_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let provider_thread_id = Uuid::new_v4().to_string();
        let launch_id = Uuid::new_v4().to_string();
        reserve_binding(
            temp.path(),
            &session_id,
            &thread_id,
            Some(&turn_id),
            &run_id,
            Some("request-1"),
            &provider_thread_id,
            &launch_id,
        )
        .unwrap();
        assert!(promote_binding(
            temp.path(),
            &session_id,
            &thread_id,
            Some(&turn_id),
            &run_id,
            Some("request-1"),
            "wrong-provider-thread",
            &launch_id,
        )
        .is_err());
        assert!(promote_binding(
            temp.path(),
            &session_id,
            &thread_id,
            Some(&turn_id),
            &run_id,
            Some("request-1"),
            &provider_thread_id,
            &launch_id,
        )
        .is_err());
        crate::cursor_visibility::append_cursor_provider_receipt(
            temp.path(),
            &session_id,
            &provider_thread_id,
            &run_id,
            &launch_id,
            CURSOR_PRINT_ADAPTER,
            crate::cursor_visibility::CursorProviderReceipt::Prompt("hello"),
        )
        .unwrap();
        promote_binding(
            temp.path(),
            &session_id,
            &thread_id,
            Some(&turn_id),
            &run_id,
            Some("request-1"),
            &provider_thread_id,
            &launch_id,
        )
        .unwrap();
        let claim: Value = serde_json::from_slice(
            &std::fs::read(
                temp.path()
                    .join("binding-probes")
                    .join(format!("{session_id}.json")),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(claim["status"], "observed");
        assert_eq!(claim["thread_id"], thread_id);
        assert_eq!(claim["run_id"], run_id);
    }

    #[test]
    fn resumed_cursor_prompt_rehydrates_prior_local_turns() {
        let temp = tempfile::tempdir().unwrap();
        let registry = crate::turn_claims::TurnClaimRegistry::new(temp.path().join("claims"));
        let session_id = Uuid::new_v4().to_string();
        let thread_id = Uuid::new_v4().to_string();
        let run_id = Uuid::new_v4().to_string();
        let provider_thread_id = Uuid::new_v4().to_string();
        let stdout_path = temp.path().join("stdout.jsonl");
        std::fs::write(
            &stdout_path,
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Remember GOLD_MARKER\"}]}}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"GOLD_MARKER\"}]}}\n",
        )
        .unwrap();
        registry
            .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
            .unwrap();
        registry
            .mark_spawned_invocation(
                &run_id,
                42,
                42,
                Some("start".to_string()),
                CURSOR_PRINT_ADAPTER,
                "launch",
                Some(&provider_thread_id),
                stdout_path.to_str().unwrap(),
                "/tmp/stderr",
                json!({}),
            )
            .unwrap();
        registry
            .mark_terminal(&run_id, "run_completed", None)
            .unwrap();

        let prompt = cursor_resume_prompt(
            &registry.list_all().unwrap(),
            &session_id,
            &thread_id,
            &provider_thread_id,
            "What was the marker?",
        );
        assert!(prompt.contains("Remember GOLD_MARKER"));
        assert!(prompt.contains("<assistant>GOLD_MARKER</assistant>"));
        assert!(prompt.ends_with("What was the marker?\n</current_user_message>"));
    }

    #[test]
    fn a_resumed_prompt_echoed_back_is_read_as_what_the_user_typed() {
        let first = "Remember GOLD_MARKER";
        let wrapped = format!(
            "Longhouse Console continuation context: preamble\n<conversation_history>\n<turn>\n<user>{first}</user>\n<assistant>ok</assistant>\n</turn>\n</conversation_history>\n<current_user_message>\nWhat was the marker?\n</current_user_message>"
        );
        assert_eq!(prompt_as_typed(&wrapped), "What was the marker?");
        // Trailing whitespace after the closing tag still unwraps it, and so
        // does an echo cut before it: either way no history comes back.
        assert_eq!(
            prompt_as_typed(&format!("{wrapped}\n\n")),
            "What was the marker?"
        );
        let cut = wrapped.trim_end_matches("</current_user_message>");
        assert_eq!(prompt_as_typed(cut), "What was the marker?");
        assert_eq!(prompt_as_typed(first), first);
        // A prompt that merely mentions the tags is left alone.
        assert_eq!(
            prompt_as_typed("explain <current_user_message> tags"),
            "explain <current_user_message> tags"
        );
    }

    #[tokio::test]
    #[ignore = "requires an authenticated stock cursor-agent and spends provider tokens"]
    async fn installed_cursor_completes_and_resumes_through_production_console_adapter() {
        let _home_guard = crate::console_adapter::longhouse_home_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("LONGHOUSE_HOME");
        unsafe {
            std::env::set_var("LONGHOUSE_HOME", temp.path().join("longhouse"));
        }
        let cursor_bin =
            std::env::var("LONGHOUSE_CURSOR_BIN").unwrap_or_else(|_| "cursor-agent".to_string());
        let marker = format!("LH_CURSOR_CONSOLE_CANARY_{}", Uuid::new_v4().simple());

        async fn run_turn(
            cursor_bin: &str,
            cwd: &Path,
            prompt: String,
            resume: Option<String>,
            longhouse_identity: Option<(String, String)>,
        ) -> CursorPrintRunSummary {
            let (session_id, thread_id) = longhouse_identity
                .unwrap_or_else(|| (Uuid::new_v4().to_string(), Uuid::new_v4().to_string()));
            let turn_id = Uuid::new_v4().to_string();
            let run_id = Uuid::new_v4().to_string();
            let client_request_id = format!("canary-{}", Uuid::new_v4());
            assert!(matches!(
                crate::turn_claims::default_registry()
                    .unwrap()
                    .claim(
                        &run_id,
                        &session_id,
                        &thread_id,
                        Some(&turn_id),
                        Some(&client_request_id),
                        "cursor",
                    )
                    .unwrap(),
                crate::turn_claims::ClaimOutcome::Acquired
            ));
            let summary = start_cursor_print_turn(CursorPrintRunConfig {
                session_id,
                thread_id,
                turn_id: Some(turn_id),
                run_id,
                client_request_id: Some(client_request_id),
                cwd: cwd.to_path_buf(),
                cursor_bin: cursor_bin.to_string(),
                prompt,
                resume_provider_thread_id: resume,
                model: Some("gpt-5.3-codex-low".to_string()),
                machine_name: "cursor-console-canary".to_string(),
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
                    let result = claim.result.unwrap();
                    assert_eq!(
                        result["terminal_state"],
                        "run_completed",
                        "stdout={}\nstderr={}",
                        std::fs::read_to_string(&summary.stdout_path).unwrap_or_default(),
                        std::fs::read_to_string(&summary.stderr_path).unwrap_or_default(),
                    );
                    return summary;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "Cursor Console canary timed out"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }

        let first = run_turn(
            &cursor_bin,
            temp.path(),
            format!("Reply with exactly {marker} and nothing else. Do not use tools."),
            None,
            None,
        )
        .await;
        let first_output = std::fs::read_to_string(&first.stdout_path).unwrap();
        assert!(first_output.contains(&marker));
        assert!(first_output.contains(&first.provider_thread_id));
        let binding: Value = serde_json::from_slice(
            &std::fs::read(
                temp.path()
                    .join("longhouse/managed-local/cursor-helm/binding-probes")
                    .join(format!("{}.json", first.session_id)),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(binding["status"], "observed");
        assert_eq!(binding["conversation_uuid"], first.provider_thread_id);
        assert_eq!(binding["thread_id"], first.thread_id);

        // Cursor closes the local process before its remote resume checkpoint
        // is immediately reusable. Real Console dispatch naturally crosses
        // the runtime-event/catalog round trip; keep the direct canary honest
        // to that boundary instead of manufacturing a zero-gap second turn.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let second = run_turn(
            &cursor_bin,
            temp.path(),
            "Reply with exactly the marker from the previous turn and nothing else. Do not use tools."
                .to_string(),
            Some(first.provider_thread_id.clone()),
            Some((first.session_id.clone(), first.thread_id.clone())),
        )
        .await;
        assert_eq!(second.provider_thread_id, first.provider_thread_id);
        // Judge the model's answer only: the echoed `user` event carries the
        // marker inside the rehydrated history, so the whole stdout always
        // contains it whether or not the model remembered anything.
        let answer = std::fs::read_to_string(&second.stdout_path)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|event| match event.get("type").and_then(Value::as_str) {
                Some("assistant") => cursor_message_text(&event),
                Some("result") => event
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            })
            .collect::<String>();
        assert!(answer.contains(&marker), "second turn answered: {answer}");

        let interrupt_turn_id = Uuid::new_v4().to_string();
        let interrupt_run_id = Uuid::new_v4().to_string();
        assert!(matches!(
            crate::turn_claims::default_registry()
                .unwrap()
                .claim(
                    &interrupt_run_id,
                    &first.session_id,
                    &first.thread_id,
                    Some(&interrupt_turn_id),
                    Some("cursor-canary-interrupt"),
                    "cursor",
                )
                .unwrap(),
            crate::turn_claims::ClaimOutcome::Acquired
        ));
        let interrupted = start_cursor_print_turn(CursorPrintRunConfig {
            session_id: first.session_id.clone(),
            thread_id: first.thread_id.clone(),
            turn_id: Some(interrupt_turn_id.clone()),
            run_id: interrupt_run_id.clone(),
            client_request_id: Some("cursor-canary-interrupt".to_string()),
            cwd: temp.path().to_path_buf(),
            cursor_bin: cursor_bin.clone(),
            prompt: "Use the shell tool to run exactly: sleep 30. Do not finish before the command finishes."
                .to_string(),
            resume_provider_thread_id: Some(first.provider_thread_id.clone()),
            model: Some("gpt-5.3-codex-low".to_string()),
            machine_name: "cursor-console-canary".to_string(),
            local_db_path: None,
        })
        .await
        .unwrap();
        let tool_deadline = tokio::time::Instant::now() + Duration::from_secs(90);
        loop {
            let stdout = std::fs::read_to_string(&interrupted.stdout_path).unwrap_or_default();
            if stdout.contains("\"type\":\"tool_call\"")
                || stdout.contains("\"type\": \"tool_call\"")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < tool_deadline,
                "Cursor did not begin the interrupt canary tool"
            );
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        interrupt_cursor_print_turn(
            &interrupt_run_id,
            &first.session_id,
            &first.thread_id,
            &interrupt_turn_id,
        )
        .unwrap();
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let claim = crate::turn_claims::default_registry()
                .unwrap()
                .read(&interrupt_run_id)
                .unwrap();
            if claim.state == "terminal" {
                assert_eq!(claim.result.unwrap()["terminal_state"], "run_cancelled");
                break;
            }
            assert!(
                tokio::time::Instant::now() < cancel_deadline,
                "Cursor interrupt did not settle"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_ne!(unsafe { libc::killpg(interrupted.process_group_id, 0) }, 0);

        tokio::time::sleep(Duration::from_secs(3)).await;
        let post_cancel_marker = format!("{marker}_AFTER_CANCEL");
        let post_cancel = run_turn(
            &cursor_bin,
            temp.path(),
            format!("Reply with exactly {post_cancel_marker} and nothing else. Do not use tools."),
            Some(first.provider_thread_id.clone()),
            Some((first.session_id.clone(), first.thread_id.clone())),
        )
        .await;
        assert!(std::fs::read_to_string(&post_cancel.stdout_path)
            .unwrap()
            .contains(&post_cancel_marker));

        match previous_home {
            Some(value) => unsafe { std::env::set_var("LONGHOUSE_HOME", value) },
            None => unsafe { std::env::remove_var("LONGHOUSE_HOME") },
        }
    }
    #[test]
    fn failed_terminal_handoff_keeps_status_until_durable() {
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
                    .claim(&run_id, &session_id, &thread_id, None, None, "cursor")
                    .unwrap();
                let sink = CursorPrintSink {
                    run: ConsoleRun {
                        provider: &CURSOR_CONSOLE,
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
                sink.post_terminal("run_completed", Some(0), None).await;
                let status_dir = crate::status_slot::status_slot_dir(&agent_dir);
                assert!(crate::status_slot::read_all(&status_dir)
                    .iter()
                    .any(|slot| slot.session_id == session_id && slot.run_id == run_id));
                assert_eq!(registry.read(&run_id).unwrap().state, "terminal");
                assert!(crate::outbox::collect_runtime_event_outbox(&outbox).is_empty());

                std::fs::remove_file(&outbox).unwrap();
                sink.post_terminal("run_completed", Some(0), None).await;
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
}
